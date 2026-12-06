//! Which running copy of a plugin a heartbeat came from, and how its
//! connection has gone.
//!
//! Added to the heartbeat in core 0.1.133, after two clients named
//! `plugin.hue` inside one process knocked each other off the broker for
//! days and nothing in the API could tell them apart. Every field is
//! optional: old plugins and SDKs that haven't caught up send none.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginInstance {
    /// Random, chosen once per process start (not per reconnect). Two of
    /// these for one plugin at once means two copies are running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// The plugin's OS process id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// MQTT ConnAcks since the process started (1 = never reconnected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connects: Option<u64>,
    /// Disconnects within 5 s of a ConnAck: likely knocked off by another
    /// client with the same id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<u64>,
    /// Commands the plugin received but could not queue or handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_commands: Option<u64>,
    /// Free-form, plugin-specific; core passes it through unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<serde_json::Value>,
}

impl PluginInstance {
    /// The fields from a heartbeat payload. Anything missing or of the wrong
    /// type is left out rather than failing the heartbeat.
    pub fn from_heartbeat(hb: &serde_json::Value) -> Self {
        Self {
            instance_id: hb
                .get("instance_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            pid: hb
                .get("pid")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
            connects: hb.get("connects").and_then(|v| v.as_u64()),
            replaced: hb.get("replaced").and_then(|v| v.as_u64()),
            dropped_commands: hb.get("dropped_commands").and_then(|v| v.as_u64()),
            diagnostics: hb.get("diagnostics").filter(|v| v.is_object()).cloned(),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_new_fields_are_read_and_missing_ones_are_fine() {
        let i = PluginInstance::from_heartbeat(&json!({
            "instance_id": "a1b2", "pid": 4242, "connects": 3, "replaced": 1,
            "dropped_commands": 7, "diagnostics": {"last_refresh": "x"}
        }));
        assert_eq!(i.instance_id.as_deref(), Some("a1b2"));
        assert_eq!(i.pid, Some(4242));
        assert_eq!(i.connects, Some(3));
        assert_eq!(i.replaced, Some(1));
        assert_eq!(i.dropped_commands, Some(7));
        assert_eq!(i.diagnostics, Some(json!({"last_refresh": "x"})));

        let old = PluginInstance::from_heartbeat(&json!({"version": "1.0", "pid": "x"}));
        assert!(old.is_empty());
    }
}
