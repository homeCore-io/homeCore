//! In-memory event log ring buffer.
//!
//! Stores the last `capacity` events from the event bus as JSON values.
//! Shared between the background subscriber task and the `GET /events` handler.
//!
//! Events excluded from the log: `MqttMessage` and `PluginHeartbeat`
//! (high-frequency, low value for the API consumer).
//!
//! A query is answered for one caller: an entry they may not see (see
//! [`crate::event_access`]) is left out, as the live stream leaves it out,
//! and `limit` counts only what they are shown.

use crate::event_access::{self, Audience, View};
use hc_auth::Claims;
use hc_types::event::Event;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Maximum events kept when no capacity is specified.
pub const DEFAULT_CAPACITY: usize = 1_000;

/// A single entry in the event log.
#[derive(Clone, serde::Serialize)]
pub struct LogEntry {
    /// Monotonically increasing sequence number (1-based).
    pub seq: u64,
    /// Snake-case event type name.
    pub event_type: String,
    /// Device ID, if this event is device-scoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// Full event serialized as a JSON object.
    pub event: Value,
    /// Who may see it, decided once when it is logged.
    #[serde(skip)]
    pub audience: Audience,
}

/// Bounded ring buffer of recent events.
#[derive(Clone)]
pub struct EventLog {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    capacity: usize,
    next_seq: u64,
    entries: VecDeque<LogEntry>,
}

impl EventLog {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                capacity,
                next_seq: 1,
                entries: VecDeque::with_capacity(capacity),
            })),
        }
    }

    /// Append an event to the log.  Drops the oldest entry if at capacity.
    /// Returns without storing if the event is filtered (e.g. MqttMessage).
    pub fn push(&self, event: &Event) {
        // Skip high-frequency / low-value events.
        if matches!(
            event,
            Event::MqttMessage { .. }
                | Event::RuleEvaluationFailed { .. }
                | Event::PluginHeartbeat { .. }
        ) {
            return;
        }

        let event_type = event_type_name(event).to_string();
        let device_id = event_device_id(event).map(str::to_string);
        let json = match serde_json::to_value(event) {
            Ok(v) => v,
            Err(_) => return,
        };

        let mut g = self.inner.lock().unwrap();
        let seq = g.next_seq;
        g.next_seq += 1;

        if g.entries.len() == g.capacity {
            g.entries.pop_front();
        }
        g.entries.push_back(LogEntry {
            seq,
            event_type,
            device_id,
            event: json,
            audience: event_access::audience(event),
        });
    }

    /// Query the log for `viewer`, leaving out what they may not see.
    /// Results are newest-first.
    pub fn query(&self, filter: &EventLogQuery, viewer: &Claims) -> Vec<LogEntry> {
        let g = self.inner.lock().unwrap();
        let limit = filter.limit.unwrap_or(50).min(1_000) as usize;

        let type_filter: Option<Vec<&str>> = filter.event_type.as_deref().map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect()
        });

        g.entries
            .iter()
            .rev()
            .filter(|e| {
                // event_type filter
                if let Some(ref types) = type_filter {
                    if !types.contains(&e.event_type.as_str()) {
                        return false;
                    }
                }
                // device_id filter
                if let Some(ref wanted) = filter.device_id {
                    if e.device_id.as_deref() != Some(wanted.as_str()) {
                        return false;
                    }
                }
                true
            })
            .filter_map(|e| match event_access::view(viewer, e.audience) {
                View::Whole if e.event_type == "plugin_capabilities" => {
                    // The two actions homeCore calls itself are not for a
                    // client to list.
                    let mut shown = e.clone();
                    crate::plugin_references::hide_from_clients(&mut shown.event);
                    Some(shown)
                }
                View::Whole => Some(e.clone()),
                View::PluginUi => Some(LogEntry {
                    seq: e.seq,
                    event_type: e.event_type.clone(),
                    device_id: e.device_id.clone(),
                    event: event_access::plugin_ui_only(&e.event),
                    audience: e.audience,
                }),
                View::CommandMasked => Some(LogEntry {
                    event: event_access::command_masked(&e.event),
                    ..e.clone()
                }),
                View::Nothing => None,
            })
            .take(limit)
            .collect()
    }
}

/// Query parameters for `GET /api/v1/events`.
#[derive(serde::Deserialize, Default)]
pub struct EventLogQuery {
    /// Maximum number of events to return (default 50, max 1000).
    pub limit: Option<u32>,
    /// Comma-separated event type names to include.
    #[serde(rename = "type")]
    pub event_type: Option<String>,
    /// Only return events for this device ID.
    pub device_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared helpers (also used by ws.rs)
// ---------------------------------------------------------------------------

/// Extract the device_id from events that carry one.
pub fn event_device_id(event: &Event) -> Option<&str> {
    match event {
        Event::DeviceStateChanged { device_id, .. }
        | Event::DeviceAvailabilityChanged { device_id, .. }
        | Event::DeviceNameChanged { device_id, .. }
        | Event::DeviceSchemaChanged { device_id, .. }
        | Event::DeviceCommandSent { device_id, .. }
        | Event::DeviceCommandUnconfirmed { device_id, .. }
        | Event::DeviceBatteryLow { device_id, .. }
        | Event::DeviceBatteryRecovered { device_id, .. }
        | Event::DeviceRemoved { device_id, .. }
        | Event::AlertCleared { device_id, .. } => Some(device_id),
        Event::AlertRaised { alert, .. } => Some(&alert.device_id),
        Event::DeviceAdded { device, .. } | Event::DeviceMetadataChanged { device, .. } => {
            Some(&device.device_id)
        }
        Event::TimerStateChanged { timer_id, .. } => Some(timer_id),
        _ => None,
    }
}

/// Canonical snake_case name for each event variant.
pub fn event_type_name(event: &Event) -> &'static str {
    match event {
        Event::MqttMessage { .. } => "mqtt_message",
        Event::DeviceStateChanged { .. } => "device_state_changed",
        Event::DeviceAvailabilityChanged { .. } => "device_availability_changed",
        Event::RuleFired { .. } => "rule_fired",
        Event::SceneActivated { .. } => "scene_activated",
        Event::PluginRegistered { .. } => "plugin_registered",
        Event::PluginOffline { .. } => "plugin_offline",
        Event::PluginRefused { .. } => "plugin_refused",
        Event::PluginHeartbeat { .. } => "plugin_heartbeat",
        Event::PluginStatusChanged { .. } => "plugin_status_changed",
        Event::DeviceNameChanged { .. } => "device_name_changed",
        Event::DeviceSchemaChanged { .. } => "device_schema_changed",
        Event::Custom { .. } => "custom",
        Event::SystemAlert { .. } => "system_alert",
        Event::RuleEvaluationFailed { .. } => "rule_evaluation_failed",
        Event::ActionFailed { .. } => "action_failed",
        Event::DeviceCommandSent { .. } => "device_command_sent",
        Event::DeviceCommandUnconfirmed { .. } => "device_command_unconfirmed",
        Event::ModeChanged { .. } => "mode_changed",
        Event::TimerStateChanged { .. } => "timer_state_changed",
        Event::PluginCapabilities { .. } => "plugin_capabilities",
        Event::DeviceBatteryLow { .. } => "device_battery_low",
        Event::DeviceBatteryRecovered { .. } => "device_battery_recovered",
        Event::DeviceAdded { .. } => "device_added",
        Event::DeviceRemoved { .. } => "device_removed",
        Event::DeviceMetadataChanged { .. } => "device_metadata_changed",
        Event::RoomChanged { .. } => "room_changed",
        Event::RoomRemoved { .. } => "room_removed",
        Event::RoomLightsChanged { .. } => "room_lights_changed",
        Event::SceneChanged { .. } => "scene_changed",
        Event::SceneRemoved { .. } => "scene_removed",
        Event::RotationChanged { .. } => "rotation_changed",
        Event::RotationRemoved { .. } => "rotation_removed",
        Event::RotationAdvanced { .. } => "rotation_advanced",
        Event::RuleChanged { .. } => "rule_changed",
        Event::RuleRemoved { .. } => "rule_removed",
        Event::AlertRaised { .. } => "alert_raised",
        Event::AlertCleared { .. } => "alert_cleared",
        Event::AlertAcknowledged { .. } => "alert_acknowledged",
        Event::PluginAlerts { .. } => "plugin_alerts",
    }
}

#[cfg(test)]
mod tests {

    /// The name a client filters the event stream on. Renaming it silently
    /// would leave every subscriber with a filter that matches nothing.
    #[test]
    fn a_schema_change_is_named_on_the_wire() {
        let event = Event::DeviceSchemaChanged {
            timestamp: chrono::Utc::now(),
            device_id: "lutron_scene_deck_on".into(),
            attributes: vec!["on".into(), "phantom_button".into()],
            actions: vec!["activate".into()],
        };
        assert_eq!(super::event_type_name(&event), "device_schema_changed");
        assert_eq!(super::event_device_id(&event), Some("lutron_scene_deck_on"));

        // And the same name on the JSON a WebSocket subscriber parses.
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["type"], "device_schema_changed");
        assert_eq!(wire["attributes"][1], "phantom_button");
    }
    use super::*;
    use chrono::Utc;
    use hc_types::device::DeviceChange;

    fn admin() -> Claims {
        crate::event_access::tests::user(hc_auth::user::Role::Admin)
    }

    fn rule_fired(rule_id: &str) -> Event {
        Event::RuleFired {
            timestamp: Utc::now(),
            rule_id: rule_id.to_string(),
            rule_name: "test rule".to_string(),
            trigger_type: "ManualTrigger".to_string(),
            action_count: 0,
            elapsed_ms: None,
            correlation_id: None,
        }
    }

    fn device_changed(device_id: &str) -> Event {
        Event::DeviceStateChanged {
            timestamp: Utc::now(),
            device_id: device_id.to_string(),
            device_name: None,
            previous: Default::default(),
            current: Default::default(),
            changed: Default::default(),
            change: DeviceChange::unknown(),
        }
    }

    fn mqtt_msg() -> Event {
        Event::MqttMessage {
            timestamp: Utc::now(),
            topic: "test/topic".to_string(),
            payload: vec![],
            retain: false,
        }
    }

    #[test]
    fn push_and_query_all() {
        let log = EventLog::new(100);
        log.push(&rule_fired("r1"));
        log.push(&rule_fired("r2"));
        let results = log.query(&EventLogQuery::default(), &admin());
        assert_eq!(results.len(), 2);
        // newest first
        assert_eq!(results[0].seq, 2);
        assert_eq!(results[1].seq, 1);
    }

    #[test]
    fn mqtt_messages_excluded() {
        let log = EventLog::new(100);
        log.push(&mqtt_msg());
        log.push(&rule_fired("r1"));
        let results = log.query(&EventLogQuery::default(), &admin());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].event_type, "rule_fired");
    }

    #[test]
    fn capacity_evicts_oldest() {
        let log = EventLog::new(3);
        for i in 0..5u64 {
            log.push(&rule_fired(&i.to_string()));
        }
        let results = log.query(&EventLogQuery::default(), &admin());
        // Only last 3 kept, newest first → seqs 5, 4, 3
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].seq, 5);
        assert_eq!(results[2].seq, 3);
    }

    #[test]
    fn filter_by_event_type() {
        let log = EventLog::new(100);
        log.push(&rule_fired("r1"));
        log.push(&device_changed("light.1"));
        let results = log.query(
            &EventLogQuery {
                event_type: Some("rule_fired".into()),
                ..Default::default()
            },
            &admin(),
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].event_type, "rule_fired");
    }

    #[test]
    fn filter_by_device_id() {
        let log = EventLog::new(100);
        log.push(&device_changed("light.1"));
        log.push(&device_changed("light.2"));
        log.push(&rule_fired("r1"));
        let results = log.query(
            &EventLogQuery {
                device_id: Some("light.1".into()),
                ..Default::default()
            },
            &admin(),
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].device_id, Some("light.1".into()));
    }

    #[test]
    fn limit_applied() {
        let log = EventLog::new(100);
        for i in 0..20u64 {
            log.push(&rule_fired(&i.to_string()));
        }
        let results = log.query(
            &EventLogQuery {
                limit: Some(5),
                ..Default::default()
            },
            &admin(),
        );
        assert_eq!(results.len(), 5);
        // Should be the 5 most recent
        assert_eq!(results[0].seq, 20);
    }

    #[test]
    fn limit_capped_at_1000() {
        let log = EventLog::new(2000);
        for i in 0..1500u64 {
            log.push(&rule_fired(&i.to_string()));
        }
        // Requesting more than 1000 should be capped
        let results = log.query(
            &EventLogQuery {
                limit: Some(9999),
                ..Default::default()
            },
            &admin(),
        );
        assert_eq!(results.len(), 1000);
    }

    #[test]
    fn multi_type_filter() {
        let log = EventLog::new(100);
        log.push(&rule_fired("r1"));
        log.push(&device_changed("light.1"));
        log.push(&Event::SceneActivated {
            timestamp: Utc::now(),
            scene_id: "s1".to_string(),
            scene_name: "Evening".to_string(),
        });
        let results = log.query(
            &EventLogQuery {
                event_type: Some("rule_fired,scene_activated".into()),
                ..Default::default()
            },
            &admin(),
        );
        assert_eq!(results.len(), 2);
    }

    /// What a narrow key reads from the log: device events, and none of the
    /// rule or webhook events beside them. The webhook's path is its secret.
    #[test]
    fn a_device_reading_key_reads_device_events_only() {
        use crate::event_access::tests::{key, rule_removed, webhook_event};
        let log = EventLog::new(100);
        log.push(&device_changed("light.1"));
        log.push(&webhook_event());
        log.push(&rule_removed());
        log.push(&rule_fired("r1"));
        log.push(&device_changed("light.2"));

        let k = key(&["devices:read"]);
        let seen = log.query(&EventLogQuery::default(), &k);
        let types: Vec<&str> = seen.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(types, ["device_state_changed", "device_state_changed"]);
        let body = serde_json::to_string(&seen).unwrap();
        assert!(
            !body.contains("s3cret-path"),
            "the webhook path leaked: {body}"
        );

        // `limit` counts what the caller is shown, not what was skipped.
        let one = log.query(
            &EventLogQuery {
                limit: Some(1),
                ..Default::default()
            },
            &k,
        );
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].device_id.as_deref(), Some("light.2"));

        // Asking for them by name does not get round it.
        let asked = log.query(
            &EventLogQuery {
                event_type: Some("custom,rule_removed,rule_fired".into()),
                ..Default::default()
            },
            &k,
        );
        assert!(asked.is_empty());

        // An admin reads all five.
        assert_eq!(log.query(&EventLogQuery::default(), &admin()).len(), 5);
    }
}
