//! The plugin's actions, for its page.

use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
use serde_json::{json, Value};

fn action(id: &str, label: &str, description: &str, role: RequiresRole) -> Action {
    Action {
        id: id.into(),
        label: label.into(),
        description: Some(description.into()),
        params: None,
        result: None,
        stream: false,
        cancelable: false,
        concurrency: Concurrency::default(),
        item_key: None,
        item_operations: None,
        requires_role: role,
        timeout_ms: None,
        danger: false,
    }
}

/// Every action [`crate::engine`] answers.
pub const ACTIONS: [&str; 14] = [
    "status",
    "readings",
    "track",
    "untrack",
    "rename",
    "set_room",
    "calibrate",
    "node_command",
    "forget_node",
    "node_settings",
    "save_node_settings",
    "set_periods",
    "device_references",
    "replace_device_reference",
];

pub fn manifest() -> Capabilities {
    let mut actions = vec![
        action(
            "status",
            "Status",
            "The nodes (online, uptime, live `settings`: max_distance_m, rx_offset_rssi, \
             absorption, tx_ref_rssi; `unconfirmed`: settings sent that the node hasn't echoed \
             back, a sign it hung), each tracked person (`room`, `distances` by node in m, \
             `signal` by node: latest rssi and rssi_at_1m, their calibration `rssi_at_1m`), \
             each room's people and who holds it, the locator `tuning` (timeout_secs, \
             stay_secs, away_secs, switch_margin_m: how much closer another node must read \
             to move someone, switch_hold_secs, edge_timeout_secs: how long a reading near a \
             node's reach counts, smoothing_secs: each node's distance is its median over this \
             long), and Bluetooth devices seen nearby. From memory: it asks the nodes nothing.",
            RequiresRole::ReadOnly,
        ),
        action(
            "readings",
            "Readings for tuning",
            "Each tracked person's signal at each node averaged over the last `window_secs` \
             (default 30, 5 to 300; optional `id` for one person): avg_rssi, min, max, count, \
             distance_m, last_heard, with the node's rx offset already in; their room, \
             calibration rssi_at_1m, and `moves_last_hour` (room changes: many means they \
             flip between rooms). Also each node's online, uptime_s, live settings and \
             `unconfirmed` settings. Use this, not one `status` reading, to calibrate or \
             compare nodes: a single reading swings by a few dBm.",
            RequiresRole::ReadOnly,
        ),
        action(
            "track",
            "Track a device",
            "Track a device seen nearby (`id`, optional `name`): it becomes a person in homeCore.",
            RequiresRole::User,
        ),
        action(
            "untrack",
            "Stop tracking",
            "Stop tracking a device (`id`). An enrolled one stays ignored until tracked again.",
            RequiresRole::User,
        ),
        action(
            "rename",
            "Rename",
            "Give a tracked device a name (`id`, `name`).",
            RequiresRole::User,
        ),
        action(
            "set_room",
            "Set a room's people and scenes",
            "A room's ranking (first is the primary person), who may override, each \
             person's scene, the empty-room scene, and whether scenes follow \
             (`room`, `setup`).",
            RequiresRole::User,
        ),
        action(
            "calibrate",
            "Calibrate a device",
            "Save a device's signal at 1 m (`id`, `rssi_at_1m`) with the nodes, so its \
             distance reads true. Have the phone held 1 m from a node, in the open, for \
             about 30 s, then use that node's avg_rssi from `readings`; typical is -50 to \
             -80 dBm (about -60 for a phone). A value louder than -50 usually means it was \
             held against the node, quieter than -80 that it was far or blocked. Takes -100 \
             to -10, for a device the nodes have seen.",
            RequiresRole::User,
        ),
        action(
            "node_command",
            "Command a node",
            "One node (`room`), `command` an object: `action` restart, update, enroll or \
             cancel_enroll; and/or live settings by attribute: `max_distance_m` (devices \
             farther aren't reported), `rx_offset_rssi` (dB added to every signal it hears: \
             + for a deaf node, - for a hot one), `absorption`, `tx_ref_rssi`. Live settings \
             take effect at once but are NOT saved on the node: a restart brings back its \
             saved value. Use save_node_settings to keep them. One the node doesn't echo \
             back shows in `unconfirmed` (it may have hung: power cycle it).",
            RequiresRole::User,
        ),
        action(
            "forget_node",
            "Forget a node",
            "Remove an offline node's devices and the messages it left (`room`).",
            RequiresRole::Admin,
        ),
        action(
            "node_settings",
            "A node's settings",
            "Read everything on a node's own Settings page (`room`), with its defaults and \
             what each one is. Asks the node at its local address.",
            RequiresRole::Admin,
        ),
        action(
            "save_node_settings",
            "Save a node's settings",
            "Change settings on a node's own Settings page (`room`, `settings`: key to value, \
             null or empty for the default), so they last across restarts. Keys are the \
             page's, not the live attributes: `max_dist`, `rx_offset_rssi`, `absorption`, \
             `tx_ref_rssi`, `rssi_window_ms`, `ref_rssi`, `skip_dist`, `skip_ms`, `include`, \
             `exclude`, … (node_settings lists them all). Live values the node runs but \
             hasn't saved are saved too. The node restarts to take them, about 15 s away.",
            RequiresRole::Admin,
        ),
        action(
            "set_periods",
            "Times of day",
            "Set the house's times of day (`periods`: each an `id`, `name`, `starts` by days of \
             the week at a clock time or the sun, and/or a homeCore `mode` it follows).",
            RequiresRole::User,
        ),
        action(
            "device_references",
            "Devices it names",
            "The homeCore modes the times of day follow, for homeCore to show where a device \
             is used. `device_ids` narrows it to those.",
            RequiresRole::ReadOnly,
        ),
        // As set_periods: it changes which mode a time of day follows.
        action(
            "replace_device_reference",
            "Use another device",
            "Has the times of day that follow the mode `from` follow the mode `to` instead, \
             when homeCore replaces a device. `dry_run` only says what would change.",
            RequiresRole::User,
        ),
    ];
    let params = |id: &str| -> Option<Value> {
        Some(match id {
            "readings" => {
                json!({ "window_secs": { "type": "number" }, "id": { "type": "string" } })
            }
            "track" | "rename" => {
                json!({ "id": { "type": "string" }, "name": { "type": "string" } })
            }
            "untrack" => json!({ "id": { "type": "string" } }),
            "set_room" => json!({ "room": { "type": "string" }, "setup": { "type": "object" } }),
            "calibrate" => {
                json!({ "id": { "type": "string" }, "rssi_at_1m": { "type": "number" } })
            }
            "node_command" => {
                json!({ "room": { "type": "string" }, "command": { "type": "object" } })
            }
            "forget_node" | "node_settings" => json!({ "room": { "type": "string" } }),
            "save_node_settings" => {
                json!({ "room": { "type": "string" }, "settings": { "type": "object" } })
            }
            "set_periods" => json!({ "periods": { "type": "array" } }),
            "device_references" => {
                json!({ "device_ids": { "type": "array", "items": { "type": "string" } } })
            }
            "replace_device_reference" => json!({
                "from": { "type": "string" }, "to": { "type": "string" },
                "to_device": { "type": "object" }, "dry_run": { "type": "boolean" }
            }),
            _ => return None,
        })
    };
    for a in &mut actions {
        a.params = params(&a.id);
    }
    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(),
        actions,
        // Room scenes are activated through homeCore's API.
        // Running room scenes; reading a scene and its devices, to tell
        // whether the room was changed by hand since its scene ran; playing
        // a room's rotation (which commands its device).
        api_scopes: vec![
            "scenes:run".into(),
            "scenes:read".into(),
            "devices:read".into(),
            "devices:command".into(),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_answered_is_declared() {
        let declared: Vec<String> = manifest().actions.into_iter().map(|a| a.id).collect();
        assert_eq!(declared, ACTIONS.to_vec());
        assert_eq!(
            manifest().api_scopes,
            vec![
                "scenes:run".to_string(),
                "scenes:read".into(),
                "devices:read".into(),
                "devices:command".into()
            ]
        );
    }
}
