//! What a Hue auxiliary device reports, described from what it reported.
//!
//! Lights and groups have declared themselves since the schema existed; the
//! sensors never did. A Hue motion sensor publishes motion, temperature,
//! illuminance and battery and declared none of it, so every client inferred
//! each attribute from its value and demoted the battery by name — the exact
//! guessing `AttributeCategory` and `BoolStates` exist to stop.
//!
//! **Generated from state, not hand-listed.** `compact_motion_facets` merges
//! several Hue resources — motion, temperature, light_level, device_power —
//! onto one homeCore device, so what a given device reports depends on how the
//! bridge modelled it and how this plugin was configured. Describing what was
//! actually published cannot drift by construction, the same approach
//! hc-ecowitt and hc-zwave take.

use std::collections::HashMap;

use plugin_sdk_rs::types::schema::{
    AttributeCategory, AttributeKind, AttributeOption, AttributeSchema, BoolStates, DeviceSchema,
    StateLabel,
};
use serde_json::{Map, Value};

/// The unit for an attribute, where Hue fixes one.
fn unit_for(name: &str) -> Option<&'static str> {
    match name {
        "battery_pct" | "brightness_pct" => Some("%"),
        // Always °C and lux: the plugin converts, the app shows °F.
        "temperature" => Some("°C"),
        "illuminance" => Some("lux"),
        "button_repeat_interval_ms" => Some("ms"),
        _ => None,
    }
}

/// Both state names for a boolean, in the device's own words.
fn states_for(name: &str) -> BoolStates {
    let pair = |t: (&str, &str), f: (&str, &str)| BoolStates {
        when_true: StateLabel::verbed(t.0, t.1),
        when_false: StateLabel::verbed(f.0, f.1),
    };
    match name {
        "motion" => pair(("motion", "detects motion"), ("clear", "clears")),
        "open" => pair(("open", "opens"), ("closed", "closes")),
        "tampered" => pair(("tampered", "is tampered with"), ("intact", "reads intact")),
        "enabled" => pair(("enabled", "is enabled"), ("disabled", "is disabled")),
        "on" => pair(("on", "turns on"), ("off", "turns off")),
        "entertainment_active" => pair(
            ("streaming", "starts streaming"),
            ("idle", "stops streaming"),
        ),
        // `*_valid` says whether the reading beside it can be trusted.
        n if n.ends_with("_valid") => pair(("valid", "becomes valid"), ("stale", "goes stale")),
        _ => pair(("yes", "becomes true"), ("no", "becomes false")),
    }
}

/// Turn an attribute name into something a person reads.
fn humanise(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (i, part) in name.split('_').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match part {
            "pct" => out.push('%'),
            "ms" => out.push_str("ms"),
            "id" => out.push_str("ID"),
            _ => {
                let mut c = part.chars();
                if let Some(first) = c.next() {
                    out.extend(first.to_uppercase());
                    out.push_str(c.as_str());
                }
            }
        }
    }
    out
}

/// Describe one attribute from its reported value.
///
/// Everything is read-only here; [`schema_for_state`] marks the two a
/// sensor takes back (`enabled`, `motion_sensitivity`).
pub fn describe_in(name: &str, value: &Value) -> AttributeSchema {
    let kind = match value {
        Value::Bool(_) => AttributeKind::Bool,
        Value::Number(n) if n.is_i64() || n.is_u64() => AttributeKind::Integer,
        Value::Number(_) => AttributeKind::Float,
        Value::String(_) => AttributeKind::String,
        _ => AttributeKind::Json,
    };

    let mut a = AttributeSchema::read_only(kind).labelled(humanise(name));
    a.unit = unit_for(name).map(str::to_string);
    // Battery, firmware and the bridge/resource ids are not what a motion
    // sensor is for. One lexicon, in the crate that defines the field.
    a.category = AttributeCategory::for_name(name).or_else(|| {
        // Hue-specific housekeeping the shared list cannot know about: the
        // `_valid` flag beside a reading, the v1 API's own id, the room a
        // scene belongs to, and the bounds of a range rather than a value
        // within it.
        (name.ends_with("_valid")
            || name.ends_with("_min")
            || name.ends_with("_max")
            || name.starts_with("group_")
            || name == "id_v1"
            || name == "raw"
            || name == "resource_type"
            // A remote's raw report and its timestamps: `last_press` says it
            // in words, and a chart of a repeat interval helps nobody.
            || name.starts_with("button_")
            || name.starts_with("rotary_updated")
            || name == "last_pressed_at"
            || name == "last_button"
            || name == "buttons"
            || name == "update_state"
            || name == "model_id"
            || name == "product_name"
            || name == "sw_version"
            || name == "connectivity_status")
            .then_some(AttributeCategory::Diagnostic)
    });
    if matches!(value, Value::Bool(_)) {
        a.states = Some(states_for(name));
    }
    a
}

/// Fill in whatever a device publishes that its hand-written schema does not
/// declare, described from the value.
///
/// **A hand-written schema covers the controls and stops.** hc-hue's lights
/// declared `on`, `brightness_pct`, `color_temp` and `color_xy` while
/// publishing fifteen more attributes — the bridge and resource ids, the
/// capability flags, the colour-temperature bounds — and its scenes declared
/// `active` while publishing eight. 47 of the 82 devices in the reference
/// house with an undeclared attribute were Hue's, and an undeclared attribute
/// is a value a person can read and nothing can label, rank or hide.
///
/// The hand-written entries win: they carry writability and ranges that
/// cannot be inferred from a value. Everything else is described the way an
/// auxiliary device's is, so this stays correct as Hue adds fields.
pub fn with_published(mut schema: DeviceSchema, state: &Value) -> DeviceSchema {
    let Some(obj) = state.as_object() else {
        return schema;
    };
    for (name, value) in obj {
        schema
            .attributes
            .entry(name.clone())
            .or_insert_with(|| describe_in(name, value));
    }
    schema
}

/// The schema for an auxiliary device that published [`state`].
pub fn schema_for_state(state: &Map<String, Value>) -> DeviceSchema {
    let mut attributes: HashMap<String, AttributeSchema> = HashMap::new();
    for (name, value) in state {
        attributes.insert(name.clone(), describe_in(name, value));
    }
    // What a sensor takes as a plain write (`{"enabled": false}`,
    // `{"motion_sensitivity": 3}`): switching it off and on, and how keen a
    // motion sensor is, up to its own top (2 on the first sensors, 4 on
    // newer ones; 2 where the bridge does not say).
    if let Some(a) = attributes.get_mut("enabled") {
        a.writable = true;
    }
    if let Some(a) = attributes.get_mut("motion_sensitivity") {
        let top = state
            .get("motion_sensitivity_max")
            .and_then(Value::as_u64)
            .unwrap_or(2);
        a.writable = true;
        a.min = Some(0.0);
        a.max = Some(top as f64);
        a.step = Some(1.0);
    }
    let mut primary = Vec::new();
    // A remote: what was pressed and how, as a choice an automation can
    // start on — "Brighter held" — rather than free text to type.
    if let Some(buttons) = state.get("buttons").and_then(Value::as_array) {
        let options: Vec<_> = buttons
            .iter()
            .filter_map(Value::as_str)
            .flat_map(|b| {
                ["down", "pressed", "held", "released", "double-pressed"]
                    .map(|w| AttributeOption::new(format!("{b} {w}")))
            })
            .collect();
        attributes.insert(
            "last_press".to_string(),
            AttributeSchema {
                options: Some(options),
                ..AttributeSchema::read_only(AttributeKind::Enum).labelled("Last press")
            },
        );
        primary.push("last_press".to_string());
    }
    DeviceSchema {
        attributes,
        primary,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema(v: Value) -> DeviceSchema {
        schema_for_state(v.as_object().unwrap())
    }

    /// A motion sensor is for motion. Its battery, its temperature validity
    /// flag and the bridge id it came from are not what anyone opened it for.
    #[test]
    fn a_motion_sensor_declares_motion_primary_and_the_rest_housekeeping() {
        let s = schema(json!({
            "motion": true,
            "temperature": 21.5,
            "battery_pct": 90,
            "motion_valid": true,
            "bridge_id": "abc123",
        }));
        assert_eq!(s.attributes["motion"].category, None);
        assert_eq!(s.attributes["temperature"].category, None);
        for name in ["battery_pct", "motion_valid", "bridge_id"] {
            assert_eq!(
                s.attributes[name].category,
                Some(AttributeCategory::Diagnostic),
                "{name}"
            );
        }
    }

    /// **A hand-written schema covers the controls and stops.** A Hue light
    /// declared four attributes and published nineteen; 47 of the 82 devices
    /// in the reference house with an undeclared attribute were Hue's.
    #[test]
    fn what_a_device_publishes_fills_in_what_the_schema_forgot() {
        let mut declared = DeviceSchema::default();
        declared.attributes.insert(
            "brightness_pct".into(),
            AttributeSchema {
                writable: true,
                min: Some(1.0),
                max: Some(100.0),
                ..AttributeSchema::new(AttributeKind::Integer)
            },
        );

        let filled = with_published(
            declared,
            &json!({
                "brightness_pct": 40,
                "bridge_id": "abc",
                "supports_dimming": true,
                "color_temp_min": 2000,
            }),
        );

        // The hand-written entry wins: writability and range cannot be
        // inferred from a value.
        let bri = &filled.attributes["brightness_pct"];
        assert!(bri.writable);
        assert_eq!(bri.min, Some(1.0));

        // The rest arrive described, and demoted.
        for name in ["bridge_id", "supports_dimming", "color_temp_min"] {
            let a = filled
                .attributes
                .get(name)
                .unwrap_or_else(|| panic!("{name} was not filled in"));
            assert!(!a.writable, "{name} claims to be writable");
            assert_eq!(
                a.category,
                Some(AttributeCategory::Diagnostic),
                "{name} ranks as a reading"
            );
        }
    }

    /// A boolean is two events, not one — and "motion, but Not" is a logic
    /// gate standing in for a word the device already has.
    #[test]
    fn motion_names_both_of_its_states() {
        let s = schema(json!({ "motion": false }));
        let states = s.attributes["motion"].states.as_ref().expect("states");
        assert_eq!(states.when_true.label, "motion");
        assert_eq!(states.when_true.verb.as_deref(), Some("detects motion"));
        assert_eq!(states.when_false.label, "clear");
    }

    /// Temperature is declared °C whatever else the state carries — the
    /// plugin publishes °C only; a stray `temperature_unit` changes nothing.
    #[test]
    fn temperature_is_always_celsius() {
        let f = schema(json!({ "temperature": 21.85, "temperature_unit": "F" }));
        assert_eq!(f.attributes["temperature"].unit.as_deref(), Some("°C"));
        let bare = schema(json!({ "temperature": 21.85 }));
        assert_eq!(bare.attributes["temperature"].unit.as_deref(), Some("°C"));
    }

    #[test]
    fn readings_carry_the_units_hue_fixes() {
        let s = schema(json!({ "battery_pct": 80, "illuminance": 120, "temperature": 20.0 }));
        assert_eq!(s.attributes["battery_pct"].unit.as_deref(), Some("%"));
        assert_eq!(s.attributes["illuminance"].unit.as_deref(), Some("lux"));
        assert_eq!(s.attributes["temperature"].unit.as_deref(), Some("°C"));
    }

    /// A sensor takes `enabled` and `motion_sensitivity` as plain writes
    /// (the command parser reads `{"enabled": false}`), so those two say so;
    /// what it only reports does not.
    #[test]
    fn a_sensor_declares_what_it_takes_back() {
        let s = schema(json!({
            "motion": true, "enabled": true, "battery_pct": 50,
            "motion_sensitivity": 2, "motion_sensitivity_max": 4
        }));
        for (name, a) in &s.attributes {
            let takes = matches!(name.as_str(), "enabled" | "motion_sensitivity");
            assert_eq!(a.writable, takes, "{name}");
        }
        let sens = &s.attributes["motion_sensitivity"];
        assert_eq!(
            (sens.min, sens.max, sens.step),
            (Some(0.0), Some(4.0), Some(1.0))
        );
        // Where the bridge does not say, the first sensors' top.
        let s = schema(json!({ "motion_sensitivity": 1 }));
        assert_eq!(s.attributes["motion_sensitivity"].max, Some(2.0));
        assert!(matches!(
            crate::commands::parse_homecore_command(json!({ "enabled": false })),
            crate::commands::PluginCommand::SetAccessoryState(_)
        ));
    }
}
