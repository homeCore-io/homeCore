//! Test stand-ins: an MQTT broker that keeps every publish it is sent, so a
//! test can read what the plugin told homeCore, and a publisher connected
//! to it. Only for tests; nothing here talks to anything but loopback.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use plugin_sdk_rs::{DevicePublisher, PluginClient, PluginConfig};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Every publish the broker was sent: topic and payload, in order.
#[derive(Clone, Default)]
pub struct Published(Arc<Mutex<Vec<Publish>>>);

/// One publish: its topic and payload.
type Publish = (String, Vec<u8>);

impl Published {
    /// Payloads sent to topics ending in `suffix` for `device_id`.
    pub fn on(&self, device_id: &str, suffix: &str) -> Vec<Vec<u8>> {
        let (instance, local) = device_id.split_once('.').expect("a dotted id");
        let topic = format!("homecore/devices/{instance}/{local}/{suffix}");
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| *t == topic)
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// The JSON payloads on that topic.
    pub fn json_on(&self, device_id: &str, suffix: &str) -> Vec<Value> {
        self.on(device_id, suffix)
            .iter()
            .filter_map(|p| serde_json::from_slice(p).ok())
            .collect()
    }

    /// The text payloads on that topic.
    pub fn text_on(&self, device_id: &str, suffix: &str) -> Vec<String> {
        self.on(device_id, suffix)
            .iter()
            .map(|p| String::from_utf8_lossy(p).to_string())
            .collect()
    }

    /// Wait until `f` holds, for up to `secs`.
    pub async fn until(&self, secs: u64, f: impl Fn(&Self) -> bool) -> bool {
        let end = tokio::time::Instant::now() + Duration::from_secs(secs);
        while tokio::time::Instant::now() < end {
            if f(self) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        f(self)
    }
}

/// A broker on loopback that accepts any login, acknowledges everything and
/// keeps what it is sent; and a publisher for `plugin_id` connected to it.
pub async fn publisher(plugin_id: &str) -> (DevicePublisher, Published) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let published = Published::default();
    let keep = published.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, keep.clone()));
        }
    });
    let client = PluginClient::connect(PluginConfig {
        broker_host: "127.0.0.1".into(),
        broker_port: port,
        plugin_id: plugin_id.into(),
        password: String::new(),
    })
    .await
    .unwrap();
    let publisher = client.device_publisher();
    tokio::spawn(async move {
        let _ = client.run(|_, _| {}).await;
    });
    (publisher, published)
}

async fn serve(mut s: TcpStream, keep: Published) {
    loop {
        let mut head = [0u8; 1];
        if s.read_exact(&mut head).await.is_err() {
            return;
        }
        let mut len = 0usize;
        let mut shift = 0;
        loop {
            let mut b = [0u8; 1];
            if s.read_exact(&mut b).await.is_err() {
                return;
            }
            len |= ((b[0] & 0x7f) as usize) << shift;
            shift += 7;
            if b[0] & 0x80 == 0 {
                break;
            }
        }
        let mut body = vec![0u8; len];
        if s.read_exact(&mut body).await.is_err() {
            return;
        }
        let reply: Vec<u8> = match head[0] >> 4 {
            1 => vec![0x20, 0x02, 0x00, 0x00],
            3 => {
                let qos = (head[0] >> 1) & 3;
                let tlen = u16::from_be_bytes([body[0], body[1]]) as usize;
                let topic = String::from_utf8_lossy(&body[2..2 + tlen]).to_string();
                let mut at = 2 + tlen;
                let pid = if qos > 0 {
                    at += 2;
                    Some([body[at - 2], body[at - 1]])
                } else {
                    None
                };
                keep.0.lock().unwrap().push((topic, body[at..].to_vec()));
                match (qos, pid) {
                    (1, Some(p)) => vec![0x40, 0x02, p[0], p[1]],
                    (2, Some(p)) => vec![0x50, 0x02, p[0], p[1]],
                    _ => vec![],
                }
            }
            6 => vec![0x70, 0x02, body[0], body[1]],
            8 => {
                let mut at = 2;
                let mut granted = vec![];
                while at + 2 <= body.len() {
                    let tlen = u16::from_be_bytes([body[at], body[at + 1]]) as usize;
                    at += 2 + tlen;
                    granted.push(body.get(at).copied().unwrap_or(0).min(1));
                    at += 1;
                }
                let mut r = vec![0x90, 2 + granted.len() as u8, body[0], body[1]];
                r.extend(granted);
                r
            }
            10 => vec![0xb0, 0x02, body[0], body[1]],
            12 => vec![0xd0, 0x00],
            14 => return,
            _ => vec![],
        };
        if !reply.is_empty() && s.write_all(&reply).await.is_err() {
            return;
        }
    }
}
