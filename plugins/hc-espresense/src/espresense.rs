//! ESPresense's MQTT, as the nodes speak it (espresense.com, configuration/mqtt
//! and rest-api, firmware v4 and v5).
//!
//! - `espresense/devices/<id>/<room>`: one Bluetooth device one node hears,
//!   not retained. `distance` in metres, `rssi`, `rssi@1m`, `name`, …
//! - `espresense/rooms/<room>/status`: `online` / `offline`, retained, and the
//!   node's last will.
//! - `espresense/rooms/<room>/telemetry`: JSON (uptime, free memory, …).
//! - `espresense/rooms/<room>/<setting>`: each setting as it is now, retained.
//! - `espresense/settings/<id>/config`: a device's name and calibration,
//!   retained; an empty payload removes it. Enrolling an Apple phone or
//!   watch publishes its `irk:<hex>` here.
//!
//! The plugin subscribes to exactly those (`+` levels), so the `…/set`
//! commands it and others send never come back to it, and a node's rare
//! sub-reports (`espresense/devices/<id>/<room>/<report>`) never arrive.

use serde_json::Value;

/// The branch, fixed in the firmware.
pub const BRANCH: &str = "espresense";

/// What the plugin subscribes to.
pub const SUBSCRIPTIONS: [&str; 3] = [
    "espresense/devices/+/+",
    "espresense/rooms/+/+",
    "espresense/settings/+/config",
];

/// The settings a node's own device lets a person change, with how each is
/// written. Never Wi-Fi or the broker address: those replay to every node
/// that joins when retained, and belong on the node's own page.
pub const NODE_SETTINGS: &[NodeSetting] = &[
    NodeSetting {
        key: "max_distance",
        attr: "max_distance_m",
        kind: SettingKind::Float {
            min: 0.0,
            max: 100.0,
        },
    },
    NodeSetting {
        key: "absorption",
        attr: "absorption",
        kind: SettingKind::Float { min: 1.0, max: 5.0 },
    },
    NodeSetting {
        key: "rx_offset_rssi",
        attr: "rx_offset_rssi",
        kind: SettingKind::Float {
            min: -100.0,
            max: 100.0,
        },
    },
    NodeSetting {
        key: "tx_ref_rssi",
        attr: "tx_ref_rssi",
        kind: SettingKind::Float {
            min: -100.0,
            max: 0.0,
        },
    },
    NodeSetting {
        key: "auto_update",
        attr: "auto_update",
        kind: SettingKind::OnOff,
    },
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeSetting {
    /// ESPresense's name, in `espresense/rooms/<room>/<key>`.
    pub key: &'static str,
    /// homeCore's attribute.
    pub attr: &'static str,
    pub kind: SettingKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingKind {
    Float { min: f64, max: f64 },
    OnOff,
}

impl NodeSetting {
    pub fn by_attr(attr: &str) -> Option<&'static NodeSetting> {
        NODE_SETTINGS.iter().find(|s| s.attr == attr)
    }
    pub fn by_key(key: &str) -> Option<&'static NodeSetting> {
        NODE_SETTINGS.iter().find(|s| s.key == key)
    }

    /// homeCore's value for ESPresense's retained text.
    pub fn read(&self, text: &str) -> Option<Value> {
        let t = text.trim();
        match self.kind {
            SettingKind::Float { .. } => t.parse::<f64>().ok().map(Value::from),
            SettingKind::OnOff => match t.to_ascii_uppercase().as_str() {
                "ON" | "TRUE" | "1" => Some(Value::Bool(true)),
                "OFF" | "FALSE" | "0" => Some(Value::Bool(false)),
                _ => None,
            },
        }
    }

    /// ESPresense's text for a value homeCore was sent, or why it can't be.
    pub fn write(&self, v: &Value) -> Result<String, String> {
        match self.kind {
            SettingKind::Float { min, max } => {
                let n = v
                    .as_f64()
                    .ok_or_else(|| format!("{} takes a number", self.attr))?;
                if !(min..=max).contains(&n) {
                    return Err(format!("{} takes {min} to {max}", self.attr));
                }
                Ok(trim_float(n))
            }
            SettingKind::OnOff => match v.as_bool() {
                Some(true) => Ok("ON".into()),
                Some(false) => Ok("OFF".into()),
                None => Err(format!("{} takes true or false", self.attr)),
            },
        }
    }
}

fn trim_float(n: f64) -> String {
    let s = format!("{n:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// One sighting: a node heard a device this far away.
#[derive(Debug, Clone, PartialEq)]
pub struct Sighting {
    pub distance: f64,
    pub rssi: Option<f64>,
    pub rssi_at_1m: Option<f64>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Seen {
        id: String,
        room: String,
        sighting: Sighting,
    },
    Status {
        room: String,
        online: bool,
    },
    Telemetry {
        room: String,
        tele: Value,
    },
    /// A retained setting or the node's name, as text.
    Setting {
        room: String,
        key: String,
        text: String,
    },
    /// A device's name and calibration; `None` once removed.
    DeviceConfig {
        id: String,
        config: Option<Value>,
    },
    /// Not one of ours, or unreadable (said by the caller at debug).
    Ignored(&'static str),
}

/// Read one message.
pub fn parse(topic: &str, payload: &[u8]) -> Msg {
    let levels: Vec<&str> = topic.split('/').collect();
    match levels.as_slice() {
        [BRANCH, "devices", id, room] => {
            let Ok(v) = serde_json::from_slice::<Value>(payload) else {
                return Msg::Ignored("a sighting that isn't JSON");
            };
            let Some(distance) = v.get("distance").and_then(Value::as_f64) else {
                return Msg::Ignored("a sighting without a distance");
            };
            if !distance.is_finite() || distance < 0.0 {
                return Msg::Ignored("a sighting with an impossible distance");
            }
            Msg::Seen {
                id: (*id).to_string(),
                room: (*room).to_string(),
                sighting: Sighting {
                    distance,
                    rssi: v.get("rssi").and_then(Value::as_f64),
                    rssi_at_1m: v.get("rssi@1m").and_then(Value::as_f64),
                    name: v
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.trim().is_empty())
                        .map(str::to_string),
                },
            }
        }
        // `*` is every node's setting at once, never a node itself.
        [BRANCH, "rooms", "*", _] => Msg::Ignored("a setting for every node"),
        [BRANCH, "rooms", room, "status"] => match text(payload).as_str() {
            "online" => Msg::Status {
                room: (*room).to_string(),
                online: true,
            },
            "offline" => Msg::Status {
                room: (*room).to_string(),
                online: false,
            },
            _ => Msg::Ignored("a status that is neither online nor offline"),
        },
        [BRANCH, "rooms", room, "telemetry"] => match serde_json::from_slice::<Value>(payload) {
            Ok(tele @ Value::Object(_)) => Msg::Telemetry {
                room: (*room).to_string(),
                tele,
            },
            _ => Msg::Ignored("telemetry that isn't a JSON object"),
        },
        // An empty retained message clears a node's value (forgetting a
        // node does it): never a node that is there.
        [BRANCH, "rooms", _, _] if payload.is_empty() => Msg::Ignored("a node's value, cleared"),
        [BRANCH, "rooms", room, key] => Msg::Setting {
            room: (*room).to_string(),
            key: (*key).to_string(),
            text: text(payload),
        },
        [BRANCH, "settings", id, "config"] => {
            if payload.is_empty() {
                return Msg::DeviceConfig {
                    id: (*id).to_string(),
                    config: None,
                };
            }
            match serde_json::from_slice::<Value>(payload) {
                Ok(c @ Value::Object(_)) => Msg::DeviceConfig {
                    id: (*id).to_string(),
                    config: Some(c),
                },
                _ => Msg::Ignored("a device config that isn't a JSON object"),
            }
        }
        _ => Msg::Ignored("not a topic this plugin reads"),
    }
}

fn text(payload: &[u8]) -> String {
    String::from_utf8_lossy(payload).trim().to_string()
}

/// A command to one node (`*` for all): `espresense/rooms/<room>/<key>/set`.
pub fn set_topic(room: &str, key: &str) -> String {
    format!("{BRANCH}/rooms/{room}/{key}/set")
}

/// A device's name and calibration, kept by the nodes (retained).
pub fn config_topic(id: &str) -> String {
    format!("{BRANCH}/settings/{id}/config")
}

/// Whether an id is safe inside a topic: one level, no wildcards.
pub fn topic_safe(s: &str) -> bool {
    !s.is_empty() && !s.contains(['/', '+', '#']) && !s.starts_with('$')
}

/// Another node's own beacon: ESPresense names each node's advertisement
/// `node:<room>` (in its device config, and as the id of its readings), to
/// measure node to node. Never a person, never a nearby device.
pub fn is_node_beacon(id: &str, config: Option<&serde_json::Value>) -> bool {
    id.starts_with("node:")
        || config
            .and_then(|c| c.get("id"))
            .and_then(|v| v.as_str())
            .is_some_and(|alias| alias.starts_with("node:"))
}

/// What kind of thing an ESPresense id is, in words, for the page.
pub fn id_kind(id: &str) -> &'static str {
    let prefix = id
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match prefix.as_str() {
        "irk" => "Apple phone or watch (enrolled)",
        "ibeacon" => "Beacon (an Android phone's companion app, or a tag)",
        "apple" => "Apple device by type only: many can share this id, so enroll it to track it",
        "name" => "Named device",
        "known" => "Known address",
        "mifit" => "Amazfit or Mi Band",
        "node" => "Another ESPresense node",
        "tile" => "Tile tag",
        _ => "Bluetooth device",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_sighting_is_read() {
        let m = parse(
            "espresense/devices/irk:0123456789abcdef0123456789abcdef/office",
            br#"{"id":"irk:0123456789abcdef0123456789abcdef","name":"Phone","rssi@1m":-65,"rssi":-71.2,"rawRssi":-73,"distance":1.93,"int":120}"#,
        );
        assert_eq!(
            m,
            Msg::Seen {
                id: "irk:0123456789abcdef0123456789abcdef".into(),
                room: "office".into(),
                sighting: Sighting {
                    distance: 1.93,
                    rssi: Some(-71.2),
                    rssi_at_1m: Some(-65.0),
                    name: Some("Phone".into()),
                }
            }
        );
        assert!(matches!(
            parse("espresense/devices/x/office", b"{}"),
            Msg::Ignored(_)
        ));
        assert!(matches!(
            parse("espresense/devices/x/office", br#"{"distance":-1}"#),
            Msg::Ignored(_)
        ));
        assert!(matches!(
            parse("espresense/devices/x/office", b"not json"),
            Msg::Ignored(_)
        ));
    }

    #[test]
    fn a_node_s_topics_are_read() {
        assert_eq!(
            parse("espresense/rooms/office/status", b"online"),
            Msg::Status {
                room: "office".into(),
                online: true
            }
        );
        assert_eq!(
            parse("espresense/rooms/office/status", b"offline"),
            Msg::Status {
                room: "office".into(),
                online: false
            }
        );
        assert_eq!(
            parse("espresense/rooms/office/max_distance", b"16"),
            Msg::Setting {
                room: "office".into(),
                key: "max_distance".into(),
                text: "16".into()
            }
        );
        assert!(matches!(
            parse("espresense/rooms/office/telemetry", br#"{"uptime":10}"#),
            Msg::Telemetry { .. }
        ));
        assert!(matches!(
            parse("espresense/rooms/*/absorption", b"3"),
            Msg::Ignored(_)
        ));
        assert!(matches!(
            parse("espresense/rooms/office/restart/set", b"x"),
            Msg::Ignored(_)
        ));
    }

    #[test]
    fn a_device_config_and_its_removal_are_read() {
        assert_eq!(
            parse(
                "espresense/settings/irk:ab/config",
                br#"{"id":"irk:ab","name":"Alex"}"#
            ),
            Msg::DeviceConfig {
                id: "irk:ab".into(),
                config: Some(json!({"id":"irk:ab","name":"Alex"}))
            }
        );
        assert_eq!(
            parse("espresense/settings/irk:ab/config", b""),
            Msg::DeviceConfig {
                id: "irk:ab".into(),
                config: None
            }
        );
    }

    #[test]
    fn settings_read_and_write_in_espresense_s_words() {
        let max = NodeSetting::by_attr("max_distance_m").unwrap();
        assert_eq!(max.read("16"), Some(json!(16.0)));
        assert_eq!(max.write(&json!(12.5)).unwrap(), "12.5");
        assert_eq!(max.write(&json!(8)).unwrap(), "8");
        assert!(max.write(&json!(101)).is_err());
        assert!(max.write(&json!("x")).is_err());
        let auto = NodeSetting::by_key("auto_update").unwrap();
        assert_eq!(auto.read("ON"), Some(json!(true)));
        assert_eq!(auto.write(&json!(false)).unwrap(), "OFF");
        assert_eq!(
            set_topic("office", "restart"),
            "espresense/rooms/office/restart/set"
        );
        assert!(topic_safe("irk:ab"));
        assert!(!topic_safe("a/b"));
        assert!(!topic_safe("#"));
    }

    #[test]
    fn node_beacons_are_known() {
        let cfg = serde_json::json!({"id": "node:office", "name": "Office"});
        assert!(is_node_beacon(
            "iBeacon:e5ca1ade-f007-ba11-0000-000000000000-64-39032",
            Some(&cfg)
        ));
        assert!(is_node_beacon("node:kitchen", None));
        let phone = serde_json::json!({"id": "irk:abc", "name": "Phone"});
        assert!(!is_node_beacon("irk:abc", Some(&phone)));
    }

    #[test]
    fn a_cleared_node_value_is_no_node() {
        for key in ["status", "telemetry", "max_distance", "name"] {
            let topic = format!("espresense/rooms/bathroom/{key}");
            assert!(matches!(parse(&topic, b""), Msg::Ignored(_)), "{key}");
        }
    }
}
