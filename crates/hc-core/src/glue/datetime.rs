//! Glue device: input datetime — stored date/time value for alarms and schedules.
//!
//! # Attributes
//!
//! ```json
//! { "value": "2026-04-04T08:00:00", "has_date": true, "has_time": true }
//! ```
//!
//! # Commands
//!
//! ```json
//! { "command": "set", "value": "2026-04-04T08:00:00" }
//! { "command": "set", "value": "08:00:00" }
//! { "command": "set", "value": "2026-04-04" }
//! { "command": "clear" }
//! ```

use super::apply_state_update;
use crate::core_mqtt::{CmdFailure, CmdOutcome};
use crate::EventBus;
use hc_state::StateStore;
use hc_types::device::extract_change_from_command_payload;
use serde_json::{json, Value};
use tracing::debug;

pub const DATETIME_ID_PREFIX: &str = "datetime_";

pub async fn handle_cmd(
    state: &StateStore,
    pub_bus: &EventBus,
    device_id: &str,
    payload: &[u8],
) -> CmdOutcome {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|e| CmdFailure::bad_payload(format!("not JSON: {e}")))?;
    let change = extract_change_from_command_payload(&value).unwrap_or_default();

    let cmd = match value.get("command").and_then(|v| v.as_str()) {
        Some(c) => c.to_string(),
        None => {
            if value.get("value").is_some() {
                "set".to_string()
            } else {
                return Err(CmdFailure::bad_payload("no command given"));
            }
        }
    };

    let dev = match state.get_device(device_id).await {
        Ok(Some(d)) => d,
        Ok(None) => return Err(CmdFailure::not_found(format!("no device {device_id}"))),
        Err(e) => {
            return Err(CmdFailure::internal(format!(
                "could not read the device: {e}"
            )))
        }
    };

    let current = dev
        .attributes
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let new_val = match cmd.as_str() {
        "set" => match value.get("value").and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None => return Err(CmdFailure::bad_payload("set needs a date/time text value")),
        },
        "clear" => String::new(),
        _ => {
            return Err(CmdFailure::bad_payload(format!("no command {cmd:?}")));
        }
    };

    if new_val == current {
        debug!(%device_id, "DateTime: unchanged");
        return Ok(());
    }

    apply_state_update(state, pub_bus, device_id, change, |attrs| {
        attrs.insert("value".into(), json!(new_val));
    })
    .await
}
