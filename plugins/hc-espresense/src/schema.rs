//! What each device reports, declared.

use plugin_sdk_rs::types::schema::{
    AttributeCategory, AttributeKind, AttributeOption, AttributeSchema, BoolStates, DeviceAction,
    DeviceSchema, ParamKind, ParamSpec, StateLabel,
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

/// One of a list that changes with the house (rooms, people, times of
/// day): `(value, name)`. Automations keep the value, so renaming one
/// breaks none of them.
pub type Choices = [(String, String)];

/// A choice among `choices`, each shown by its name. With none yet it is
/// plain text, as an empty list would offer nothing to choose.
fn choice(label: &str, choices: &Choices) -> AttributeSchema {
    if choices.is_empty() {
        return ro(AttributeKind::String, label);
    }
    let mut a = ro(AttributeKind::Enum, label);
    a.options = Some(
        choices
            .iter()
            .map(|(v, n)| AttributeOption::new(v.clone()).labelled(n.clone()))
            .collect(),
    );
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

/// A tracked person or thing: which room (one of `rooms`), how far, home.
pub fn person(rooms: &Choices) -> DeviceSchema {
    let mut a = HashMap::new();
    a.insert("room".into(), choice("Room", rooms));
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

/// A room with a node: who is in it, and whose room it is (one of
/// `people`); and what an automation can ask of it.
pub fn room(people: &Choices) -> DeviceSchema {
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
    a.insert("active_person".into(), choice("Whose room it is", people));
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
    a.insert(
        "last_rotation".into(),
        diagnostic(ro(AttributeKind::String, "Last rotation")),
    );
    a.insert(
        "last_rotation_at".into(),
        diagnostic(ro(AttributeKind::String, "Last rotation at")),
    );
    a.insert(
        "rotation_error".into(),
        diagnostic(ro(AttributeKind::String, "Rotation problem")),
    );
    DeviceSchema {
        attributes: a,
        primary: vec![
            "occupied".into(),
            "active_person_name".into(),
            "occupancy_count".into(),
        ],
        actions: vec![
            DeviceAction {
                description: Some(
                    "The scene its people and the time of day choose, as the room's scene grid \
                     says, whether or not scenes follow its people."
                        .into(),
                ),
                ..room_action("run_scene", "Run its scene now", "run the scene for")
            },
            DeviceAction {
                description: Some(
                    "Its scenes no longer follow its people, until started again here or on \
                     ESPresense's page."
                        .into(),
                ),
                ..room_action(
                    "stop_following",
                    "Stop following",
                    "stop scenes following in",
                )
            },
            room_action(
                "start_following",
                "Start following",
                "start scenes following in",
            ),
            DeviceAction {
                description: Some(
                    "As if changed by hand: the time of day's scenes leave it as it is until \
                     someone comes or goes."
                        .into(),
                ),
                ..room_action("hold", "Hold as is", "hold")
            },
            room_action("release", "Release", "release"),
        ],
    }
}

/// The time of day (one of `periods`, from ESPresense's Times of day).
pub fn time_of_day(periods: &Choices) -> DeviceSchema {
    let mut a = HashMap::new();
    a.insert("period".into(), choice("Time of day", periods));
    a.insert(
        "period_name".into(),
        ro(AttributeKind::String, "Time of day (name)"),
    );
    DeviceSchema {
        attributes: a,
        primary: vec!["period".into()],
        ..Default::default()
    }
}

fn room_action(id: &str, label: &str, verb: &str) -> DeviceAction {
    DeviceAction {
        category: Some("Room".into()),
        ..action(id, label, verb)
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
        assert_eq!(room(&[]).primary[0], "occupied");
        assert_eq!(person(&[]).primary[0], "room");
    }

    fn choices(c: &[(&str, &str)]) -> Vec<(String, String)> {
        c.iter()
            .map(|(v, n)| (v.to_string(), n.to_string()))
            .collect()
    }

    #[test]
    fn rooms_people_and_times_of_day_are_choices_by_name() {
        let p = person(&choices(&[
            ("living_room", "Living Room"),
            ("office", "Office"),
        ]));
        let r = &p.attributes["room"];
        assert_eq!(r.kind, AttributeKind::Enum);
        let o = r.options.as_ref().unwrap();
        assert_eq!(o[0].value, "living_room");
        assert_eq!(o[0].label.as_deref(), Some("Living Room"));
        // With nothing to choose from yet, plain text.
        assert_eq!(person(&[]).attributes["room"].kind, AttributeKind::String);

        let rm = room(&choices(&[("irk:aa", "John iPhone")]));
        assert_eq!(rm.attributes["active_person"].kind, AttributeKind::Enum);
        let t = time_of_day(&choices(&[("evening", "Evening")]));
        assert_eq!(t.attributes["period"].kind, AttributeKind::Enum);
    }

    #[test]
    fn a_room_offers_what_an_automation_can_ask_of_it() {
        let r = room(&[]);
        let ids: Vec<&str> = r.actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "run_scene",
                "stop_following",
                "start_following",
                "hold",
                "release"
            ]
        );
    }
}
