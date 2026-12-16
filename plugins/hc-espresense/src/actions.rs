//! The plugin's actions, for its page.

use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
use serde_json::json;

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
pub const ACTIONS: [&str; 11] = [
    "status",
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
];

pub fn manifest() -> Capabilities {
    let mut actions = vec![
        action(
            "status",
            "Status",
            "The nodes, who is tracked and where, each room's people and who holds it, \
             and the Bluetooth devices seen nearby. From memory: it asks the nodes nothing.",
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
             distance reads true.",
            RequiresRole::User,
        ),
        action(
            "node_command",
            "Command a node",
            "Restart, update, enroll, or change a setting of one node (`room`, `command`).",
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
             null or empty for the default). The node restarts to take them.",
            RequiresRole::Admin,
        ),
        action(
            "set_periods",
            "Times of day",
            "Set the house's times of day (`periods`: each an `id`, `name`, `starts` by days of \
             the week at a clock time or the sun, and/or a homeCore `mode` it follows).",
            RequiresRole::User,
        ),
    ];
    actions[1].params = Some(json!({ "id": { "type": "string" }, "name": { "type": "string" } }));
    actions[2].params = Some(json!({ "id": { "type": "string" } }));
    actions[3].params = Some(json!({ "id": { "type": "string" }, "name": { "type": "string" } }));
    actions[4].params =
        Some(json!({ "room": { "type": "string" }, "setup": { "type": "object" } }));
    actions[5].params =
        Some(json!({ "id": { "type": "string" }, "rssi_at_1m": { "type": "number" } }));
    actions[6].params =
        Some(json!({ "room": { "type": "string" }, "command": { "type": "object" } }));
    actions[7].params = Some(json!({ "room": { "type": "string" } }));
    actions[8].params = Some(json!({ "room": { "type": "string" } }));
    actions[9].params =
        Some(json!({ "room": { "type": "string" }, "settings": { "type": "object" } }));
    actions[10].params = Some(json!({ "periods": { "type": "array" } }));
    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(),
        actions,
        // Room scenes are activated through homeCore's API.
        // Running room scenes; reading a scene and its devices, to tell
        // whether the room was changed by hand since its scene ran.
        api_scopes: vec![
            "scenes:run".into(),
            "scenes:read".into(),
            "devices:read".into(),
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
                "devices:read".into()
            ]
        );
    }
}
