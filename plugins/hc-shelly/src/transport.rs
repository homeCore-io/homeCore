//! One session per dimmer. Only one RPC is outstanding at a time.
use crate::{
    config::{DeviceEntry, Mqtt, Transport},
    rpc::{base_url, rpc_error, Http, ShellyError},
};
use anyhow::{bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use rumqttc::{AsyncClient, Event, EventLoop, MqttOptions, Packet, QoS, SubscribeFilter};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::net::{TcpStream, UdpSocket};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};
use tracing::warn;

pub enum Channel {
    Http(Box<Http>),
    Rpc {
        wire: Wire,
        challenge: Option<Value>,
        pending_refresh: bool,
    },
}

type PacketBus = tokio::sync::broadcast::Sender<std::sync::Arc<rumqttc::Publish>>;
#[derive(Clone)]
pub struct Embedded {
    pub publisher: plugin_sdk_rs::DevicePublisher,
    pub bus: PacketBus,
}

pub enum MqttLink {
    External(AsyncClient, Box<EventLoop>),
    Core(
        Box<plugin_sdk_rs::DevicePublisher>,
        tokio::sync::broadcast::Receiver<std::sync::Arc<rumqttc::Publish>>,
    ),
}
impl MqttLink {
    async fn next(&mut self) -> Result<std::sync::Arc<rumqttc::Publish>> {
        match self {
            Self::Core(_, rx) => Ok(rx.recv().await?),
            Self::External(_, events) => loop {
                if let Event::Incoming(Packet::Publish(msg)) = events.poll().await? {
                    return Ok(std::sync::Arc::new(msg));
                }
            },
        }
    }
}
pub enum Wire {
    Ws(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Udp(UdpSocket),
    Mqtt {
        link: MqttLink,
        topic: String,
        reply: String,
        events_topic: String,
        online_topic: String,
    },
}

enum Incoming {
    Frame(Value),
    Refresh,
}

pub(crate) fn is_light_change_notification(frame: &Value) -> bool {
    let Some(light) = frame
        .get("params")
        .and_then(|p| p.get("light:0"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    match frame.get("method").and_then(Value::as_str) {
        Some("NotifyFullStatus") => true,
        Some("NotifyStatus") => light.contains_key("output") || light.contains_key("brightness"),
        _ => false,
    }
}

impl Channel {
    pub async fn connect(
        device: &DeviceEntry,
        broker: &Mqtt,
        source: &str,
        http_timeout: Duration,
    ) -> Result<Self> {
        let mut pending_refresh = false;
        let wire = match device.transport {
            Transport::Http => {
                return Ok(Self::Http(Box::new(Http::new(
                    &device.host,
                    &device.password,
                    http_timeout,
                )?)))
            }
            Transport::Websocket => {
                let mut url = base_url(&device.host)?.join("rpc")?;
                url.set_scheme("ws")
                    .map_err(|_| anyhow::anyhow!("invalid WebSocket URL"))?;
                Wire::Ws(Box::new(
                    tokio_tungstenite::connect_async(url.as_str()).await?.0,
                ))
            }
            Transport::Udp => {
                let url = base_url(&device.host)?;
                let addr = tokio::net::lookup_host((
                    url.host_str().unwrap().trim_matches(['[', ']']),
                    device.udp_port.context("missing udp_port")?,
                ))
                .await?
                .next()
                .context("unresolved UDP host")?;
                let socket = UdpSocket::bind(if addr.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                })
                .await?;
                socket.connect(addr).await?;
                Wire::Udp(socket)
            }
            Transport::Mqtt => {
                let reply = format!("{source}/rpc");
                let events_topic = format!("{}/events/rpc", device.mqtt_topic);
                let online_topic = format!("{}/online", device.mqtt_topic);
                let link = if let Some(core) = &broker.embedded {
                    MqttLink::Core(Box::new(core.publisher.clone()), core.bus.subscribe())
                } else {
                    let mut opts =
                        MqttOptions::new(source, broker.broker_host.trim(), broker.broker_port);
                    if !broker.username.trim().is_empty() {
                        opts.set_credentials(&broker.username, &broker.password);
                    }
                    let (client, mut events) = AsyncClient::new(opts, 8);
                    let filters = [reply.clone(), events_topic.clone(), online_topic.clone()];
                    client
                        .subscribe_many(filters.map(|t| SubscribeFilter::new(t, QoS::AtMostOnce)))
                        .await?;
                    loop {
                        match events.poll().await? {
                            Event::Incoming(Packet::SubAck(ack)) => {
                                ensure!(
                                    ack.return_codes.len() == 3
                                        && !ack
                                            .return_codes
                                            .contains(&rumqttc::SubscribeReasonCode::Failure),
                                    "broker rejected Shelly subscriptions"
                                );
                                break;
                            }
                            Event::Incoming(Packet::Publish(msg)) if msg.topic == online_topic => {
                                ensure!(msg.payload.as_ref() != b"false", "Shelly offline");
                                if !msg.retain && msg.payload.as_ref() == b"true" {
                                    pending_refresh = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    MqttLink::External(client, Box::new(events))
                };
                Wire::Mqtt {
                    link,
                    topic: format!("{}/rpc", device.mqtt_topic),
                    reply,
                    events_topic,
                    online_topic,
                }
            }
        };
        Ok(Self::Rpc {
            wire,
            challenge: None,
            pending_refresh,
        })
    }

    pub async fn call(
        &mut self,
        source: &str,
        password: &str,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let (wire, challenge, pending_refresh) = match self {
            Self::Http(http) => return http.call(method, params).await,
            Self::Rpc {
                wire,
                challenge,
                pending_refresh,
            } => (wire, challenge, pending_refresh),
        };
        for attempt in 0..2 {
            let id = rand::random::<u32>() & 0x7fffffff;
            let mut request = json!({"id":id,"src":source,"method":method,"params":params});
            if let Some(c) = challenge.as_mut() {
                request["auth"] = auth(c, password, rand::random())?;
                c["nc"] = json!(c["nc"].as_u64().unwrap_or(1) + 1);
            }
            wire.send(request).await?;
            let response = loop {
                match wire.recv().await? {
                    Incoming::Refresh => {
                        *pending_refresh = true;
                    }
                    Incoming::Frame(frame) => {
                        if frame.get("id").and_then(Value::as_u64) == Some(u64::from(id)) {
                            break frame;
                        }
                        if is_light_change_notification(&frame) {
                            *pending_refresh = true;
                        }
                    }
                }
            };
            if let Some(err) = response.get("error") {
                if err.get("code").and_then(Value::as_i64) == Some(401) {
                    if attempt == 0 {
                        if password.is_empty() {
                            return Err(ShellyError::Auth(
                                "device requires its admin password".into(),
                            )
                            .into());
                        }
                        let raw_challenge =
                            err.get("message").and_then(Value::as_str).ok_or_else(|| {
                                ShellyError::Auth("missing authentication challenge".into())
                            })?;
                        let parsed: Value = serde_json::from_str(raw_challenge).map_err(|_| {
                            ShellyError::Auth("invalid authentication challenge".into())
                        })?;
                        *challenge = Some(parsed);
                        continue;
                    }
                    *challenge = None;
                    return Err(ShellyError::Auth("device rejected admin password".into()).into());
                }
                return Err(rpc_error(method, err));
            }
            return response
                .get("result")
                .cloned()
                .context("missing RPC result");
        }
        Err(ShellyError::Auth("device rejected admin password".into()).into())
    }

    // Notifications often contain just one attribute. Read the full component
    // after a change rather than publishing partial or retained device state.
    pub async fn changed(&mut self) -> Result<()> {
        let Self::Rpc {
            wire,
            pending_refresh,
            ..
        } = self
        else {
            return std::future::pending().await;
        };
        if std::mem::take(pending_refresh) {
            return Ok(());
        }
        loop {
            match wire.recv().await? {
                Incoming::Refresh => return Ok(()),
                Incoming::Frame(frame) => {
                    if is_light_change_notification(&frame) {
                        return Ok(());
                    }
                }
            }
        }
    }
}

impl Wire {
    async fn send(&mut self, frame: Value) -> Result<()> {
        let text = frame.to_string();
        match self {
            Self::Ws(ws) => ws.send(Message::Text(text.into())).await?,
            Self::Udp(socket) => {
                socket.send(text.as_bytes()).await?;
            }
            Self::Mqtt {
                link: MqttLink::Core(publisher, _),
                topic,
                ..
            } => {
                publisher
                    .publish_topic(topic, text.as_bytes(), false)
                    .await?
            }
            Self::Mqtt {
                link: MqttLink::External(client, _),
                topic,
                ..
            } => {
                client
                    .publish(topic.as_str(), QoS::AtMostOnce, false, text)
                    .await?
            }
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<Incoming> {
        loop {
            match self {
                Self::Ws(ws) => match ws.next().await.context("WebSocket disconnected")?? {
                    Message::Text(text) => match serde_json::from_str::<Value>(&text) {
                        Ok(frame) => return Ok(Incoming::Frame(frame)),
                        Err(error) => {
                            warn!(%error, "Ignoring malformed JSON WebSocket frame from Shelly");
                        }
                    },
                    Message::Close(_) => bail!("WebSocket closed"),
                    Message::Ping(_) => ws.flush().await?,
                    _ => {}
                },
                Self::Udp(socket) => {
                    let mut buf = [0; 8192];
                    let n = socket.recv(&mut buf).await?;
                    match serde_json::from_slice::<Value>(&buf[..n]) {
                        Ok(frame) => return Ok(Incoming::Frame(frame)),
                        Err(error) => {
                            warn!(%error, bytes = n, "Ignoring malformed JSON UDP packet from Shelly");
                        }
                    }
                }
                Self::Mqtt {
                    link,
                    reply,
                    events_topic,
                    online_topic,
                    ..
                } => {
                    let msg = link.next().await?;
                    if msg.topic != *reply
                        && msg.topic != *events_topic
                        && msg.topic != *online_topic
                    {
                        continue;
                    }
                    // Handle retained and live online status BEFORE skipping retained events.
                    if msg.topic == *online_topic {
                        ensure!(msg.payload.as_ref() != b"false", "Shelly offline");
                        if !msg.retain && msg.payload.as_ref() == b"true" {
                            return Ok(Incoming::Refresh);
                        }
                        continue;
                    }
                    if msg.retain {
                        continue;
                    }
                    let frame: Value = match serde_json::from_slice(&msg.payload) {
                        Ok(frame) => frame,
                        Err(error) => {
                            warn!(
                                topic = %msg.topic,
                                %error,
                                "Ignoring malformed JSON MQTT payload from Shelly"
                            );
                            continue;
                        }
                    };
                    if msg.topic == *reply
                        || (msg.topic == *events_topic && frame.get("method").is_some())
                    {
                        return Ok(Incoming::Frame(frame));
                    }
                }
            }
        }
    }
}

fn auth(challenge: &Value, password: &str, cnonce: u32) -> Result<Value> {
    if password.is_empty() {
        return Err(ShellyError::Auth("device requires its admin password".into()).into());
    }
    if challenge["auth_type"] != "digest" || challenge["algorithm"] != "SHA-256" {
        return Err(ShellyError::Auth("unsupported RPC authentication challenge".into()).into());
    }
    let realm = challenge["realm"]
        .as_str()
        .ok_or_else(|| ShellyError::Auth("authentication realm missing".into()))?;
    let nonce = match &challenge["nonce"] {
        Value::String(nonce) => nonce.clone(),
        Value::Number(nonce) => nonce.to_string(),
        _ => return Err(ShellyError::Auth("authentication nonce missing".into()).into()),
    };
    let nc = format!("{:08x}", challenge["nc"].as_u64().unwrap_or(1));
    let hash = |value: &str| format!("{:x}", Sha256::digest(value.as_bytes()));
    let ha1 = hash(&format!("admin:{realm}:{password}"));
    let ha2 = hash("dummy_method:dummy_uri");
    let response = hash(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"));
    Ok(
        json!({"realm":realm,"username":"admin","nonce":challenge["nonce"],
        "cnonce":cnonce,"nc":nc,"response":response,"algorithm":"SHA-256"}),
    )
}

#[cfg(test)]
mod tests;
