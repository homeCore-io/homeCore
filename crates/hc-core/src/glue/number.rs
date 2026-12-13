//! Glue device: input number — user-adjustable numeric value with min/max/step.
//!
//! # Attributes
//!
//! ```json
//! { "value": 50.0, "min": 0.0, "max": 100.0, "step": 1.0, "unit": "%" }
//! ```
//!
//! # Commands
//!
//! ```json
//! { "command": "set", "value": 75.0 }
//! { "command": "increment" }
//! { "command": "decrement" }
//! ```

use super::apply_state_update;
use crate::core_mqtt::{CmdFailure, CmdOutcome};
use crate::EventBus;
use hc_state::StateStore;
use hc_types::device::extract_change_from_command_payload;
use serde_json::{json, Value};
use tracing::debug;

pub const NUMBER_ID_PREFIX: &str = "number_";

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
            // Accept bare {"value": N} as a set command.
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
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let step = dev
        .attributes
        .get("step")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let min = dev.attributes.get("min").and_then(|v| v.as_f64());
    let max = dev.attributes.get("max").and_then(|v| v.as_f64());

    let clamp = |v: f64| -> f64 {
        let v = if let Some(mn) = min { v.max(mn) } else { v };
        if let Some(mx) = max {
            v.min(mx)
        } else {
            v
        }
    };

    let new_val = match cmd.as_str() {
        "set" => match value.get("value").and_then(|v| v.as_f64()) {
            Some(v) => clamp(v),
            None => return Err(CmdFailure::bad_payload("set needs a number value")),
        },
        "increment" => clamp(current + step),
        "decrement" => clamp(current - step),
        _ => {
            return Err(CmdFailure::bad_payload(format!("no command {cmd:?}")));
        }
    };

    if (new_val - current).abs() < f64::EPSILON {
        debug!(%device_id, value = new_val, "Number: unchanged");
        return Ok(());
    }

    apply_state_update(state, pub_bus, device_id, change, |attrs| {
        attrs.insert("value".into(), json!(new_val));
    })
    .await
}
