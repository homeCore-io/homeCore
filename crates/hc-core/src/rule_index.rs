//! Which rules an event can start, found without looking at the others.
//!
//! The engine used to walk every rule for every event, and copy each rule
//! whose kind of moment matched, so a house with thousands of rules spent
//! milliseconds on every device report before doing anything. The index
//! holds the rules shared (`Arc`) and filed by the kind of event they wait
//! for and, where a moment names devices, by device. A report then touches
//! only the rules that name its device, plus any of its kind that name none.

use hc_types::event::Event;
use hc_types::rule::{Rule, Trigger};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

/// The kinds of event a moment can wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EventClass {
    DeviceState,
    Availability,
    BatteryLow,
    BatteryRecovered,
    AlertRaised,
    AlertCleared,
    AlertAcknowledged,
    Mqtt,
    Webhook,
    HubVariable,
    Calendar,
    SystemStarted,
    ModeChanged,
    Custom,
    /// An event no moment waits for: it starts no rule.
    Other,
}

pub(crate) fn event_class(event: &Event) -> EventClass {
    use EventClass::*;
    match event {
        Event::DeviceStateChanged { .. } => DeviceState,
        Event::DeviceAvailabilityChanged { .. } => Availability,
        Event::DeviceBatteryLow { .. } => BatteryLow,
        Event::DeviceBatteryRecovered { .. } => BatteryRecovered,
        Event::AlertRaised { .. } => AlertRaised,
        Event::AlertCleared { .. } => AlertCleared,
        Event::AlertAcknowledged { .. } => AlertAcknowledged,
        Event::MqttMessage { .. } => Mqtt,
        Event::Custom { event_type, .. } => custom_class(event_type),
        _ => Other,
    }
}

/// The kind of event a moment waits for; `None` for moments the scheduler
/// or the API start, which no dispatched event matches.
pub(crate) fn trigger_class(trigger: &Trigger) -> Option<EventClass> {
    use EventClass::*;
    Some(match trigger {
        Trigger::TimeOfDay { .. }
        | Trigger::SunEvent { .. }
        | Trigger::Cron { .. }
        | Trigger::Periodic { .. }
        | Trigger::AlertActiveFor { .. }
        | Trigger::ManualTrigger => return None,
        Trigger::DeviceStateChanged { .. }
        | Trigger::ButtonEvent { .. }
        | Trigger::NumericThreshold { .. } => DeviceState,
        Trigger::DeviceAvailabilityChanged { .. } => Availability,
        Trigger::DeviceBatteryLow { .. } => BatteryLow,
        Trigger::DeviceBatteryRecovered { .. } => BatteryRecovered,
        Trigger::AlertRaised { .. } => AlertRaised,
        Trigger::AlertCleared { .. } => AlertCleared,
        Trigger::AlertAcknowledged { .. } => AlertAcknowledged,
        Trigger::MqttMessage { .. } => Mqtt,
        Trigger::WebhookReceived { .. } => Webhook,
        Trigger::HubVariableChanged { .. } => HubVariable,
        Trigger::CalendarEvent { .. } => Calendar,
        Trigger::SystemStarted => SystemStarted,
        Trigger::ModeChanged { .. } => ModeChanged,
        // Filed where its event is: "on the custom event mode_changed" is
        // matched by the engine, but under Custom it was never looked at.
        Trigger::CustomEvent { event_type } => custom_class(event_type),
    })
}

/// The class a custom event of this type is filed under: core's own events
/// travel as custom events with a type of their own.
fn custom_class(event_type: &str) -> EventClass {
    use EventClass::*;
    match event_type {
        "webhook" => Webhook,
        "hub_variable_changed" => HubVariable,
        "calendar_event" => Calendar,
        "system_started" => SystemStarted,
        "mode_changed" => ModeChanged,
        // Unknown or user-emitted events can only match CustomEvent triggers.
        _ => Custom,
    }
}

/// Whether a moment of this kind could match the event at all.
pub(crate) fn can_match(trigger: &Trigger, event: &Event) -> bool {
    match (trigger_class(trigger), event_class(event)) {
        (None, _) => false,
        (Some(_), EventClass::Other) => false,
        (Some(t), e) => t == e,
    }
}

/// The devices a moment names, when it matches only those: the event's
/// device must be one of them.
fn trigger_devices(trigger: &Trigger) -> Option<Vec<&str>> {
    match trigger {
        Trigger::DeviceStateChanged {
            device_id,
            device_ids,
            ..
        } => Some(
            std::iter::once(device_id.as_str())
                .chain(device_ids.iter().map(String::as_str))
                .collect(),
        ),
        Trigger::ButtonEvent { device_id, .. }
        | Trigger::NumericThreshold { device_id, .. }
        | Trigger::DeviceAvailabilityChanged { device_id, .. } => Some(vec![device_id.as_str()]),
        Trigger::DeviceBatteryLow {
            device_id: Some(device_id),
        }
        | Trigger::DeviceBatteryRecovered {
            device_id: Some(device_id),
        } => Some(vec![device_id.as_str()]),
        _ => None,
    }
}

fn event_device(event: &Event) -> Option<&str> {
    match event {
        Event::DeviceStateChanged { device_id, .. }
        | Event::DeviceAvailabilityChanged { device_id, .. }
        | Event::DeviceBatteryLow { device_id, .. }
        | Event::DeviceBatteryRecovered { device_id, .. } => Some(device_id),
        _ => None,
    }
}

/// The rules, shared, with where to find the ones an event can start. Built
/// from the rule list after each edit; positions keep the list's order, which
/// is the order rules are tried in.
pub(crate) struct RuleIndex {
    /// The rule list's edit count this was built from.
    pub edits: u64,
    rules: Vec<Arc<Rule>>,
    by_id: HashMap<Uuid, usize>,
    /// Switched-on rules with a moment of this kind naming this device.
    by_device: HashMap<EventClass, HashMap<String, Vec<usize>>>,
    /// Switched-on rules with a moment of this kind naming no device.
    by_class: HashMap<EventClass, Vec<usize>>,
}

impl RuleIndex {
    pub fn build(rules: &[Rule], edits: u64) -> Self {
        let mut by_device: HashMap<EventClass, HashMap<String, Vec<usize>>> = HashMap::new();
        let mut by_class: HashMap<EventClass, Vec<usize>> = HashMap::new();
        for (i, rule) in rules.iter().enumerate() {
            if !rule.enabled {
                continue;
            }
            for trigger in rule.all_triggers() {
                let Some(class) = trigger_class(trigger) else {
                    continue;
                };
                match trigger_devices(trigger) {
                    Some(devices) => {
                        let map = by_device.entry(class).or_default();
                        for d in devices {
                            map.entry(d.to_string()).or_default().push(i);
                        }
                    }
                    None => by_class.entry(class).or_default().push(i),
                }
            }
        }
        // A rule with several moments naming the same device is filed once.
        for list in by_device
            .values_mut()
            .flat_map(|m| m.values_mut())
            .chain(by_class.values_mut())
        {
            list.dedup();
        }
        Self {
            edits,
            by_id: rules.iter().enumerate().map(|(i, r)| (r.id, i)).collect(),
            rules: rules.iter().cloned().map(Arc::new).collect(),
            by_device,
            by_class,
        }
    }

    /// A rule by id, switched on or off.
    pub fn rule(&self, id: Uuid) -> Option<&Arc<Rule>> {
        self.by_id.get(&id).map(|&i| &self.rules[i])
    }

    /// The switched-on rules this event could start, in the list's order. A
    /// rule here may still not match (its moment checks more than the kind
    /// and the device); a rule left out cannot.
    pub fn candidates(&self, event: &Event) -> Vec<Arc<Rule>> {
        let class = event_class(event);
        // No moment matches an event of another kind (a rule's run, a device
        // added, …); offering them every rule cost a pass over all of them
        // for each rule that ran.
        let positions: Vec<usize> = if class == EventClass::Other {
            Vec::new()
        } else {
            let general = self.by_class.get(&class).map(Vec::as_slice).unwrap_or(&[]);
            let named = event_device(event)
                .and_then(|d| self.by_device.get(&class)?.get(d))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if named.is_empty() {
                general.to_vec()
            } else if general.is_empty() {
                named.to_vec()
            } else {
                let mut all = [general, named].concat();
                all.sort_unstable();
                all.dedup();
                all
            }
        };
        positions
            .into_iter()
            .map(|i| Arc::clone(&self.rules[i]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use hc_types::device::DeviceChange;
    use std::collections::HashMap;

    fn rule(name: &str, enabled: bool, trigger: &str) -> Rule {
        ron::from_str(&format!(
            r#"Rule(id: "{}", name: "{name}", enabled: {enabled}, priority: 0, trigger: {trigger}, actions: [])"#,
            Uuid::new_v4()
        ))
        .unwrap()
    }

    fn report(device: &str) -> Event {
        Event::DeviceStateChanged {
            timestamp: Utc::now(),
            device_id: device.into(),
            device_name: None,
            previous: HashMap::new(),
            current: HashMap::new(),
            changed: vec![],
            change: DeviceChange::unknown(),
        }
    }

    fn names(rules: Vec<Arc<Rule>>) -> Vec<String> {
        rules.iter().map(|r| r.name.clone()).collect()
    }

    /// A custom-event moment on one of core's own event types is offered
    /// that event.
    #[test]
    fn a_custom_event_moment_on_a_core_event_type_is_a_candidate() {
        let rules = vec![
            rule("mode", true, r#"CustomEvent(event_type: "mode_changed")"#),
            rule("mine", true, r#"CustomEvent(event_type: "laundry_done")"#),
        ];
        let index = RuleIndex::build(&rules, 0);
        let custom = |t: &str| Event::Custom {
            timestamp: Utc::now(),
            event_type: t.into(),
            payload: serde_json::json!({}),
        };
        assert_eq!(names(index.candidates(&custom("mode_changed"))), ["mode"]);
        assert_eq!(names(index.candidates(&custom("laundry_done"))), ["mine"]);
        assert!(can_match(&rules[0].trigger, &custom("mode_changed")));
    }

    #[test]
    fn a_report_finds_the_rules_naming_its_device_in_order() {
        let rules = vec![
            rule("door", true, r#"DeviceStateChanged(device_id: "door")"#),
            rule(
                "either",
                true,
                r#"DeviceStateChanged(device_id: "window", device_ids: ["door"])"#,
            ),
            rule("off", false, r#"DeviceStateChanged(device_id: "door")"#),
            rule(
                "button",
                true,
                r#"ButtonEvent(device_id: "door", event: Pushed)"#,
            ),
            rule("lamp", true, r#"DeviceStateChanged(device_id: "lamp")"#),
            rule(
                "online",
                true,
                r#"DeviceAvailabilityChanged(device_id: "door")"#,
            ),
            rule("nightly", true, r#"TimeOfDay(time: "23:00:00", days: [])"#),
        ];
        let index = RuleIndex::build(&rules, 0);
        assert_eq!(
            names(index.candidates(&report("door"))),
            ["door", "either", "button"]
        );
        assert_eq!(names(index.candidates(&report("window"))), ["either"]);
        assert!(index.candidates(&report("garage")).is_empty());
        // Off rules are found by id, for running on request.
        assert_eq!(index.rule(rules[2].id).unwrap().name, "off");
    }

    #[test]
    fn a_moment_naming_no_device_hears_every_device() {
        let rules = vec![
            rule("low", true, r#"DeviceBatteryLow(device_id: Some("door"))"#),
            rule("any low", true, "DeviceBatteryLow()"),
            rule("custom", true, r#"CustomEvent(event_type: "x")"#),
        ];
        let index = RuleIndex::build(&rules, 0);
        let low = |d: &str| Event::DeviceBatteryLow {
            timestamp: Utc::now(),
            device_id: d.into(),
            device_name: None,
            battery_pct: 5.0,
            threshold_pct: 10.0,
        };
        assert_eq!(names(index.candidates(&low("door"))), ["low", "any low"]);
        assert_eq!(names(index.candidates(&low("lamp"))), ["any low"]);
        let custom = Event::Custom {
            timestamp: Utc::now(),
            event_type: "x".into(),
            payload: serde_json::json!({}),
        };
        assert_eq!(names(index.candidates(&custom)), ["custom"]);
        // A rule's run is no moment's event.
        let ran = Event::RuleFired {
            timestamp: Utc::now(),
            rule_id: Uuid::new_v4().to_string(),
            rule_name: "r".into(),
            trigger_type: "DeviceStateChanged".into(),
            action_count: 1,
            elapsed_ms: None,
            correlation_id: None,
        };
        assert!(index.candidates(&ran).is_empty());
    }
}
