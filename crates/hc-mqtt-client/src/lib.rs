//! `hc-mqtt-client` — async MQTT client and internal event bridge.
//!
//! Connects to the broker via `rumqttc`, subscribes to `homecore/#`, converts
//! incoming publishes into typed [`Event`] values, and broadcasts them on a
//! Tokio `broadcast` channel.  A lightweight [`PublishHandle`] is exposed so
//! other crates can send commands without depending on `rumqttc` directly.

use anyhow::{Context, Result};
use hc_types::event::Event;
use rumqttc::{AsyncClient, EventLoop, MqttOptions, Packet, QoS};
use tokio::sync::{broadcast, oneshot};
use tracing::{debug, error, info, warn};

/// Configuration for the internal MQTT client.
#[derive(Debug, Clone)]
pub struct MqttClientConfig {
    pub broker_host: String,
    pub broker_port: u16,
    pub client_id: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl Default for MqttClientConfig {
    fn default() -> Self {
        Self {
            broker_host: "127.0.0.1".into(),
            broker_port: 1883,
            client_id: "internal.core".into(),
            username: None,
            password: None,
        }
    }
}

/// Cheap-to-clone handle for publishing to the broker.
#[derive(Clone)]
pub struct PublishHandle {
    out: Out,
    /// Whether the client is connected to the broker now.
    link: tokio::sync::watch::Receiver<bool>,
    /// The devices being deleted, which take no command (see [`Leaving`]).
    leaving: std::sync::Arc<Leaving>,
}

/// Where a publish goes: the broker, or (for tests) a channel that keeps it.
#[derive(Clone)]
enum Out {
    Mqtt(AsyncClient),
    Kept(tokio::sync::mpsc::UnboundedSender<Published>),
}

/// One message a [`PublishHandle::keeping`] handle was asked to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub topic: String,
    pub payload: Vec<u8>,
    pub retain: bool,
}

/// The devices being deleted right now. homeCore turns a switch off before
/// deleting it when a plugin controls it (`hc_api::delete_safely`), and
/// until the device is gone nothing else may command it: not the plugin
/// through the API, not a rule that answers "off" with "on", not a scene or
/// a rotation. Every command leaves through a [`PublishHandle`], so it is
/// checked here, once, for all of them.
///
/// The count is what an ordinary command reads: one atomic load, zero
/// unless a delete is under way, and nothing more.
#[derive(Default)]
struct Leaving {
    held: std::sync::atomic::AtomicUsize,
    /// How many deletes hold each device: two of the same device at once
    /// keep it shut until both are done.
    ids: std::sync::Mutex<std::collections::HashMap<String, usize>>,
}

impl Leaving {
    fn has(&self, device_id: &str) -> bool {
        if self.held.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return false;
        }
        self.ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(device_id)
    }
}

/// A device shut to commands until this is dropped ([`PublishHandle::hold`]).
pub struct Held {
    leaving: std::sync::Arc<Leaving>,
    device_id: String,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut ids = self.leaving.ids.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = ids.get_mut(&self.device_id) {
            *n -= 1;
            if *n == 0 {
                ids.remove(&self.device_id);
            }
        }
        self.leaving
            .held
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

/// A device command that wasn't sent: the device is being deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLeaving(pub String);

impl std::fmt::Display for DeviceLeaving {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "device {} is being deleted and takes no more commands, so this one wasn't sent",
            self.0
        )
    }
}

impl std::error::Error for DeviceLeaving {}

/// How long a device command waits for the broker connection to come back
/// before it fails. Long enough to ride out a reconnect (the client tries
/// again 2 s after losing the broker); short enough that a command is never
/// carried out minutes after it was asked for.
pub const COMMAND_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// A device command that wasn't sent: core isn't connected to its broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrokerUnavailable;

impl std::fmt::Display for BrokerUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("homeCore isn't connected to its MQTT broker, so the command wasn't sent")
    }
}

impl std::error::Error for BrokerUnavailable {}

impl PublishHandle {
    /// Whether the client is connected to the broker now.
    pub fn connected(&self) -> bool {
        *self.link.borrow()
    }

    /// Whether the client is connected, to watch: it changes as the
    /// connection comes and goes. For a publisher that must send its retained
    /// messages again whenever core is back on the broker.
    pub fn link(&self) -> tokio::sync::watch::Receiver<bool> {
        self.link.clone()
    }

    /// Wait up to [`COMMAND_GRACE`] for the broker connection; an error
    /// ([`BrokerUnavailable`]) if it doesn't come. Device commands check this
    /// before they are sent, and before they are tracked for confirmation, so
    /// one made while the broker is away fails now rather than waiting in the
    /// queue to be carried out whenever the broker comes back.
    pub async fn wait_connected(&self) -> Result<()> {
        if self.connected() {
            return Ok(());
        }
        let mut link = self.link.clone();
        let up = tokio::time::timeout(COMMAND_GRACE, async {
            link.wait_for(|up| *up).await.is_ok()
        })
        .await
        .unwrap_or(false);
        if up {
            Ok(())
        } else {
            Err(BrokerUnavailable.into())
        }
    }

    /// A handle that publishes nowhere and keeps what it was asked to
    /// publish, connected as far as callers can tell. For tests that need
    /// to see what homeCore sends without a broker.
    pub fn keeping() -> (Self, tokio::sync::mpsc::UnboundedReceiver<Published>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // The link keeps its last value, up, once the sender is gone.
        let (_, link) = tokio::sync::watch::channel(true);
        (
            Self {
                out: Out::Kept(tx),
                link,
                leaving: Default::default(),
            },
            rx,
        )
    }

    async fn send(&self, topic: &str, qos: QoS, retain: bool, payload: Vec<u8>) -> Result<()> {
        match &self.out {
            Out::Mqtt(client) => client
                .publish(topic, qos, retain, payload)
                .await
                .context("MQTT publish failed"),
            Out::Kept(tx) => tx
                .send(Published {
                    topic: topic.to_string(),
                    payload,
                    retain,
                })
                .map_err(|_| anyhow::anyhow!("nothing is keeping what this handle publishes")),
        }
    }

    /// Shut `device_id` to commands until what is returned is dropped: it is
    /// being deleted. Held once per delete, so two deletes of one device at
    /// once keep it shut until both are done. Every clone of this handle
    /// sees it.
    pub fn hold(&self, device_id: &str) -> Held {
        *self
            .leaving
            .ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(device_id.to_string())
            .or_insert(0) += 1;
        self.leaving
            .held
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Held {
            leaving: self.leaving.clone(),
            device_id: device_id.to_string(),
        }
    }

    /// Whether `device_id` is being deleted and takes no command. For a
    /// caller to ask before it holds a command for confirmation; the publish
    /// itself refuses too. One atomic load when no delete is under way.
    #[inline]
    pub fn leaving(&self, device_id: &str) -> bool {
        self.leaving.has(device_id)
    }

    /// A command written straight to a device's command topic (a rule's
    /// publish step) is a command too.
    fn refuse_if_leaving(&self, topic: &str) -> Result<()> {
        if self.leaving.held.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return Ok(());
        }
        match hc_types::device_id::parse_device_topic(topic) {
            Some(t) if t.kind == "cmd" && self.leaving.has(&t.device_id()) => {
                Err(DeviceLeaving(t.device_id()).into())
            }
            _ => Ok(()),
        }
    }

    /// Publish raw bytes to `topic` at QoS 0, non-retained.
    pub async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<()> {
        self.refuse_if_leaving(topic)?;
        self.send(topic, QoS::AtMostOnce, false, payload).await
    }

    /// The off that a delete itself sends to the device it holds
    /// ([`Self::hold`]): the one command that still goes.
    pub async fn publish_command_held(&self, device_id: &str, payload: Vec<u8>) -> Result<()> {
        let topic = hc_types::device_id::device_topic(device_id, "cmd").ok_or_else(|| {
            anyhow::anyhow!(
                "device id {device_id:?} is not <instance>.<local id>, so it has no command topic"
            )
        })?;
        self.wait_connected().await?;
        self.send(&topic, QoS::AtMostOnce, false, payload).await
    }

    /// Send a command to a device, on its command topic
    /// (`homecore/devices/<instance>/<local id>/cmd`). An id without an
    /// instance has no topic: that is an error, not a silent no-op.
    ///
    /// Boxed: the rule executor awaits this inside its recursive step
    /// future, where every byte counts against the stack of a rule that
    /// runs another (see the Delay step's boxing there).
    pub fn publish_command<'a>(
        &'a self,
        device_id: &'a str,
        payload: Vec<u8>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let topic = hc_types::device_id::device_topic(device_id, "cmd").ok_or_else(|| {
                anyhow::anyhow!(
                    "device id {device_id:?} is not <instance>.<local id>, so it has no command topic"
                )
            })?;
            if self.leaving(device_id) {
                return Err(DeviceLeaving(device_id.to_string()).into());
            }
            self.wait_connected().await?;
            // Again: a delete may have begun while this waited for the broker.
            if self.leaving(device_id) {
                return Err(DeviceLeaving(device_id.to_string()).into());
            }
            self.send(&topic, QoS::AtMostOnce, false, payload).await
        })
    }

    /// Publish a retained message at QoS 1.
    pub async fn publish_retained(&self, topic: &str, payload: Vec<u8>) -> Result<()> {
        self.send(topic, QoS::AtLeastOnce, true, payload).await
    }

    /// Serialise `value` to JSON and publish it.
    pub async fn publish_json<T: serde::Serialize>(
        &self,
        topic: &str,
        value: &T,
        retain: bool,
    ) -> Result<()> {
        let payload = serde_json::to_vec(value).context("JSON serialisation failed")?;
        self.refuse_if_leaving(topic)?;
        self.send(topic, QoS::AtLeastOnce, retain, payload).await
    }
}

/// Owns the MQTT event loop.  Drive it by calling [`MqttClient::run`].
pub struct MqttClient {
    config: MqttClientConfig,
    tx: broadcast::Sender<Event>,
    client: AsyncClient,
    eventloop: EventLoop,
    /// Additional topic filters to subscribe to on connect (beyond `homecore/#`).
    extra_subscriptions: Vec<String>,
    /// Whether the client is connected to the broker; read by [`PublishHandle`].
    link: tokio::sync::watch::Sender<bool>,
    /// The devices being deleted; shared with every [`PublishHandle`].
    leaving: std::sync::Arc<Leaving>,
    /// Optional one-shot sender that fires once subscriptions are confirmed on
    /// the first connect.  Lets the caller know it is safe to launch plugins.
    ready_tx: Option<oneshot::Sender<()>>,
}

impl MqttClient {
    /// Build the client.  Returns `(MqttClient, broadcast::Receiver<Event>)`.
    pub fn new(config: MqttClientConfig) -> (Self, broadcast::Receiver<Event>) {
        // Room for a burst (every plugin re-sending every device at start)
        // while the state bridge catches up; a receiver that falls further
        // behind loses the oldest messages.
        let (tx, rx) = broadcast::channel(8192);

        let mut opts = MqttOptions::new(&config.client_id, &config.broker_host, config.broker_port);
        opts.set_keep_alive(std::time::Duration::from_secs(30));
        opts.set_clean_session(true);
        // Accept large payloads (up to the broker's 256 KiB max) so big retained
        // capability manifests (rich config schema + actions) aren't dropped on
        // the way in — the rumqttc default incoming limit is only ~10 KiB.
        opts.set_max_packet_size(256 * 1024, 256 * 1024);

        if let (Some(u), Some(p)) = (&config.username, &config.password) {
            opts.set_credentials(u, p);
        }

        let (client, mut eventloop) = AsyncClient::new(opts, 256);
        // Commands go out as soon as a rule sends them. With Nagle on, a
        // command sent while the one before was still unacknowledged waited
        // for that ack, and delayed acks made it up to 40 ms.
        let mut network = rumqttc::NetworkOptions::new();
        network.set_tcp_nodelay(true);
        eventloop.set_network_options(network);
        (
            Self {
                config,
                tx,
                client,
                eventloop,
                extra_subscriptions: Vec::new(),
                ready_tx: None,
                link: tokio::sync::watch::channel(false).0,
                leaving: Default::default(),
            },
            rx,
        )
    }

    /// Register a one-shot sender that will be signalled once the first
    /// `homecore/#` subscription is confirmed.  Use this to delay plugin
    /// launch until the internal client is actually listening.
    pub fn set_ready_notify(&mut self, tx: oneshot::Sender<()>) {
        self.ready_tx = Some(tx);
    }

    /// Add extra topic filters to subscribe to on (re)connect.
    /// Call before [`run`] to ensure the subscriptions are in place from the start.
    pub fn add_subscription(&mut self, filter: impl Into<String>) {
        self.extra_subscriptions.push(filter.into());
    }

    /// Returns a publish handle that can be cloned and shared freely.
    pub fn publish_handle(&self) -> PublishHandle {
        PublishHandle {
            out: Out::Mqtt(self.client.clone()),
            link: self.link.subscribe(),
            leaving: self.leaving.clone(),
        }
    }

    /// Connect, subscribe to `homecore/#`, and drive the event loop.
    /// Spawn this in a dedicated `tokio::task`.
    pub async fn run(mut self) -> Result<()> {
        info!(
            broker = %self.config.broker_host,
            port   = self.config.broker_port,
            id     = %self.config.client_id,
            "homeCore connecting to the MQTT broker at {}:{} as {}, to hear every homecore/ topic",
            self.config.broker_host,
            self.config.broker_port,
            self.config.client_id
        );

        loop {
            match self.eventloop.poll().await {
                Ok(rumqttc::Event::Incoming(Packet::ConnAck(_))) => {
                    info!(
                        "homeCore connected to the MQTT broker at {}:{} as {}; subscribing to its topics",
                        self.config.broker_host,
                        self.config.broker_port,
                        self.config.client_id
                    );
                    self.link.send_replace(true);
                    // Queued from another task, never awaited here. A
                    // subscribe waits for room in the request queue, and only
                    // this loop's `poll` empties it: publishes made while the
                    // broker was away can fill it, and waiting here then left
                    // core connected and deaf for good.
                    let client = self.client.clone();
                    let filters = subscription_filters(&self.extra_subscriptions);
                    // Fires only on the first connect; reconnects have none.
                    let ready = self.ready_tx.take();
                    tokio::spawn(async move {
                        for filter in filters {
                            debug!(%filter, "homeCore subscribing to {filter} on its MQTT broker");
                            // QoS 0, not 1. rumqttd gives a new subscription
                            // its retained messages in one batch and drops
                            // what doesn't fit; at QoS 1 the batch is its
                            // in-flight window, a constant 100, so a restart
                            // lost every retained state, availability and
                            // plugin manifest past the hundredth. At QoS 0 it
                            // is `max_outgoing_packet_count`, which hc-broker
                            // sets. On loopback the ack adds nothing, and
                            // rumqttd still reads QoS 0 from its log at the
                            // client's pace, so a busy moment drops nothing.
                            if let Err(e) = client.subscribe(&filter, QoS::AtMostOnce).await {
                                // The event loop has gone; nothing to subscribe for.
                                error!(
                                    %filter,
                                    error = %e,
                                    "homeCore could not subscribe to {filter}: {e}. Its MQTT client is no longer running (as when homeCore shuts down), so the remaining subscriptions are skipped"
                                );
                                return;
                            }
                        }
                        // Subscribed and ready.
                        if let Some(tx) = ready {
                            let _ = tx.send(());
                        }
                    });
                }

                Ok(rumqttc::Event::Incoming(Packet::Publish(p))) => {
                    debug!(topic = %p.topic, bytes = p.payload.len(), "MQTT rx");
                    let ev = Event::MqttMessage {
                        timestamp: chrono::Utc::now(),
                        topic: p.topic.clone(),
                        payload: p.payload.to_vec(),
                        retain: p.retain,
                    };
                    let _ = self.tx.send(ev);
                }

                Ok(rumqttc::Event::Incoming(Packet::Disconnect)) => {
                    warn!(
                        "The MQTT broker at {}:{} disconnected homeCore's client {}; reconnecting",
                        self.config.broker_host, self.config.broker_port, self.config.client_id
                    );
                    self.link.send_replace(false);
                }

                Ok(_) => {}

                Err(e) => {
                    error!(
                        error = %e,
                        "homeCore lost or could not make its connection to the MQTT broker at {}:{}: {e}. \
                         Device and plugin messages do not reach homeCore meanwhile; trying again in 2 s",
                        self.config.broker_host,
                        self.config.broker_port
                    );
                    self.link.send_replace(false);
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
    }
}

/// Push connections off the broker by client id, now.
///
/// The broker checks a login only when a connection opens, so a client whose
/// login was just removed (a plugin runtime removed or reset in homeCore, and
/// the plugins placed on it) would otherwise stay connected until it next
/// reconnected. MQTT replaces a connection when another arrives with the same
/// client id, so core connects briefly as each one, with its own login, and
/// leaves at once. The client's reconnect then meets the login check and is
/// refused.
///
/// Best effort: an id that is not connected costs one short connection, and a
/// broker that does not answer is logged rather than failing the caller.
pub async fn take_over(cfg: &MqttClientConfig, client_ids: &[String]) {
    for id in client_ids {
        match take_over_one(cfg, id).await {
            Ok(()) => info!(
                client_id = %id,
                "Pushed client {id} off the MQTT broker because its login was removed; its next login is checked and refused"
            ),
            Err(e) => {
                warn!(
                    client_id = %id,
                    error = %format!("{e:#}"),
                    "Could not push client {id} off the MQTT broker after its login was removed: {e:#}. It stays connected until it next reconnects, when its login is refused"
                )
            }
        }
    }
}

async fn take_over_one(cfg: &MqttClientConfig, client_id: &str) -> Result<()> {
    let mut opts = MqttOptions::new(client_id, cfg.broker_host.clone(), cfg.broker_port);
    opts.set_keep_alive(std::time::Duration::from_secs(5));
    opts.set_clean_session(true);
    if let (Some(u), Some(p)) = (&cfg.username, &cfg.password) {
        opts.set_credentials(u.clone(), p.clone());
    }
    let (client, mut events) = AsyncClient::new(opts, 4);
    let connected = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match events.poll().await {
                Ok(rumqttc::Event::Incoming(Packet::ConnAck(_))) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(anyhow::anyhow!("{e}")),
            }
        }
    })
    .await
    .context("the broker did not answer")?;
    connected?;
    let _ = client.disconnect().await;
    // Let the DISCONNECT go out before the connection is dropped.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while events.poll().await.is_ok() {}
    })
    .await;
    Ok(())
}

/// The filters to subscribe to: `homecore/#` and the extra ones, leaving out
/// any another one already covers. A broker delivers a message once for each
/// subscribed filter it matches, so overlapping filters (`homecore/#` and
/// `#`) would hand core every message twice: a toggle command relayed twice
/// undoes itself.
fn subscription_filters(extra: &[String]) -> Vec<String> {
    let mut all: Vec<String> = std::iter::once("homecore/#".to_string())
        .chain(extra.iter().cloned())
        .collect();
    all.dedup();
    let mut kept: Vec<String> = Vec::new();
    for (i, f) in all.iter().enumerate() {
        let covered = all
            .iter()
            .enumerate()
            .any(|(j, g)| j != i && filter_covers(g, f) && (!filter_covers(f, g) || j < i));
        if !covered && !kept.contains(f) {
            kept.push(f.clone());
        }
    }
    kept
}

/// Whether every topic `inner` matches is matched by `outer` too.
fn filter_covers(outer: &str, inner: &str) -> bool {
    let o: Vec<&str> = outer.split('/').collect();
    let n: Vec<&str> = inner.split('/').collect();
    for (k, seg) in o.iter().enumerate() {
        if *seg == "#" {
            // `#` matches the level above it too, and anything below. A `$`
            // topic is matched only by a filter that names `$` itself.
            return !(k == 0 && n.first().is_some_and(|s| s.starts_with('$')));
        }
        let Some(other) = n.get(k) else {
            return false;
        };
        match (*seg, *other) {
            ("+", "#") => return false,
            ("+", _) => {}
            (a, b) if a == b => {}
            _ => return false,
        }
    }
    o.len() == n.len()
}

#[cfg(test)]
mod subscription_tests {
    use super::*;

    #[test]
    fn everything_takes_the_place_of_homecore() {
        assert_eq!(subscription_filters(&["#".into()]), vec!["#".to_string()]);
    }

    #[test]
    fn filters_that_do_not_overlap_are_all_kept() {
        assert_eq!(
            subscription_filters(&["stat/#".into(), "zigbee2mqtt/+".into()]),
            vec!["homecore/#", "stat/#", "zigbee2mqtt/+"]
        );
    }

    #[test]
    fn a_filter_inside_another_goes() {
        assert_eq!(
            subscription_filters(&[
                "homecore/devices/+/state".into(),
                "stat/#".into(),
                "stat/+/POWER".into()
            ]),
            vec!["homecore/#", "stat/#"]
        );
        assert_eq!(
            subscription_filters(&["homecore/#".into()]),
            vec!["homecore/#"]
        );
    }

    #[test]
    fn covering() {
        assert!(filter_covers("a/#", "a"));
        assert!(filter_covers("a/+/c", "a/b/c"));
        assert!(!filter_covers("a/+/c", "a/#"));
        assert!(!filter_covers("a/b", "a/b/c"));
        assert!(!filter_covers("#", "$SYS/#"));
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Read one MQTT packet: its type nibble, discarding its body.
    async fn read_packet(sock: &mut tokio::net::TcpStream) -> std::io::Result<u8> {
        Ok(read_packet_body(sock).await?.0)
    }

    /// Read one MQTT packet: its type nibble and its body.
    async fn read_packet_body(sock: &mut tokio::net::TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
        let first = sock.read_u8().await?;
        let (mut len, mut shift) = (0usize, 0);
        loop {
            let b = sock.read_u8().await?;
            len |= ((b & 0x7f) as usize) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let mut body = vec![0; len];
        sock.read_exact(&mut body).await?;
        Ok((first >> 4, body))
    }

    /// A broker that answers on `port`: accepts one connection, CONNACKs it,
    /// and returns the topic of every PUBLISH it hears within `window`.
    async fn broker_hearing(listener: TcpListener, window: std::time::Duration) -> Vec<String> {
        let (mut sock, _) = listener.accept().await.unwrap();
        assert_eq!(read_packet(&mut sock).await.unwrap(), 1, "CONNECT");
        sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        let mut topics = Vec::new();
        let _ = tokio::time::timeout(window, async {
            loop {
                let Ok((kind, body)) = read_packet_body(&mut sock).await else {
                    return;
                };
                if kind == 3 {
                    let len = u16::from_be_bytes([body[0], body[1]]) as usize;
                    topics.push(String::from_utf8(body[2..2 + len].to_vec()).unwrap());
                }
            }
        })
        .await;
        topics
    }

    /// A command made while the broker is away fails once the grace runs
    /// out, and is never carried out when the broker comes back: a toggle
    /// made during an outage must not flip the light minutes later.
    #[tokio::test]
    async fn a_command_made_while_the_broker_is_away_fails_and_never_goes_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (client, _rx) = MqttClient::new(MqttClientConfig {
            broker_port: port,
            client_id: "test.core".into(),
            ..Default::default()
        });
        let handle = client.publish_handle();
        // The broker is away: connections are refused.
        drop(listener);
        let run = tokio::spawn(client.run());
        let asked = std::time::Instant::now();
        let err = handle
            .publish_command("hue.lamp", br#"{"on":"toggle"}"#.to_vec())
            .await
            .expect_err("a command with no broker must fail");
        assert!(err.downcast_ref::<BrokerUnavailable>().is_some(), "{err}");
        assert!(asked.elapsed() >= COMMAND_GRACE, "it waited for the grace");

        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let heard = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            broker_hearing(listener, std::time::Duration::from_secs(1)),
        )
        .await
        .expect("the client never reconnected");
        run.abort();
        assert!(
            !heard.iter().any(|t| t.ends_with("/cmd")),
            "the failed command went out late: {heard:?}"
        );
    }

    /// A command made before the connection is up (core starting, or a
    /// reconnect under way) waits for it and goes out.
    #[tokio::test]
    async fn a_command_made_before_the_connection_is_up_waits_for_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (client, _rx) = MqttClient::new(MqttClientConfig {
            broker_port: port,
            client_id: "test.core".into(),
            ..Default::default()
        });
        let handle = client.publish_handle();
        let broker = tokio::spawn(broker_hearing(listener, std::time::Duration::from_secs(2)));
        let run = tokio::spawn(client.run());
        handle
            .publish_command("hue.lamp", br#"{"on":true}"#.to_vec())
            .await
            .unwrap();
        let heard = broker.await.unwrap();
        run.abort();
        assert!(
            heard.contains(&"homecore/devices/hue/lamp/cmd".to_string()),
            "{heard:?}"
        );
    }

    /// Publishes made while the broker was away fill the client's request
    /// queue. On the next CONNACK the subscriptions must still go out:
    /// awaiting room in that queue from inside the loop that empties it
    /// left core connected and deaf for good.
    #[tokio::test]
    async fn a_full_request_queue_does_not_stop_the_subscriptions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (client, _rx) = MqttClient::new(MqttClientConfig {
            broker_port: port,
            client_id: "test.core".into(),
            ..Default::default()
        });
        let handle = client.publish_handle();
        // What other tasks queued while the broker was down: the queue is full.
        for i in 0..256 {
            handle
                .publish(&format!("homecore/devices/d{i}/cmd"), b"{}".to_vec())
                .await
                .unwrap();
        }

        let broker = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            assert_eq!(read_packet(&mut sock).await.unwrap(), 1, "CONNECT");
            sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
            loop {
                if read_packet(&mut sock).await.unwrap() == 8 {
                    return; // SUBSCRIBE
                }
            }
        });
        let run = tokio::spawn(client.run());

        let heard = tokio::time::timeout(std::time::Duration::from_secs(5), broker).await;
        run.abort();
        assert!(
            heard.is_ok(),
            "the client never subscribed after connecting"
        );
    }
}

#[cfg(test)]
mod leaving_tests {
    use super::*;

    fn last(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Published>) -> Option<Published> {
        let mut last = None;
        while let Ok(p) = rx.try_recv() {
            last = Some(p);
        }
        last
    }

    #[tokio::test]
    async fn a_held_device_takes_no_command_by_any_publish_until_every_hold_is_gone() {
        let (ph, mut rx) = PublishHandle::keeping();
        let other = ph.clone();
        ph.publish_command("zigbee.plug", b"1".to_vec())
            .await
            .unwrap();
        assert!(last(&mut rx).is_some());

        // Two deletes of the same device at once.
        let first = ph.hold("zigbee.plug");
        let second = other.hold("zigbee.plug");
        let refused = other
            .publish_command("zigbee.plug", b"on".to_vec())
            .await
            .unwrap_err();
        assert_eq!(
            refused.downcast_ref::<DeviceLeaving>(),
            Some(&DeviceLeaving("zigbee.plug".into()))
        );
        // Written straight to its command topic, raw or as JSON: refused too.
        assert!(ph
            .publish("homecore/devices/zigbee/plug/cmd", b"on".to_vec())
            .await
            .is_err());
        assert!(ph
            .publish_json("homecore/devices/zigbee/plug/cmd", &true, false)
            .await
            .is_err());
        assert!(last(&mut rx).is_none(), "nothing reached the device");

        // Everything else still goes: another device, and this one's state.
        ph.publish_command("zigbee.lamp", b"on".to_vec())
            .await
            .unwrap();
        ph.publish("homecore/devices/zigbee/plug/state", b"{}".to_vec())
            .await
            .unwrap();
        // And the delete's own off.
        ph.publish_command_held("zigbee.plug", b"off".to_vec())
            .await
            .unwrap();
        assert_eq!(last(&mut rx).unwrap().payload, b"off");

        // The first delete finishing does not reopen it.
        drop(first);
        assert!(ph.leaving("zigbee.plug"));
        assert!(ph
            .publish_command("zigbee.plug", b"on".to_vec())
            .await
            .is_err());
        drop(second);
        assert!(!ph.leaving("zigbee.plug"));
        assert_eq!(
            ph.leaving.held.load(std::sync::atomic::Ordering::Acquire),
            0
        );
        ph.publish_command("zigbee.plug", b"on".to_vec())
            .await
            .unwrap();
        assert_eq!(last(&mut rx).unwrap().payload, b"on");
    }
}
