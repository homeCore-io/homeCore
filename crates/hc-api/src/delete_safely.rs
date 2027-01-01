//! A switch a plugin controls is turned off before it is deleted.
//!
//! A thermostat that switches a heater through a plug keeps the plug's id in
//! its own settings. Delete the plug while it is on and nothing can turn it
//! off again: the thermostat's commands are answered "no such device", and
//! the heater stays on.
//!
//! So when a person deletes a device, and a plugin's answer to
//! `device_references` (see [`crate::plugin_references`]) says it **sets**
//! the device's `on`, and the device is on, homeCore:
//!
//! 1. stops taking commands for the device from anyone else
//!    ([`Leaving`]), so whatever controls it cannot turn it straight back
//!    on between the off and the delete;
//! 2. sends `{"on": false}` the way any command goes;
//! 3. waits a short, bounded time for the device to report off, and a
//!    moment more for a command that was already on its way;
//! 4. deletes it. After that a command to it is a 404.
//!
//! When off cannot be confirmed the delete is refused (409,
//! `may_still_be_on`) unless the request says `may_stay_on`, which a person
//! is asked for in so many words. Nothing but `on` is ever commanded: never
//! a lock, a cover or a valve. All of it goes by the contract alone; no
//! plugin and no kind of device is known here by name.
//!
//! What this does not claim:
//! - A place that sets the device without saying what (`access: set`, no
//!   attribute or action: a thermostat with on and off payloads of its own)
//!   cannot be turned off by homeCore, which does not know how. Unless the
//!   device reports `on: false`, that is "may still be on" too.
//! - A place that sets another attribute or calls an action (a lock, a
//!   cover) is not an on/off switch: nothing is commanded, and the delete
//!   goes ahead as before.
//! - A plugin that could not be asked is not held against the delete, or
//!   a stopped plugin would make every delete need the second question.
//!   The answer and the question before it already name that plugin as
//!   not asked.
//! - A device nothing sets, or one that is off, is deleted at once as before.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hc_auth::Claims;
use hc_types::device::{DeviceChange, DeviceState};
use serde::Serialize;
use serde_json::{json, Value};

use crate::plugin_references::PluginReferences;
use crate::AppState;

/// How long the device has to report off after the command.
pub const CONFIRM_WITHIN: Duration = Duration::from_secs(5);
/// How long it must then stay off: time for a command that passed the
/// check just before [`Leaving`] shut to arrive and show.
const SETTLE: Duration = Duration::from_millis(400);
const POLL: Duration = Duration::from_millis(50);

/// The devices being deleted right now, which take no command but
/// homeCore's own off.
#[derive(Default)]
pub struct Leaving(Mutex<HashSet<String>>);

impl Leaving {
    pub fn has(&self, device_id: &str) -> bool {
        self.0.lock().unwrap().contains(device_id)
    }

    /// Shut the device to commands until what is returned is dropped.
    pub fn hold(self: &Arc<Self>, device_id: &str) -> Held {
        self.0.lock().unwrap().insert(device_id.to_string());
        Held {
            leaving: self.clone(),
            device_id: device_id.to_string(),
        }
    }
}

pub struct Held {
    leaving: Arc<Leaving>,
    device_id: String,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.leaving.0.lock().unwrap().remove(&self.device_id);
    }
}

/// Why a command was not sent: the device is on its way out.
#[derive(Debug)]
pub struct BeingDeleted(pub String);

impl std::fmt::Display for BeingDeleted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "device {} is being deleted and takes no more commands",
            self.0
        )
    }
}

impl std::error::Error for BeingDeleted {}

/// A place in a plugin's settings that controls the device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Control {
    pub plugin_id: String,
    #[serde(rename = "where")]
    pub place: String,
    /// Whether it says it sets `on`, which is all homeCore will command.
    pub sets_on: bool,
}

/// The places among `plugins`' answers that control `device_id`.
pub fn controls(plugins: &[PluginReferences], device_id: &str) -> Vec<Control> {
    plugins
        .iter()
        .flat_map(|p| {
            p.references
                .iter()
                .filter(|r| {
                    // Setting `on`, or setting it without saying what: a
                    // place that names another attribute or an action (a
                    // lock, a cover) is no on/off switch and is left alone.
                    r.device_id == device_id
                        && r.access.as_deref() == Some("set")
                        && (r.attribute.as_deref() == Some("on")
                            || (r.attribute.is_none() && r.action.is_none()))
                })
                .map(|r| Control {
                    plugin_id: p.plugin_id.clone(),
                    place: r.place.clone(),
                    sets_on: r.attribute.as_deref() == Some("on"),
                })
        })
        .collect()
}

/// What became of turning a device off before deleting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Off {
    /// Nothing controls it, or it is off already.
    NotNeeded,
    /// Sent, and the device reported off and stayed off.
    Confirmed,
    /// It may still be on, and why. `sent`: whether the off went out.
    Unconfirmed { reason: String, sent: bool },
}

impl Off {
    /// For the answer, the audit and the log. `None` when nothing was needed.
    pub fn json(&self) -> Option<Value> {
        match self {
            Off::NotNeeded => None,
            Off::Confirmed => Some(json!({ "sent": true, "confirmed": true })),
            Off::Unconfirmed { reason, sent } => {
                Some(json!({ "sent": sent, "confirmed": false, "reason": reason }))
            }
        }
    }
}

fn is_on(d: &DeviceState) -> Option<bool> {
    d.attributes.get("on").and_then(Value::as_bool)
}

/// Whether deleting `device` needs it turned off first. The caller takes
/// [`Leaving::hold`] before [`turn_off`] only when this says so, so an
/// ordinary delete shuts nothing and waits for nothing.
pub fn needed(device: &DeviceState, controls: &[Control]) -> bool {
    !controls.is_empty() && is_on(device) != Some(false)
}

/// Turn `device` off and see that it is off. Call with the device held
/// ([`Leaving::hold`]) and delete it before letting go.
pub async fn turn_off(
    s: &AppState,
    claims: &Claims,
    device: &DeviceState,
    controls: &[Control],
) -> Off {
    if !needed(device, controls) {
        return Off::NotNeeded;
    }
    let id = &device.device_id;
    let unconfirmed = |reason: String, sent: bool| Off::Unconfirmed { reason, sent };
    let by = controls
        .iter()
        .map(|c| hc_core::alerts::plugin_name(&c.plugin_id))
        .collect::<Vec<_>>()
        .join(", ");
    if !controls.iter().any(|c| c.sets_on) {
        return unconfirmed(
            format!(
                "{by} controls it in a way homeCore is not told, so homeCore cannot turn it off"
            ),
            false,
        );
    }
    let Some(true) = is_on(device) else {
        return unconfirmed(
            "it does not report whether it is on, so homeCore cannot tell".into(),
            false,
        );
    };
    if !device.available {
        return unconfirmed(
            "it is offline, so it cannot be turned off from here".into(),
            false,
        );
    }
    // Turning it off is commanding it: what a caller may not do directly is
    // not done for them on the way to a delete.
    let off = json!({ "on": false });
    let may = (claims.has_scope("devices:write") || claims.has_scope("devices:command"))
        && crate::device_action_roles::may_command(s, claims, id, &off)
            .await
            .is_ok();
    if !may {
        return unconfirmed(
            "you may delete it but not command it, so it was not turned off".into(),
            false,
        );
    }
    let change = DeviceChange::homecore("delete")
        .with_actor(Some(claims.uid.clone()), Some(claims.sub.clone()))
        .with_correlation_id(Some(uuid::Uuid::new_v4().to_string()));
    if let Err(e) = crate::handlers::publish_device_command_held(s, id, off, change).await {
        return unconfirmed(format!("the off command could not be sent ({e})"), false);
    }
    let reads = || async {
        match s.store.get_device(id).await {
            Ok(Some(d)) => is_on(&d),
            _ => None,
        }
    };
    let until = tokio::time::Instant::now() + CONFIRM_WITHIN;
    loop {
        if reads().await == Some(false) {
            break;
        }
        if tokio::time::Instant::now() >= until {
            return unconfirmed(
                format!(
                    "it was sent off and did not report off within {} s",
                    CONFIRM_WITHIN.as_secs()
                ),
                true,
            );
        }
        tokio::time::sleep(POLL).await;
    }
    tokio::time::sleep(SETTLE).await;
    if reads().await != Some(false) {
        return unconfirmed("it reported off and was then turned on again".into(), true);
    }
    Off::Confirmed
}

/// The 409 for a delete that would leave a controlled switch on: readable
/// as it is by a client that knows nothing of it (`error`), and with the
/// parts for one that asks the second question.
pub fn refusal(device: &DeviceState, controls: &[Control], off: &Off) -> Value {
    let Off::Unconfirmed { reason, sent } = off else {
        return json!({});
    };
    let name = device.effective_name();
    let places = controls
        .iter()
        .map(|c| {
            format!(
                "{} ({})",
                hc_core::alerts::plugin_name(&c.plugin_id),
                c.place
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    json!({
        "error": format!(
            "{name} ({}) was not deleted, because it may still be on: {places} controls it, and \
             {reason}. Once deleted, nothing in homeCore can turn it off. Turn it off first, or \
             delete it all the same by sending may_stay_on=true",
            device.device_id
        ),
        "code": "may_still_be_on",
        "device_id": device.device_id,
        "name": name,
        "controlled_by": controls,
        "reason": reason,
        "off_sent": sent,
    })
}

/// Log and audit what was done about turning `device` off for its delete.
pub async fn record(s: &AppState, claims: &Claims, device: &DeviceState, off: &Off, deleted: bool) {
    let Some(detail) = off.json() else { return };
    let (id, name) = (&device.device_id, device.effective_name());
    match off {
        Off::Confirmed => tracing::info!(
            device_id = %id,
            "Turned {name} ({id}) off before deleting it, as a plugin's settings say it switches \
             it; it reported off"
        ),
        Off::Unconfirmed { reason, .. } if deleted => tracing::warn!(
            device_id = %id,
            reason = %reason,
            "{name} ({id}) was deleted although it may still be on: {reason}. Whoever deleted it \
             was asked and said to go on. Nothing in homeCore can turn it off now; check it by hand"
        ),
        Off::Unconfirmed { reason, .. } => tracing::warn!(
            device_id = %id,
            reason = %reason,
            "{name} ({id}) was not deleted, because it may still be on: {reason}. It stays in \
             homeCore; turn it off and delete it again, or delete it with may_stay_on"
        ),
        Off::NotNeeded => {}
    }
    let mut e = crate::audit::entry_from_claims(claims, "device.turned_off_for_delete")
        .with_target("device", id.clone());
    let mut detail = detail;
    detail["deleted"] = json!(deleted);
    detail["name"] = json!(name);
    e.detail = detail;
    crate::audit::emit(s, e).await;
}
