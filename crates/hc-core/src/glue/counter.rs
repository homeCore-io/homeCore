//! Glue device: counter — tracks event counts with increment/decrement/reset.
//!
//! # Attributes
//!
//! ```json
//! { "count": 5, "step": 1, "min": 0, "max": null }
//! ```
//!
//! # Commands
//!
//! ```json
//! { "command": "increment" }
//! { "command": "decrement" }
//! { "command": "reset" }
//! { "command": "set", "value": 10 }
//! ```

use super::apply_state_update;
use crate::core_mqtt::{CmdFailure, CmdOutcome};
use crate::EventBus;
use hc_state::StateStore;
use hc_types::device::extract_change_from_command_payload;
use serde_json::{json, Value};
use tracing::debug;

pub const COUNTER_ID_PREFIX: &str = "counter_";

pub async fn handle_cmd(
    state: &StateStore,
    pub_bus: &EventBus,
    device_id: &str,
    payload: &[u8],
) -> CmdOutcome {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|e| CmdFailure::bad_payload(format!("not JSON: {e}")))?;
    let change = extract_change_from_command_payload(&value).unwrap_or_default();

    let Some(cmd) = value.get("command").and_then(|v| v.as_str()) else {
        return Err(CmdFailure::bad_payload(
            "a counter takes {\"command\": \"increment\" | \"decrement\" | \"reset\" | \"set\"}",
        ));
    };
    let cmd = cmd.to_string();
    debug!(%device_id, %cmd, "Counter command");

    // Read current state for bounds checking.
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
        .get("count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let step = dev
        .attributes
        .get("step")
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let min = dev.attributes.get("min").and_then(|v| v.as_i64());
    let max = dev.attributes.get("max").and_then(|v| v.as_i64());

    let new_count = match cmd.as_str() {
        "increment" => {
            let v = current.saturating_add(step);
            if let Some(mx) = max {
                v.min(mx)
            } else {
                v
            }
        }
        "decrement" => {
            let v = current.saturating_sub(step);
            if let Some(mn) = min {
                v.max(mn)
            } else {
                v
            }
        }
        "reset" => min.unwrap_or(0),
        "set" => {
            // A value missing or not a whole number is refused: it set the
            // count to 0.
            let Some(v) = value.get("value").and_then(|v| v.as_i64()) else {
                return Err(CmdFailure::bad_payload(format!(
                    "set needs a whole-number value, not {}",
                    value
                        .get("value")
                        .map_or("nothing".into(), |v| v.to_string())
                )));
            };
            let v = if let Some(mn) = min { v.max(mn) } else { v };
            if let Some(mx) = max {
                v.min(mx)
            } else {
                v
            }
        }
        other => {
            return Err(CmdFailure::bad_payload(format!(
                "a counter has no command {other:?}: increment, decrement, reset or set"
            )));
        }
    };

    if new_count == current {
        debug!(%device_id, count = new_count, "Counter: unchanged");
        return Ok(());
    }

    apply_state_update(state, pub_bus, device_id, change, |attrs| {
        attrs.insert("count".into(), json!(new_count));
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::device::DeviceState;

    async fn counter(count: i64) -> (StateStore, EventBus, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let mut dev = DeviceState::new("counter_visits", "Visits", "core.glue");
        dev.attributes.insert("count".into(), json!(count));
        dev.attributes.insert("step".into(), json!(1));
        store.upsert_device(&dev).await.unwrap();
        (store, EventBus::new(16), dir)
    }

    async fn count(store: &StateStore) -> Value {
        store
            .get_device("counter_visits")
            .await
            .unwrap()
            .unwrap()
            .attributes["count"]
            .clone()
    }

    /// One past the largest count overflowed: a panic that took the glue
    /// manager — every switch, counter and group — down with it.
    #[tokio::test]
    async fn a_count_at_its_limit_stays_there() {
        let (store, bus, _dir) = counter(i64::MAX).await;
        handle_cmd(
            &store,
            &bus,
            "counter_visits",
            br#"{"command":"increment"}"#,
        )
        .await
        .unwrap();
        assert_eq!(count(&store).await, json!(i64::MAX));
    }

    /// A set without a whole number set the count to 0.
    #[tokio::test]
    async fn a_set_without_a_whole_number_changes_nothing() {
        let (store, bus, _dir) = counter(7).await;
        for bad in [
            r#"{"command":"set"}"#,
            r#"{"command":"set","value":"9"}"#,
            r#"{"command":"set","value":2.5}"#,
        ] {
            let e = handle_cmd(&store, &bus, "counter_visits", bad.as_bytes())
                .await
                .unwrap_err();
            assert_eq!(e.code, "bad_payload", "{bad}");
            assert_eq!(count(&store).await, json!(7), "{bad}");
        }
        handle_cmd(
            &store,
            &bus,
            "counter_visits",
            br#"{"command":"set","value":9}"#,
        )
        .await
        .unwrap();
        assert_eq!(count(&store).await, json!(9));
    }
}
