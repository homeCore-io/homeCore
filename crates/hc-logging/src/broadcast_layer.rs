//! A `tracing_subscriber::Layer` that forwards formatted log events into a
//! `tokio::sync::broadcast` channel and keeps a fixed-size ring buffer of
//! recent lines for late subscribers.

use hc_types::LogLine;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

pub type LogRing = Arc<Mutex<VecDeque<LogLine>>>;
pub type LogSender = broadcast::Sender<LogLine>;

pub struct BroadcastLayer {
    tx: broadcast::Sender<LogLine>,
    ring: LogRing,
    capacity: usize,
}

impl BroadcastLayer {
    pub fn new(capacity: usize) -> (Self, broadcast::Sender<LogLine>, LogRing) {
        let (tx, _) = broadcast::channel(2048);
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(capacity)));
        let layer = Self {
            tx: tx.clone(),
            ring: ring.clone(),
            capacity,
        };
        (layer, tx, ring)
    }
}

impl<S: Subscriber> Layer<S> for BroadcastLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        // Masked before anyone can read it: the stream, /logs, /diagnostics.
        let line = line_from_event(event).redacted();

        // Into the ring and out to live subscribers under one lock, so a
        // reader that takes the lock to subscribe and copy the ring
        // ([`subscribe_with_history`]) gets every line once: in its copy or
        // on its receiver, never both and never neither. Sending never
        // waits. A poisoned lock (a panic while logging) still broadcasts.
        let mut ring = self.ring.lock().ok();
        if let Some(ring) = ring.as_mut() {
            if ring.len() >= self.capacity {
                ring.pop_front();
            }
            ring.push_back(line.clone());
        }
        // No subscribers is the usual case, not a failure.
        let _ = self.tx.send(line);
    }
}

/// The last `history` lines kept, and a receiver for every line after them.
///
/// Taken together under the ring's lock, which the layer holds while it adds
/// a line and sends it. Copying the ring first and subscribing afterwards
/// lost every line logged in between: a log stream sent its history, which
/// can take a while on a slow connection, and only then began to listen.
pub fn subscribe_with_history(
    ring: &LogRing,
    tx: &LogSender,
    history: usize,
) -> (Vec<LogLine>, broadcast::Receiver<LogLine>) {
    // A poisoned lock still holds the lines: a panic while logging must not
    // cost the reader the log that says why.
    let ring = ring.lock().unwrap_or_else(|e| e.into_inner());
    let rx = tx.subscribe();
    let start = ring.len().saturating_sub(history);
    (ring.iter().skip(start).cloned().collect(), rx)
}

/// A tracing event as a [`LogLine`], stamped now.
pub(crate) fn line_from_event(event: &Event<'_>) -> LogLine {
    let meta = event.metadata();
    let mut visitor = FieldVisitor::default();
    event.record(&mut visitor);
    LogLine {
        timestamp: chrono::Utc::now(),
        level: meta.level().to_string(),
        target: meta.target().to_string(),
        message: visitor.message,
        fields: if visitor.fields.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::Object(visitor.fields)
        },
    }
}

#[derive(Default)]
struct FieldVisitor {
    message: String,
    fields: serde_json::Map<String, serde_json::Value>,
}

impl tracing::field::Visit for FieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.insert(
                field.name().to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let s = format!("{value:?}");
        if field.name() == "message" {
            self.message = s;
        } else {
            self.fields
                .insert(field.name().to_string(), serde_json::Value::String(s));
        }
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::Bool(value));
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.fields.insert(
            field.name().to_string(),
            serde_json::Value::Number(value.into()),
        );
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields.insert(
            field.name().to_string(),
            serde_json::Value::Number(value.into()),
        );
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        if let Some(n) = serde_json::Number::from_f64(value) {
            self.fields
                .insert(field.name().to_string(), serde_json::Value::Number(n));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    /// A log stream copied the ring, sent that history, and only then
    /// subscribed: a line logged in between was in neither. Taken together,
    /// every line is in the history or on the receiver, once.
    #[test]
    fn history_and_the_live_tail_meet_with_no_line_lost_or_doubled() {
        let (layer, tx, ring) = BroadcastLayer::new(100);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("one");
            tracing::info!("two");
            let (history, mut rx) = subscribe_with_history(&ring, &tx, 10);
            // Logged while the history is still on its way out.
            tracing::info!("three");

            let said: Vec<_> = history.iter().map(|l| l.message.as_str()).collect();
            assert_eq!(said, ["one", "two"]);
            assert_eq!(rx.try_recv().unwrap().message, "three");
            assert!(rx.try_recv().is_err(), "nothing from the history again");

            // Only as much history as asked for.
            let (history, _rx) = subscribe_with_history(&ring, &tx, 1);
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].message, "three");
        });
    }
}
