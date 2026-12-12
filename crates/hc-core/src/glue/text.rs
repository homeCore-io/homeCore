//! Glue device: input text — stored string value.
//!
//! # Attributes
//!
//! ```json
//! { "value": "hello", "max_length": 255 }
//! ```
//!
//! # Commands
//!
//! ```json
//! { "command": "set", "value": "new text" }
//! { "command": "clear" }
//! ```

use super::apply_state_update;
use crate::core_mqtt::{CmdFailure, CmdOutcome};
use crate::EventBus;
use hc_state::StateStore;
use hc_types::device::extract_change_from_command_payload;
use serde_json::{json, Value};
use tracing::debug;

pub const TEXT_ID_PREFIX: &str = "text_";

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
    let max_length = dev
        .attributes
        .get("max_length")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

    let new_val = match cmd.as_str() {
        "set" => {
            let mut s = match value.get("value").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => return Err(CmdFailure::bad_payload("set needs a text value")),
            };
            // At most `max_length` characters. Cut at a byte count, a
            // character of more than one byte at the limit panicked, and
            // took the glue manager (every switch and counter) with it.
            if let Some((at, _)) = max_length.and_then(|max| s.char_indices().nth(max)) {
                s.truncate(at);
            }
            s
        }
        "clear" => String::new(),
        _ => {
            return Err(CmdFailure::bad_payload(format!("no command {cmd:?}")));
        }
    };

    if new_val == current {
        debug!(%device_id, "Text: unchanged");
        return Ok(());
    }

    apply_state_update(state, pub_bus, device_id, change, |attrs| {
        attrs.insert("value".into(), json!(new_val));
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::device::DeviceState;

    /// A text longer than its `max_length` was cut at a byte count: a
    /// character of more than one byte at the limit panicked, taking the
    /// glue manager (every switch, counter and group) down with it.
    #[tokio::test]
    async fn a_long_text_is_cut_at_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let mut dev = DeviceState::new("core.text_note", "Note", "core.glue");
        dev.attributes.insert("value".into(), json!(""));
        dev.attributes.insert("max_length".into(), json!(2));
        store.upsert_device(&dev).await.unwrap();
        handle_cmd(
            &store,
            &EventBus::new(16),
            "core.text_note",
            r#"{"command":"set","value":"aé!"}"#.as_bytes(),
        )
        .await
        .unwrap();
        let now = store.get_device("core.text_note").await.unwrap().unwrap();
        assert_eq!(now.attributes["value"], json!("aé"));
    }

    /// A set without a text value is refused, not taken as clearing it.
    #[tokio::test]
    async fn a_set_without_text_is_refused_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let mut dev = DeviceState::new("core.text_note", "Note", "core.glue");
        dev.attributes.insert("value".into(), json!("keep"));
        store.upsert_device(&dev).await.unwrap();
        for payload in [r#"{"command":"set","value":5}"#, r#"{"command":"set"}"#] {
            let err = handle_cmd(
                &store,
                &EventBus::new(16),
                "core.text_note",
                payload.as_bytes(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.code, "bad_payload", "{payload}");
        }
        let now = store.get_device("core.text_note").await.unwrap().unwrap();
        assert_eq!(now.attributes["value"], json!("keep"));
    }
}
