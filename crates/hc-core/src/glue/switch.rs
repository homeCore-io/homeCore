//! Glue device: virtual on/off switch.

use super::apply_state_update;
use crate::core_mqtt::{CmdFailure, CmdOutcome};
use crate::EventBus;
use hc_state::StateStore;
use hc_types::device::extract_change_from_command_payload;
use serde::Deserialize;
use serde_json::json;
use tracing::debug;

pub const SWITCH_ID_PREFIX: &str = "switch_";

#[derive(Debug, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum SwitchCommand {
    On,
    Off,
    Toggle,
}

pub async fn handle_cmd(
    state: &StateStore,
    pub_bus: &EventBus,
    device_id: &str,
    payload: &[u8],
) -> CmdOutcome {
    let value = serde_json::from_slice::<serde_json::Value>(payload)
        .map_err(|e| CmdFailure::bad_payload(format!("not JSON: {e}")))?;
    let change = extract_change_from_command_payload(&value).unwrap_or_default();

    // Accept both {"command":"on"} and {"on":true} forms.
    let cmd: SwitchCommand = if let Some(on) = value.get("on").and_then(|b| b.as_bool()) {
        if on {
            SwitchCommand::On
        } else {
            SwitchCommand::Off
        }
    } else {
        serde_json::from_value(value).map_err(|_| {
            CmdFailure::bad_payload(
                "a switch takes {\"command\": \"on\" | \"off\" | \"toggle\"} or {\"on\": true | false}",
            )
        })?
    };
    debug!(%device_id, ?cmd, "Switch command");

    // Read current state to compute toggle and detect no-change.
    let current_on = match state.get_device(device_id).await {
        Ok(Some(d)) => d
            .attributes
            .get("on")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        Ok(None) => return Err(CmdFailure::not_found(format!("no device {device_id}"))),
        Err(e) => {
            return Err(CmdFailure::internal(format!(
                "could not read the device: {e}"
            )))
        }
    };

    let new_on = match cmd {
        SwitchCommand::On => true,
        SwitchCommand::Off => false,
        SwitchCommand::Toggle => !current_on,
    };

    if new_on == current_on {
        debug!(%device_id, on = new_on, "Switch: unchanged");
        return Ok(());
    }

    apply_state_update(state, pub_bus, device_id, change, |attrs| {
        attrs.insert("on".into(), json!(new_on));
    })
    .await
}
