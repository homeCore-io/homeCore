//! A [`DevicePublisher`] whose sends a test can read back.
//!
//! Behind the `testing` feature, for a plugin's own tests: add the SDK again
//! under `[dev-dependencies]` with `features = ["testing"]`. Nothing here
//! connects anywhere — every publish, subscribe and unsubscribe the publisher
//! makes is kept for [`Recorder::take`] instead of going to a broker.
//!
//! ```ignore
//! let (publisher, recorder) = DevicePublisher::recording("plugin.weather");
//! publisher.publish_state("weather.home", &json!({"temp": 20})).await?;
//! let sent = recorder.take();
//! assert_eq!(sent[0].topic(), "homecore/devices/weather/home/state");
//! ```

use crate::DevicePublisher;
use rumqttc::{AsyncClient, Request};
use serde_json::Value;

/// One thing the publisher sent.
#[derive(Debug, Clone, PartialEq)]
pub enum Sent {
    Publish {
        topic: String,
        payload: Vec<u8>,
        retain: bool,
    },
    Subscribe(String),
    Unsubscribe(String),
}

impl Sent {
    /// The topic it was sent on (or subscribed / unsubscribed).
    pub fn topic(&self) -> &str {
        match self {
            Sent::Publish { topic, .. } | Sent::Subscribe(topic) | Sent::Unsubscribe(topic) => {
                topic
            }
        }
    }

    /// A publish's payload as JSON; `None` for anything else, an empty
    /// payload (a cleared retained topic) or one that isn't JSON.
    pub fn json(&self) -> Option<Value> {
        match self {
            Sent::Publish { payload, .. } => serde_json::from_slice(payload).ok(),
            _ => None,
        }
    }
}

/// What a recording [`DevicePublisher`] sent, in order.
pub struct Recorder {
    rx: flume::Receiver<Request>,
}

impl Recorder {
    /// Everything sent since the last `take`, oldest first.
    pub fn take(&self) -> Vec<Sent> {
        self.rx
            .try_iter()
            .flat_map(|r| -> Vec<Sent> {
                match r {
                    Request::Publish(p) => vec![Sent::Publish {
                        topic: p.topic,
                        payload: p.payload.to_vec(),
                        retain: p.retain,
                    }],
                    Request::Subscribe(s) => s
                        .filters
                        .into_iter()
                        .map(|f| Sent::Subscribe(f.path))
                        .collect(),
                    Request::Unsubscribe(u) => {
                        u.topics.into_iter().map(Sent::Unsubscribe).collect()
                    }
                    _ => Vec::new(),
                }
            })
            .collect()
    }

    /// The publishes since the last `take` on `topic`, as JSON (see
    /// [`Sent::json`]); anything else sent is dropped.
    pub fn published_on(&self, topic: &str) -> Vec<Value> {
        self.take()
            .into_iter()
            .filter(|s| matches!(s, Sent::Publish { .. }) && s.topic() == topic)
            .filter_map(|s| s.json())
            .collect()
    }
}

impl DevicePublisher {
    /// A publisher for `plugin_id` that sends nowhere, and the [`Recorder`]
    /// of what it sends.
    pub fn recording(plugin_id: &str) -> (Self, Recorder) {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance(plugin_id);
        p.client = AsyncClient::from_senders(tx);
        (p, Recorder { rx })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_recording_publisher_keeps_what_it_sends() {
        let (p, rec) = DevicePublisher::recording("plugin.weather");
        p.publish_state("weather.home", &json!({"temp": 20}))
            .await
            .unwrap();
        p.subscribe_commands("weather.home").await.unwrap();
        let sent = rec.take();
        assert_eq!(
            sent[0],
            Sent::Publish {
                topic: "homecore/devices/weather/home/state".into(),
                payload: br#"{"temp":20}"#.to_vec(),
                retain: true,
            }
        );
        assert_eq!(sent[0].json(), Some(json!({"temp": 20})));
        assert_eq!(
            sent[1],
            Sent::Subscribe("homecore/devices/weather/home/cmd".into())
        );
        assert!(rec.take().is_empty(), "take drains");
    }
}
