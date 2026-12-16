//! What each device reports, declared.

use plugin_sdk_rs::types::schema::{
    AttributeCategory, AttributeKind, AttributeSchema, BoolStates, DeviceAction, DeviceSchema,
    ParamKind, ParamSpec, StateLabel,
};
use std::collections::HashMap;

use crate::espresense::{SettingKind, NODE_SETTINGS};

fn ro(kind: AttributeKind, label: &str) -> AttributeSchema {
    AttributeSchema::read_only(kind).labelled(label)
}

fn unit(mut a: AttributeSchema, u: &str) -> AttributeSchema {
    a.unit = Some(u.to_string());
    a
}

fn diagnostic(mut a: AttributeSchema) -> AttributeSchema {
    a.category = Some(AttributeCategory::Diagnostic);
    a
}

fn ro_bool(label: &str, on: (&str, &str), off: (&str, &str)) -> AttributeSchema {
    ro(AttributeKind::Bool, label).with_states(BoolStates {
        when_true: StateLabel::verbed(on.0, on.1),
        when_false: StateLabel::verbed(off.0, off.1),
    })
}

/// A tracked person or thing: which room, how far, home.
pub fn person() -> DeviceSchema {
    let mut a = HashMap::new();
    a.insert("room".into(), ro(AttributeKind::String, "Room"));
    a.insert("room_name".into(), ro(AttributeKind::String, "Room name"));
    a.insert(
        "home".into(),
        ro_bool("Home", ("home", "comes home"), ("away", "leaves")),
    );
    a.insert(
        "distance_m".into(),
        unit(ro(AttributeKind::Float, "Distance from the node"), "m"),
    );
    a.insert(
        "last_seen".into(),
        diagnostic(ro(AttributeKind::String, "Last heard")),
    );
    a.insert(
        "espresense_id".into(),
        diagnostic(ro(AttributeKind::String, "ESPresense id")),
    );
    DeviceSchema {
        attributes: a,
        primary: vec!["room".into(), "home".into()],
        ..Default::default()
    }
}

/// A room with a node: who is in it, and whose room it is.
pub fn room() -> DeviceSchema {
    let mut a = HashMap::new();
    a.insert(
        "occupied".into(),
        ro_bool(
            "Occupied",
            ("occupied", "becomes occupied"),
            ("empty", "empties"),
        ),
    );
    a.insert(
        "occupancy_count".into(),
        ro(AttributeKind::Integer, "People in the room"),
    );
    a.insert("occupants".into(), ro(AttributeKind::Json, "Who is here"));
    a.insert(
        "active_person".into(),
        ro(AttributeKind::String, "Whose room it is"),
    );
    a.insert(
        "active_person_name".into(),
        ro(AttributeKind::String, "Whose room it is (name)"),
    );
    a.insert(
        "active_since".into(),
        diagnostic(ro(AttributeKind::String, "Theirs since")),
    );
    a.insert(
        "scenes_follow".into(),
        diagnostic(ro_bool(
            "Scenes follow the room's people",
            ("on", "starts following"),
            ("off", "stops following"),
        )),
    );
    a.insert(
        "last_scene".into(),
        diagnostic(ro(AttributeKind::String, "Last scene")),
    );
    a.insert(
        "last_scene_at".into(),
        diagnostic(ro(AttributeKind::String, "Last scene at")),
    );
    a.insert(
        "scene_error".into(),
        diagnostic(ro(AttributeKind::String, "Scene problem")),
    );
    DeviceSchema {
        attributes: a,
        primary: vec![
            "occupied".into(),
            "active_person_name".into(),
            "occupancy_count".into(),
        ],
        ..Default::default()
    }
}

/// An ESPresense node: health, its settings, and what it can be asked.
pub fn node() -> DeviceSchema {
    let mut a = HashMap::new();
    a.insert("room".into(), diagnostic(ro(AttributeKind::String, "Room")));
    a.insert(
        "firmware".into(),
        diagnostic(ro(AttributeKind::String, "Firmware")),
    );
    a.insert(
        "uptime_s".into(),
        diagnostic(unit(ro(AttributeKind::Integer, "Up for"), "s")),
    );
    a.insert(
        "free_heap".into(),
        diagnostic(unit(ro(AttributeKind::Integer, "Free memory"), "B")),
    );
    a.insert(
        "update_error".into(),
        diagnostic(ro(AttributeKind::String, "Last update problem")),
    );
    a.insert(
        "devices_heard".into(),
        ro(AttributeKind::Integer, "Bluetooth devices heard"),
    );
    a.insert(
        "people_here".into(),
        ro(AttributeKind::Integer, "Tracked people in its room"),
    );
    for s in NODE_SETTINGS {
        let attr = match s.kind {
            SettingKind::Float { min, max } => {
                let mut x =
                    AttributeSchema::new(AttributeKind::Float).labelled(setting_label(s.key));
                x.min = Some(min);
                x.max = Some(max);
                if s.key == "max_distance" {
                    x.unit = Some("m".into());
                }
                if s.key.ends_with("rssi") {
                    x.unit = Some("dBm".into());
                }
                x
            }
            SettingKind::OnOff => AttributeSchema::new(AttributeKind::Bool)
                .labelled(setting_label(s.key))
                .with_states(BoolStates {
                    when_true: StateLabel::verbed("on", "is turned on"),
                    when_false: StateLabel::verbed("off", "is turned off"),
                }),
        };
        let mut attr = attr;
        attr.category = Some(AttributeCategory::Config);
        a.insert(s.attr.into(), attr);
    }
    DeviceSchema {
        attributes: a,
        actions: vec![
            action("restart", "Restart the node", "restart"),
            action("update", "Update the node's firmware", "update"),
            DeviceAction {
                params: vec![ParamSpec {
                    name: "name".into(),
                    kind: ParamKind::String,
                    label: Some("Name it".into()),
                    required: false,
                    default: None,
                    unit: None,
                    min: None,
                    max: None,
                    step: None,
                    options: None,
                    options_from: None,
                }],
                description: Some(
                    "For two minutes the node offers to pair as a heart rate monitor: pair \
                     the phone or watch from its Bluetooth settings and it is tracked."
                        .into(),
                ),
                ..action("enroll", "Enroll a phone or watch", "enroll")
            },
            action("cancel_enroll", "Stop enrolling", "cancel enroll"),
        ],
        primary: vec!["devices_heard".into(), "people_here".into()],
    }
}

fn action(id: &str, label: &str, verb: &str) -> DeviceAction {
    DeviceAction {
        id: id.into(),
        label: label.into(),
        description: None,
        category: Some("Node".into()),
        icon: None,
        params: Vec::new(),
        writes: None,
        sentence: Some(format!("{verb} {{device}}")),
        confirm: None,
        requires_role: Default::default(),
    }
}

fn setting_label(key: &str) -> &'static str {
    match key {
        "max_distance" => "Max distance",
        "absorption" => "Absorption",
        "rx_offset_rssi" => "Receive offset",
        "tx_ref_rssi" => "Its own 1 m signal",
        "auto_update" => "Update by itself",
        _ => "Setting",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_setting_is_declared_writable_on_a_node() {
        let s = node();
        for set in NODE_SETTINGS {
            let a = &s.attributes[set.attr];
            assert!(a.writable, "{}", set.attr);
        }
        assert!(!s.attributes["firmware"].writable);
        assert!(s.actions.iter().any(|a| a.id == "enroll"));
    }

    #[test]
    fn a_room_leads_with_whether_it_is_occupied() {
        assert_eq!(room().primary[0], "occupied");
        assert_eq!(person().primary[0], "room");
    }
}
