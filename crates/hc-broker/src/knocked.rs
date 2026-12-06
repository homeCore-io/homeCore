//! Who the broker has pushed off because another connection took its id.
//!
//! MQTT allows one connection per client id: when a second connects, the
//! broker drops the first. Two copies of a plugin (or anything else sharing
//! its id) then knock each other off every few seconds, for as long as both
//! run. Each copy looks connected most of the time, heartbeats get through,
//! and commands to its devices are mostly lost. Nothing else notices.
//!
//! `rumqttd` says so only in its log ("Duplicate client_id, dropping previous
//! connection", inside an `incoming_connect` span carrying the `client_id`),
//! so [`KnockedOffLayer`] watches the log for it and [`KnockedOff`] keeps
//! when each id was knocked off. Upgrading rumqttd can change that wording;
//! the test in `tests/knocked_off.rs` runs the real broker to catch it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

/// How far back knock-offs are kept.
pub const KEPT_FOR: Duration = Duration::minutes(30);
/// The most kept for one id: a fight knocks one off every couple of seconds.
const MOST_KEPT: usize = 2_000;

/// When each client id was knocked off, over the last [`KEPT_FOR`].
#[derive(Clone, Default)]
pub struct KnockedOff(Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>);

/// One client id's knock-offs within a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Knocks {
    pub count: usize,
    pub first: DateTime<Utc>,
    pub last: DateTime<Utc>,
}

impl KnockedOff {
    pub fn new() -> Self {
        Self::default()
    }

    /// `client_id` was knocked off at `at`.
    pub fn record(&self, client_id: &str, at: DateTime<Utc>) {
        let Ok(mut map) = self.0.lock() else { return };
        let times = map.entry(client_id.to_string()).or_default();
        times.push_back(at);
        while times.len() > MOST_KEPT || times.front().is_some_and(|t| at - *t > KEPT_FOR) {
            times.pop_front();
        }
    }

    /// Every id knocked off since `since`, with how often.
    pub fn since(&self, since: DateTime<Utc>) -> HashMap<String, Knocks> {
        let Ok(mut map) = self.0.lock() else {
            return HashMap::new();
        };
        let cutoff = Utc::now() - KEPT_FOR;
        map.retain(|_, t| t.back().is_some_and(|last| *last > cutoff));
        map.iter()
            .filter_map(|(id, times)| {
                let mut recent = times.iter().filter(|t| **t >= since);
                let first = *recent.next()?;
                let (count, last) = recent.fold((1, first), |(n, _), t| (n + 1, *t));
                Some((id.clone(), Knocks { count, first, last }))
            })
            .collect()
    }

    /// The layer that fills this from rumqttd's log.
    pub fn layer(&self) -> KnockedOffLayer {
        KnockedOffLayer(self.clone())
    }
}

/// A `tracing` layer that records rumqttd's "Duplicate client_id" lines.
pub struct KnockedOffLayer(KnockedOff);

/// The client id an `incoming_connect` span was opened with.
struct ClientId(String);

#[derive(Default)]
struct Grab {
    client_id: Option<String>,
    message: Option<String>,
}

impl Visit for Grab {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "client_id" => self.client_id = Some(value.to_string()),
            "message" => self.message = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "client_id" => {
                self.client_id = Some(format!("{value:?}").trim_matches('"').to_string())
            }
            "message" => self.message = Some(format!("{value:?}")),
            _ => {}
        }
    }
}

const CONNECT_SPAN: &str = "incoming_connect";
const ROUTER: &str = "rumqttd::router::routing";
const DUPLICATE: &str = "Duplicate client_id";

impl<S> Layer<S> for KnockedOffLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if attrs.metadata().name() != CONNECT_SPAN {
            return;
        }
        let mut grab = Grab::default();
        attrs.record(&mut grab);
        if let (Some(client_id), Some(span)) = (grab.client_id, ctx.span(id)) {
            span.extensions_mut().insert(ClientId(client_id));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() != Level::ERROR || meta.target() != ROUTER {
            return;
        }
        let mut grab = Grab::default();
        event.record(&mut grab);
        if !grab.message.is_some_and(|m| m.starts_with(DUPLICATE)) {
            return;
        }
        let Some(scope) = ctx.event_scope(event) else {
            return;
        };
        for span in scope {
            if let Some(ClientId(id)) = span.extensions().get::<ClientId>() {
                self.0.record(id, Utc::now());
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knock_offs_are_counted_within_the_window() {
        let k = KnockedOff::new();
        let now = Utc::now();
        for s in [600, 240, 120, 2] {
            k.record("plugin.hue", now - Duration::seconds(s));
        }
        let recent = k.since(now - Duration::minutes(5));
        let hue = &recent["plugin.hue"];
        assert_eq!(hue.count, 3);
        assert_eq!(hue.first, now - Duration::seconds(240));
        assert_eq!(hue.last, now - Duration::seconds(2));
    }

    #[test]
    fn old_knock_offs_are_forgotten() {
        let k = KnockedOff::new();
        let now = Utc::now();
        k.record("plugin.old", now - Duration::hours(2));
        k.record("plugin.new", now);
        assert!(!k.since(now - Duration::hours(3)).contains_key("plugin.old"));
        assert_eq!(k.since(now - Duration::hours(3))["plugin.new"].count, 1);
    }
}
