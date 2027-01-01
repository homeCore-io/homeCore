//! `plugin-sdk-rs` — Rust SDK for homeCore device plugins.
//!
//! Provides:
//! - [`PluginClient`] — connects to the broker, handles registration, typed
//!   publish/subscribe helpers, and a command callback loop.
//! - [`DevicePublisher`] — cloneable handle for publishing state from spawned tasks.
//! - [`ManagementHandle`] — enable heartbeat + remote config/log management.
//!
//! ## Re-exports — single dependency for plugins
//!
//! The [`types`] and [`logging`] modules re-export the surface plugins
//! need from `hc-types` and `hc-logging`. Plugins should consume these
//! through `plugin-sdk-rs` rather than depending on `hc-types` /
//! `hc-logging` directly — that keeps the SDK as the single
//! upstream-homeCore dep, with one SemVer to track and one Cargo.lock
//! conflict surface to manage. Component versioning plan, Phase C.
//!
//! Direct dependencies on `hc-types` / `hc-logging` from existing plugin
//! repos are still supported (additive change — nothing was renamed or
//! removed). New plugins should prefer the re-exports; existing ones
//! migrate as they're touched.

/// Typed authoring for a plugin's config descriptor. The vocabulary lives in
/// `hc-types` because core describes `homecore.toml` with the same builders and
/// checks it with the same [`missing_schema_coverage`](hc_types::config_descriptor::missing_schema_coverage)
/// rule; core cannot depend on this crate without a cycle. Re-exported
/// unchanged, so `plugin_sdk_rs::config_descriptor::*` keeps working and no
/// plugin source changes.
pub use hc_types::config_descriptor;

pub mod api_access;
pub mod config_file;
pub mod conformance;
pub mod device_actions;
pub mod mqtt_log_layer;
mod not_answering;
mod session;
mod stopping;
pub mod streaming;
mod sub_acks;
pub mod supervised;
mod telemetry;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod ui;
mod unsent;
pub mod upload;

/// Re-exports of the `hc-types` surface plugins use directly. Plugins
/// should `use plugin_sdk_rs::types::X;` rather than depending on
/// `hc-types` directly. Keeps the SDK as the single upstream-homeCore
/// dep. The whole `hc_types::schema` module is re-exported so plugins
/// can grow new uses (e.g. `schema::Range`) without an SDK PR per item.
pub mod types {
    pub use hc_types::device::{with_command_change_metadata, DeviceChange};
    pub use hc_types::plugin_capabilities::{
        Action, Capabilities, Concurrency, ItemOp, RequiresRole,
    };
    // Needed to construct anything for `PluginClient::notices()`. Without this
    // a plugin would have to depend on hc-types directly, which is exactly what
    // this module exists to avoid — and 0.3.7 shipped the handle without it,
    // making the feature uncallable.
    pub use hc_types::schema;
    // Which attributes are temperatures, and the °C helpers.
    pub use hc_types::schema::{
        AttributeKind, AttributeSchema, BoolStates, DeviceSchema, StateLabel,
    };
    pub use hc_types::temperature;
    pub use hc_types::{NoticeLevel, PluginNotice};
    // Alerts about a plugin's devices (and itself): declared on the manifest
    // with `ManagementHandle::with_alert_kinds`, published with
    // `DevicePublisher::set_alerts`.
    pub use hc_types::alert::{AlertAction, AlertActionTarget, PluginAlert, PluginAlertKind};
    pub use hc_types::event::AlertSeverity;
    // A plugin's own screens, declared with `ManagementHandle::with_ui`.
    pub use hc_types::plugin_ui::{PluginUi, UiSlot, HOST_API};
}

pub use hc_types::location::HouseLocation;

// The house's coordinates, from core's retained `homecore/system/location`.
// Set by the event loop when the message arrives, a few ms after connect.
static HOUSE_LOCATION: Mutex<Option<HouseLocation>> = Mutex::new(None);

fn set_house_location(here: HouseLocation) {
    if let Ok(mut g) = HOUSE_LOCATION.lock() {
        *g = Some(here);
    }
}

/// Where the house is, as homeCore said (its `[location]`), once the
/// retained message has arrived. `None` before then, or from a homeCore
/// too old to say.
pub fn house_location() -> Option<HouseLocation> {
    HOUSE_LOCATION.lock().ok().and_then(|g| *g)
}

/// [`house_location`], waiting up to `timeout` for it to arrive. Call it
/// after `run_managed` has started: the event loop reads the message.
pub async fn wait_house_location(timeout: Duration) -> Option<HouseLocation> {
    let until = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(here) = house_location() {
            return Some(here);
        }
        if tokio::time::Instant::now() >= until {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Log rotation, compression, retention, and the plugin's tracing setup.
/// Also re-exports the `hc-logging` items plugins use directly.
pub mod logging;

use anyhow::{Context, Result};
use hc_types::device::{change_from_command_payload, with_state_change_metadata, DeviceChange};
use hc_types::PluginNotice;
use rumqttc::{AsyncClient, EventLoop, MqttOptions, Packet, QoS};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, error, info, warn};

pub use api_access::{ApiAccess, Caller};
pub use hc_types::device::{command_fields, command_id, COMMAND_METADATA_KEYS};
pub use hc_types::device_id::local_id;
pub use not_answering::NotAnswering;
pub use session::{command_of, Manifest, MqttDriver, Session};
pub use stopping::{StopFuture, StopHandler};
pub use streaming::{StreamContext, StreamingAction};
pub use supervised::SUPERVISED_ENV;
pub use telemetry::{instance_id, CommandResult, DroppedCommands, PluginDiagnostics};

/// Shared tracker of MQTT topics this plugin has subscribed to.
/// On reconnect (ConnAck), all tracked topics are re-subscribed.
type SubscriptionTracker = Arc<Mutex<HashSet<String>>>;

/// No-op state callback used when the plugin doesn't need to observe other
/// devices (most plugins). Passed to `run_inner` from `run` / `run_managed`.
fn noop_state_cb(_device_id: String, _state: Value, _retained: bool) {}

/// Another device's state, as `on_state` is given it: `None` for an empty
/// payload, which is a retained state cleared because the device is gone —
/// nothing to pass on, and not a malformed report.
fn state_payload(payload: &[u8]) -> serde_json::Result<Option<Value>> {
    if payload.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(payload).map(Some)
}

/// Inner state of the device tracker. Holds the set of device_ids this
/// plugin has registered with homeCore plus an optional path to mirror
/// the set onto disk so it survives plugin restarts.
///
/// Persistence is opt-in via [`PluginClient::with_device_persistence`]
/// or [`DevicePublisher::enable_persistence`]. When enabled, every
/// register/unregister mutation is followed by a synchronous JSON
/// write — fine for the typical scale (dozens to a few hundred
/// devices) and avoids any reconnect/restart races.
#[derive(Default)]
pub(crate) struct DeviceTrackerInner {
    set: HashSet<String>,
    persist_path: Option<std::path::PathBuf>,
    /// Tells the heartbeat task when the set changes, and when the plugin
    /// is stopping.
    pub(crate) watch: Arc<DeviceSetWatch>,
}

/// After the set of registered devices changes, a heartbeat goes out this
/// long after the last change of a burst, so homeCore's count of the plugin's
/// devices does not wait for the next regular beat. The same two numbers in
/// the Python, Node.js and .NET SDKs.
pub(crate) const DEVICE_CHANGE_QUIET: Duration = Duration::from_secs(2);

/// And no later than this after the first change of a burst, however long
/// the changes keep coming.
pub(crate) const DEVICE_CHANGE_MAX_WAIT: Duration = Duration::from_secs(5);

/// What the device tracker and the stop path share with the heartbeat task.
#[derive(Default)]
pub(crate) struct DeviceSetWatch {
    /// A device joined or left the set.
    changed: tokio::sync::Notify,
    /// The plugin is stopping: no heartbeat from here on.
    stopping: std::sync::atomic::AtomicBool,
    /// Held by the heartbeat task while it queues a beat, so a beat is
    /// either queued ahead of the goodbye or not sent at all.
    sending: tokio::sync::Mutex<()>,
    /// Makes the plugin's last heartbeat, the one that says it is stopping.
    /// Set once heartbeats are on; a plugin that sends none has none to end.
    last_beat: Mutex<Option<LastBeat>>,
}

/// The topic and payload of a stopping plugin's last heartbeat, or why it
/// could not be made. `None` when the client it was for is gone.
type LastBeat = Box<dyn Fn() -> Option<Result<(String, Vec<u8>)>> + Send + Sync>;

impl std::fmt::Debug for DeviceSetWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceSetWatch")
            .field("stopping", &self.stopping)
            .finish_non_exhaustive()
    }
}

impl DeviceSetWatch {
    /// Called first thing when the plugin is asked to stop.
    pub(crate) async fn stop(&self, plugin_id: &str) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // A beat being queued right now goes first. One that cannot be
        // queued (the client's queue is full, with no connection to empty
        // it) is not waited for: the goodbye queues behind it anyway.
        if tokio::time::timeout(Duration::from_millis(100), self.sending.lock())
            .await
            .is_err()
        {
            debug!(
                plugin_id = %plugin_id,
                "Plugin {plugin_id} is stopping while a heartbeat waits for room in the client's queue; not waiting for it, the goodbye is queued behind it"
            );
        }
        // Ends the heartbeat task if it is waiting.
        self.changed.notify_one();
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The stopping plugin's last heartbeat (`"stopping": true`), for the
    /// goodbye to send just before the plugin's `offline`. `None` when the
    /// plugin sends no heartbeats.
    pub(crate) fn stopping_beat(&self) -> Option<Result<(String, Vec<u8>)>> {
        self.last_beat
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|make| make())
    }
}

/// Insert `plugin_id` into a device-snapshot filename so two plugins sharing a
/// config directory cannot share a snapshot:
/// `.published-device-ids.json` → `.published-device-ids.plugin.hue.json`.
///
/// Idempotent: a path that already carries this plugin's id is returned
/// unchanged, so repeated calls cannot keep extending the name.
fn scoped_device_snapshot_path(path: &std::path::Path, plugin_id: &str) -> std::path::PathBuf {
    // Plugin ids contain dots ("plugin.hue"), and so does the base filename, so
    // work with the full file name rather than Path::file_stem/extension —
    // otherwise "plugin.hue" would be mistaken for an extension.
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return path.to_path_buf();
    };
    let scoped = match name.strip_suffix(".json") {
        Some(base) if base.ends_with(plugin_id) => name.to_string(),
        Some(base) => format!("{base}.{plugin_id}.json"),
        None => format!("{name}.{plugin_id}"),
    };
    path.with_file_name(scoped)
}

/// A file a plugin keeps for itself beside its config (a cache, remembered
/// state), for this copy of it. The first copy (`plugin_id == package`) keeps
/// the name as it is; another copy of the package (`plugin.zwave-2`), whose
/// config sits in the same folder, gets its own:
/// `.zwave-code-names.json` → `.zwave-code-names.zwave-2.json`.
///
/// `package` is the plugin's own id as published (`"plugin.zwave"`).
pub fn instance_file(path: &std::path::Path, plugin_id: &str, package: &str) -> std::path::PathBuf {
    if plugin_id == package || plugin_id.is_empty() {
        return path.to_path_buf();
    }
    let instance = hc_types::device_id::instance_of(plugin_id);
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return path.to_path_buf();
    };
    let scoped = match name.rsplit_once('.') {
        // `.zwave-code-names.json`: before the extension.
        Some((base, ext)) if !base.is_empty() => format!("{base}.{instance}.{ext}"),
        // `.roku-files`, `backups`: after the name.
        _ => format!("{name}.{instance}"),
    };
    path.with_file_name(scoped)
}

impl DeviceTrackerInner {
    fn enable_persistence(&mut self, path: std::path::PathBuf) {
        // This snapshot is the only record of devices registered in *earlier*
        // runs, so it is what lets `reconcile_devices` retire a device that has
        // since been dropped from config.  If it fails to load we silently lose
        // that ability and the device lingers in homeCore forever, still
        // accepting commands nothing will execute — so never fail quietly here.
        match std::fs::read_to_string(&path) {
            Ok(body) => match serde_json::from_str::<Vec<String>>(&body) {
                Ok(ids) => {
                    // An id that isn't `<instance>.<local id>` has no topics
                    // and can't be one of this plugin's devices (homeCore
                    // before 0.3 wrote such ids): named, dropped and the file
                    // written again without it, so it is said once.
                    let (ids, foreign): (Vec<String>, Vec<String>) = ids
                        .into_iter()
                        .partition(|id| hc_types::device_id::split(id).is_some());
                    debug!(
                        path = %path.display(),
                        count = ids.len(),
                        "Loaded published-device snapshot"
                    );
                    if !ids.is_empty() {
                        self.watch.changed.notify_one();
                    }
                    self.set.extend(ids);
                    if !foreign.is_empty() {
                        warn!(
                            path = %path.display(), ids = ?foreign,
                            "Dropping {} ids without an instance (written by homeCore before 0.3) from the plugin's \
                             list of published devices {}: {}. They have no topics, so they cannot be checked \
                             against the plugin's devices; the file is written again without them",
                            foreign.len(),
                            path.display(),
                            foreign.join(", ")
                        );
                        self.persist_path = Some(path);
                        self.save();
                        return;
                    }
                }
                Err(e) => warn!(
                    path = %path.display(), error = %e,
                    "The plugin's list of published devices {} is not valid JSON ({e}), so devices \
                     registered in earlier runs that are gone now are not removed from homeCore. \
                     Remove such devices in homeCore by hand; the list is written again as devices register",
                    path.display()
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!(path = %path.display(), "No published-device snapshot yet — first run");
            }
            Err(e) => warn!(
                path = %path.display(), error = %e,
                "Could not read the plugin's list of published devices {} ({e}), so devices \
                 registered in earlier runs that are gone now are not removed from homeCore. \
                 Remove such devices in homeCore by hand",
                path.display()
            ),
        }
        self.persist_path = Some(path);
    }

    fn insert(&mut self, id: &str) {
        if self.set.insert(id.to_string()) {
            self.save();
            self.watch.changed.notify_one();
        }
    }

    fn remove(&mut self, id: &str) {
        if self.set.remove(id) {
            self.save();
            self.watch.changed.notify_one();
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.set.len()
    }

    fn snapshot(&self) -> HashSet<String> {
        self.set.clone()
    }

    fn save(&self) {
        let Some(p) = &self.persist_path else { return };
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut sorted: Vec<&String> = self.set.iter().collect();
        sorted.sort();
        if let Ok(body) = serde_json::to_vec_pretty(&sorted) {
            if let Err(e) = std::fs::write(p, body) {
                warn!(
                    path = %p.display(),
                    error = %e,
                    "Could not save the plugin's list of published devices to {}: {e}. After a restart, \
                     devices that went away meanwhile may not be removed from homeCore",
                    p.display()
                );
            }
        }
    }
}

/// Shared tracker of device IDs this plugin has registered with homeCore.
/// Shared between `PluginClient` and `DevicePublisher` so registrations
/// from spawned tasks are reflected in the heartbeat's `device_count`
/// and in `reconcile_devices`.
type DeviceTracker = Arc<Mutex<DeviceTrackerInner>>;

/// Shared set of notices this plugin is currently reporting about itself.
/// Cloned into the heartbeat task and into every [`PluginNotices`] handle, so
/// a condition detected deep in a spawned task reaches core on the next beat.
type NoticeTracker = Arc<Mutex<Vec<PluginNotice>>>;

/// The alerts last published, by topic, so a reconnect can say them again:
/// core's broker forgets retained messages when it restarts, and an alert the
/// plugin set an hour ago must not vanish because core did.
type AlertTracker = Arc<Mutex<std::collections::BTreeMap<String, Vec<u8>>>>;

/// Handle for reporting what is wrong with this plugin.
///
/// A plugin that starts cleanly but cannot do its job is the case this exists
/// for — a receiver bound to an address nothing can reach, a credential that
/// is absent, a gateway that has never once answered. Logging it is not enough:
/// the operator is looking at the plugin page, where the plugin reads `active`.
///
/// The notices you hold are **current state**, republished in full on every
/// heartbeat. Core replaces its copy each time, so:
///
/// - raise a notice when you detect the condition,
/// - clear it when it resolves,
/// - and never worry about a stale one lingering — if you stop reporting it,
///   it disappears from the UI on the next beat.
///
/// Obtain one with [`PluginClient::notices`] *before* calling `run()`, since
/// `run()` consumes the client. The handle is `Clone` and cheap to move into
/// tasks.
///
/// ```rust,ignore
/// let notices = client.notices();
/// if bind_is_loopback && cfg.gateway_ip.is_none() {
///     notices.raise(
///         PluginNotice::warning(
///             "receiver_unreachable",
///             "The receiver is bound to loopback, so uploads from a gateway \
///              elsewhere on the network are dropped before they arrive.",
///         )
///         .with_remedy(r#"Set [ecowitt].bind_addr = "0.0.0.0"."#),
///     );
/// } else {
///     notices.clear("receiver_unreachable");
/// }
/// ```
#[derive(Clone)]
pub struct PluginNotices {
    inner: NoticeTracker,
    /// Wakes the heartbeat task when the set changes, so a raised or cleared
    /// notice reaches core within a second instead of at the next interval.
    wake: Arc<tokio::sync::Notify>,
}

/// The notices the SDK raises and clears itself.
const SDK_NOTICES: [&str; 3] = [
    telemetry::NOTICE_REPLACED,
    telemetry::NOTICE_LOGIN_REFUSED,
    telemetry::NOTICE_SUBSCRIPTION_REFUSED,
];

impl PluginNotices {
    /// Create a detached handle for use in unit tests.
    ///
    /// Notices raised on it are held in memory and never reach a heartbeat,
    /// which is what a test wants: constructing whatever owns the handle
    /// should not require a broker. Deliberately a named constructor rather
    /// than a `Default` impl, so a detached handle cannot be created by
    /// accident somewhere that expected notices to actually be delivered.
    pub fn test_instance() -> Self {
        Self {
            inner: NoticeTracker::default(),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn changed(&self) {
        self.wake.notify_one();
    }

    /// Raise a notice, replacing any existing one with the same `code`.
    ///
    /// Keying on `code` is what makes this safe to call from a polling loop:
    /// re-raising the same condition every 30 seconds updates in place instead
    /// of accumulating duplicates, and re-raising it unchanged does not send
    /// an extra heartbeat.
    pub fn raise(&self, notice: PluginNotice) {
        let changed = {
            let mut set = self.inner.lock().unwrap();
            match set.iter_mut().find(|n| n.code == notice.code) {
                Some(existing) if *existing == notice => false,
                Some(existing) => {
                    *existing = notice;
                    true
                }
                None => {
                    set.push(notice);
                    true
                }
            }
        };
        if changed {
            self.changed();
        }
    }

    /// Clear the notice with this `code`, if present. Idempotent — clearing a
    /// condition that was never raised is a no-op, so callers can clear
    /// unconditionally on the healthy branch.
    pub fn clear(&self, code: &str) {
        let changed = {
            let mut set = self.inner.lock().unwrap();
            let before = set.len();
            set.retain(|n| n.code != code);
            set.len() != before
        };
        if changed {
            self.changed();
        }
    }

    /// Replace the entire set. For plugins that recompute every condition in
    /// one pass and would rather state the result than diff it.
    ///
    /// The notices the SDK raises about the connection itself (a refused
    /// login or subscription, the connection taken over) are kept unless
    /// `notices` has its own of that code: the plugin doesn't know them, and
    /// the SDK raises some only when the broker next answers.
    pub fn set(&self, mut notices: Vec<PluginNotice>) {
        let changed = {
            let mut set = self.inner.lock().unwrap();
            for kept in set
                .iter()
                .filter(|n| SDK_NOTICES.contains(&n.code.as_str()))
            {
                if !notices.iter().any(|n| n.code == kept.code) {
                    notices.push(kept.clone());
                }
            }
            let changed = *set != notices;
            *set = notices;
            changed
        };
        if changed {
            self.changed();
        }
    }

    /// Drop every notice the plugin raised (the SDK's own about the
    /// connection stay; see [`set`](Self::set)).
    pub fn clear_all(&self) {
        self.set(Vec::new());
    }

    /// Snapshot of what would be sent on the next heartbeat.
    pub fn current(&self) -> Vec<PluginNotice> {
        self.inner.lock().unwrap().clone()
    }
}

/// Outcome of [`DevicePublisher::reconcile_devices`].
#[derive(Debug, Default)]
pub struct ReconcileReport {
    /// Device IDs that were registered before this reconcile but are
    /// not in the supplied `live` set, so were unregistered.
    pub stale_unregistered: Vec<String>,
    /// Device IDs that were in the `live` set but had not been
    /// registered. Usually empty — non-empty means the caller passed
    /// a live set that includes devices it never registered with the
    /// SDK. Logged for diagnostic value, no action taken.
    pub unknown_in_live: Vec<String>,
}

/// A cloneable handle for publishing device state from outside the `run()` loop.
///
/// Obtained via [`PluginClient::device_publisher`] before calling `run()`.
#[derive(Clone)]
pub struct DevicePublisher {
    client: AsyncClient,
    plugin_id: String,
    subscriptions: SubscriptionTracker,
    devices: DeviceTracker,
    alerts: AlertTracker,
    telemetry: Arc<telemetry::Telemetry>,
}

pub fn change_from_command(command_payload: &Value, fallback_source: &str) -> DeviceChange {
    change_from_command_payload(command_payload, fallback_source)
}

/// `patch` with the command's own id (`_hc.command_id`) added, so core
/// confirms exactly that command with this state.
fn with_command_id(patch: &Value, command_payload: &Value) -> Value {
    let mut patch = patch.clone();
    if let (Some(id), Some(obj)) = (command_id(command_payload), patch.as_object_mut()) {
        let hc = obj
            .entry("_hc")
            .or_insert_with(|| Value::Object(Default::default()));
        if let Some(hc) = hc.as_object_mut() {
            hc.insert(
                hc_types::device::COMMAND_ID.to_string(),
                Value::String(id.to_string()),
            );
        }
    }
    patch
}

impl DevicePublisher {
    /// Return the plugin ID this publisher was created with.
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// The device id for one of this plugin's devices: its instance and the
    /// local id (`abc` → `hue.abc`). Build the local id with [`local_id`]
    /// from the device's permanent upstream identity. An error for a local
    /// id outside `a-z 0-9 _ -` or longer than 64.
    pub fn device_id(&self, local: &str) -> Result<String> {
        device_id_of(self.plugin_id(), local)
    }

    async fn clear_retained_topic(&self, topic: &str) -> Result<()> {
        self.client
            .publish(topic, QoS::AtLeastOnce, true, Vec::<u8>::new())
            .await
            .with_context(|| format!("clear retained topic failed: {topic}"))
    }

    // ── Full state publishing ────────────────────────────────────────────

    /// Publish a full device state to `homecore/devices/<instance>/<local>/state` (retained).
    pub async fn publish_state(&self, device_id: &str, state: &Value) -> Result<()> {
        self.publish_state_with_change(device_id, state, None).await
    }

    /// Publish a full device state with explicit provenance metadata.
    pub async fn publish_state_with_change(
        &self,
        device_id: &str,
        state: &Value,
        change: Option<&DeviceChange>,
    ) -> Result<()> {
        let topic = device_topic(device_id, "state")?;
        let payload = match change {
            Some(change) => serde_json::to_vec(&with_state_change_metadata(state.clone(), change))?,
            None => serde_json::to_vec(state)?,
        };
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
            .context("publish_state failed")
    }

    /// Publish a full device state caused by an inbound homeCore command.
    pub async fn publish_state_for_command(
        &self,
        device_id: &str,
        state: &Value,
        command_payload: &Value,
        fallback_source: &str,
    ) -> Result<()> {
        let change = change_from_command(command_payload, fallback_source);
        self.publish_state_with_change(device_id, state, Some(&change))
            .await
    }

    // ── Partial state publishing ─────────────────────────────────────────

    /// Publish a partial state update (not retained): only the keys given; a
    /// null is kept as a null. To remove keys, send [`removal_patch`].
    pub async fn publish_state_partial(&self, device_id: &str, patch: &Value) -> Result<()> {
        self.publish_state_partial_with_change(device_id, patch, None)
            .await
    }

    /// Publish a partial state update with explicit provenance metadata.
    pub async fn publish_state_partial_with_change(
        &self,
        device_id: &str,
        patch: &Value,
        change: Option<&DeviceChange>,
    ) -> Result<()> {
        let topic = device_topic(device_id, "state/partial")?;
        let payload = match change {
            Some(change) => serde_json::to_vec(&with_state_change_metadata(patch.clone(), change))?,
            None => serde_json::to_vec(patch)?,
        };
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, false, payload)
            .await
            .context("publish_state_partial failed")
    }

    /// Publish a partial state update caused by an inbound homeCore command.
    pub async fn publish_state_partial_for_command(
        &self,
        device_id: &str,
        patch: &Value,
        command_payload: &Value,
        fallback_source: &str,
    ) -> Result<()> {
        let change = change_from_command(command_payload, fallback_source);
        let patch = with_command_id(patch, command_payload);
        self.publish_state_partial_with_change(device_id, &patch, Some(&change))
            .await
    }

    // ── Availability ─────────────────────────────────────────────────────

    /// Publish `"online"` or `"offline"` to the device's availability topic (retained).
    pub async fn set_available(&self, device_id: &str, available: bool) -> Result<()> {
        let topic = device_topic(device_id, "availability")?;
        let payload = if available { "online" } else { "offline" };
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload.as_bytes())
            .await
            .context("set_available failed")
    }

    // ── Alerts ───────────────────────────────────────────────────────────

    /// Say which of the plugin's alerts are true of a device now — the whole
    /// list; an empty one clears them. Each names a kind declared with
    /// [`ManagementHandle::with_alert_kinds`]; homeCore decides whether it is
    /// shown and where it is sent.
    ///
    /// Retained, and said again on every reconnect, so set it when something
    /// changes, not on a timer.
    pub async fn set_alerts(
        &self,
        device_id: &str,
        alerts: &[hc_types::alert::PluginAlert],
    ) -> Result<()> {
        self.publish_alerts(device_topic(device_id, "alerts")?, alerts)
            .await
    }

    /// The same for the plugin's alerts about itself — a login that expired,
    /// a bridge that needs its button pressed.
    pub async fn set_plugin_alerts(&self, alerts: &[hc_types::alert::PluginAlert]) -> Result<()> {
        self.publish_alerts(
            format!("homecore/plugins/{}/alerts", self.plugin_id),
            alerts,
        )
        .await
    }

    async fn publish_alerts(
        &self,
        topic: String,
        alerts: &[hc_types::alert::PluginAlert],
    ) -> Result<()> {
        let payload = serde_json::to_vec(alerts)?;
        // Checked before it is held: held alerts are sent again on every
        // reconnect.
        check_fits(&topic, payload.len())?;
        {
            let mut held = self.alerts.lock().unwrap();
            if alerts.is_empty() {
                held.remove(&topic);
            } else {
                held.insert(topic.clone(), payload.clone());
            }
        }
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
            .context("set_alerts failed")
    }

    /// Alias for [`set_available`] — matches the naming used by most plugins.
    pub async fn publish_availability(&self, device_id: &str, online: bool) -> Result<()> {
        self.set_available(device_id, online).await
    }

    // ── Schema ───────────────────────────────────────────────────────────

    /// Publish a device capability schema (retained) so homeCore stores it and
    /// API clients can retrieve it via `GET /api/v1/devices/{id}/schema`.
    pub async fn register_device_schema(
        &self,
        device_id: &str,
        schema: &hc_types::DeviceSchema,
    ) -> Result<()> {
        let topic = device_topic(device_id, "schema")?;
        let payload = serde_json::to_vec(schema).context("serialising device schema")?;
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
            .context("register_device_schema failed")
    }

    /// Publish a device capability schema built as JSON.
    ///
    /// The route for a schema carrying **action declarations** — see
    /// [`device_actions::with_actions`](crate::device_actions::with_actions).
    /// Deliberately separate from [`Self::register_device_schema`]: the typed
    /// `DeviceSchema` this SDK compiles against is whatever `hc-types` on
    /// `main` says it is, so a plugin declaring actions would otherwise wait on
    /// a core release, an SDK repin and a plugin repin before it could say
    /// anything new. The `Value` costs compile-time checking of the shape,
    /// which the builders give back.
    pub async fn register_device_schema_json(&self, device_id: &str, schema: &Value) -> Result<()> {
        let topic = device_topic(device_id, "schema")?;
        let payload = serde_json::to_vec(schema).context("serialising device schema")?;
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
            .context("register_device_schema_json failed")
    }

    // ── Unregister ───────────────────────────────────────────────────────

    /// Retire a device from homeCore by clearing retained topics and publishing
    /// a plugin-scoped unregister command.
    ///
    /// Its alerts go too: cleared first, while core still knows the device and
    /// can end them, and no longer held, so a reconnect does not say them
    /// again for a device that is gone. So does its command subscription: no
    /// longer tracked, so a reconnect does not subscribe a retired device's
    /// `cmd` topic again, and unsubscribed — an unsubscribe the client can't
    /// send is an error, once the device is otherwise retired.
    pub async fn unregister_device(&self, plugin_id: &str, device_id: &str) -> Result<()> {
        let alerts_topic = device_topic(device_id, "alerts")?;
        self.alerts.lock().unwrap().remove(&alerts_topic);
        self.clear_retained_topic(&alerts_topic).await?;
        for kind in ["state", "availability", "schema"] {
            self.clear_retained_topic(&device_topic(device_id, kind)?)
                .await?;
        }
        self.client
            .publish(
                format!("homecore/plugins/{plugin_id}/unregister"),
                QoS::AtLeastOnce,
                false,
                serde_json::to_vec(&serde_json::json!({ "device_id": device_id }))?,
            )
            .await
            .context("unregister_device failed")?;
        self.devices.lock().unwrap().remove(device_id);
        let cmd_topic = device_topic(device_id, "cmd")?;
        self.telemetry.forget_subscription(&cmd_topic);
        let was_subscribed = self.subscriptions.lock().unwrap().remove(&cmd_topic);
        if was_subscribed {
            unsubscribe_topics(&self.client, &[&cmd_topic])
                .await
                .with_context(|| {
                    format!("{device_id} is retired, but its command topic is still subscribed")
                })?;
        }
        Ok(())
    }

    // ── Command results and self-reporting ───────────────────────────────

    /// Say how a command went: publishes `result` to
    /// `homecore/devices/<instance>/<local>/cmd/result` (QoS 1, not retained).
    ///
    /// Optional. Core counts a command confirmed when the device reports the
    /// attributes it set, or a state carrying its correlation id, in time
    /// (5 s, longer while your plugin has others waiting); this is for the
    /// cases state cannot show — a command
    /// that failed (core then reports the failure, with your message, on the
    /// rule run that sent it), or one that succeeded without changing
    /// anything. Publish it once per command, after acting on it.
    pub async fn publish_command_result(
        &self,
        device_id: &str,
        result: &CommandResult,
    ) -> Result<()> {
        let topic = device_topic(device_id, "cmd/result")?;
        let bytes = serde_json::to_vec(result).context("serialise command result")?;
        // A result with a very long message: refused here, not sent to cost
        // the connection.
        check_fits(&topic, bytes.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, false, bytes)
            .await
            .with_context(|| format!("publish {topic} failed"))
    }

    /// A command for `device_id` was not taken because the plugin's own
    /// queue was full: publish `cmd/result` failed, code `busy`, saying
    /// "<plugin_name> was too busy to take this command", so the rule run or
    /// person that sent it learns now instead of waiting for a confirmation
    /// that never comes.
    ///
    /// Made to be called from the command callback, alongside
    /// [`DroppedCommands::record`]: it does not wait. The callback runs
    /// inside the client's event loop, and a publish waits on the request
    /// queue only that loop drains, so the publish goes out on a task of its
    /// own.
    ///
    /// `command_id` is the dropped command's own id ([`command_id`] of its
    /// payload): the answer then settles that command and no other.
    pub fn report_busy(&self, device_id: &str, plugin_name: &str, command_id: Option<&str>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let publisher = self.clone();
        let device_id = device_id.to_string();
        let mut result = CommandResult::failed(
            "busy",
            format!("{plugin_name} was too busy to take this command"),
        );
        result.command_id = command_id.map(str::to_string);
        rt.spawn(async move {
            if let Err(e) = publisher.publish_command_result(&device_id, &result).await {
                warn!(device_id, error = %e, "Could not tell homeCore that a command to {device_id} was dropped because the plugin was busy: {e}. homeCore shows it as not confirmed when its wait ends");
            }
        });
    }

    /// Counter for commands received but not acted on. See [`DroppedCommands`].
    pub fn dropped_commands(&self) -> DroppedCommands {
        DroppedCommands {
            plugin_id: self.plugin_id.clone(),
            telemetry: Arc::clone(&self.telemetry),
        }
    }

    /// The `diagnostics` object every heartbeat carries. See [`PluginDiagnostics`].
    pub fn diagnostics(&self) -> PluginDiagnostics {
        PluginDiagnostics {
            telemetry: Arc::clone(&self.telemetry),
        }
    }

    // ── Plugin status ────────────────────────────────────────────────────

    /// Publish plugin status (`"active"`, `"degraded"`, `"offline"`) to
    /// `homecore/plugins/{id}/status` (retained).
    pub async fn publish_plugin_status(&self, status: &str) -> Result<()> {
        let topic = format!("homecore/plugins/{}/status", self.plugin_id);
        check_fits(&topic, status.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, status.as_bytes())
            .await
            .context("publish_plugin_status failed")
    }

    // ── Events ───────────────────────────────────────────────────────────

    /// Publish a structured event to `homecore/events/{event_type}`.
    pub async fn publish_event(&self, event_type: &str, payload: &Value) -> Result<()> {
        let topic = format!("homecore/events/{event_type}");
        let bytes = serde_json::to_vec(payload)?;
        check_fits(&topic, bytes.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, false, bytes)
            .await
            .context("publish_event failed")
    }

    // ── Dynamic registration (for plugins that discover devices at runtime) ─

    /// Register a device with all optional fields via the publisher.
    ///
    /// This mirrors [`PluginClient::register_device_full`] but can be called
    /// from spawned tasks that only hold a `DevicePublisher` handle (after the
    /// `PluginClient` has been consumed by `run_managed`).
    pub async fn register_device_full(
        &self,
        device_id: &str,
        name: &str,
        device_type: Option<&str>,
        area: Option<&str>,
        capabilities: Option<Value>,
    ) -> Result<()> {
        self.register_device_detailed(device_id, name, device_type, area, capabilities, None)
            .await
    }

    /// Register a device, including what the hardware actually is and what it
    /// sits behind. See [`PluginClient::register_device_detailed`].
    ///
    /// `device_id` must be `<instance>.<local id>` in this plugin's instance
    /// (build it with [`Self::device_id`]); any other id is refused with an
    /// error naming it, logged here too, and nothing is sent.
    pub async fn register_device_detailed(
        &self,
        device_id: &str,
        name: &str,
        device_type: Option<&str>,
        area: Option<&str>,
        capabilities: Option<Value>,
        hardware: Option<&DeviceHardware>,
    ) -> Result<()> {
        check_registrable(&self.plugin_id, device_id)?;
        let topic = format!("homecore/plugins/{}/register", self.plugin_id);
        let mut payload = serde_json::json!({
            "device_id": device_id,
            "plugin_id": self.plugin_id,
            "name": name,
        });
        if let Some(dt) = device_type {
            payload["device_type"] = Value::String(dt.to_string());
        }
        if let Some(a) = area {
            payload["area"] = Value::String(a.to_string());
        }
        if let Some(c) = capabilities {
            payload["capabilities"] = c;
        }
        if let Some(hw) = hardware {
            for (key, value) in [
                ("manufacturer", &hw.manufacturer),
                ("model", &hw.model),
                ("sw_version", &hw.sw_version),
                ("parent_device_id", &hw.parent_device_id),
            ] {
                if let Some(v) = value.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    payload[key] = Value::String(v.to_string());
                }
            }
        }
        let bytes = serde_json::to_vec(&payload)?;
        check_fits(&topic, bytes.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, false, bytes)
            .await
            .context("DevicePublisher::register_device_full failed")?;
        self.devices.lock().unwrap().insert(device_id);
        Ok(())
    }

    /// Enable cross-restart persistence for the device tracker.
    ///
    /// Loads any previously-saved device IDs from `path` into the
    /// in-memory tracker, then mirrors every register/unregister
    /// mutation back to disk. Combined with [`Self::reconcile_devices`]
    /// this gives plugins a "set what's live this cycle, SDK cleans
    /// up everything else" workflow that survives plugin restarts.
    ///
    /// Idempotent — call once at startup, before the first
    /// `register_device_full` of the session. Multiple calls re-load
    /// from the same path which is harmless but pointless.
    ///
    /// Path is typically `<config_dir>/.published-device-ids.json`. As with
    /// [`PluginClient::with_device_persistence`], the plugin id is inserted
    /// into the filename so plugins sharing a config directory cannot share a
    /// snapshot and unregister each other's devices.
    pub fn enable_persistence(&self, path: std::path::PathBuf) {
        let scoped = scoped_device_snapshot_path(&path, &self.plugin_id);
        self.devices.lock().unwrap().enable_persistence(scoped);
    }

    /// Every device this plugin has registered, this run and (with
    /// persistence) in earlier ones: what [`Self::reconcile_devices`] would
    /// judge. For a plugin that retires devices by its own rules.
    pub fn known_devices(&self) -> HashSet<String> {
        self.devices.lock().unwrap().snapshot()
    }

    /// Reconcile the live device set against everything this plugin
    /// has ever registered (both in-session via `register_device_full`
    /// and across restarts when persistence is enabled).
    ///
    /// `live` should be the set of device_ids the plugin's authoritative
    /// upstream (Hue bridge, Z-Wave network, YoLink cloud, etc.)
    /// reports as currently existing. Anything previously registered
    /// but absent from `live` gets `unregister_device`d, removed from
    /// the tracker, and (if persistence is on) the new live set is
    /// written to disk.
    ///
    /// Caller is responsible for not invoking this when an upstream
    /// fetch failed — a partial live set would otherwise wipe legit
    /// devices behind a temporarily-unreachable upstream. With several
    /// upstreams, use [`reconcile_devices_in_scope`](Self::reconcile_devices_in_scope)
    /// and leave out the devices of the ones that didn't answer.
    ///
    /// New devices in `live` that the plugin hasn't yet registered
    /// are reported in `unknown_in_live` but otherwise ignored — call
    /// `register_device_full` for them first to bring them into the
    /// tracker.
    pub async fn reconcile_devices(&self, live: HashSet<String>) -> Result<ReconcileReport> {
        self.reconcile_devices_in_scope(live, |_| true).await
    }

    /// [`reconcile_devices`](Self::reconcile_devices) for part of the
    /// plugin's devices: `live` is authoritative only for the devices
    /// `in_scope` says belong to it, and the rest are left alone.
    ///
    /// For a plugin with several upstreams (bridges, gateways): reconcile
    /// each one that answered against its own devices, so one that is
    /// unreachable keeps its devices without holding up the others'
    /// clean-up.
    pub async fn reconcile_devices_in_scope(
        &self,
        live: HashSet<String>,
        in_scope: impl Fn(&str) -> bool,
    ) -> Result<ReconcileReport> {
        let known = self.devices.lock().unwrap().snapshot();
        let stale: Vec<String> = known
            .difference(&live)
            .filter(|id| in_scope(id))
            .cloned()
            .collect();
        let unknown_in_live: Vec<String> = live.difference(&known).cloned().collect();
        let mut unregistered = Vec::with_capacity(stale.len());
        for id in &stale {
            match self.unregister_device(&self.plugin_id, id).await {
                Ok(()) => {
                    unregistered.push(id.clone());
                    info!(
                        plugin_id = %self.plugin_id,
                        device_id = %id,
                        "Plugin {} removed device {id} from homeCore: it was registered before but its system no longer reports it",
                        self.plugin_id
                    );
                }
                Err(e) => {
                    warn!(
                        plugin_id = %self.plugin_id,
                        device_id = %id,
                        error = %e,
                        "Plugin {} could not remove device {id} from homeCore, though its system no longer reports it: {e:#}. It stays in the plugin's list and is tried again at the next check",
                        self.plugin_id
                    );
                }
            }
        }
        if !unknown_in_live.is_empty() {
            debug!(
                plugin_id = %self.plugin_id,
                count = unknown_in_live.len(),
                "reconcile_devices saw live ids not yet registered with the SDK; \
                 caller should `register_device_full` first"
            );
        }
        Ok(ReconcileReport {
            stale_unregistered: unregistered,
            unknown_in_live,
        })
    }

    /// Subscribe to command messages for a device and track the subscription
    /// so it is restored on MQTT reconnect.
    ///
    /// This mirrors [`PluginClient::subscribe_commands`] but can be called
    /// from spawned tasks that only hold a `DevicePublisher` handle.
    pub async fn subscribe_commands(&self, device_id: &str) -> Result<()> {
        let topic = device_topic(device_id, "cmd")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic, QoS::AtLeastOnce)
            .await
            .context("DevicePublisher::subscribe_commands failed")?;
        self.subscriptions.lock().unwrap().insert(topic);
        Ok(())
    }

    /// Subscribe to state updates for a device this plugin does **not** own.
    /// Tracked in the shared subscription set so reconnect restores it.
    ///
    /// Mirrors [`PluginClient::subscribe_state`].
    pub async fn subscribe_state(&self, device_id: &str) -> Result<()> {
        let topic_full = device_topic(device_id, "state")?;
        let topic_partial = device_topic(device_id, "state/partial")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic_full, QoS::AtLeastOnce)
            .await
            .context("DevicePublisher::subscribe_state (full) failed")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic_partial, QoS::AtLeastOnce)
            .await
            .context("DevicePublisher::subscribe_state (partial) failed")?;
        let mut subs = self.subscriptions.lock().unwrap();
        subs.insert(topic_full);
        subs.insert(topic_partial);
        Ok(())
    }

    /// Remove a subscription previously added with [`subscribe_state`].
    pub async fn unsubscribe_state(&self, device_id: &str) -> Result<()> {
        let topic_full = device_topic(device_id, "state")?;
        let topic_partial = device_topic(device_id, "state/partial")?;
        self.telemetry.forget_subscription(&topic_full);
        self.telemetry.forget_subscription(&topic_partial);
        {
            let mut subs = self.subscriptions.lock().unwrap();
            subs.remove(&topic_full);
            subs.remove(&topic_partial);
        }
        unsubscribe_topics(&self.client, &[&topic_full, &topic_partial]).await?;
        Ok(())
    }

    /// Subscribe to a topic filter outside `homecore/`, in a branch this
    /// plugin owns (its package's `topics`, e.g. `espresense/#`): for devices
    /// that speak only their own MQTT topics. Messages go to
    /// [`ManagementHandle::with_message_handler`]. Tracked, so a reconnect
    /// restores it. The broker refuses a branch the plugin doesn't own.
    pub async fn subscribe_topic(&self, filter: &str) -> Result<()> {
        if filter.starts_with("homecore/") || filter.starts_with(['#', '+']) {
            anyhow::bail!("subscribe_topic is for a branch outside homecore/, not {filter}");
        }
        self.telemetry
            .subscriptions
            .subscribe(&self.client, filter, QoS::AtLeastOnce)
            .await
            .context("DevicePublisher::subscribe_topic failed")?;
        self.subscriptions
            .lock()
            .unwrap()
            .insert(filter.to_string());
        Ok(())
    }

    /// Publish to a topic outside `homecore/`, in a branch this plugin owns
    /// (an ESPresense node's `espresense/rooms/<room>/restart/set`). QoS 1.
    pub async fn publish_topic(&self, topic: &str, payload: &[u8], retain: bool) -> Result<()> {
        if topic.starts_with("homecore/") || topic.contains(['#', '+']) {
            anyhow::bail!("publish_topic is for a topic outside homecore/, not {topic}");
        }
        check_fits(topic, payload.len())?;
        self.client
            .publish(topic, QoS::AtLeastOnce, retain, payload.to_vec())
            .await
            .context("DevicePublisher::publish_topic failed")?;
        Ok(())
    }

    /// Subscribe to whether a device this plugin does **not** own is online
    /// (`homecore/devices/<instance>/<local>/availability`, retained). Messages go to
    /// [`ManagementHandle::with_availability_handler`]. Tracked, so a
    /// reconnect restores it.
    pub async fn subscribe_availability(&self, device_id: &str) -> Result<()> {
        let topic = device_topic(device_id, "availability")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic, QoS::AtLeastOnce)
            .await
            .context("DevicePublisher::subscribe_availability failed")?;
        self.subscriptions.lock().unwrap().insert(topic);
        Ok(())
    }

    /// Remove a subscription added with [`subscribe_availability`].
    pub async fn unsubscribe_availability(&self, device_id: &str) -> Result<()> {
        let topic = device_topic(device_id, "availability")?;
        self.telemetry.forget_subscription(&topic);
        self.subscriptions.lock().unwrap().remove(&topic);
        unsubscribe_topics(&self.client, &[&topic]).await?;
        Ok(())
    }

    /// Subscribe to the schema of a device this plugin does **not** own
    /// (`homecore/devices/<instance>/<local>/schema`, retained). Messages go to
    /// [`ManagementHandle::with_schema_handler`]. Tracked, so a reconnect
    /// restores it.
    pub async fn subscribe_schema(&self, device_id: &str) -> Result<()> {
        let topic = device_topic(device_id, "schema")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic, QoS::AtLeastOnce)
            .await
            .context("DevicePublisher::subscribe_schema failed")?;
        self.subscriptions.lock().unwrap().insert(topic);
        Ok(())
    }

    /// Remove a subscription added with [`subscribe_schema`].
    pub async fn unsubscribe_schema(&self, device_id: &str) -> Result<()> {
        let topic = device_topic(device_id, "schema")?;
        self.telemetry.forget_subscription(&topic);
        self.subscriptions.lock().unwrap().remove(&topic);
        unsubscribe_topics(&self.client, &[&topic]).await?;
        Ok(())
    }

    /// Create a `DevicePublisher` for use in unit tests.
    ///
    /// The underlying MQTT client is connected to `127.0.0.1:1883` and will
    /// not actually send messages unless a broker is running.
    pub fn test_instance(plugin_id: &str) -> Self {
        use rumqttc::MqttOptions;
        use std::time::Duration;
        let mut opts = MqttOptions::new(format!("{plugin_id}-test"), "127.0.0.1", 1883);
        opts.set_keep_alive(Duration::from_secs(30));
        let (client, _eventloop) = AsyncClient::new(opts, 8);
        Self {
            client,
            plugin_id: plugin_id.to_string(),
            subscriptions: Arc::new(Mutex::new(HashSet::new())),
            devices: Arc::new(Mutex::new(DeviceTrackerInner::default())),
            alerts: Arc::new(Mutex::new(Default::default())),
            telemetry: telemetry::Telemetry::new(),
        }
    }
}

/// Boxed handler for management actions the built-in dispatcher does not
/// recognise. Installed via [`ManagementHandle::with_custom_handler`].
type CustomActionHandler = Arc<dyn Fn(&Value) -> Option<Value> + Send + Sync>;

/// What an asynchronous action handler answers with: the reply, later.
pub type AsyncActionFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>;

/// Boxed handler for management actions answered asynchronously. Installed
/// via [`ManagementHandle::with_async_handler`].
type AsyncActionHandler = Arc<dyn Fn(&Value) -> Option<AsyncActionFuture> + Send + Sync>;

/// Management actions the SDK answers itself; neither kind of custom handler
/// sees them. `api_access` is answered by the SDK too, but a custom handler
/// still sees it (see [`ManagementHandle::with_api_access_handler`]).
const BUILT_IN_ACTIONS: &[&str] = &[
    "ping",
    "ui_file",
    "plugin_file",
    "get_config",
    "set_config",
    "set_log_level",
    "cancel",
    "respond",
    "upload_chunk",
];

/// What [`ManagementHandle::with_message_handler`] is given: topic, payload, retained.
type MessageHandler = Arc<dyn Fn(String, Vec<u8>, bool) + Send + Sync>;

/// Handle returned by [`PluginClient::enable_management`].
///
/// Pass this to [`PluginClient::run_managed`] to automatically handle
/// `get_config`, `set_config`, and `set_log_level` management commands.
#[derive(Clone)]
pub struct ManagementHandle {
    plugin_id: String,
    config_path: Option<String>,
    log_level_handle: Option<hc_logging::LogLevelHandle>,
    custom_handler: Option<CustomActionHandler>,
    async_handler: Option<AsyncActionHandler>,
    /// Capability manifest, published retained on
    /// `homecore/plugins/{id}/capabilities` after the first CONNACK.
    capabilities: Option<hc_types::Capabilities>,
    /// JSON Schema for the plugin's operator config, injected into the
    /// published capability manifest as `config_schema`. Core extracts it and
    /// serves it at `GET /plugins/{id}/config/schema` so the config editor can
    /// render a typed form. `None` → no schema published (editor uses raw TOML).
    config_schema: Option<Value>,
    /// The plugin's own config *descriptor*, injected into the published
    /// capability manifest as `config_descriptor`. Core serves it at
    /// `GET /plugins/{id}/config/descriptor`; the editor renders it directly
    /// instead of guessing a form from the schema. `None` → the client
    /// auto-derives a baseline descriptor from `config_schema`.
    config_descriptor: Option<Value>,
    /// The kinds of alert the plugin can raise, injected into the published
    /// manifest as `alert_kinds`.
    alert_kinds: Vec<hc_types::alert::PluginAlertKind>,
    ui: Option<hc_types::plugin_ui::PluginUi>,
    /// Where the UI's files are, when the plugin serves them.
    ui_dir: Option<std::path::PathBuf>,
    /// Files the plugin keeps while it runs, served by `plugin_file`.
    files_dir: Option<std::path::PathBuf>,
    /// Callback invoked with the plugin's durable learned-state document
    /// (`homecore/plugins/{id}/state`, retained + owned by core) whenever it
    /// arrives — once shortly after connect, and again on any core-side change.
    /// Set via [`ManagementHandle::with_state_handler`]; when present the SDK
    /// subscribes to that topic on connect.
    state_handler: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    /// Callback invoked with `(device_id, online)` for every availability
    /// message on a topic subscribed with `subscribe_availability`. Set via
    /// [`ManagementHandle::with_availability_handler`].
    availability_handler: Option<Arc<dyn Fn(String, bool) + Send + Sync>>,
    /// Callback invoked with `(topic, payload, retained)` for every message
    /// outside `homecore/` (subscribed with `subscribe_topic`). Set via
    /// [`ManagementHandle::with_message_handler`].
    message_handler: Option<MessageHandler>,
    /// Callback invoked with `(device_id, schema)` for every schema on a
    /// topic subscribed with `subscribe_schema`. Set via
    /// [`ManagementHandle::with_schema_handler`].
    schema_handler: Option<Arc<dyn Fn(String, Value) + Send + Sync>>,
    /// Registered streaming action handlers, indexed by action id.
    streaming_actions: Arc<HashMap<String, StreamingAction>>,
    /// Live streams, keyed by `request_id`. Entries are added on
    /// dispatch and removed after the action closure exits.
    active_streams: streaming::ActiveStreams,
    /// Run when the plugin is asked to stop, before its devices go offline.
    /// Set via [`ManagementHandle::with_stop_handler`].
    stop_handler: Option<StopHandler>,
    /// The REST access core sent with `api_access`, shared by every clone.
    api_access: api_access::ApiAccessCell,
    /// Called with each `api_access` as it arrives. Set via
    /// [`ManagementHandle::with_api_access_handler`].
    api_access_handler: Option<api_access::ApiAccessHandler>,
}

impl ManagementHandle {
    /// Call `f` with each [`ApiAccess`] homeCore sends: after every start,
    /// since the key is minted fresh each time and the old one revoked, so
    /// replace whatever client you built from the last one.
    ///
    /// Only a plugin whose manifest lists `api_scopes` is sent access. The SDK
    /// answers the `api_access` action itself and keeps what it carried
    /// either way ([`api_access`](Self::api_access),
    /// [`wait_for_api_access`](Self::wait_for_api_access)); this hook is for a
    /// plugin that wants to act the moment it arrives. It runs on the
    /// management task: keep it quick, and hand anything slow to a task of
    /// its own. A panic in it is caught and logged.
    ///
    /// **A custom handler that answers `api_access`.** Plugins written before
    /// the SDK did this answered it from
    /// [`with_custom_handler`](Self::with_custom_handler) or
    /// [`with_async_handler`](Self::with_async_handler). They keep working:
    /// the SDK keeps the access and calls this hook first, then offers the
    /// command to those handlers, and a reply from one of them is what core
    /// gets. When neither answers, the SDK replies `ok`, or
    /// `api_access needs a url and a key`.
    pub fn with_api_access_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(&ApiAccess) + Send + Sync + 'static,
    {
        self.api_access_handler = Some(Arc::new(f));
        self
    }

    /// The REST access homeCore granted, or `None` until it arrives.
    ///
    /// Clone the handle before passing it to
    /// [`PluginClient::run_managed`]: every clone sees the same access.
    pub fn api_access(&self) -> Option<ApiAccess> {
        self.api_access.borrow().clone()
    }

    /// Wait until homeCore has sent REST access, or `timeout` passes.
    /// Returns the access, or `None` on timeout.
    ///
    /// The access arrives on the management loop that
    /// [`PluginClient::run_managed`] drives, so await this on a task of its
    /// own, never before `run_managed` has started.
    pub async fn wait_for_api_access(&self, timeout: Duration) -> Option<ApiAccess> {
        api_access::wait(&self.api_access, timeout).await
    }

    /// A receiver that sees every access homeCore sends from now on, for a
    /// task that rebuilds its REST client each time
    /// (`rx.changed().await`).
    pub fn api_access_updates(&self) -> tokio::sync::watch::Receiver<Option<ApiAccess>> {
        self.api_access.subscribe()
    }

    /// Install a plugin-specific handler for actions not recognised by the
    /// built-in dispatcher (`ping`, `get_config`, `set_config`, `set_log_level`).
    ///
    /// Return `Some(response)` to handle the action (the SDK fills in
    /// `request_id` automatically), or `None` to fall through to the standard
    /// "unknown action" error.
    pub fn with_custom_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(&Value) -> Option<Value> + Send + Sync + 'static,
    {
        self.custom_handler = Some(Arc::new(f));
        self
    }

    /// Install a handler for actions answered **asynchronously** — ones that
    /// talk to a device, which must not hold up the MQTT loop or a runtime
    /// thread while they wait.
    ///
    /// Return `Some(future)` to handle the action (its value is the reply; the
    /// SDK fills in `request_id`), or `None` to pass it on to the
    /// [custom handler](Self::with_custom_handler) and then to the "unknown
    /// action" error. Each request already runs on a task of its own, so a
    /// slow one holds up nothing else. The SDK's built-in actions (`ping`,
    /// `get_config`, …) are never passed to it.
    ///
    /// ```ignore
    /// mgmt.with_async_handler(move |cmd| {
    ///     (cmd["action"] == "status").then(|| {
    ///         let b = bridge.clone();
    ///         Box::pin(async move { b.status().await }) as AsyncActionFuture
    ///     })
    /// })
    /// ```
    pub fn with_async_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(&Value) -> Option<AsyncActionFuture> + Send + Sync + 'static,
    {
        self.async_handler = Some(Arc::new(f));
        self
    }

    /// Serve files the plugin keeps while it runs — pictures it fetched from
    /// its devices, say — from `dir`. homeCore passes them to the app at
    /// `GET /plugins/{id}/files/{path}` (pictures only), asking for them here
    /// (`plugin_file`, in pieces); a plugin's screens make that address with
    /// `host.fileUrl(path)`.
    ///
    /// **A file's name is its identity**: the app caches each one for good,
    /// so write a new name when the contents change (hc-roku names an icon by
    /// channel and version). Nothing outside `dir` is ever served.
    pub fn with_files_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        let dir = dir.into();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!(
                dir = %dir.display(),
                error = %e,
                "Plugin {} could not make its files folder {}: {e}. Its pictures and other files cannot be saved or served until the folder can be made",
                self.plugin_id,
                dir.display()
            );
        }
        self.files_dir = Some(dir);
        self
    }

    /// Declare the plugin's capability manifest. The SDK publishes it
    /// retained on `homecore/plugins/{id}/capabilities` after each CONNACK
    /// so reconnects refresh the cached manifest.
    ///
    /// `spec` and `plugin_id` are set by the SDK if empty — callers only
    /// need to provide the `actions` list in most cases.
    pub fn with_capabilities(mut self, mut caps: hc_types::Capabilities) -> Self {
        if caps.spec.is_empty() {
            caps.spec = "1".into();
        }
        if caps.plugin_id.is_empty() {
            caps.plugin_id = self.plugin_id.clone();
        }
        self.capabilities = Some(caps);
        self
    }

    /// Declare the JSON Schema of the plugin's operator config. The SDK injects
    /// it into the published capability manifest as `config_schema`; core serves
    /// it at `GET /plugins/{id}/config/schema` so the config editor can render a
    /// typed form instead of a raw textarea.
    ///
    /// Requires a capability manifest — the schema rides on it, so call
    /// [`with_capabilities`](Self::with_capabilities) too (an empty manifest is
    /// fine). Typically `serde_json::to_value(schemars::schema_for!(MyConfig))`.
    pub fn with_config_schema(mut self, schema: Value) -> Self {
        self.config_schema = Some(schema);
        self
    }

    /// Declare the plugin's own **config descriptor** — an expressive
    /// description of its configuration (sections, field kinds, conditionals,
    /// data sources) that the config editor renders directly, rather than
    /// guessing a form from the JSON Schema.
    ///
    /// Rides on the capability manifest exactly like
    /// [`with_config_schema`](Self::with_config_schema) (so call
    /// [`with_capabilities`](Self::with_capabilities) too); core serves it at
    /// `GET /plugins/{id}/config/descriptor`. Publish the schema as well — the
    /// schema stays authoritative for *existence* and core-side validation,
    /// while the descriptor annotates *intent*.
    pub fn with_config_descriptor(mut self, descriptor: Value) -> Self {
        self.config_descriptor = Some(descriptor);
        self
    }

    /// Declare the kinds of alert the plugin can raise. Rides on the
    /// capability manifest as `alert_kinds`, so the settings screen can list
    /// each — and let someone turn it on or off — before it ever happens.
    /// Raise them with [`DevicePublisher::set_alerts`].
    pub fn with_alert_kinds(
        mut self,
        kinds: impl IntoIterator<Item = hc_types::alert::PluginAlertKind>,
    ) -> Self {
        self.alert_kinds = kinds.into_iter().collect();
        self
    }

    /// Carry and serve the plugin's own screens: the built UI folder `dir`
    /// (its `manifest.json` says where each component goes). They are
    /// declared on the manifest under `version` — the plugin's — with a hash
    /// of the files as their `build`, and served from `dir` when homeCore
    /// asks; homeCore passes them through to the app and keeps none.
    ///
    /// A folder that isn't there, or offers nothing, is said in the log and
    /// skipped — the app then shows its generic screens.
    ///
    /// ```ignore
    /// if let Some(dir) = plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
    ///     mgmt = mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION"));
    /// }
    /// ```
    pub fn with_ui_dir(mut self, dir: impl Into<std::path::PathBuf>, version: &str) -> Self {
        let dir = dir.into();
        match ui::load(&dir, version) {
            Ok(u) => {
                tracing::info!(
                    dir = %dir.display(),
                    build = %u.build,
                    "Plugin {} offers its own screens to the app from {} (build {})",
                    self.plugin_id,
                    dir.display(),
                    u.build
                );
                self.ui = Some(u);
                self.ui_dir = Some(dir);
            }
            Err(e) => tracing::warn!(
                dir = %dir.display(),
                error = %e,
                "Plugin {} offers no screens of its own: its UI folder {} could not be used ({e:#}). The app shows its generic screens for this plugin",
                self.plugin_id,
                dir.display()
            ),
        }
        self
    }

    /// Register a handler for the plugin's durable learned-state document
    /// (`homecore/plugins/{id}/state`) — vendor secrets the plugin discovers at
    /// runtime (Hue `app_key`s, OAuth tokens, published-device-ids), which core
    /// persists and hands back on connect. The SDK subscribes to the topic and
    /// invokes `f` with the parsed document each time it arrives (once shortly
    /// after connect via the retained value, then on any change).
    ///
    /// Persist updates with [`PluginClient::persist_state`] /
    /// [`PluginStateWriter::persist`].
    pub fn with_state_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        self.state_handler = Some(Arc::new(f));
        self
    }

    /// Hear whether devices this plugin does **not** own are online: `f` gets
    /// `(device_id, online)` for each `homecore/devices/<instance>/<local>/availability`
    /// message on a topic subscribed with
    /// [`DevicePublisher::subscribe_availability`] (retained, so once at
    /// subscribe and again on every change). `"online"` / `"offline"` (and
    /// `true` / `false`) are read; anything else is ignored.
    ///
    /// For a plugin that acts on other plugins' devices — a thermostat must
    /// not count a sensor that has gone offline, or wait for a switch that
    /// cannot hear it.
    pub fn with_availability_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(String, bool) + Send + Sync + 'static,
    {
        self.availability_handler = Some(Arc::new(f));
        self
    }

    /// Hear the messages on topics outside `homecore/` that this plugin
    /// subscribed to with [`DevicePublisher::subscribe_topic`]: `f` gets
    /// `(topic, payload, retained)`. It runs on the SDK's event loop, so it
    /// must be quick: hand the message to a channel (`try_send`) and say when
    /// that is full rather than wait.
    pub fn with_message_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(String, Vec<u8>, bool) + Send + Sync + 'static,
    {
        self.message_handler = Some(Arc::new(f));
        self
    }

    /// Hear the schemas of devices this plugin does **not** own: `f` gets
    /// `(device_id, schema)` for each `homecore/devices/<instance>/<local>/schema` message
    /// on a topic subscribed with [`DevicePublisher::subscribe_schema`]
    /// (retained, so once at subscribe and again on every change). A cleared
    /// topic is not passed on.
    ///
    /// For a plugin that reads other plugins' devices and needs to know what
    /// their readings mean — a thermostat checking its sensor's unit.
    pub fn with_schema_handler<F>(mut self, f: F) -> Self
    where
        F: Fn(String, Value) + Send + Sync + 'static,
    {
        self.schema_handler = Some(Arc::new(f));
        self
    }

    /// Register a handler for a streaming action declared in the
    /// capability manifest. When `homecore/plugins/{id}/manage/cmd`
    /// receives a command whose `action` matches `action.id()`, the SDK
    /// replies `status:"accepted"` and spawns the closure with a fresh
    /// [`StreamContext`]. The closure must emit exactly one terminal
    /// stage before returning.
    pub fn with_streaming_action(mut self, action: StreamingAction) -> Self {
        // Arc<HashMap<_,_>> is immutable after clone; rebuild on add.
        let mut map: HashMap<String, StreamingAction> = (*self.streaming_actions).clone();
        map.insert(action.id.clone(), action);
        self.streaming_actions = Arc::new(map);
        self
    }

    /// Something to do when the plugin is asked to stop (SIGTERM, which is how
    /// homeCore and a plugin runtime stop a plugin, or Ctrl-C): leave what it
    /// controls safe, sign out of a session. It may still publish and send
    /// commands; those go out before the goodbye.
    ///
    /// Then, with or without one, the SDK marks every registered device
    /// offline, reports the plugin offline, disconnects and exits the
    /// process. homeCore kills a plugin 2 seconds after asking, so the handler
    /// gets 1 second.
    pub fn with_stop_handler<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        self.stop_handler = Some(Arc::new(move || Box::pin(f())));
        self
    }
}

/// Connection configuration for a plugin.
/// What a device *is*, as its own system reports it.
///
/// Every field optional, because a plugin usually learns them at different
/// times — a bridge names the manufacturer at discovery and the firmware only
/// after the first poll. Absent leaves whatever core already knows alone.
///
/// Nothing in homeCore branches on these. They exist so an operator staring at
/// a device that stopped working can tell which one it is, what it is running,
/// and whether the other three like it are the same model.
#[derive(Debug, Clone, Default)]
pub struct DeviceHardware {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    /// Firmware, as the device reports it — not any homeCore version.
    pub sw_version: Option<String>,
    /// The device this one sits behind — a bulb's bridge, a node's
    /// controller, an outlet's strip. Advisory; nothing routes through it.
    pub parent_device_id: Option<String>,
}

impl DeviceHardware {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn manufacturer(mut self, v: impl Into<String>) -> Self {
        self.manufacturer = Some(v.into());
        self
    }
    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = Some(v.into());
        self
    }
    pub fn sw_version(mut self, v: impl Into<String>) -> Self {
        self.sw_version = Some(v.into());
        self
    }
    /// Say what this device sits behind. The id must be one this plugin also
    /// registers — a bridge, a controller, a strip.
    pub fn behind(mut self, device_id: impl Into<String>) -> Self {
        self.parent_device_id = Some(device_id.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct PluginConfig {
    pub broker_host: String,
    pub broker_port: u16,
    pub plugin_id: String,
    pub password: String,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            broker_host: "127.0.0.1".into(),
            broker_port: 1883,
            plugin_id: "plugin.unnamed".into(),
            password: String::new(),
        }
    }
}

/// The MQTT options [`PluginClient::connect`] connects with.
fn mqtt_options(config: &PluginConfig) -> MqttOptions {
    let mut opts = MqttOptions::new(&config.plugin_id, &config.broker_host, config.broker_port);
    opts.set_keep_alive(Duration::from_secs(30));
    opts.set_clean_session(true);
    // What the broker says for this plugin when its connection ends without
    // a goodbye: the same retained "offline" on its status topic that
    // `stopping::goodbye` publishes when it is asked to stop. Without it, a
    // plugin that was killed, crashed, or lost its network read as running,
    // its devices online, until its heartbeats were missed. The next
    // heartbeat after it reconnects says it is back.
    opts.set_last_will(rumqttc::LastWill::new(
        format!("homecore/plugins/{}/status", config.plugin_id),
        "offline",
        QoS::AtLeastOnce,
        true,
    ));
    // The default max packet size (~10 KB) silently drops a large capability
    // manifest (rich config schema + actions) at the eventloop — the plugin
    // stays connected (heartbeats are tiny) but its schema never publishes.
    // Outgoing is capped at what homeCore's broker accepts: a larger
    // packet makes the broker hang up within milliseconds, on every
    // reconnect, which looks exactly like another client taking this
    // plugin's id. Capped here, rumqttc refuses it on this side and says
    // so. Incoming stays at 1 MiB for an external broker that allows more.
    opts.set_max_packet_size(1024 * 1024, MAX_PUBLISH_BYTES);
    if !config.password.is_empty() {
        opts.set_credentials(&config.plugin_id, &config.password);
    }
    opts
}

/// Callback type invoked when a command arrives for a device.
pub type CommandHandler = Box<dyn Fn(String, Value) + Send + Sync + 'static>;

/// A connected plugin client.
pub struct PluginClient {
    client: AsyncClient,
    eventloop: EventLoop,
    config: PluginConfig,
    subscriptions: SubscriptionTracker,
    devices: DeviceTracker,
    notices: NoticeTracker,
    alerts: AlertTracker,
    telemetry: Arc<telemetry::Telemetry>,
    /// Releases this plugin id for this broker when the client is dropped.
    _live: telemetry::LiveIdGuard,
}

/// Cloneable handle for persisting plugin learned-state deltas without holding
/// the `PluginClient` (which `run_managed` consumes). Obtain via
/// [`PluginClient::state_writer`]; safe to move into callbacks.
#[derive(Clone)]
pub struct PluginStateWriter {
    client: AsyncClient,
    plugin_id: String,
}

impl PluginStateWriter {
    /// Create a `PluginStateWriter` for use in unit tests. The underlying MQTT
    /// client points at `127.0.0.1:1883` and won't actually send unless a broker
    /// is running.
    pub fn test_instance(plugin_id: &str) -> Self {
        let mut opts = MqttOptions::new(format!("{plugin_id}-state-test"), "127.0.0.1", 1883);
        opts.set_keep_alive(Duration::from_secs(30));
        let (client, _eventloop) = AsyncClient::new(opts, 8);
        Self {
            client,
            plugin_id: plugin_id.to_string(),
        }
    }

    /// Publish a learned-state delta to `homecore/plugins/{id}/state/set`
    /// (non-retained). Core merges it and re-publishes the retained
    /// authoritative `homecore/plugins/{id}/state`.
    pub async fn persist(&self, delta: &Value) -> Result<()> {
        let topic = format!("homecore/plugins/{}/state/set", self.plugin_id);
        let bytes = serde_json::to_vec(delta).context("serialise state delta")?;
        check_fits(&topic, bytes.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, false, bytes)
            .await
            .with_context(|| format!("publish {topic} failed"))
    }
}

impl PluginClient {
    /// Connect to the homeCore broker and return a ready client.
    ///
    /// One process may hold one client per plugin id and broker. A second
    /// `connect` for an id whose client is still alive fails and says why:
    /// two clients with one id push each other off the broker every few
    /// seconds, and commands that reach the stale one are lost. The id is
    /// released when the client is dropped — its run loop ended or its task
    /// was aborted. A plugin that retries its start-up should connect once
    /// and retry only what comes after.
    pub async fn connect(config: PluginConfig) -> Result<Self> {
        let live = telemetry::claim(&config.plugin_id, &config.broker_host, config.broker_port)?;
        supervised::watch(&config.plugin_id);
        let opts = mqtt_options(&config);
        let (client, mut eventloop) = AsyncClient::new(opts, 64);
        // Reports go out as soon as they are made. With Nagle on, a report
        // sent while the one before was still unacknowledged waited for that
        // ack, and the broker's delayed acks made it up to 40 ms.
        let mut network = rumqttc::NetworkOptions::new();
        network.set_tcp_nodelay(true);
        eventloop.set_network_options(network);
        info!(
            plugin_id = %config.plugin_id,
            "Plugin {} will connect to homeCore's broker at {}:{} when its event loop runs",
            config.plugin_id,
            config.broker_host,
            config.broker_port
        );
        Ok(Self {
            client,
            eventloop,
            config,
            subscriptions: Arc::new(Mutex::new(HashSet::new())),
            devices: Arc::new(Mutex::new(DeviceTrackerInner::default())),
            notices: Arc::new(Mutex::new(Vec::new())),
            alerts: Arc::new(Mutex::new(Default::default())),
            telemetry: telemetry::Telemetry::new(),
            _live: live,
        })
    }

    /// Connect with the service's own MQTT options: its client id, Last
    /// Will, keep-alive, credentials or session settings, which are used as
    /// given. The SDK adds only `TCP_NODELAY`, and claims the plugin id for
    /// that broker as [`connect`](Self::connect) does (two clients with one
    /// id in a process push each other off the broker).
    ///
    /// For a service that handles its own messages, go on with
    /// [`start_mqtt`](Self::start_mqtt).
    pub fn with_mqtt_options(
        plugin_id: impl Into<String>,
        options: MqttOptions,
        queue_capacity: usize,
    ) -> Result<Self> {
        let plugin_id = plugin_id.into();
        let (host, port) = options.broker_address();
        let live = telemetry::claim(&plugin_id, &host, port)?;
        supervised::watch(&plugin_id);
        let (client, mut eventloop) = AsyncClient::new(options, queue_capacity.max(1));
        let mut network = rumqttc::NetworkOptions::new();
        network.set_tcp_nodelay(true);
        eventloop.set_network_options(network);
        info!(
            plugin_id = %plugin_id,
            "Plugin {plugin_id} will connect to the broker at {host}:{port}, with its own MQTT options, when its event loop runs"
        );
        Ok(Self {
            client,
            eventloop,
            config: PluginConfig {
                broker_host: host,
                broker_port: port,
                plugin_id,
                password: String::new(),
            },
            subscriptions: Arc::new(Mutex::new(HashSet::new())),
            devices: Arc::new(Mutex::new(DeviceTrackerInner::default())),
            notices: Arc::new(Mutex::new(Vec::new())),
            alerts: Arc::new(Mutex::new(Default::default())),
            telemetry: telemetry::Telemetry::new(),
            _live: live,
        })
    }

    /// Run the session with the service handling every message itself: the
    /// SDK polls, reconnects (waiting longer after a refused login) and keeps
    /// homeCore's protocol — see [`Session`] — and passes each event to
    /// `on_event`, which must return promptly (it runs in the event loop; a
    /// callback waiting on the publish queue would wait on itself).
    ///
    /// Devices registered, topics subscribed and notices raised before this
    /// carry on. Use [`MqttDriver::session`] to publish, and
    /// [`MqttDriver::shutdown`] to stop.
    pub fn start_mqtt(
        self,
        on_event: impl FnMut(std::result::Result<rumqttc::Event, rumqttc::ConnectionError>)
            + Send
            + 'static,
    ) -> MqttDriver {
        let session = Session::from_parts(self.device_publisher(), self.notices());
        MqttDriver::start(session, self.eventloop, Some(self._live), on_event)
    }

    /// Return the plugin ID.
    pub fn plugin_id(&self) -> &str {
        &self.config.plugin_id
    }

    /// The device id for one of this plugin's devices: its instance and the
    /// local id (`abc` → `hue.abc`). Build the local id with [`local_id`]
    /// from the device's permanent upstream identity. An error for a local
    /// id outside `a-z 0-9 _ -` or longer than 64.
    pub fn device_id(&self, local: &str) -> Result<String> {
        device_id_of(self.plugin_id(), local)
    }

    /// Return a clone of the underlying MQTT client handle.
    pub fn mqtt_client(&self) -> AsyncClient {
        self.client.clone()
    }

    /// Enable cross-restart persistence for the device tracker.
    ///
    /// Builder-style — call once after `connect`, before any
    /// `register_device_full` calls. Loads any previously-saved
    /// device IDs into the in-memory tracker so
    /// [`DevicePublisher::reconcile_devices`] can clean up devices
    /// that disappeared while the plugin was offline.
    ///
    /// Path is typically `<config_dir>/.published-device-ids.json`. The
    /// **plugin id is inserted into the filename** — the caller does not have
    /// to, and must not rely on getting back exactly the path it passed.
    ///
    /// That scoping is load-bearing, not tidiness. Every plugin derives this
    /// path as a sibling of its own config file, and a real deployment keeps
    /// all plugin configs in one directory — so nine plugins were sharing a
    /// single `.published-device-ids.json`. Each start-up read the previous
    /// plugin's device ids, concluded they were its own and now stale,
    /// unregistered them, and wrote the file back containing only its own. The
    /// plugins deleted each other's devices in a loop, which looked like
    /// devices randomly disappearing and coming back.
    pub fn with_device_persistence(self, path: std::path::PathBuf) -> Self {
        let scoped = scoped_device_snapshot_path(&path, self.plugin_id());
        self.devices.lock().unwrap().enable_persistence(scoped);
        self
    }

    // ── Plugin learned-state (D8 write-back) ─────────────────────────────

    /// Persist a learned-state delta to core. Publishes `delta` to
    /// `homecore/plugins/{id}/state/set`; core shallow-merges it into the
    /// durable store and re-publishes the authoritative retained
    /// `homecore/plugins/{id}/state` (delivered to your
    /// [`ManagementHandle::with_state_handler`]). Top-level keys set to `null`
    /// are deleted. Not retained — a one-shot write, not a source of truth.
    pub async fn persist_state(&self, delta: &Value) -> Result<()> {
        self.state_writer().persist(delta).await
    }

    /// Handle for reporting conditions that stop this plugin working.
    /// Take it before `run()` consumes the client. See [`PluginNotices`].
    pub fn notices(&self) -> PluginNotices {
        PluginNotices {
            inner: Arc::clone(&self.notices),
            wake: self.telemetry.wake_handle(),
        }
    }

    /// Counter for commands received but not acted on, sent as
    /// `dropped_commands` in the heartbeat. See [`DroppedCommands`].
    pub fn dropped_commands(&self) -> DroppedCommands {
        DroppedCommands {
            plugin_id: self.config.plugin_id.clone(),
            telemetry: Arc::clone(&self.telemetry),
        }
    }

    /// The `diagnostics` object every heartbeat carries. See [`PluginDiagnostics`].
    pub fn diagnostics(&self) -> PluginDiagnostics {
        PluginDiagnostics {
            telemetry: Arc::clone(&self.telemetry),
        }
    }

    /// A cloneable handle for persisting learned state from anywhere — e.g. a
    /// callback, after `run_managed` has consumed the client by value.
    pub fn state_writer(&self) -> PluginStateWriter {
        PluginStateWriter {
            client: self.client.clone(),
            plugin_id: self.config.plugin_id.clone(),
        }
    }

    // ── Full state publishing ────────────────────────────────────────────

    /// Publish a full device state update (retained so new subscribers see it).
    pub async fn publish_state(&self, device_id: &str, state: &Value) -> Result<()> {
        self.publish_state_with_change(device_id, state, None).await
    }

    /// Publish a full device state update with explicit provenance metadata.
    pub async fn publish_state_with_change(
        &self,
        device_id: &str,
        state: &Value,
        change: Option<&DeviceChange>,
    ) -> Result<()> {
        let topic = device_topic(device_id, "state")?;
        let payload = match change {
            Some(change) => serde_json::to_vec(&with_state_change_metadata(state.clone(), change))?,
            None => serde_json::to_vec(state)?,
        };
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
            .context("publish_state failed")
    }

    /// Publish a full device state caused by an inbound homeCore command.
    pub async fn publish_state_for_command(
        &self,
        device_id: &str,
        state: &Value,
        command_payload: &Value,
        fallback_source: &str,
    ) -> Result<()> {
        let change = change_from_command(command_payload, fallback_source);
        self.publish_state_with_change(device_id, state, Some(&change))
            .await
    }

    // ── Partial state publishing ─────────────────────────────────────────

    /// Publish a partial state update (not retained): only the keys given; a
    /// null is kept as a null. To remove keys, send [`removal_patch`].
    pub async fn publish_state_partial(&self, device_id: &str, patch: &Value) -> Result<()> {
        self.publish_state_partial_with_change(device_id, patch, None)
            .await
    }

    /// Publish a partial state update with explicit provenance metadata.
    pub async fn publish_state_partial_with_change(
        &self,
        device_id: &str,
        patch: &Value,
        change: Option<&DeviceChange>,
    ) -> Result<()> {
        let topic = device_topic(device_id, "state/partial")?;
        let payload = match change {
            Some(change) => serde_json::to_vec(&with_state_change_metadata(patch.clone(), change))?,
            None => serde_json::to_vec(patch)?,
        };
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, false, payload)
            .await
            .context("publish_state_partial failed")
    }

    /// Publish a partial state update caused by an inbound homeCore command.
    pub async fn publish_state_partial_for_command(
        &self,
        device_id: &str,
        patch: &Value,
        command_payload: &Value,
        fallback_source: &str,
    ) -> Result<()> {
        let change = change_from_command(command_payload, fallback_source);
        let patch = with_command_id(patch, command_payload);
        self.publish_state_partial_with_change(device_id, &patch, Some(&change))
            .await
    }

    // ── Availability ─────────────────────────────────────────────────────

    /// Publish `"online"` or `"offline"` to the device's availability topic.
    pub async fn set_available(&self, device_id: &str, available: bool) -> Result<()> {
        let topic = device_topic(device_id, "availability")?;
        let payload = if available { "online" } else { "offline" };
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload.as_bytes())
            .await
            .context("set_available failed")
    }

    /// Alias for [`set_available`] — matches the naming used by most plugins.
    pub async fn publish_availability(&self, device_id: &str, online: bool) -> Result<()> {
        self.set_available(device_id, online).await
    }

    // ── Device registration ──────────────────────────────────────────────

    /// Register a device with its capability schema.
    pub async fn register_device(
        &self,
        device_id: &str,
        name: &str,
        capabilities: Value,
    ) -> Result<()> {
        self.register_device_detailed(device_id, name, None, None, Some(capabilities), None)
            .await
    }

    /// Register a device by type name.
    ///
    /// Instead of providing a full capability schema, supply a `device_type` string
    /// that homeCore resolves against its built-in device-type catalog (loaded from
    /// `config/profiles/examples/device-types.toml`).  This is the recommended
    /// registration path for well-known device categories.
    ///
    /// # Example types
    /// `"light"`, `"switch"`, `"motion_sensor"`, `"contact_sensor"`,
    /// `"temperature_sensor"`, `"power_monitor"`, `"cover"`, `"lock"`,
    /// `"climate"`, `"virtual_switch"`, …
    pub async fn register_device_typed(
        &self,
        device_id: &str,
        name: &str,
        device_type: &str,
        area: Option<&str>,
    ) -> Result<()> {
        self.register_device_full(device_id, name, Some(device_type), area, None)
            .await
    }

    /// Register a device with all optional fields: device_type, area, and capabilities.
    ///
    /// This is the most flexible registration method. Use it when you need to
    /// combine a device_type with custom capabilities, or when you need to set
    /// the area alongside capabilities.
    pub async fn register_device_full(
        &self,
        device_id: &str,
        name: &str,
        device_type: Option<&str>,
        area: Option<&str>,
        capabilities: Option<Value>,
    ) -> Result<()> {
        self.register_device_detailed(device_id, name, device_type, area, capabilities, None)
            .await
    }

    /// Register a device, including what the hardware actually is.
    ///
    /// The same as [`Self::register_device_full`] plus [`DeviceHardware`] —
    /// manufacturer, model and firmware, as the upstream system reports them.
    /// homeCore acts on none of it; it is there for the operator looking at a
    /// device that has stopped working and needing to know which one it is and
    /// what it is running.
    ///
    /// A separate method rather than three more arguments, because
    /// `register_device_full` is called by every plugin in the fleet and a
    /// changed signature is a fleet-wide edit for the plugins that have
    /// nothing to add.
    ///
    /// Absent fields leave whatever core already stored alone, so reporting
    /// firmware only after the first poll — the common case — is fine.
    pub async fn register_device_detailed(
        &self,
        device_id: &str,
        name: &str,
        device_type: Option<&str>,
        area: Option<&str>,
        capabilities: Option<Value>,
        hardware: Option<&DeviceHardware>,
    ) -> Result<()> {
        self.device_publisher()
            .register_device_detailed(device_id, name, device_type, area, capabilities, hardware)
            .await?;
        info!(
            device_id,
            "Plugin {} registered device {device_id} ({name}) with homeCore", self.config.plugin_id
        );
        Ok(())
    }

    // ── Schema ───────────────────────────────────────────────────────────

    /// Publish a device capability schema (retained) so homeCore stores it and
    /// API clients can retrieve it via `GET /api/v1/devices/{id}/schema`.
    pub async fn register_device_schema(
        &self,
        device_id: &str,
        schema: &hc_types::DeviceSchema,
    ) -> Result<()> {
        let topic = device_topic(device_id, "schema")?;
        let payload = serde_json::to_vec(schema).context("serialising device schema")?;
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
            .context("register_device_schema failed")
    }

    /// Publish a device capability schema built as JSON.
    ///
    /// The route for a schema carrying **action declarations** — see
    /// [`device_actions::with_actions`](crate::device_actions::with_actions).
    /// Deliberately separate from [`Self::register_device_schema`]: the typed
    /// `DeviceSchema` this SDK compiles against is whatever `hc-types` on
    /// `main` says it is, so a plugin declaring actions would otherwise wait on
    /// a core release, an SDK repin and a plugin repin before it could say
    /// anything new. The `Value` costs compile-time checking of the shape,
    /// which the builders give back.
    pub async fn register_device_schema_json(&self, device_id: &str, schema: &Value) -> Result<()> {
        let topic = device_topic(device_id, "schema")?;
        let payload = serde_json::to_vec(schema).context("serialising device schema")?;
        check_fits(&topic, payload.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
            .context("register_device_schema_json failed")
    }

    // ── Unregister ───────────────────────────────────────────────────────

    /// Retire a device from homeCore by clearing retained topics and publishing
    /// a plugin-scoped unregister command.
    pub async fn unregister_device(&self, device_id: &str) -> Result<()> {
        self.device_publisher()
            .unregister_device(&self.config.plugin_id, device_id)
            .await?;
        info!(
            device_id,
            "Plugin {} removed device {device_id} from homeCore (unregistered)",
            self.config.plugin_id
        );
        Ok(())
    }

    // ── Plugin status ────────────────────────────────────────────────────

    /// Publish plugin status (`"active"`, `"degraded"`, `"offline"`) to
    /// `homecore/plugins/{id}/status` (retained).
    pub async fn publish_plugin_status(&self, status: &str) -> Result<()> {
        let topic = format!("homecore/plugins/{}/status", self.config.plugin_id);
        check_fits(&topic, status.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, true, status.as_bytes())
            .await
            .context("publish_plugin_status failed")
    }

    // ── Events ───────────────────────────────────────────────────────────

    /// Publish a structured event to `homecore/events/{event_type}`.
    pub async fn publish_event(&self, event_type: &str, payload: &Value) -> Result<()> {
        let topic = format!("homecore/events/{event_type}");
        let bytes = serde_json::to_vec(payload)?;
        check_fits(&topic, bytes.len())?;
        self.client
            .publish(&topic, QoS::AtLeastOnce, false, bytes)
            .await
            .context("publish_event failed")
    }

    // ── Publisher handle ─────────────────────────────────────────────────

    /// Return a [`DevicePublisher`] that can publish state concurrently with `run()`.
    ///
    /// Call this **before** `run()` — `run()` consumes `self`, so any handles
    /// must be obtained first.  The returned publisher is `Clone`.
    pub fn device_publisher(&self) -> DevicePublisher {
        DevicePublisher {
            client: self.client.clone(),
            plugin_id: self.config.plugin_id.clone(),
            subscriptions: Arc::clone(&self.subscriptions),
            devices: Arc::clone(&self.devices),
            alerts: Arc::clone(&self.alerts),
            telemetry: Arc::clone(&self.telemetry),
        }
    }

    // ── Management ───────────────────────────────────────────────────────

    /// Enable the management protocol: heartbeat publisher + command listener.
    ///
    /// Call this **before** `run()`.  The heartbeat is published every
    /// `interval_secs` seconds to `homecore/plugins/{id}/heartbeat`.
    /// Management commands arrive on `homecore/plugins/{id}/manage/cmd` and are
    /// dispatched inside `run()` via the provided callbacks.
    ///
    /// `config_path` is the plugin's config file path — used to implement
    /// `get_config` and `set_config` commands automatically.
    pub async fn enable_management(
        &self,
        interval_secs: u64,
        version: Option<String>,
        config_path: Option<String>,
        log_level_handle: Option<hc_logging::LogLevelHandle>,
    ) -> Result<ManagementHandle> {
        // Track management subscription for reconnect.
        let mgmt_topic = format!("homecore/plugins/{}/manage/cmd", self.config.plugin_id);
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &mgmt_topic, QoS::AtLeastOnce)
            .await
            .context("subscribe management/cmd failed")?;
        self.subscriptions.lock().unwrap().insert(mgmt_topic);

        // Spawn heartbeat publisher.
        spawn_heartbeat(
            self.client.clone(),
            self.config.plugin_id.clone(),
            version.clone(),
            Arc::clone(&self.devices),
            self.notices(),
            Arc::clone(&self.telemetry),
            interval_secs,
        );

        info!(
            plugin_id = %self.config.plugin_id,
            "Plugin {} answers homeCore's management commands and sends a heartbeat every {interval_secs}s",
            self.config.plugin_id
        );
        Ok(ManagementHandle {
            plugin_id: self.config.plugin_id.clone(),
            config_path,
            log_level_handle,
            custom_handler: None,
            async_handler: None,
            capabilities: None,
            config_schema: None,
            config_descriptor: None,
            alert_kinds: Vec::new(),
            ui: None,
            ui_dir: None,
            files_dir: None,
            state_handler: None,
            availability_handler: None,
            message_handler: None,
            schema_handler: None,
            streaming_actions: Arc::new(HashMap::new()),
            active_streams: Arc::new(Mutex::new(HashMap::new())),
            stop_handler: None,
            api_access: api_access::new_cell(),
            api_access_handler: None,
        })
    }

    // ── Command subscriptions ────────────────────────────────────────────

    /// Subscribe to command messages for a device.
    ///
    /// The subscription is tracked and automatically restored on MQTT reconnect
    /// (clean_session=true loses subscriptions on disconnect).
    pub async fn subscribe_commands(&self, device_id: &str) -> Result<()> {
        let topic = device_topic(device_id, "cmd")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic, QoS::AtLeastOnce)
            .await
            .context("subscribe_commands failed")?;
        self.subscriptions.lock().unwrap().insert(topic);
        debug!(device_id, "Subscribed to commands");
        Ok(())
    }

    // ── External state subscription (cross-device consumer plugins) ─────

    /// Subscribe to state updates for a device this plugin does **not** own.
    ///
    /// Used by cross-device consumer plugins (e.g. thermostats observing
    /// external temperature sensors). The subscription is tracked and
    /// automatically restored on MQTT reconnect, just like
    /// [`subscribe_commands`].
    ///
    /// Use [`run_managed_with_state`] to receive these messages in a callback.
    pub async fn subscribe_state(&self, device_id: &str) -> Result<()> {
        let topic_full = device_topic(device_id, "state")?;
        let topic_partial = device_topic(device_id, "state/partial")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic_full, QoS::AtLeastOnce)
            .await
            .context("subscribe_state (full) failed")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic_partial, QoS::AtLeastOnce)
            .await
            .context("subscribe_state (partial) failed")?;
        {
            let mut subs = self.subscriptions.lock().unwrap();
            subs.insert(topic_full);
            subs.insert(topic_partial);
        }
        debug!(
            device_id,
            "Subscribed to external device state (full + partial)"
        );
        Ok(())
    }

    /// Remove a subscription previously added with [`subscribe_state`].
    pub async fn unsubscribe_state(&self, device_id: &str) -> Result<()> {
        let topic_full = device_topic(device_id, "state")?;
        let topic_partial = device_topic(device_id, "state/partial")?;
        self.telemetry.forget_subscription(&topic_full);
        self.telemetry.forget_subscription(&topic_partial);
        {
            let mut subs = self.subscriptions.lock().unwrap();
            subs.remove(&topic_full);
            subs.remove(&topic_partial);
        }
        unsubscribe_topics(&self.client, &[&topic_full, &topic_partial]).await?;
        debug!(device_id, "Unsubscribed from external device state");
        Ok(())
    }

    /// Subscribe to whether a device this plugin does **not** own is online.
    /// See [`DevicePublisher::subscribe_availability`].
    pub async fn subscribe_availability(&self, device_id: &str) -> Result<()> {
        let topic = device_topic(device_id, "availability")?;
        self.telemetry
            .subscriptions
            .subscribe(&self.client, &topic, QoS::AtLeastOnce)
            .await
            .context("subscribe_availability failed")?;
        self.subscriptions.lock().unwrap().insert(topic);
        Ok(())
    }

    // ── Event loop ───────────────────────────────────────────────────────

    /// Drive the MQTT event loop, calling `on_command` whenever a `cmd`
    /// message arrives for any subscribed device.
    ///
    /// This method blocks until the connection is lost or an error occurs.
    pub async fn run<F>(mut self, on_command: F) -> Result<()>
    where
        F: Fn(String, Value) + Send + Sync + 'static,
    {
        self.run_inner(on_command, noop_state_cb, None).await
    }

    /// Like [`run`], but also handles management protocol commands (heartbeat
    /// responses, config read/write, log level changes).
    ///
    /// Pass the [`ManagementHandle`] returned by [`enable_management`].
    pub async fn run_managed<F>(mut self, on_command: F, mgmt: ManagementHandle) -> Result<()>
    where
        F: Fn(String, Value) + Send + Sync + 'static,
    {
        self.run_inner(on_command, noop_state_cb, Some(mgmt)).await
    }

    /// Like [`run_managed`], but additionally delivers state updates for any
    /// device subscribed to via [`subscribe_state`] into `on_state`.
    ///
    /// Use for cross-device consumer plugins (e.g. thermostat observes sensors).
    pub async fn run_managed_with_state<F, S>(
        mut self,
        on_command: F,
        on_state: S,
        mgmt: ManagementHandle,
    ) -> Result<()>
    where
        F: Fn(String, Value) + Send + Sync + 'static,
        S: Fn(String, Value) + Send + Sync + 'static,
    {
        self.run_inner(
            on_command,
            move |id, state, _retained| on_state(id, state),
            Some(mgmt),
        )
        .await
    }

    /// Like [`run_managed_with_state`], but `on_state` is also told whether
    /// the message was *retained*: `true` when the broker delivered the state
    /// it had stored, because this plugin (re)subscribed — at start or after a
    /// reconnect — rather than because the device has just reported. A
    /// retained state can be hours old, so a consumer that judges how fresh a
    /// reading is should not take its arrival as a new report.
    pub async fn run_managed_with_state_retain<F, S>(
        mut self,
        on_command: F,
        on_state: S,
        mgmt: ManagementHandle,
    ) -> Result<()>
    where
        F: Fn(String, Value) + Send + Sync + 'static,
        S: Fn(String, Value, bool) + Send + Sync + 'static,
    {
        self.run_inner(on_command, on_state, Some(mgmt)).await
    }

    async fn run_inner<F, S>(
        &mut self,
        on_command: F,
        on_state: S,
        mgmt: Option<ManagementHandle>,
    ) -> Result<()>
    where
        F: Fn(String, Value) + Send + Sync + 'static,
        S: Fn(String, Value, bool) + Send + Sync + 'static,
    {
        let plugin_id = self.config.plugin_id.clone();
        let subs = Arc::clone(&self.subscriptions);
        let notices = self.notices();
        let telemetry = Arc::clone(&self.telemetry);
        let held_alerts = Arc::clone(&self.alerts);
        info!(
            plugin_id = %plugin_id,
            "Plugin {plugin_id} starting its event loop: connecting to the broker and handling its messages"
        );
        // Asked to stop: say goodbye on a task of its own (it goes through the
        // request queue only this loop drains), keep the loop running until
        // the DISCONNECT is out, then exit.
        let stop_signal = stopping::signal();
        tokio::pin!(stop_signal);
        let mut stop_by: Option<tokio::time::Instant> = None;
        // What a failed connection left unsent, for the next one. A stop
        // asked for while connected needs nothing more for these: rumqttc
        // sends what is handed back before it reads the client's queue, so
        // they go out ahead of the goodbye and its DISCONNECT.
        let mut unsent = unsent::Unsent::default();
        loop {
            let event = tokio::select! {
                event = self.eventloop.poll() => event,
                _ = &mut stop_signal, if stop_by.is_none() => {
                    stop_by = Some(tokio::time::Instant::now() + stopping::DEADLINE);
                    tokio::spawn(stopping::goodbye(
                        self.client.clone(),
                        plugin_id.clone(),
                        Arc::clone(&self.devices),
                        mgmt.as_ref().and_then(|m| m.stop_handler.clone()),
                    ));
                    continue;
                }
                _ = tokio::time::sleep_until(stop_by.unwrap_or_else(tokio::time::Instant::now)),
                    if stop_by.is_some() =>
                {
                    // What was held from a failed connection used to go
                    // here without a word.
                    let waiting = unsent.waiting();
                    warn!(
                        plugin_id = %plugin_id,
                        unsent = waiting,
                        "Plugin {plugin_id} could not finish marking its devices offline and disconnecting within 1.8 s of being asked to stop; exiting anyway, as homeCore kills it at 2 s. Devices not yet marked keep their last availability, and {waiting} messages held from a failed connection were not sent again"
                    );
                    std::process::exit(0);
                }
            };
            unsent.after_poll(&plugin_id, &event, &mut self.eventloop);
            if stop_by.is_some() {
                if let Ok(rumqttc::Event::Outgoing(rumqttc::Outgoing::Disconnect)) = event {
                    // One more turn so the write is flushed, then go.
                    let _ = tokio::time::timeout(Duration::from_millis(100), self.eventloop.poll())
                        .await;
                    info!(
                        plugin_id = %plugin_id,
                        "Plugin {plugin_id} stopped as asked, after marking its devices offline and disconnecting from the broker"
                    );
                    std::process::exit(0);
                }
            }
            // Which subscription each broker answer is for, and any refused.
            telemetry.on_subscriptions(&plugin_id, &event, &self.eventloop.pending, &notices);
            match event {
                Ok(rumqttc::Event::Incoming(Packet::ConnAck(_))) => {
                    info!(plugin_id = %plugin_id, "{plugin_id} connected to homeCore's broker");
                    telemetry.on_connack(std::time::Instant::now(), &notices);
                    // On a task of its own, not here: everything below goes
                    // through the client's request queue (64), which only this
                    // loop drains. When the broker was not up at first, the
                    // plugin's own subscribes have been queueing the whole time;
                    // re-subscribing them all from inside the loop then fills
                    // the queue and the loop waits on itself for ever — no
                    // message is read again (hc-thermostat, every core restart).
                    tokio::spawn(on_connect(
                        plugin_id.clone(),
                        self.client.clone(),
                        Arc::clone(&telemetry),
                        Arc::clone(&subs),
                        Arc::clone(&held_alerts),
                        mgmt.as_ref().and_then(manifest_for),
                        mgmt.as_ref()
                            .filter(|m| m.state_handler.is_some())
                            .map(|m| m.plugin_id.clone()),
                    ));
                }
                Ok(rumqttc::Event::Incoming(Packet::Publish(p))) => {
                    let parts: Vec<&str> = p.topic.split('/').collect();

                    // The house's time zone and location (retained).
                    if apply_house_topic(&p) {
                        continue;
                    }

                    // A device's topics, in its instance's branch:
                    // `homecore/devices/<instance>/<local id>/<kind>`.
                    if let Some(dt) = hc_types::device_id::parse_device_topic(&p.topic) {
                        let device_id = dt.device_id();
                        match dt.kind {
                            // A command the broker kept and sent again
                            // at this subscribe: not one to run.
                            "cmd" if session::replayed_command(&p) => {}
                            // A command for one of this plugin's devices.
                            "cmd" => match serde_json::from_slice::<Value>(&p.payload) {
                                Ok(cmd) => on_command(device_id, cmd),
                                Err(e) => {
                                    warn!(
                                        topic = %p.topic,
                                        error = %e,
                                        "Plugin {plugin_id} ignored a command for device {device_id} on {}: the payload is not JSON ({e}). The device was not told anything; whoever sent it must send a JSON object",
                                        p.topic
                                    )
                                }
                            },
                            // Another device's, for a plugin that subscribed
                            // with `subscribe_availability`.
                            "availability" => {
                                if let Some(handler) =
                                    mgmt.as_ref().and_then(|m| m.availability_handler.as_ref())
                                {
                                    match parse_availability(&p.payload) {
                                        Some(online) => handler(device_id, online),
                                        None => {
                                            debug!(topic = %p.topic, "Unreadable availability payload")
                                        }
                                    }
                                }
                            }
                            // Another device's, for a plugin that subscribed
                            // with `subscribe_schema`.
                            "schema" => {
                                if let Some(handler) =
                                    mgmt.as_ref().and_then(|m| m.schema_handler.as_ref())
                                {
                                    if !p.payload.is_empty() {
                                        match serde_json::from_slice::<Value>(&p.payload) {
                                            Ok(schema) => handler(device_id, schema),
                                            Err(e) => {
                                                debug!(topic = %p.topic, error = %e, "Unreadable schema payload")
                                            }
                                        }
                                    }
                                }
                            }
                            // Full state or a merge patch, for subscribe_state
                            // consumers: both go to the same callback so a
                            // cross-device consumer sees updates between full
                            // pushes.
                            "state" | "state/partial" => match state_payload(&p.payload) {
                                Ok(Some(state)) => on_state(device_id, state, p.retain),
                                Ok(None) => {
                                    debug!(topic = %p.topic, "State cleared: the device is gone")
                                }
                                Err(e) => {
                                    warn!(
                                        topic = %p.topic,
                                        error = %e,
                                        kind = dt.kind,
                                        "Plugin {plugin_id} ignored a state message for device {device_id} on {}: the payload is not JSON ({e}). The plugin's state handler is not told of it",
                                        p.topic
                                    )
                                }
                            },
                            _ => {}
                        }
                        continue;
                    }
                    if not_a_device_topic(&p.topic) {
                        continue;
                    }
                    // A branch outside homecore/ the plugin owns.
                    if !p.topic.starts_with("homecore/") {
                        match mgmt.as_ref().and_then(|m| m.message_handler.as_ref()) {
                            Some(handler) => handler(p.topic.clone(), p.payload.to_vec(), p.retain),
                            None => {
                                debug!(topic = %p.topic, "A message outside homecore/ with no handler")
                            }
                        }
                        continue;
                    }

                    // homecore/plugins/{id}/state — durable learned-state doc,
                    // owned + retained by core. Delivered to the state handler.
                    if let Some(ref mgmt) = mgmt {
                        if parts.len() == 4
                            && parts[0] == "homecore"
                            && parts[1] == "plugins"
                            && parts[2] == mgmt.plugin_id
                            && parts[3] == "state"
                        {
                            if let Some(ref handler) = mgmt.state_handler {
                                // Empty retained payload = core cleared it
                                // (e.g. on deregister) — nothing to deliver.
                                if !p.payload.is_empty() {
                                    match serde_json::from_slice::<Value>(&p.payload) {
                                        Ok(doc) => handler(doc),
                                        Err(e) => {
                                            warn!(
                                                topic = %p.topic,
                                                error = %e,
                                                "Plugin {plugin_id} ignored its saved learned state on {}: it is not JSON ({e}). The plugin starts without it; homeCore keeps the document until the plugin saves a new one",
                                                p.topic
                                            )
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                    }

                    // homecore/plugins/{id}/manage/cmd
                    if let Some(ref mgmt) = mgmt {
                        if parts.len() == 5
                            && parts[0] == "homecore"
                            && parts[1] == "plugins"
                            && parts[3] == "manage"
                            && parts[4] == "cmd"
                        {
                            let cmd = match serde_json::from_slice::<Value>(&p.payload) {
                                Ok(cmd) => cmd,
                                Err(e) => {
                                    warn!(
                                        topic = %p.topic,
                                        error = %e,
                                        "Plugin {plugin_id} did not answer a management command on {}: the payload is not JSON ({e}). Whoever sent it gets no answer, so its request times out",
                                        p.topic
                                    );
                                    continue;
                                }
                            };
                            // On its own task: an action that takes a minute (a
                            // firmware install waiting for its controller to come
                            // back) must not stop this loop — while it ran inline,
                            // nothing else was read, not even keep-alives.
                            let mgmt = mgmt.clone();
                            let client = self.client.clone();
                            tokio::spawn(async move {
                                let resp = dispatch_management_cmd(&mgmt, &client, &cmd).await;
                                let resp_topic =
                                    format!("homecore/plugins/{}/manage/response", mgmt.plugin_id);
                                let bytes = management_response_bytes(&resp_topic, &cmd, &resp);
                                if let Err(e) = client
                                    .publish(&resp_topic, QoS::AtLeastOnce, false, bytes)
                                    .await
                                {
                                    warn!(
                                        topic = %resp_topic,
                                        error = %e,
                                        "Plugin {} could not send its answer to a management command on {resp_topic}: {e}. Its connection to homeCore's broker is usually no longer running; homeCore's request times out without the answer",
                                        mgmt.plugin_id
                                    );
                                }
                            });
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    let wait = after_failure(&telemetry, &notices, &plugin_id, &e);
                    // Not connected, so there is nobody to say goodbye to: a
                    // stop asked for meanwhile just stops.
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = &mut stop_signal, if stop_by.is_none() => {
                            // What was held for the next connection used
                            // to go here without a word.
                            let stranded = unsent.stranded();
                            if stranded > 0 {
                                warn!(
                                    plugin_id = %plugin_id,
                                    abandoned = stranded,
                                    "Plugin {plugin_id} was asked to stop while not connected to the broker, with {stranded} messages its last connection failed with still waiting to be sent again. They are given up: homeCore does not get them, and the plugin reports its devices' state afresh when it next starts"
                                );
                            }
                            info!(
                                plugin_id = %plugin_id,
                                "Plugin {plugin_id} stopped as asked while not connected to the broker, so its devices could not be marked offline"
                            );
                            std::process::exit(0);
                        }
                    }
                }
            }
        }
    }
}

/// Apply the house's time zone or location from a message on its topic.
/// Whether it was one.
pub(crate) fn apply_house_topic(p: &rumqttc::Publish) -> bool {
    // homecore/system/tz — retained IANA zone name from core. Applied via
    // hc_time::init, so log lines switch to the operator's zone at once.
    if p.topic == "homecore/system/tz" {
        match std::str::from_utf8(&p.payload) {
            Ok(name) => {
                let trimmed = name.trim();
                match hc_time::parse_iana(trimmed) {
                    Ok(tz) => {
                        hc_time::init(tz);
                        info!(
                            tz = trimmed,
                            "Using the house's time zone {trimmed}, as homeCore set on homecore/system/tz; log times and schedules follow it"
                        );
                    }
                    Err(e) => warn!(
                        payload = trimmed,
                        error = %e,
                        "Ignoring the time zone {trimmed:?} on homecore/system/tz: it is not a known IANA zone ({e}). Keeping the time zone in use; set a valid one in homeCore"
                    ),
                }
            }
            Err(e) => warn!(
                error = %e,
                "Ignoring the message on homecore/system/tz: it is not UTF-8 text ({e}). Keeping the time zone in use"
            ),
        }
        return true;
    }
    // homecore/system/location: the house's coordinates.
    if p.topic == hc_types::location::TOPIC {
        match HouseLocation::from_payload(&p.payload) {
            Some(here) => set_house_location(here),
            None => warn!(
                "Ignoring the house location on {}: it is not a readable position. Keeping the location in use, if any; set the house's position in homeCore",
                hc_types::location::TOPIC
            ),
        }
        return true;
    }
    false
}

/// What a plugin does on every connect, run by itself or by a service that
/// drives its own session ([`Session`]): subscribe to the house's time zone
/// and location, subscribe again to everything it tracks (a new session
/// starts with none), say its alerts again, publish its manifest, and
/// subscribe to its learned state.
///
/// On a task of its own, never in the event loop: all of it goes through the
/// client's request queue, which only the loop drains.
pub(crate) async fn on_connect(
    plugin_id: String,
    client: AsyncClient,
    tele: Arc<telemetry::Telemetry>,
    subs: SubscriptionTracker,
    held_alerts: AlertTracker,
    manifest: Option<(String, Value)>,
    learned_state_of: Option<String>,
) {
    // The house's zone, retained, so it arrives within ms; the message
    // handler applies it via `hc_time::init`. QoS 0: late is fine.
    if let Err(e) = tele
        .subscriptions
        .subscribe(&client, "homecore/system/tz", QoS::AtMostOnce)
        .await
    {
        warn!(
            error = %e,
            "Plugin {plugin_id} could not subscribe to homecore/system/tz after connecting: {e}. It keeps the time zone it has; its connection to the broker is usually no longer running, and the next connect tries again"
        );
    }
    // Where the house is (retained), for `house_location`.
    if let Err(e) = tele
        .subscriptions
        .subscribe(&client, hc_types::location::TOPIC, QoS::AtMostOnce)
        .await
    {
        warn!(
            error = %e,
            "Plugin {plugin_id} could not subscribe to {} after connecting: {e}. It keeps the house location it has; its connection to the broker is usually no longer running, and the next connect tries again",
            hc_types::location::TOPIC
        );
    }
    // Re-subscribe to all tracked topics on every (re)connect.
    // With clean_session=true, subscriptions are lost on reconnect.
    let topics: Vec<String> = subs.lock().unwrap().iter().cloned().collect();
    for topic in &topics {
        if let Err(e) = tele
            .subscriptions
            .subscribe(&client, topic.as_str(), QoS::AtLeastOnce)
            .await
        {
            error!(
                topic,
                error = %e,
                "Plugin {plugin_id} could not subscribe again to {topic} after connecting: {e}. Nothing on that topic reaches the plugin; its connection to the broker is usually no longer running, and the next connect tries again"
            );
        }
    }
    if !topics.is_empty() {
        info!(
            count = topics.len(),
            "Subscribed again to {} topics after connecting to homeCore's broker, so commands and settings reach this plugin",
            topics.len()
        );
    }
    // Say the alerts again: a restarted core's broker has forgotten them.
    let alerts: Vec<(String, Vec<u8>)> = held_alerts
        .lock()
        .unwrap()
        .iter()
        .map(|(t, p)| (t.clone(), p.clone()))
        .collect();
    for (topic, payload) in alerts {
        if let Err(e) = client
            .publish(&topic, QoS::AtLeastOnce, true, payload)
            .await
        {
            warn!(
                topic,
                error = %e,
                "Plugin {plugin_id} could not publish its alerts on {topic} again after connecting: {e}. A homeCore that restarted does not show them until the next connect or the next change"
            );
        }
    }
    // The capability manifest, retained so a core that starts later sees it.
    if let Some((manifest_id, manifest)) = manifest {
        let topic = format!("homecore/plugins/{manifest_id}/capabilities");
        let bytes = serde_json::to_vec(&manifest).unwrap_or_default();
        if check_fits(&topic, bytes.len()).is_err() {
            // Said, naming the topic. Sending it would cost the
            // connection, on every reconnect.
        } else if let Err(e) = client.publish(&topic, QoS::AtLeastOnce, true, bytes).await {
            warn!(
                error = %e,
                "Plugin {manifest_id} could not publish its capabilities on {topic} after connecting: {e}. homeCore keeps the ones it had, if any, until the next connect"
            );
        }
    }
    // Learned state: subscribe to the retained doc core owns.
    if let Some(state_id) = learned_state_of {
        let topic = format!("homecore/plugins/{state_id}/state");
        if let Err(e) = tele
            .subscriptions
            .subscribe(&client, &topic, QoS::AtLeastOnce)
            .await
        {
            warn!(
                error = %e,
                "Plugin {state_id} could not subscribe to its learned state on {topic} after connecting: {e}. Its state handler gets no saved state until the next connect"
            );
        }
    }
}

/// The manifest a management handle declares, with its plugin id: the
/// capabilities (or an empty set) with the config schema, settings form,
/// alert kinds and screens riding on it. `None` when it declares none.
pub(crate) fn manifest_for(mgmt: &ManagementHandle) -> Option<(String, Value)> {
    let declared = mgmt.capabilities.is_some()
        || mgmt.config_schema.is_some()
        || mgmt.config_descriptor.is_some()
        || !mgmt.alert_kinds.is_empty()
        || mgmt.ui.is_some();
    if !declared {
        return None;
    }
    manifest_of(
        &mgmt.plugin_id,
        mgmt.capabilities.as_ref(),
        mgmt.config_schema.as_ref(),
        mgmt.config_descriptor.as_ref(),
        &mgmt.alert_kinds,
        mgmt.ui.as_ref(),
    )
}

/// Build a manifest from its parts; `None` (and a warning) when it can't be
/// serialised.
pub(crate) fn manifest_of(
    plugin_id: &str,
    capabilities: Option<&hc_types::Capabilities>,
    config_schema: Option<&Value>,
    config_descriptor: Option<&Value>,
    alert_kinds: &[hc_types::alert::PluginAlertKind],
    ui: Option<&hc_types::plugin_ui::PluginUi>,
) -> Option<(String, Value)> {
    // A schema-only plugin (no actions) still gets a manifest.
    let synthesized;
    let caps = match capabilities {
        Some(c) => c,
        None => {
            synthesized = hc_types::Capabilities {
                spec: "1".into(),
                plugin_id: plugin_id.to_string(),
                actions: Vec::new(),
                api_scopes: Vec::new(),
            };
            &synthesized
        }
    };
    let manifest =
        build_capability_manifest(caps, config_schema, config_descriptor, alert_kinds, ui);
    if manifest.is_null() {
        warn!(
            "Plugin {plugin_id}'s capability manifest could not be turned into JSON, so it is not published: homeCore does not see its actions, settings form or screens. The plugin's declared capabilities need a fix"
        );
        return None;
    }
    Some((plugin_id.to_string(), manifest))
}

/// Make sense of a failed poll: count it, say what it means (a refused
/// login, another client with this id, an oversize message), and how long to
/// wait before trying again — longer after a refused login, which doesn't
/// fix itself in two seconds.
pub(crate) fn after_failure(
    telemetry: &telemetry::Telemetry,
    notices: &PluginNotices,
    plugin_id: &str,
    e: &rumqttc::ConnectionError,
) -> Duration {
    let now = std::time::Instant::now();
    let failure = telemetry::PollFailure::of(e);
    match telemetry.on_failure(now, failure, notices) {
        telemetry::Verdict::LoginRefused {
            reason,
            wait,
            log,
            attempts,
        } => {
            if log {
                warn!(
                    plugin_id = %plugin_id,
                    reason,
                    attempts,
                    retry_in_secs = wait.as_secs(),
                    error = %e,
                    "homeCore's broker refused the login of plugin {plugin_id} ({reason}; {attempts} tries so far): {e}. \
                     Check the plugin's broker password in homeCore. Trying again in {}s, more slowly each time",
                    wait.as_secs()
                );
            } else {
                debug!(reason, attempts, retry_in_secs = wait.as_secs(), error = %e, "Login refused again");
            }
            return wait;
        }
        telemetry::Verdict::Replaced => warn!(
            error = %e,
            "Plugin {plugin_id} was pushed off the broker seconds after connecting ({e}); another client \
             may be using the client id {plugin_id}, such as a second copy of this plugin. Reconnecting in 2 s"
        ),
        telemetry::Verdict::Failed => match e {
            rumqttc::ConnectionError::MqttState(rumqttc::StateError::Deserialization(
                rumqttc::mqttbytes::Error::OutgoingPacketTooLarge { pkt_size, max },
            )) => error!(
                size = pkt_size,
                limit = max,
                "Plugin {plugin_id} tried to send a message of {pkt_size} bytes, more than the {max} homeCore's broker accepts; \
                 it was not sent, and the plugin reconnects in 2 s"
            ),
            _ => warn!(
                error = %e,
                "Plugin {plugin_id} lost or could not make its connection to the broker: {e}. \
                 Trying again in 2 s"
            ),
        },
    }
    Duration::from_secs(2)
}

/// Send a heartbeat every `interval_secs`, soon after a notice changes, and
/// soon after the set of registered devices changes (2 s after the last
/// change of a burst, 5 s after the first at the latest). Stops when the
/// client is gone or the plugin is stopping.
pub(crate) fn spawn_heartbeat(
    client: AsyncClient,
    plugin_id: String,
    version: Option<String>,
    devices: DeviceTracker,
    notices: PluginNotices,
    telemetry: Arc<telemetry::Telemetry>,
    interval_secs: u64,
) {
    let wake = telemetry.wake_handle();
    let watch = Arc::clone(&devices.lock().unwrap().watch);
    let started_at = std::time::Instant::now();
    // The last heartbeat, made when the plugin stops: the same message with
    // `stopping` in it, so homeCore knows this copy is leaving and not to
    // count it as running. Weak, as the watch is held by what it reads.
    {
        let topic = format!("homecore/plugins/{plugin_id}/heartbeat");
        let version = version.clone();
        let devices = Arc::downgrade(&devices);
        let telemetry = Arc::downgrade(&telemetry);
        let notices = notices.clone();
        *watch.last_beat.lock().unwrap() = Some(Box::new(move || {
            let (devices, telemetry) = (devices.upgrade()?, telemetry.upgrade()?);
            let device_count = devices.lock().unwrap().len() as u64;
            let beat = |notices: &[PluginNotice]| -> Result<Vec<u8>> {
                let mut payload = telemetry::heartbeat_payload(
                    version.as_deref(),
                    started_at.elapsed().as_secs(),
                    device_count,
                    notices,
                    &telemetry,
                );
                payload["stopping"] = Value::Bool(true);
                Ok(serde_json::to_vec(&payload)?)
            };
            let bytes = beat(&notices.current()).and_then(|bytes| {
                // Too large with its notices: without them, as any beat.
                if bytes.len() + topic.len() + 7 <= MAX_PUBLISH_BYTES {
                    Ok(bytes)
                } else {
                    beat(&[])
                }
            });
            Some(bytes.map(|bytes| (topic.clone(), bytes)))
        }));
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs.max(1)));
        let mut last_sent: Option<tokio::time::Instant> = None;
        let mut too_large_said = false;
        // A burst of device changes not yet reported: when it began, and
        // when its heartbeat is due.
        let mut burst: Option<(tokio::time::Instant, tokio::time::Instant)> = None;
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = watch.changed.notified() => {
                    if watch.is_stopping() {
                        debug!(plugin_id = %plugin_id, "Plugin stopping; heartbeat stopping");
                        break;
                    }
                    let now = tokio::time::Instant::now();
                    let first = burst.map_or(now, |(first, _)| first);
                    let due = (now + DEVICE_CHANGE_QUIET).min(first + DEVICE_CHANGE_MAX_WAIT);
                    burst = Some((first, due));
                    continue;
                }
                _ = tokio::time::sleep_until(burst.map_or_else(tokio::time::Instant::now, |(_, due)| due)),
                    if burst.is_some() => {}
                _ = wake.notified() => {
                    // A changed notice goes out now, but at most one extra
                    // beat a second however often notices change.
                    let soonest = last_sent
                        .map(|t| t + Duration::from_secs(1))
                        .unwrap_or_else(tokio::time::Instant::now);
                    tokio::time::sleep_until(soonest).await;
                }
            }
            telemetry.evaluate(std::time::Instant::now(), &notices);
            let device_count = devices.lock().unwrap().len() as u64;
            let topic = format!("homecore/plugins/{plugin_id}/heartbeat");
            let beat = |notices: &[PluginNotice]| {
                serde_json::to_vec(&telemetry::heartbeat_payload(
                    version.as_deref(),
                    started_at.elapsed().as_secs(),
                    device_count,
                    notices,
                    &telemetry,
                ))
            };
            let bytes = beat(&notices.current()).and_then(|bytes| {
                if heartbeat_fits(&topic, bytes.len(), &mut too_large_said) {
                    Ok(bytes)
                } else {
                    // Without its notices, so homeCore still hears the plugin
                    // is alive: no heartbeat at all reads as a dead plugin.
                    beat(&[])
                }
            });
            let bytes = match bytes {
                Ok(bytes) => bytes,
                Err(e) => {
                    error!(
                        plugin_id = %plugin_id,
                        error = %e,
                        "Plugin {plugin_id} could not write its heartbeat as JSON: {e}. This one is not sent; the next is tried in {interval_secs} s, and homeCore counts the plugin stopped if they keep failing"
                    );
                    continue;
                }
            };
            // Not once the plugin is stopping: a heartbeat after its goodbye
            // would tell homeCore it is running again.
            let sending = watch.sending.lock().await;
            if watch.is_stopping() {
                debug!(plugin_id = %plugin_id, "Plugin stopping; heartbeat stopping");
                break;
            }
            let sent = client.publish(&topic, QoS::AtMostOnce, false, bytes).await;
            drop(sending);
            // Whatever woke this beat, it carried the device count as it is
            // now: a burst waiting to be reported has been.
            burst = None;
            if sent.is_err() {
                // Only fails once the client's event loop is gone: a heartbeat
                // for a client that no longer exists would tell core a plugin
                // is alive when nothing reads its commands.
                debug!(plugin_id = %plugin_id, "Client gone; heartbeat stopping");
                break;
            }
            last_sent = Some(tokio::time::Instant::now());
        }
    });
}

/// Whether a heartbeat of `len` bytes fits in a message. A heartbeat carries
/// every notice the plugin has raised, so enough long ones made it too large,
/// and it went out anyway: rumqttc refused it and ended the connection, at
/// every beat. Said once when it stops fitting and once when it fits again,
/// not at every beat.
fn heartbeat_fits(topic: &str, len: usize, said: &mut bool) -> bool {
    // Fixed header (≤5), topic length (2); QoS 0 has no packet id.
    let size = len + topic.len() + 7;
    let fits = size <= MAX_PUBLISH_BYTES;
    if !fits && !*said {
        error!(
            topic,
            size,
            limit = MAX_PUBLISH_BYTES,
            "Not sending a heartbeat of {size} bytes on {topic}: homeCore's broker accepts at most {MAX_PUBLISH_BYTES}, and a larger one would cost the connection. The plugin's notices are what make it this large; heartbeats go out without them, so homeCore shows none of this plugin's notices, until they fit again"
        );
    } else if fits && *said {
        info!(
            topic,
            size,
            "Heartbeats on {topic} fit in a message again ({size} bytes) and carry the plugin's notices as before"
        );
    }
    *said = !fits;
    fits
}

/// Unsubscribe from each of `topics`, trying them all; the first failure
/// comes back as an error naming its topic (the caller has already stopped
/// tracking them, so a reconnect doesn't restore them either way).
pub(crate) async fn unsubscribe_topics(client: &AsyncClient, topics: &[&str]) -> Result<()> {
    let mut first: Option<anyhow::Error> = None;
    for topic in topics {
        if let Err(e) = client.unsubscribe(*topic).await {
            warn!(
                topic,
                error = %e,
                "Could not unsubscribe from {topic}: {e}. The plugin's connection to the broker is usually no longer running; the topic is no longer tracked, so the next connect does not subscribe to it again"
            );
            first.get_or_insert_with(|| {
                anyhow::Error::new(e).context(format!("unsubscribe {topic} failed"))
            });
        }
    }
    first.map_or(Ok(()), Err)
}

/// A plugin's device id for `local` (see [`DevicePublisher::device_id`]).
/// The error says which part is wrong: a plugin id that names no valid
/// instance (`plugin.core`, say), or the local id.
fn device_id_of(plugin_id: &str, local: &str) -> Result<String> {
    use hc_types::device_id::{instance_of, valid_instance, INSTANCE_MAX};
    if !valid_instance(instance_of(plugin_id)) {
        anyhow::bail!(
            "plugin id {plugin_id:?} names no valid instance, so its devices can have no ids \
             (plugin.<a-z 0-9 ->, at most {INSTANCE_MAX}, not plugin.core)"
        );
    }
    hc_types::device_id::device_id_for(plugin_id, local).with_context(|| {
        format!("not a valid local device id: {local:?} (a-z 0-9 _ -, at most 64)")
    })
}

/// The topic for `kind` (`state`, `cmd`, …) of a device:
/// `homecore/devices/<instance>/<local id>/<kind>`. Registration refuses an id
/// that isn't `<instance>.<local id>` ([`check_registrable`]), so one reaching
/// here is a bug in the plugin; it comes back as an error naming the id, never
/// a message on some other topic.
pub(crate) fn device_topic(device_id: &str, kind: &str) -> Result<String> {
    hc_types::device_id::device_topic(device_id, kind).with_context(|| {
        format!(
            "device id {device_id:?} has no topics: it isn't `<instance>.<local id>` \
             (build it with device_id(local))"
        )
    })
}

/// Whether `topic` is under `homecore/devices/` but not a device topic
/// (`homecore/devices/<instance>/<local id>/<kind>`), such as the flat
/// `homecore/devices/<id>/cmd` of homeCore before 0.3: said with a warning
/// and not acted on.
pub(crate) fn not_a_device_topic(topic: &str) -> bool {
    if !topic.starts_with("homecore/devices/") {
        return false;
    }
    warn!(
        topic,
        "Ignoring a message on {topic}: it is under homecore/devices/ but is not a device topic \
         (homecore/devices/<instance>/<local id>/<kind>), such as the flat topics of homeCore before 0.3. \
         Whoever sends it should use the device's own topic"
    );
    true
}

/// Whether `plugin_id` may register `device_id`: it must be
/// `<instance>.<local id>` in this plugin's own instance, the only shape that
/// has topics and the only one core accepts from this plugin. Logged here as
/// well as returned, so a plugin that drops the error still leaves a line.
pub(crate) fn check_registrable(plugin_id: &str, device_id: &str) -> Result<()> {
    let instance = hc_types::device_id::instance_of(plugin_id);
    let refused = match hc_types::device_id::split(device_id) {
        Some((owner, _)) if owner == instance => return Ok(()),
        Some((owner, _)) => format!(
            "device id {device_id:?} is instance `{owner}`'s, not this plugin's \
             (`{instance}`): build it with device_id(local)"
        ),
        None => format!(
            "device id {device_id:?} isn't `{instance}.<local id>` (local id: a-z 0-9 _ -, \
             at most 64): build it with device_id(local)"
        ),
    };
    error!(
        plugin_id,
        device_id, "Plugin {plugin_id} is not registering device {device_id}: {refused}"
    );
    anyhow::bail!("not registering the device: {refused}")
}

/// The bytes of a management command's answer, for `topic`. An answer too
/// large to send (an action that returns a whole file, say) used to go to
/// rumqttc as it was, which refused it and ended the connection; the request
/// then timed out with no answer. Now whoever asked gets an error in its
/// place, under the same request id, saying how large the answer was.
fn management_response_bytes(topic: &str, cmd: &Value, resp: &Value) -> Vec<u8> {
    let bytes = match serde_json::to_vec(resp) {
        Ok(bytes) => bytes,
        Err(e) => {
            error!(
                topic,
                error = %e,
                "Could not write the answer to a management command on {topic} as JSON: {e}. Whoever asked gets an error instead"
            );
            return management_error_bytes(cmd, &format!("the plugin's answer is not JSON: {e}"));
        }
    };
    // Logs the topic and the sizes when it does not fit.
    if check_fits(topic, bytes.len()).is_ok() {
        return bytes;
    }
    management_error_bytes(
        cmd,
        &format!(
            "the plugin's answer is {} bytes, more than homeCore's broker accepts ({MAX_PUBLISH_BYTES}); it was not sent",
            bytes.len()
        ),
    )
}

fn management_error_bytes(cmd: &Value, error: &str) -> Vec<u8> {
    json!({
        "request_id": cmd["request_id"].as_str().unwrap_or(""),
        "status": "error",
        "error": error,
    })
    .to_string()
    .into_bytes()
}

/// The largest MQTT packet this client sends. Matches homeCore's broker,
/// which hangs up on a client that sends a larger one (its
/// `max_payload_size`, crates/hc-broker). rumqttc counts the whole packet and
/// the broker only what follows the fixed header, so a packet this client
/// accepts always fits.
pub const MAX_PUBLISH_BYTES: usize = 256 * 1024;

/// Whether a publish of `payload_len` bytes to `topic` fits under
/// [`MAX_PUBLISH_BYTES`]. When it does not, says so naming the topic and
/// returns an error, so the caller does not hand rumqttc a packet it will
/// refuse — which costs the connection and everything queued behind it.
pub(crate) fn check_fits(topic: &str, payload_len: usize) -> Result<()> {
    // Fixed header (≤5), topic length (2), packet id (2).
    let size = payload_len + topic.len() + 9;
    if size > MAX_PUBLISH_BYTES {
        error!(
            topic,
            size,
            limit = MAX_PUBLISH_BYTES,
            "Not sending a message of {size} bytes on {topic}: homeCore's broker accepts at most {MAX_PUBLISH_BYTES}, \
             and a larger one would cost the connection. The caller gets an error; the message must be made smaller"
        );
        anyhow::bail!(
            "{topic}: {size} bytes is more than homeCore's broker accepts ({MAX_PUBLISH_BYTES})"
        );
    }
    Ok(())
}

/// A partial that takes attribute names out of the device's stored state:
/// `{"_hc": {"remove": [...]}}`, for `publish_state_partial`. For names a
/// plugin no longer publishes (moved to the shared vocabulary): homeCore keeps
/// a null in a partial as a null, so sending the old name as null would leave
/// it there.
pub fn removal_patch<'a>(names: impl IntoIterator<Item = &'a str>) -> Value {
    let names: Vec<Value> = names.into_iter().map(|n| Value::String(n.into())).collect();
    serde_json::json!({ "_hc": { "remove": names } })
}

/// An availability payload: `online` / `offline`, or `true` / `false` (also as
/// JSON strings). Empty — a cleared retained topic — and anything else is
/// `None`.
pub fn parse_availability(payload: &[u8]) -> Option<bool> {
    let text = std::str::from_utf8(payload).ok()?.trim().trim_matches('"');
    match text.to_ascii_lowercase().as_str() {
        "online" | "true" => Some(true),
        "offline" | "false" => Some(false),
        _ => None,
    }
}

/// Serialise the capability manifest and inject `config_schema` (which rides on
/// the manifest JSON, not the frozen `Capabilities` type). Returns `Value::Null`
/// if `caps` fails to serialise.
fn build_capability_manifest(
    caps: &hc_types::Capabilities,
    config_schema: Option<&Value>,
    config_descriptor: Option<&Value>,
    alert_kinds: &[hc_types::alert::PluginAlertKind],
    ui: Option<&hc_types::plugin_ui::PluginUi>,
) -> Value {
    match serde_json::to_value(caps) {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                if let Some(ui) = ui {
                    obj.insert("ui".into(), serde_json::to_value(ui).unwrap_or_default());
                }
                if !alert_kinds.is_empty() {
                    obj.insert(
                        "alert_kinds".into(),
                        serde_json::to_value(alert_kinds).unwrap_or_default(),
                    );
                }
                if let Some(schema) = config_schema {
                    obj.insert("config_schema".into(), schema.clone());
                }
                if let Some(descriptor) = config_descriptor {
                    obj.insert("config_descriptor".into(), descriptor.clone());
                }
            }
            v
        }
        Err(_) => Value::Null,
    }
}

/// Top-level management-cmd dispatcher. Handles streaming actions
/// (`action` matches a registered `StreamingAction`), `cancel`, and
/// `respond` before falling through to the sync built-in handler.
async fn dispatch_management_cmd(
    mgmt: &ManagementHandle,
    client: &AsyncClient,
    cmd: &Value,
) -> Value {
    // A piece of a file on its way to an action (`POST /plugins/{id}/upload`).
    if cmd["action"].as_str() == Some("upload_chunk") {
        return upload::chunk(cmd);
    }
    // An action sent a file: it gets a local `file_path`, removed when it
    // has replied.
    if let Some(path) = upload::path_for(cmd) {
        let mut with_file = cmd.clone();
        if let Some(o) = with_file.as_object_mut() {
            o.insert("file_path".into(), json!(path.display().to_string()));
        }
        let reply = Box::pin(dispatch_guarded(mgmt, client, with_file)).await;
        let _ = std::fs::remove_file(&path);
        return reply;
    }
    dispatch_guarded(mgmt, client, cmd.clone()).await
}

/// Run [`dispatch_action`] on a task of its own, so a plugin handler that
/// panics (custom, async or `api_access`) still gets the request an error
/// reply, rather than leaving core to wait out its timeout.
async fn dispatch_guarded(mgmt: &ManagementHandle, client: &AsyncClient, cmd: Value) -> Value {
    let action = cmd["action"].as_str().unwrap_or("").to_string();
    // No plugin code runs answering these (a streaming action's handler has
    // its own task), so they answer as promptly as they always have.
    if matches!(action.as_str(), "cancel" | "respond")
        || mgmt.streaming_actions.contains_key(&action)
    {
        return dispatch_action(mgmt, client, &cmd).await;
    }
    let request_id = cmd["request_id"].as_str().unwrap_or("").to_string();
    let mgmt_id = mgmt.plugin_id.clone();
    let (mgmt, client) = (mgmt.clone(), client.clone());
    match tokio::spawn(async move { dispatch_action(&mgmt, &client, &cmd).await }).await {
        Ok(reply) => reply,
        Err(e) => {
            if e.is_panic() {
                error!(
                    action = %action,
                    request_id = %request_id,
                    "Plugin {}'s handler for the management action {action:?} (request {request_id}) panicked. homeCore is answered with an error; the plugin keeps running, and the panic is a bug in the plugin",
                    mgmt_id
                );
            } else {
                error!(
                    action = %action,
                    request_id = %request_id,
                    error = %e,
                    "Plugin {}'s handler for the management action {action:?} (request {request_id}) was stopped before it finished: {e}. homeCore is answered with an error",
                    mgmt_id
                );
            }
            json!({
                "request_id": request_id,
                "status": "error",
                "error": format!("the plugin failed while handling {action}"),
            })
        }
    }
}

async fn dispatch_action(mgmt: &ManagementHandle, client: &AsyncClient, cmd: &Value) -> Value {
    let action = cmd["action"].as_str().unwrap_or("").to_string();
    let request_id = cmd["request_id"].as_str().unwrap_or("").to_string();

    // `cancel` — flip the cancel flag on the targeted active stream.
    if action == "cancel" {
        let Some(target) = cmd["target_request_id"].as_str() else {
            return json!({
                "request_id": request_id,
                "status": "error",
                "error": "cancel requires target_request_id",
            });
        };
        let found = {
            let map = mgmt.active_streams.lock().unwrap();
            if let Some(entry) = map.get(target) {
                entry
                    .cancel
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        if found {
            return json!({ "request_id": request_id, "status": "ok" });
        } else {
            return json!({
                "request_id": request_id,
                "status": "error",
                "error": "no active stream for target_request_id",
            });
        }
    }

    // `respond` — deliver response payload to the targeted active stream.
    if action == "respond" {
        let Some(target) = cmd["target_request_id"].as_str() else {
            return json!({
                "request_id": request_id,
                "status": "error",
                "error": "respond requires target_request_id",
            });
        };
        let response = cmd
            .get("response")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        let delivered = {
            let map = mgmt.active_streams.lock().unwrap();
            match map.get(target) {
                Some(entry) => entry.respond_tx.send(response).is_ok(),
                None => false,
            }
        };
        if delivered {
            return json!({ "request_id": request_id, "status": "ok" });
        } else {
            return json!({
                "request_id": request_id,
                "status": "error",
                "error": "no active awaiting_user stream for target_request_id",
            });
        }
    }

    // Streaming action match?
    if let Some(streaming_action) = mgmt.streaming_actions.get(&action) {
        return dispatch_streaming_action(mgmt, client, streaming_action, cmd).await;
    }

    // REST access for the plugin: the SDK keeps it, then lets a plugin's own
    // handler answer as it did before the SDK knew the action.
    if action == "api_access" {
        return dispatch_api_access(mgmt, cmd).await;
    }

    // An action answered later, on this task.
    if !BUILT_IN_ACTIONS.contains(&action.as_str()) {
        if let Some(fut) = mgmt.async_handler.as_ref().and_then(|h| h(cmd)) {
            return with_request_id(
                fut.await,
                cmd["request_id"].as_str().unwrap_or("").to_string(),
            );
        }
    }

    // Fall through to synchronous built-ins + custom handler.
    handle_management_cmd(mgmt, cmd)
}

/// A handler's answer with the request's id on it. An answer that is not a
/// JSON object (a string, a list, a number) is the result of a request that
/// worked.
///
/// Only the asynchronous handler's answer was wrapped so: the same value from
/// a [custom handler](ManagementHandle::with_custom_handler) had the id
/// written into it as a key, which panics on anything but an object, so the
/// action was answered "the plugin failed" though it had run.
fn with_request_id(resp: Value, request_id: String) -> Value {
    let mut resp = if resp.is_object() {
        resp
    } else {
        json!({ "status": "ok", "result": resp })
    };
    resp["request_id"] = Value::String(request_id);
    resp
}

/// Keep the REST access core sent, tell the plugin, and answer.
///
/// Precedence: the SDK always keeps a valid grant and calls the
/// `api_access` hook; a plugin's async or custom handler that answers the
/// command supplies the reply; otherwise the SDK replies itself.
async fn dispatch_api_access(mgmt: &ManagementHandle, cmd: &Value) -> Value {
    let request_id = cmd["request_id"].as_str().unwrap_or("").to_string();
    let parsed = ApiAccess::from_cmd(cmd);
    if let Ok(access) = &parsed {
        mgmt.api_access.send_replace(Some(access.clone()));
        info!(
            url = %access.url,
            scopes = access.scopes.len(),
            "homeCore gave plugin {} access to its REST API at {}, with scopes: {}",
            mgmt.plugin_id,
            access.url,
            if access.scopes.is_empty() {
                "none".to_string()
            } else {
                access.scopes.join(", ")
            }
        );
        if let Some(h) = &mgmt.api_access_handler {
            let run = std::panic::AssertUnwindSafe(|| h(access));
            if std::panic::catch_unwind(run).is_err() {
                error!(
                    "Plugin {}'s own handler for its REST API access panicked. The SDK still keeps the access and answers homeCore; the panic is a bug in the plugin",
                    mgmt.plugin_id
                );
            }
        }
    }
    if let Some(fut) = mgmt.async_handler.as_ref().and_then(|h| h(cmd)) {
        return with_request_id(fut.await, request_id);
    }
    if let Some(resp) = mgmt.custom_handler.as_ref().and_then(|h| h(cmd)) {
        return with_request_id(resp, request_id);
    }
    match parsed {
        Ok(_) => json!({ "request_id": request_id, "status": "ok" }),
        Err(e) => json!({ "request_id": request_id, "status": "error", "error": e }),
    }
}

/// Dispatch a streaming action: register state, spawn the closure, and
/// return the sync `accepted` reply with the stream topic.
async fn dispatch_streaming_action(
    mgmt: &ManagementHandle,
    client: &AsyncClient,
    action: &StreamingAction,
    cmd: &Value,
) -> Value {
    let request_id = cmd["request_id"].as_str().unwrap_or("").to_string();
    if request_id.is_empty() {
        return json!({
            "status": "error",
            "error": "streaming action requires request_id on the command",
        });
    }

    // Extract params: everything except action/request_id/target_request_id.
    let params = {
        let mut p = cmd.clone();
        if let Some(obj) = p.as_object_mut() {
            obj.remove("action");
            obj.remove("request_id");
            obj.remove("target_request_id");
            // The caller is on the context, not among the action's params.
            obj.remove("caller");
        }
        p
    };
    let caller = Caller::from_cmd(cmd);

    let stream_topic = format!(
        "homecore/plugins/{}/commands/{}/events",
        mgmt.plugin_id, request_id
    );
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let terminal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (respond_tx, respond_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();

    {
        let mut map = mgmt.active_streams.lock().unwrap();
        map.insert(
            request_id.clone(),
            streaming::ActiveStreamEntry {
                cancel: Arc::clone(&cancel),
                respond_tx,
            },
        );
    }

    let ctx = StreamContext::new(
        request_id.clone(),
        mgmt.plugin_id.clone(),
        action.id.clone(),
        client.clone(),
        Arc::clone(&cancel),
        Arc::clone(&terminal),
        respond_rx,
    )
    .with_caller(caller);
    let clock = ctx.clock();

    let handler = Arc::clone(&action.handler);
    let registry = Arc::clone(&mgmt.active_streams);
    let rid_clone = request_id.clone();
    let topic_clone = stream_topic.clone();
    let terminal_clone = Arc::clone(&terminal);
    let client_clone = client.clone();
    let (plugin_id, action_id) = (mgmt.plugin_id.clone(), action.id.clone());

    tokio::spawn(async move {
        // On a task of its own, so a handler that panics still ends its
        // stream with an error, and leaves the registry, rather than leaving
        // the caller waiting on a stream nobody will finish.
        let result = match tokio::spawn(handler(ctx, params)).await {
            Ok(result) => result,
            Err(e) if e.is_panic() => {
                error!(
                    request_id = %rid_clone,
                    "Plugin {plugin_id}'s streaming action {action_id:?} (request {rid_clone}) panicked. Its stream is ended with an error; the plugin keeps running, and the panic is a bug in the plugin"
                );
                Err(anyhow::anyhow!("the action panicked"))
            }
            Err(e) => Err(anyhow::anyhow!("the action was stopped: {e}")),
        };
        streaming::finalize_stream(
            &client_clone,
            &topic_clone,
            &rid_clone,
            &terminal_clone,
            &clock,
            result,
        )
        .await;
        // Clean up registry entry after finalize — any late cancel/respond
        // after terminal becomes a no-op.
        let mut map = registry.lock().unwrap();
        map.remove(&rid_clone);
    });

    json!({
        "request_id": request_id,
        "status": "accepted",
        "stream_topic": stream_topic,
    })
}

/// Handle a management command and return a JSON response.
fn handle_management_cmd(mgmt: &ManagementHandle, cmd: &Value) -> Value {
    let action = cmd["action"].as_str().unwrap_or("");
    let request_id = cmd["request_id"].as_str().unwrap_or("").to_string();

    match action {
        "ping" => serde_json::json!({
            "request_id": request_id,
            "status": "ok",
        }),
        // A piece of one of the UI's files — or of a file the plugin keeps
        // while it runs — for homeCore to pass on.
        "ui_file" | "plugin_file" => {
            use base64::Engine;
            let (dir, none) = if action == "ui_file" {
                (&mgmt.ui_dir, "no such file: this plugin serves no UI")
            } else {
                (&mgmt.files_dir, "no such file: this plugin keeps no files")
            };
            let Some(ref dir) = dir else {
                return serde_json::json!({
                    "request_id": request_id, "status": "error", "error": none,
                });
            };
            let file = cmd["file"].as_str().unwrap_or("");
            let offset = cmd["offset"].as_u64().unwrap_or(0);
            let max = cmd["max"]
                .as_u64()
                .unwrap_or(128 * 1024)
                .clamp(1, 160 * 1024) as usize;
            match ui::piece(dir, file, offset, max) {
                Ok((bytes, done)) => serde_json::json!({
                    "request_id": request_id,
                    "status": "ok",
                    "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                    "done": done,
                }),
                Err(e) => {
                    serde_json::json!({ "request_id": request_id, "status": "error", "error": e })
                }
            }
        }
        "get_config" => {
            if let Some(ref path) = mgmt.config_path {
                match std::fs::read_to_string(path) {
                    Ok(content) => serde_json::json!({
                        "request_id": request_id,
                        "status": "ok",
                        "data": content,
                    }),
                    Err(e) => serde_json::json!({
                        "request_id": request_id,
                        "status": "error",
                        "error": format!("failed to read config: {e}"),
                    }),
                }
            } else {
                serde_json::json!({
                    "request_id": request_id,
                    "status": "error",
                    "error": "no config path configured",
                })
            }
        }
        "set_config" => {
            if let Some(ref path) = mgmt.config_path {
                let config_str = if let Some(s) = cmd["config"].as_str() {
                    s.to_string()
                } else if let Some(obj) = cmd["config"].as_object() {
                    // JSON object → TOML
                    let toml_val: toml::Value =
                        match serde_json::from_value(Value::Object(obj.clone())) {
                            Ok(v) => v,
                            Err(e) => {
                                return serde_json::json!({
                                    "request_id": request_id,
                                    "status": "error",
                                    "error": format!("invalid config: {e}"),
                                })
                            }
                        };
                    // An error here used to be read as an empty config, which
                    // was then written over the plugin's file.
                    match toml::to_string_pretty(&toml_val) {
                        Ok(text) => text,
                        Err(e) => {
                            return serde_json::json!({
                                "request_id": request_id,
                                "status": "error",
                                "error": format!("the config can't be written as TOML: {e}"),
                            })
                        }
                    }
                } else {
                    return serde_json::json!({
                        "request_id": request_id,
                        "status": "error",
                        "error": "missing 'config' field",
                    });
                };
                // With the lock homeCore takes for its own edits of this
                // file, and moved into place whole: written straight over
                // the file, this could land between homeCore's read and its
                // write and be undone, and a reader could see half of it.
                let path = std::path::Path::new(path);
                let written = {
                    let _held = config_file::lock(path);
                    config_file::write(path, config_str.as_bytes())
                };
                match written {
                    Ok(()) => serde_json::json!({
                        "request_id": request_id,
                        "status": "ok",
                    }),
                    Err(e) => serde_json::json!({
                        "request_id": request_id,
                        "status": "error",
                        "error": format!("failed to write config: {e}"),
                    }),
                }
            } else {
                serde_json::json!({
                    "request_id": request_id,
                    "status": "error",
                    "error": "no config path configured",
                })
            }
        }
        "set_log_level" => {
            let level = cmd["level"].as_str().unwrap_or("info");
            if let Some(ref handle) = mgmt.log_level_handle {
                match handle.set_level(level) {
                    Ok(()) => {
                        info!(
                            level,
                            "Plugin {}'s log level is now {level}, as homeCore asked; no restart needed",
                            mgmt.plugin_id
                        );
                        serde_json::json!({
                            "request_id": request_id,
                            "status": "ok",
                        })
                    }
                    Err(e) => serde_json::json!({
                        "request_id": request_id,
                        "status": "error",
                        "error": e,
                    }),
                }
            } else {
                info!(
                    level,
                    "homeCore asked plugin {} to log at {level}, but it cannot change its log level while running, so the plugin must be restarted for it to take effect",
                    mgmt.plugin_id
                );
                serde_json::json!({
                    "request_id": request_id,
                    "status": "ok",
                    "note": "log level change acknowledged; restart required to take effect",
                })
            }
        }
        _ => {
            if let Some(ref h) = mgmt.custom_handler {
                if let Some(resp) = h(cmd) {
                    return with_request_id(resp, request_id);
                }
            }
            serde_json::json!({
                "request_id": request_id,
                "status": "error",
                "error": format!("unknown action: {action}"),
            })
        }
    }
}

#[cfg(test)]
mod device_snapshot_path_tests {
    use super::*;
    use std::path::Path;

    /// The bug this guards: every plugin derives its snapshot path as a sibling
    /// of its own config, and real deployments keep all plugin configs in one
    /// directory — so the unscoped name collided and plugins unregistered each
    /// other's devices.
    #[test]
    fn two_plugins_in_one_config_dir_get_different_files() {
        let shared = Path::new("/config/plugins/.published-device-ids.json");
        let hue = scoped_device_snapshot_path(shared, "plugin.hue");
        let sonos = scoped_device_snapshot_path(shared, "plugin.sonos");
        assert_ne!(hue, sonos);
        assert_eq!(
            hue,
            Path::new("/config/plugins/.published-device-ids.plugin.hue.json")
        );
    }

    /// Plugin ids contain dots, so a file_stem/extension implementation would
    /// treat "hue" as the extension and mangle the name.
    #[test]
    fn dotted_plugin_id_is_not_mistaken_for_an_extension() {
        let p =
            scoped_device_snapshot_path(Path::new("/c/.published-device-ids.json"), "plugin.hue");
        assert_eq!(p.extension().and_then(|e| e.to_str()), Some("json"));
    }

    #[test]
    fn scoping_is_idempotent() {
        let once =
            scoped_device_snapshot_path(Path::new("/c/.published-device-ids.json"), "plugin.hue");
        let twice = scoped_device_snapshot_path(&once, "plugin.hue");
        assert_eq!(once, twice);
    }

    #[test]
    fn a_copy_keeps_its_own_files() {
        let f = |p: &str, id: &str| super::instance_file(Path::new(p), id, "plugin.zwave");
        assert_eq!(
            f("/c/.zwave-code-names.json", "plugin.zwave"),
            Path::new("/c/.zwave-code-names.json")
        );
        assert_eq!(
            f("/c/.zwave-code-names.json", "plugin.zwave-2"),
            Path::new("/c/.zwave-code-names.zwave-2.json")
        );
        assert_eq!(
            f("/c/.cached-gateway-ip", "plugin.zwave-2"),
            Path::new("/c/.cached-gateway-ip.zwave-2")
        );
        assert_eq!(
            f("/c/backups", "plugin.zwave-2"),
            Path::new("/c/backups.zwave-2")
        );
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    /// Only `<instance>.<local id>` in the plugin's own instance is
    /// registered; anything else is an error the plugin sees, nothing is
    /// sent and nothing is tracked.
    #[tokio::test]
    async fn an_id_without_topics_is_refused_at_registration() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.hue");
        p.client = AsyncClient::from_senders(tx);
        for bad in ["hue_abc", "lutron.10", "hue.A b", "hue."] {
            let err = p
                .register_device_full(bad, "Lamp", None, None, None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(bad), "{err}");
        }
        assert!(rx.try_recv().is_err(), "nothing sent for a refused id");
        assert!(p.known_devices().is_empty());

        p.register_device_full("hue.abc", "Lamp", None, None, None)
            .await
            .unwrap();
        assert!(p.known_devices().contains("hue.abc"));
    }

    /// `device_id` says whether the plugin id or the local id is wrong.
    #[test]
    fn device_id_says_which_part_is_wrong() {
        let err = DevicePublisher::test_instance("plugin.core")
            .device_id("abc")
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("plugin id \"plugin.core\" names no valid instance"),
            "{err}"
        );
        let err = DevicePublisher::test_instance("plugin.hue")
            .device_id("A b")
            .unwrap_err();
        assert!(
            err.to_string().contains("not a valid local device id"),
            "{err}"
        );
    }

    /// Past registration, an id without topics is an error naming it, never
    /// a message on some other topic.
    #[tokio::test]
    async fn publishing_for_an_id_without_topics_is_an_error() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.hue");
        p.client = AsyncClient::from_senders(tx);
        let err = p.publish_state("hue_abc", &json!({})).await.unwrap_err();
        assert!(err.to_string().contains("hue_abc"), "{err}");
        assert!(p.subscribe_commands("hue_abc").await.is_err());
        assert!(p.unregister_device("plugin.hue", "hue_abc").await.is_err());
        assert!(rx.try_recv().is_err());
    }

    /// An unsubscribe the client can't send is an error the plugin sees, not
    /// an `Ok` — and the topics are no longer tracked, so a reconnect doesn't
    /// bring them back.
    #[tokio::test]
    async fn a_failed_unsubscribe_is_an_error() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.thermostat");
        p.client = AsyncClient::from_senders(tx);
        p.subscribe_state("lutron.10").await.unwrap();
        p.subscribe_availability("lutron.10").await.unwrap();
        p.subscribe_schema("lutron.10").await.unwrap();
        drop(rx); // the event loop is gone
        let err = p.unsubscribe_state("lutron.10").await.unwrap_err();
        assert!(
            format!("{err:#}").contains("homecore/devices/lutron/10/state"),
            "{err:#}"
        );
        assert!(p.unsubscribe_availability("lutron.10").await.is_err());
        assert!(p.unsubscribe_schema("lutron.10").await.is_err());
        assert!(p.subscriptions.lock().unwrap().is_empty());
    }

    /// A snapshot from before ids carried their instance loses those ids,
    /// once: the file is written again without them.
    #[test]
    fn a_snapshot_drops_ids_without_an_instance_and_is_rewritten() {
        let dir = std::env::temp_dir().join(format!(
            "hc-sdk-snapshot-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.json");
        std::fs::write(&path, r#"["hue_abc", "hue.abc"]"#).unwrap();
        let mut inner = DeviceTrackerInner::default();
        inner.enable_persistence(path.clone());
        assert_eq!(inner.snapshot(), HashSet::from(["hue.abc".to_string()]));
        let saved: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved, ["hue.abc"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod availability_tests {
    use super::parse_availability;

    /// Core and every SDK publish the words; a hand-written retained message
    /// may be a bool or quoted. A cleared topic is not "offline".
    #[test]
    fn availability_is_read_from_the_words_and_bools() {
        assert_eq!(parse_availability(b"online"), Some(true));
        assert_eq!(parse_availability(b"offline"), Some(false));
        assert_eq!(parse_availability(b" Online\n"), Some(true));
        assert_eq!(parse_availability(b"true"), Some(true));
        assert_eq!(parse_availability(b"\"offline\""), Some(false));
        assert_eq!(parse_availability(b""), None);
        assert_eq!(parse_availability(b"maybe"), None);
    }
}

#[cfg(test)]
mod config_schema_tests {
    use super::*;

    fn caps() -> hc_types::Capabilities {
        hc_types::Capabilities {
            spec: "1".into(),
            plugin_id: "plugin.hue".into(),
            actions: vec![],
            api_scopes: Vec::new(),
        }
    }

    #[test]
    fn manifest_injects_config_schema_when_present() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "poll_interval_secs": { "type": "integer" } }
        });
        let m = build_capability_manifest(&caps(), Some(&schema), None, &[], None);
        assert_eq!(m["plugin_id"], "plugin.hue");
        assert_eq!(m["spec"], "1");
        assert_eq!(m["config_schema"], schema);
    }

    #[test]
    fn manifest_omits_config_schema_when_absent() {
        let m = build_capability_manifest(&caps(), None, None, &[], None);
        assert!(m.get("config_schema").is_none());
        // Base manifest still intact.
        assert_eq!(m["plugin_id"], "plugin.hue");
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;
    use hc_types::NoticeLevel;

    fn handle() -> PluginNotices {
        PluginNotices::test_instance()
    }

    #[test]
    fn raise_dedupes_on_code() {
        // The motivating shape: a plugin re-detects the same condition on every
        // poll and re-raises it. That must update in place, not accumulate — a
        // 30-second heartbeat would otherwise grow the payload without bound.
        let n = handle();
        n.raise(PluginNotice::warning("receiver_unreachable", "first"));
        n.raise(PluginNotice::warning("receiver_unreachable", "second"));
        n.raise(PluginNotice::error("other", "x"));
        let cur = n.current();
        assert_eq!(cur.len(), 2);
        let first = cur
            .iter()
            .find(|x| x.code == "receiver_unreachable")
            .unwrap();
        assert_eq!(first.message, "second", "re-raise must replace, not append");
    }

    #[test]
    fn clear_is_idempotent_and_targeted() {
        // Callers clear unconditionally on the healthy branch, so clearing
        // something never raised must be a no-op rather than a panic.
        let n = handle();
        n.clear("never_raised");
        n.raise(PluginNotice::warning("a", "m"));
        n.raise(PluginNotice::warning("b", "m"));
        n.clear("a");
        n.clear("a");
        let codes: Vec<String> = n.current().into_iter().map(|x| x.code).collect();
        assert_eq!(codes, vec!["b"]);
    }

    #[test]
    fn set_replaces_wholesale() {
        let n = handle();
        n.raise(PluginNotice::warning("old", "m"));
        n.set(vec![PluginNotice::info("new", "m")]);
        let cur = n.current();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].code, "new");
        assert_eq!(cur[0].level, NoticeLevel::Info);
    }

    #[test]
    fn clones_share_one_set() {
        // The handle is cloned into spawned tasks; a condition detected there
        // has to reach the heartbeat task holding a different clone.
        let a = handle();
        let b = a.clone();
        b.raise(PluginNotice::error("from_task", "m"));
        assert_eq!(a.current().len(), 1);
        a.clear("from_task");
        assert!(b.current().is_empty());
    }

    #[test]
    fn empty_set_serialises_as_an_empty_array() {
        // What every plugin that never raises anything sends. Core reads it as
        // "nothing to report", identical to omitting the field.
        let n = handle();
        assert_eq!(serde_json::to_string(&n.current()).unwrap(), "[]");
    }

    #[test]
    fn remedy_survives_the_wire() {
        let n = handle();
        n.raise(PluginNotice::warning("receiver_unreachable", "msg").with_remedy("set bind_addr"));
        let json = serde_json::to_string(&n.current()).unwrap();
        let back: Vec<PluginNotice> = serde_json::from_str(&json).unwrap();
        assert_eq!(back[0].remedy.as_deref(), Some("set bind_addr"));
    }
}

#[cfg(test)]
fn async_and_files_tests_bare() -> ManagementHandle {
    async_and_files_tests::bare()
}

#[cfg(test)]
mod async_and_files_tests {
    use super::*;

    pub(super) fn bare() -> ManagementHandle {
        ManagementHandle {
            plugin_id: "plugin.test".into(),
            config_path: None,
            log_level_handle: None,
            custom_handler: None,
            async_handler: None,
            capabilities: None,
            config_schema: None,
            config_descriptor: None,
            alert_kinds: Vec::new(),
            ui: None,
            ui_dir: None,
            files_dir: None,
            state_handler: None,
            availability_handler: None,
            message_handler: None,
            schema_handler: None,
            streaming_actions: Arc::new(HashMap::new()),
            active_streams: Arc::new(Mutex::new(HashMap::new())),
            stop_handler: None,
            api_access: api_access::new_cell(),
            api_access_handler: None,
        }
    }

    fn client() -> AsyncClient {
        let (c, _el) = AsyncClient::new(MqttOptions::new("t", "127.0.0.1", 1), 8);
        c
    }

    /// An action answered later is answered with its own reply and the
    /// request's id; one it passes on reaches the synchronous handler.
    #[tokio::test]
    async fn an_async_handler_answers_and_passes_on_what_it_does_not_take() {
        let mgmt = bare()
            .with_async_handler(|cmd| {
                (cmd["action"] == "slow").then(|| {
                    Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        json!({ "status": "ok", "answer": 42 })
                    }) as AsyncActionFuture
                })
            })
            .with_custom_handler(|cmd| {
                (cmd["action"] == "quick").then(|| json!({ "status": "ok" }))
            });
        let c = client();
        let r =
            dispatch_management_cmd(&mgmt, &c, &json!({ "action": "slow", "request_id": "r1" }))
                .await;
        assert_eq!(
            (r["answer"].as_i64(), r["request_id"].as_str()),
            (Some(42), Some("r1"))
        );
        let r =
            dispatch_management_cmd(&mgmt, &c, &json!({ "action": "quick", "request_id": "r2" }))
                .await;
        assert_eq!(r["status"], "ok");
        let r =
            dispatch_management_cmd(&mgmt, &c, &json!({ "action": "other", "request_id": "r3" }))
                .await;
        assert_eq!(r["status"], "error");
    }

    /// The built-in actions never reach a plugin's handler, however eager.
    #[tokio::test]
    async fn built_in_actions_never_reach_the_async_handler() {
        let mgmt = bare().with_async_handler(|_| {
            Some(Box::pin(async { json!({ "status": "hijacked" }) }) as AsyncActionFuture)
        });
        let r = dispatch_management_cmd(
            &mgmt,
            &client(),
            &json!({ "action": "ping", "request_id": "p" }),
        )
        .await;
        assert_eq!(r["status"], "ok");
    }

    /// Files the plugin keeps are served from their folder and nowhere else;
    /// a plugin with none says so.
    #[tokio::test]
    async fn plugin_files_come_from_their_folder_only() {
        use base64::Engine;
        let dir = std::env::temp_dir().join(format!("hc-files-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("icons")).unwrap();
        std::fs::write(dir.join("icons/12-5.1.png"), b"PNGDATA").unwrap();
        let c = client();
        let none = dispatch_management_cmd(
            &bare(),
            &c,
            &json!({ "action": "plugin_file", "file": "icons/12-5.1.png" }),
        )
        .await;
        assert!(none["error"].as_str().unwrap().contains("no such file"));

        let mgmt = bare().with_files_dir(&dir);
        let r = dispatch_management_cmd(
            &mgmt,
            &c,
            &json!({ "action": "plugin_file", "file": "icons/12-5.1.png" }),
        )
        .await;
        let data = base64::engine::general_purpose::STANDARD
            .decode(r["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            (data.as_slice(), r["done"].as_bool()),
            (&b"PNGDATA"[..], Some(true))
        );
        let out = dispatch_management_cmd(
            &mgmt,
            &c,
            &json!({ "action": "plugin_file", "file": "../etc/passwd" }),
        )
        .await;
        assert_eq!(out["status"], "error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A handler that panics still answers its request, with an error that
    /// names the action, and the next request is answered as usual.
    #[tokio::test]
    async fn a_handler_that_panics_still_gets_an_error_reply() {
        let mgmt = bare()
            .with_async_handler(|cmd| {
                (cmd["action"] == "boom_async").then(|| {
                    Box::pin(async {
                        if true {
                            panic!("async handler blew up");
                        }
                        json!({})
                    }) as AsyncActionFuture
                })
            })
            .with_custom_handler(|cmd| match cmd["action"].as_str() {
                Some("boom_sync") => panic!("custom handler blew up"),
                Some("fine") => Some(json!({ "status": "ok" })),
                _ => None,
            });
        let c = client();
        for (action, rid) in [("boom_async", "a1"), ("boom_sync", "s1")] {
            let r = tokio::time::timeout(
                Duration::from_secs(5),
                dispatch_management_cmd(&mgmt, &c, &json!({ "action": action, "request_id": rid })),
            )
            .await
            .expect("a reply, not a hang");
            assert_eq!(r["status"], "error", "{action}: {r}");
            assert_eq!(r["request_id"], rid);
            assert_eq!(
                r["error"],
                format!("the plugin failed while handling {action}")
            );
        }
        let r = dispatch_management_cmd(&mgmt, &c, &json!({ "action": "fine", "request_id": "f" }))
            .await;
        assert_eq!(r["status"], "ok");
    }

    /// A custom handler that answered with a string or a list had the
    /// request id written into that as a key, which panics: the action ran
    /// and homeCore was told the plugin had failed. The asynchronous handler's
    /// same answer was already taken as the result.
    #[tokio::test]
    async fn a_custom_handler_may_answer_with_something_other_than_an_object() {
        let mgmt = bare().with_custom_handler(|cmd| match cmd["action"].as_str() {
            Some("text") => Some(json!("done")),
            Some("list") => Some(json!([1, 2])),
            Some("api_access") => Some(json!(true)),
            _ => None,
        });
        let c = client();
        for (action, result) in [
            ("text", json!("done")),
            ("list", json!([1, 2])),
            ("api_access", json!(true)),
        ] {
            let r = dispatch_management_cmd(
                &mgmt,
                &c,
                &json!({ "action": action, "request_id": "r1" }),
            )
            .await;
            assert_eq!(r["status"], "ok", "{action}: {r}");
            assert_eq!(r["result"], result, "{action}: {r}");
            assert_eq!(r["request_id"], "r1");
        }
    }
}

#[cfg(test)]
mod api_access_and_caller_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn bare() -> ManagementHandle {
        async_and_files_tests_bare()
    }

    fn client() -> AsyncClient {
        let (c, _el) = AsyncClient::new(MqttOptions::new("t", "127.0.0.1", 1), 8);
        c
    }

    fn grant(rid: &str) -> Value {
        json!({
            "action": "api_access", "request_id": rid,
            "url": "http://127.0.0.1:8080/api/v1/", "key": "hc_sk_k",
            "scopes": ["devices:read"],
        })
    }

    /// The SDK answers `api_access` itself, keeps it on every clone of the
    /// handle, and calls the hook.
    #[tokio::test]
    async fn the_sdk_answers_api_access_and_keeps_it() {
        let seen = Arc::new(AtomicUsize::new(0));
        let s2 = Arc::clone(&seen);
        let mgmt = bare().with_api_access_handler(move |a| {
            assert_eq!(a.key, "hc_sk_k");
            s2.fetch_add(1, Ordering::SeqCst);
        });
        let watcher = mgmt.clone();
        assert_eq!(watcher.api_access(), None);
        let r = dispatch_management_cmd(&mgmt, &client(), &grant("g1")).await;
        assert_eq!(
            (r["status"].as_str(), r["request_id"].as_str()),
            (Some("ok"), Some("g1"))
        );
        let a = watcher
            .wait_for_api_access(Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(a.url, "http://127.0.0.1:8080/api/v1");
        assert_eq!(a.scopes, vec!["devices:read"]);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn api_access_without_a_key_is_refused_and_not_kept() {
        let mgmt = bare();
        let r = dispatch_management_cmd(
            &mgmt,
            &client(),
            &json!({ "action": "api_access", "request_id": "g", "url": "http://h" }),
        )
        .await;
        assert_eq!(r["status"], "error");
        assert_eq!(r["error"], "api_access needs a url and a key");
        assert_eq!(mgmt.api_access(), None);
    }

    /// A plugin that answered `api_access` itself before the SDK did keeps
    /// its reply, and the SDK still keeps the access.
    #[tokio::test]
    async fn a_custom_handler_that_answers_api_access_still_works() {
        let mgmt = bare().with_custom_handler(|cmd| {
            (cmd["action"] == "api_access").then(|| json!({ "status": "ok", "mine": true }))
        });
        let r = dispatch_management_cmd(&mgmt, &client(), &grant("g2")).await;
        assert_eq!(
            (r["mine"].as_bool(), r["request_id"].as_str()),
            (Some(true), Some("g2"))
        );
        assert!(mgmt.api_access().is_some());

        let mgmt = bare().with_async_handler(|cmd| {
            (cmd["action"] == "api_access").then(|| {
                Box::pin(async { json!({ "status": "ok", "later": 1 }) }) as AsyncActionFuture
            })
        });
        let r = dispatch_management_cmd(&mgmt, &client(), &grant("g3")).await;
        assert_eq!(r["later"], 1);
        assert!(mgmt.api_access().is_some());
    }

    /// A hook that panics does not take the reply down with it.
    #[tokio::test]
    async fn a_panicking_hook_is_contained() {
        let mgmt = bare().with_api_access_handler(|_| panic!("plugin bug"));
        let r = dispatch_management_cmd(&mgmt, &client(), &grant("g4")).await;
        assert_eq!(r["status"], "ok");
    }

    /// A streaming action reads the caller from its context, and the caller
    /// is not among its params.
    #[tokio::test]
    async fn a_stream_gets_the_caller_on_its_context() {
        let (tx, rx) = tokio::sync::oneshot::channel::<(Option<Caller>, Value)>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let action = StreamingAction::new("ask", move |ctx, params| {
            let tx = Arc::clone(&tx);
            async move {
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send((ctx.caller().cloned(), params));
                }
                ctx.complete(json!({})).await
            }
        });
        let mgmt = bare().with_streaming_action(action);
        let r = dispatch_management_cmd(
            &mgmt,
            &client(),
            &json!({
                "action": "ask", "request_id": "s1", "text": "hi",
                "caller": { "uid": "u1", "username": "ann", "role": "user",
                            "scopes": ["devices:read"], "kind": "user" },
            }),
        )
        .await;
        assert_eq!(r["status"], "accepted");
        let (caller, params) = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        let caller = caller.unwrap();
        assert_eq!(caller.username.as_deref(), Some("ann"));
        assert_eq!(params, json!({ "text": "hi" }));
    }

    /// A streaming action that panics still ends its stream, with an error,
    /// and is no longer listed as running.
    #[tokio::test]
    async fn a_panicking_stream_is_ended_with_an_error() {
        let action =
            StreamingAction::new("boom", |_ctx, _params| async move { panic!("plugin bug") });
        let mgmt = bare().with_streaming_action(action);
        let (tx, rx) = flume::unbounded();
        let client = AsyncClient::from_senders(tx);
        let r = dispatch_management_cmd(
            &mgmt,
            &client,
            &json!({ "action": "boom", "request_id": "s9" }),
        )
        .await;
        assert_eq!(r["status"], "accepted");
        let mut terminal = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            terminal = rx.try_iter().find_map(|req| match req {
                rumqttc::Request::Publish(p) if !p.payload.is_empty() => {
                    serde_json::from_slice::<Value>(&p.payload).ok()
                }
                _ => None,
            });
            if terminal.is_some() {
                break;
            }
        }
        let terminal = terminal.expect("the stream must end");
        assert_eq!(terminal["stage"], "error");
        assert!(terminal["message"].as_str().unwrap().contains("panicked"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(mgmt.active_streams.lock().unwrap().is_empty());
    }

    /// Immediate actions read the caller from the command they are given.
    #[test]
    fn an_immediate_action_reads_the_caller_from_its_command() {
        let cmd = json!({ "action": "x", "caller": { "role": "admin", "kind": "local_admin" } });
        assert_eq!(
            Caller::from_cmd(&cmd).unwrap().role.as_deref(),
            Some("admin")
        );
    }
}

#[cfg(test)]
mod house_location_tests {
    use super::*;

    #[tokio::test]
    async fn the_house_is_known_once_core_has_said() {
        let here = HouseLocation {
            latitude: 38.9072,
            longitude: -77.0369,
        };
        set_house_location(here);
        assert_eq!(house_location(), Some(here));
        assert_eq!(
            wait_house_location(Duration::from_millis(10)).await,
            Some(here)
        );
    }
}

#[cfg(test)]
mod robustness_tests {
    use super::*;
    use rumqttc::Request;

    fn config(id: &str, port: u16) -> PluginConfig {
        PluginConfig {
            broker_host: "127.0.0.1".into(),
            broker_port: port,
            plugin_id: id.into(),
            password: String::new(),
        }
    }

    #[tokio::test]
    async fn a_second_connect_with_a_live_id_fails_and_says_why() {
        // No broker needed: connect only builds the client; the network is
        // touched once a run loop polls it.
        let first = PluginClient::connect(config("plugin.guard-test", 1))
            .await
            .unwrap();
        let err = match PluginClient::connect(config("plugin.guard-test", 1)).await {
            Ok(_) => panic!("a second client with a live id must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("already connected"), "{err}");
        assert!(err.contains("push the first off the broker"), "{err}");
        drop(first);
        // Released with the client.
        PluginClient::connect(config("plugin.guard-test", 1))
            .await
            .expect("the id is free again once the first client is dropped");
    }

    /// homeCore's own broker on a free port, accepting `plugin.*` with `pw`.
    fn real_broker() -> u16 {
        use std::sync::Arc;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        hc_broker::Broker::new(hc_broker::BrokerConfig {
            host: "127.0.0.1".into(),
            port,
            v5_port: None,
            clients: vec![hc_broker::ClientAcl {
                client_id: "internal.core".into(),
                password: "core-pw".into(),
                allow_pub: vec![],
                allow_sub: vec![],
            }],
            live_logins: Some(hc_broker::LiveLogins(Arc::new(|_, _, pass| pass == "pw"))),
            ..Default::default()
        })
        .spawn()
        .unwrap();
        port
    }

    async fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
        let until = tokio::time::Instant::now() + Duration::from_secs(secs);
        while !done() {
            assert!(
                tokio::time::Instant::now() < until,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A service that handles its own messages: the SDK drives the session,
    /// the service hears a command for its device, and a shutdown marks the
    /// device offline before the session ends.
    #[tokio::test]
    async fn a_session_the_sdk_drives_carries_commands_and_says_goodbye() {
        let port = real_broker();
        let mut opts = MqttOptions::new("plugin.driven", "127.0.0.1", port);
        opts.set_credentials("plugin.driven", "pw");
        opts.set_keep_alive(Duration::from_secs(5));
        let client = PluginClient::with_mqtt_options("plugin.driven", opts, 64).unwrap();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let h = Arc::clone(&heard);
        let driver = client.start_mqtt(move |event| {
            if let Ok(rumqttc::Event::Incoming(Packet::Publish(p))) = event {
                if let Some(cmd) = command_of(&p) {
                    h.lock().unwrap().push(cmd);
                }
            }
        });
        let mut connected = driver.connected();
        tokio::time::timeout(Duration::from_secs(10), connected.wait_for(|c| *c))
            .await
            .expect("connected")
            .unwrap();
        let publisher = driver.session().publisher();
        publisher
            .register_device_full("driven.d1", "Driven", Some("switch"), None, None)
            .await
            .unwrap();
        publisher.subscribe_commands("driven.d1").await.unwrap();
        publisher
            .publish_availability("driven.d1", true)
            .await
            .unwrap();

        // A watcher as homeCore: send a command, then see the goodbye.
        let mut wopts = MqttOptions::new("internal.core", "127.0.0.1", port);
        wopts.set_credentials("internal.core", "core-pw");
        let (watcher, mut wloop) = AsyncClient::new(wopts, 16);
        watcher
            .subscribe("homecore/devices/driven/d1/availability", QoS::AtLeastOnce)
            .await
            .unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s = Arc::clone(&seen);
        let wtask = tokio::spawn(async move {
            while let Ok(e) = wloop.poll().await {
                if let rumqttc::Event::Incoming(Packet::Publish(p)) = e {
                    s.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&p.payload).into_owned());
                }
            }
        });
        wait_for("the watcher to see online", 10, || {
            seen.lock().unwrap().iter().any(|v| v == "online")
        })
        .await;
        watcher
            .publish(
                "homecore/devices/driven/d1/cmd",
                QoS::AtLeastOnce,
                false,
                br#"{"on":true}"#.to_vec(),
            )
            .await
            .unwrap();
        wait_for("the command", 10, || !heard.lock().unwrap().is_empty()).await;
        assert_eq!(
            heard.lock().unwrap()[0],
            ("driven.d1".to_string(), json!({"on": true}))
        );

        driver.shutdown().await;
        wait_for("the goodbye", 10, || {
            seen.lock().unwrap().last().map(String::as_str) == Some("offline")
        })
        .await;
        wtask.abort();
    }

    /// As homeCore: follow `topics` on the broker and collect what arrives,
    /// as `topic payload`.
    async fn watch(port: u16, id: &str, topics: &[&str]) -> Arc<Mutex<Vec<String>>> {
        let mut opts = MqttOptions::new(id, "127.0.0.1", port);
        opts.set_credentials(id, "pw");
        let (watcher, mut wloop) = AsyncClient::new(opts, 16);
        for topic in topics {
            watcher.subscribe(*topic, QoS::AtLeastOnce).await.unwrap();
        }
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s = Arc::clone(&seen);
        let subscribed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let acks = Arc::clone(&subscribed);
        tokio::spawn(async move {
            // Holds the client, so its requests keep being served.
            let _watcher = watcher;
            while let Ok(e) = wloop.poll().await {
                match e {
                    rumqttc::Event::Incoming(Packet::Publish(p)) => s.lock().unwrap().push(
                        format!("{} {}", p.topic, String::from_utf8_lossy(&p.payload)),
                    ),
                    rumqttc::Event::Incoming(Packet::SubAck(_)) => {
                        acks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        });
        let wanted = topics.len();
        wait_for("the watcher's subscriptions", 10, || {
            subscribed.load(std::sync::atomic::Ordering::SeqCst) >= wanted
        })
        .await;
        seen
    }

    /// A relay between a client and the broker that can lose what the client
    /// sends and then hang up, as a network that fails does.
    struct Relay {
        port: u16,
        losing: Arc<std::sync::atomic::AtomicBool>,
        links: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    }

    impl Relay {
        async fn to(broker_port: u16) -> Self {
            use std::sync::atomic::{AtomicBool, Ordering};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let losing = Arc::new(AtomicBool::new(false));
            let links = Arc::new(Mutex::new(Vec::new()));
            let (lose, all) = (Arc::clone(&losing), Arc::clone(&links));
            tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    let lose = Arc::clone(&lose);
                    let link = tokio::spawn(async move {
                        let Ok(mut broker) =
                            tokio::net::TcpStream::connect(("127.0.0.1", broker_port)).await
                        else {
                            return;
                        };
                        let (mut up, mut down) = ([0u8; 4096], [0u8; 4096]);
                        loop {
                            tokio::select! {
                                n = client.read(&mut up) => match n {
                                    Ok(n) if n > 0 => {
                                        if !lose.load(Ordering::SeqCst)
                                            && broker.write_all(&up[..n]).await.is_err()
                                        {
                                            return;
                                        }
                                    }
                                    _ => return,
                                },
                                n = broker.read(&mut down) => match n {
                                    Ok(n) if n > 0 => {
                                        if client.write_all(&down[..n]).await.is_err() {
                                            return;
                                        }
                                    }
                                    _ => return,
                                },
                            }
                        }
                    });
                    all.lock().unwrap().push(link);
                }
            });
            Self {
                port,
                losing,
                links,
            }
        }

        /// From now on, what the client sends goes nowhere.
        fn lose_what_is_sent(&self) {
            self.losing.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        /// Hang up on every connection; new ones work again.
        fn hang_up(&self) {
            for link in self.links.lock().unwrap().drain(..) {
                link.abort();
            }
            self.losing
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// What a plugin had sent and not had acknowledged when its connection
    /// failed never reached homeCore: rumqttc sets it aside for the session
    /// to resume, and a plugin's session is a new one, which empties it. A
    /// device's state and a command's result were lost without a word.
    #[tokio::test]
    async fn what_a_failed_connection_left_unsent_arrives_on_the_next_one() {
        let port = real_broker();
        let relay = Relay::to(port).await;
        let seen = watch(
            port,
            "plugin.resend-watch",
            &[
                "homecore/devices/resend/d1/state",
                "homecore/devices/resend/d1/cmd/result",
            ],
        )
        .await;

        let mut opts = MqttOptions::new("plugin.resend", "127.0.0.1", relay.port);
        opts.set_credentials("plugin.resend", "pw");
        opts.set_keep_alive(Duration::from_secs(5));
        let client = PluginClient::with_mqtt_options("plugin.resend", opts, 64).unwrap();
        let driver = client.start_mqtt(|_| {});
        let mut connected = driver.connected();
        tokio::time::timeout(Duration::from_secs(10), connected.wait_for(|c| *c))
            .await
            .expect("connected")
            .unwrap();
        let publisher = driver.session().publisher();
        publisher
            .register_device_full("resend.d1", "Resend", Some("switch"), None, None)
            .await
            .unwrap();
        publisher
            .publish_state("resend.d1", &json!({"n": 1}))
            .await
            .unwrap();
        let has = |seen: &Arc<Mutex<Vec<String>>>, what: &str| {
            seen.lock().unwrap().iter().any(|line| line.contains(what))
        };
        wait_for("the first state", 10, || has(&seen, r#""n":1"#)).await;

        // The network stops carrying what the plugin sends, then drops.
        relay.lose_what_is_sent();
        publisher
            .publish_state("resend.d1", &json!({"n": 2}))
            .await
            .unwrap();
        publisher
            .publish_command_result("resend.d1", &CommandResult::ok())
            .await
            .unwrap();
        publisher
            .publish_state("resend.d1", &json!({"n": 3}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        relay.hang_up();

        wait_for("the latest state after reconnecting", 20, || {
            has(&seen, r#""n":3"#)
        })
        .await;
        wait_for("the command's result after reconnecting", 10, || {
            has(&seen, "cmd/result")
        })
        .await;
        // The broker keeps one state per device: the older of the two is
        // not sent again to be replaced at once.
        assert!(!has(&seen, r#""n":2"#), "{:?}", seen.lock().unwrap());
        driver.shutdown().await;
    }

    /// A plugin that is killed says no goodbye. The broker says it for the
    /// plugin, from the Last Will the plugin connected with.
    #[tokio::test]
    async fn a_plugin_that_dies_is_reported_offline_by_the_broker() {
        let port = real_broker();
        let seen = watch(
            port,
            "plugin.will-watch",
            &["homecore/plugins/plugin.will-test/status"],
        )
        .await;
        let mut cfg = config("plugin.will-test", port);
        cfg.password = "pw".into();
        let mut client = PluginClient::connect(cfg).await.unwrap();
        // Poll by hand until connected, then drop the connection with no
        // DISCONNECT, as a killed process does.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(rumqttc::Event::Incoming(Packet::ConnAck(_))) =
                    client.eventloop.poll().await
                {
                    break;
                }
            }
        })
        .await
        .expect("connected");
        assert!(seen.lock().unwrap().is_empty());
        drop(client);
        wait_for("the broker to publish the plugin's will", 10, || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|line| line == "homecore/plugins/plugin.will-test/status offline")
        })
        .await;
    }

    #[tokio::test]
    async fn a_wrong_password_on_homecores_broker_reads_as_a_refused_login() {
        // rumqttd sends no CONNACK on a failed login; it hangs up. The plugin
        // must still work out that its login is refused, not retry every two
        // seconds for ever in silence, and never take it for being replaced.
        let port = real_broker();
        let mut cfg = config("plugin.wrongpw", port);
        cfg.password = "wrong".into();
        let client = PluginClient::connect(cfg).await.unwrap();
        let notices = client.notices();
        let telemetry = Arc::clone(&client.telemetry);
        let run = tokio::spawn(client.run(|_, _| {}));
        wait_for("login_refused", 20, || {
            notices
                .current()
                .iter()
                .any(|n| n.code == telemetry::NOTICE_LOGIN_REFUSED)
        })
        .await;
        assert_eq!(
            telemetry
                .connects
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert_eq!(
            telemetry
                .replaced
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        run.abort();
    }

    #[tokio::test]
    async fn a_broker_that_is_not_there_is_not_a_refused_login() {
        // Nothing listens on the port: the login is never tried.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cfg = config("plugin.nobroker", port);
        cfg.password = "pw".into();
        let client = PluginClient::connect(cfg).await.unwrap();
        let notices = client.notices();
        let run = tokio::spawn(client.run(|_, _| {}));
        // Long enough for four attempts two seconds apart.
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(notices.current().is_empty(), "{:?}", notices.current());
        run.abort();
    }

    #[tokio::test]
    async fn a_publish_over_the_brokers_limit_is_refused_here_and_is_not_replaced() {
        let port = real_broker();
        let mut cfg = config("plugin.big", port);
        cfg.password = "pw".into();
        let client = PluginClient::connect(cfg).await.unwrap();
        let publisher = client.device_publisher();
        let raw = client.mqtt_client();
        let telemetry = Arc::clone(&client.telemetry);
        let run = tokio::spawn(client.run(|_, _| {}));
        let connects = || {
            telemetry
                .connects
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        wait_for("first connect", 10, || connects() >= 1).await;

        // Through the SDK: refused before it is sent, naming the topic.
        let big = json!({ "blob": "x".repeat(300_000) });
        let err = publisher.publish_state("big.dev", &big).await.unwrap_err();
        assert!(
            err.to_string().contains("homecore/devices/big/dev/state"),
            "{err}"
        );
        assert_eq!(connects(), 1, "the connection is untouched");

        // Past the SDK, straight to rumqttc: refused on this side, which
        // costs the connection — but that is not being replaced.
        raw.publish(
            "homecore/devices/big/dev/state",
            QoS::AtLeastOnce,
            false,
            vec![b'x'; 300_000],
        )
        .await
        .unwrap();
        wait_for("reconnect", 10, || connects() >= 2).await;
        assert_eq!(
            telemetry
                .replaced
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        run.abort();
    }

    #[tokio::test]
    async fn a_changed_notice_wakes_the_heartbeat_and_an_unchanged_one_does_not() {
        let n = PluginNotices::test_instance();
        n.raise(PluginNotice::error("x", "m"));
        tokio::time::timeout(Duration::from_millis(100), n.wake.notified())
            .await
            .expect("raise wakes");
        // Raised again, word for word: nothing to send.
        n.raise(PluginNotice::error("x", "m"));
        n.clear("never_raised");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), n.wake.notified())
                .await
                .is_err(),
            "an unchanged set must not wake the heartbeat"
        );
        n.clear("x");
        tokio::time::timeout(Duration::from_millis(100), n.wake.notified())
            .await
            .expect("clear wakes");
    }

    #[test]
    fn a_plugin_setting_its_notices_keeps_the_sdks_own() {
        let n = PluginNotices::test_instance();
        n.raise(PluginNotice::error(
            telemetry::NOTICE_SUBSCRIPTION_REFUSED,
            "refused",
        ));
        n.raise(PluginNotice::error("sensor_stale", "old"));
        n.set(vec![PluginNotice::error("bridge_down", "down")]);
        let mut codes: Vec<String> = n
            .inner
            .lock()
            .unwrap()
            .iter()
            .map(|x| x.code.clone())
            .collect();
        codes.sort();
        assert_eq!(codes, ["bridge_down", "subscription_refused"]);
        n.clear_all();
        let codes: Vec<String> = n
            .inner
            .lock()
            .unwrap()
            .iter()
            .map(|x| x.code.clone())
            .collect();
        assert_eq!(codes, ["subscription_refused"]);
    }

    /// Heartbeats the client sends, read back from its request queue.
    fn heartbeats(rx: &flume::Receiver<Request>) -> Vec<Value> {
        rx.try_iter()
            .filter_map(|r| match r {
                Request::Publish(p) if p.topic.ends_with("/heartbeat") => {
                    serde_json::from_slice(&p.payload).ok()
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_raised_notice_reaches_core_in_seconds_with_the_contract_fields() {
        let mut client = PluginClient::connect(config("plugin.wake-test", 2))
            .await
            .unwrap();
        let (tx, rx) = flume::unbounded();
        client.client = AsyncClient::from_senders(tx);
        let notices = client.notices();
        client.dropped_commands().record("dev1", "queue full");
        client.diagnostics().set("upstream", "ok");
        // An hour between regular beats: anything after the first is a wake.
        let _mgmt = client
            .enable_management(3600, Some("9.9.9".into()), None, None)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let first = heartbeats(&rx);
        assert_eq!(first.len(), 1, "the interval's immediate first beat");
        assert_eq!(first[0]["dropped_commands"], 1);
        assert_eq!(first[0]["connects"], 0);
        assert_eq!(first[0]["replaced"], 0);
        assert_eq!(first[0]["pid"], std::process::id());
        assert_eq!(first[0]["instance_id"], instance_id());
        assert_eq!(first[0]["diagnostics"]["upstream"], "ok");

        notices.raise(PluginNotice::error("upstream_down", "gone"));
        let mut woke = Vec::new();
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            woke = heartbeats(&rx);
            if !woke.is_empty() {
                break;
            }
        }
        assert_eq!(woke.len(), 1, "one extra beat for the notice");
        assert_eq!(woke[0]["notices"][0]["code"], "upstream_down");
    }

    /// A client with management on, an hour between regular beats, whose
    /// requests the test reads back. The first, immediate beat is read off.
    async fn device_beat_client(id: &str, port: u16) -> (PluginClient, flume::Receiver<Request>) {
        let mut client = PluginClient::connect(config(id, port)).await.unwrap();
        let (tx, rx) = flume::unbounded();
        client.client = AsyncClient::from_senders(tx);
        let _mgmt = client
            .enable_management(3600, None, None, None)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let first = heartbeats(&rx);
        assert_eq!(first.len(), 1, "the interval's immediate first beat");
        assert_eq!(first[0]["device_count"], 0);
        (client, rx)
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_registrations_sends_one_heartbeat_with_the_new_count() {
        let (client, rx) = device_beat_client("plugin.devbeat-burst", 4).await;
        for i in 0..60 {
            client
                .register_device(&format!("devbeat-burst.d{i}"), "Lamp", json!({}))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // 2 s after the last change, not before.
        tokio::time::sleep(Duration::from_millis(1900)).await;
        assert!(heartbeats(&rx).is_empty(), "still inside the quiet time");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let beats = heartbeats(&rx);
        assert_eq!(beats.len(), 1, "one extra beat for the whole burst");
        assert_eq!(beats[0]["device_count"], 60);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(heartbeats(&rx).is_empty(), "and no more after it");
    }

    #[tokio::test(start_paused = true)]
    async fn changes_that_keep_coming_are_reported_within_five_seconds() {
        let (client, rx) = device_beat_client("plugin.devbeat-long", 4).await;
        // One a second never leaves 2 quiet seconds.
        for i in 0..5 {
            client
                .register_device(&format!("devbeat-long.d{i}"), "Lamp", json!({}))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(heartbeats(&rx).is_empty(), "4.9 s into the burst");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let beats = heartbeats(&rx);
        assert_eq!(beats.len(), 1, "5 s after the first change");
        assert_eq!(beats[0]["device_count"], 5);
    }

    #[tokio::test(start_paused = true)]
    async fn registering_a_known_device_again_sends_no_extra_heartbeat() {
        let (client, rx) = device_beat_client("plugin.devbeat-same", 4).await;
        client
            .register_device("devbeat-same.a", "Lamp", json!({}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(heartbeats(&rx).len(), 1);
        client
            .register_device("devbeat-same.a", "Lamp", json!({}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(heartbeats(&rx).is_empty(), "the set did not change");
    }

    #[tokio::test(start_paused = true)]
    async fn removing_a_device_sends_one_heartbeat_with_the_new_count() {
        let (client, rx) = device_beat_client("plugin.devbeat-gone", 4).await;
        for id in ["devbeat-gone.a", "devbeat-gone.b"] {
            client.register_device(id, "Lamp", json!({})).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(6)).await;
        let beats = heartbeats(&rx);
        assert_eq!(beats.len(), 1);
        assert_eq!(beats[0]["device_count"], 2);
        client.unregister_device("devbeat-gone.a").await.unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        let beats = heartbeats(&rx);
        assert_eq!(beats.len(), 1, "one extra beat for the removal");
        assert_eq!(beats[0]["device_count"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopping_plugin_sends_no_heartbeat_after_its_goodbye() {
        let (client, rx) = device_beat_client("plugin.devbeat-stop", 4).await;
        client
            .register_device("devbeat-stop.a", "Lamp", json!({}))
            .await
            .unwrap();
        // The extra beat is pending when the plugin is asked to stop.
        tokio::time::sleep(Duration::from_millis(500)).await;
        stopping::goodbye(
            client.client.clone(),
            "plugin.devbeat-stop".into(),
            Arc::clone(&client.devices),
            None,
        )
        .await;
        // Past the extra beat's time and past several regular ones.
        tokio::time::sleep(Duration::from_secs(4 * 3600)).await;
        let said: Vec<(String, Vec<u8>)> = rx
            .try_iter()
            .filter_map(|r| match r {
                Request::Publish(p) => Some((p.topic, p.payload.to_vec())),
                _ => None,
            })
            .collect();
        let topics: Vec<&str> = said.iter().map(|(t, _)| t.as_str()).collect();
        // The one last heartbeat first, then the device offline and the
        // plugin offline, and nothing after.
        let n = topics.len();
        assert_eq!(
            topics[n - 3..],
            [
                "homecore/plugins/plugin.devbeat-stop/heartbeat",
                "homecore/devices/devbeat-stop/a/availability",
                "homecore/plugins/plugin.devbeat-stop/status",
            ],
            "{topics:?}"
        );
        let beats: Vec<Value> = said
            .iter()
            .filter(|(t, _)| t.ends_with("/heartbeat"))
            .map(|(_, p)| serde_json::from_slice(p).unwrap())
            .collect();
        assert_eq!(beats.len(), 1, "only the stopping beat follows the stop");
        assert_eq!(beats[0]["stopping"], true);
        assert_eq!(beats[0]["device_count"], 1);
        assert_eq!(beats[0]["instance_id"], instance_id());
        assert_eq!(beats[0]["pid"], std::process::id());
    }

    /// An ordinary heartbeat has no `stopping` in it.
    #[tokio::test(start_paused = true)]
    async fn a_running_plugins_heartbeats_do_not_say_stopping() {
        let (client, rx) = device_beat_client("plugin.devbeat-run", 4).await;
        client
            .register_device("devbeat-run.a", "Lamp", json!({}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        let beats = heartbeats(&rx);
        assert_eq!(beats.len(), 1);
        assert!(beats[0].get("stopping").is_none(), "{}", beats[0]);
    }

    #[tokio::test]
    async fn the_heartbeat_stops_when_the_client_is_dropped() {
        // A client whose event loop is gone can no longer read commands; its
        // heartbeat must not go on saying it is alive.
        let client = PluginClient::connect(config("plugin.hb-stop-test", 3))
            .await
            .unwrap();
        let _mgmt = client.enable_management(1, None, None, None).await.unwrap();
        let wake = client.telemetry.wake_handle();
        let weak = Arc::downgrade(&client.telemetry);
        drop(client);
        wake.notify_one();
        let mut gone = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if weak.strong_count() == 0 {
                gone = true;
                break;
            }
        }
        assert!(
            gone,
            "the heartbeat task should end and let go of the client's state"
        );
    }

    /// A scoped reconcile retires only the stale devices in its scope: the
    /// devices behind another bridge stay, whatever `live` says.
    #[tokio::test]
    async fn a_scoped_reconcile_leaves_other_bridges_devices_alone() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.hue");
        p.client = AsyncClient::from_senders(tx);
        for id in ["hue.a_1", "hue.a_2", "hue.b_1"] {
            p.register_device_full(id, id, None, None, None)
                .await
                .unwrap();
        }
        while rx.try_recv().is_ok() {}

        // Bridge a answered with only one of its devices; b didn't answer.
        let live: HashSet<String> = ["hue.a_1".to_string()].into();
        let report = p
            .reconcile_devices_in_scope(live, |id| id.starts_with("hue.a_"))
            .await
            .unwrap();
        assert_eq!(report.stale_unregistered, ["hue.a_2"]);
        let known = p.devices.lock().unwrap().snapshot();
        assert!(known.contains("hue.a_1") && known.contains("hue.b_1"));
        assert!(!known.contains("hue.a_2"));
        let unregistered: Vec<String> = rx
            .try_iter()
            .filter_map(|r| match r {
                rumqttc::Request::Publish(p) if p.topic.ends_with("/unregister") => {
                    serde_json::from_slice::<Value>(&p.payload).ok()
                }
                _ => None,
            })
            .filter_map(|v| v["device_id"].as_str().map(str::to_string))
            .collect();
        assert_eq!(unregistered, ["hue.a_2"]);
    }

    #[tokio::test]
    async fn publish_command_result_goes_to_the_cmd_result_topic() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.test");
        p.client = AsyncClient::from_senders(tx);
        p.publish_command_result(
            "light.a",
            &CommandResult::failed("unreachable", "No answer"),
        )
        .await
        .unwrap();
        match rx.try_recv().unwrap() {
            Request::Publish(pb) => {
                assert_eq!(pb.topic, "homecore/devices/light/a/cmd/result");
                assert_eq!(pb.qos, QoS::AtLeastOnce);
                assert!(!pb.retain);
                let v: Value = serde_json::from_slice(&pb.payload).unwrap();
                assert_eq!(
                    v,
                    json!({"ok": false, "code": "unreachable", "message": "No answer"})
                );
            }
            other => panic!("expected a publish, got {other:?}"),
        }
    }

    /// These went to rumqttc whatever their size. One over the broker's
    /// limit is refused there and ends the connection, with everything
    /// queued behind it.
    #[tokio::test]
    async fn messages_too_large_for_the_broker_are_refused_not_sent() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.test");
        p.client = AsyncClient::from_senders(tx);
        let big = "x".repeat(MAX_PUBLISH_BYTES);

        let e = p
            .publish_command_result("light.a", &CommandResult::failed("failed", big.clone()))
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("homecore/devices/light/a/cmd/result"),
            "{e}"
        );
        let e = p
            .publish_topic("espresense/rooms/kitchen/set", big.as_bytes(), false)
            .await
            .unwrap_err();
        assert!(
            e.to_string().contains("espresense/rooms/kitchen/set"),
            "{e}"
        );
        let e = p.publish_plugin_status(&big).await.unwrap_err();
        assert!(
            e.to_string()
                .contains("homecore/plugins/plugin.test/status"),
            "{e}"
        );
        assert!(rx.try_recv().is_err(), "nothing may be queued");
    }

    /// An action's answer too large to send cost the connection, and the
    /// request timed out. Whoever asked now gets an error under its id.
    #[test]
    fn a_management_answer_too_large_for_the_broker_becomes_an_error_answer() {
        let topic = "homecore/plugins/plugin.test/manage/response";
        let cmd = json!({"action": "export", "request_id": "r-7"});
        let big =
            json!({"request_id": "r-7", "status": "ok", "data": "x".repeat(MAX_PUBLISH_BYTES)});
        let bytes = management_response_bytes(topic, &cmd, &big);
        let sent: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(sent["request_id"], "r-7");
        assert_eq!(sent["status"], "error");
        assert!(sent["error"]
            .as_str()
            .unwrap()
            .contains("more than homeCore's broker accepts"));

        let small = json!({"request_id": "r-7", "status": "ok"});
        let bytes = management_response_bytes(topic, &cmd, &small);
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), small);
    }

    /// Said once when heartbeats stop fitting and once when they fit again.
    #[test]
    fn a_heartbeat_too_large_for_the_broker_is_not_sent_as_it_is() {
        let topic = "homecore/plugins/plugin.test/heartbeat";
        let mut said = false;
        assert!(heartbeat_fits(topic, 400, &mut said));
        assert!(!said);
        assert!(!heartbeat_fits(topic, MAX_PUBLISH_BYTES, &mut said));
        assert!(said);
        assert!(!heartbeat_fits(topic, MAX_PUBLISH_BYTES, &mut said));
        assert!(heartbeat_fits(topic, 400, &mut said));
        assert!(!said);
    }

    /// A plugin that was killed, or whose machine dropped off the network,
    /// said nothing: no Last Will, so it read as running until its
    /// heartbeats were missed.
    #[test]
    fn a_plugin_leaves_a_last_will_that_says_offline_on_its_status_topic() {
        let will = mqtt_options(&config("plugin.willed", 1883))
            .last_will()
            .expect("a Last Will");
        assert_eq!(will.topic, "homecore/plugins/plugin.willed/status");
        assert_eq!(&will.message[..], b"offline");
        assert_eq!(will.qos, QoS::AtLeastOnce);
        assert!(will.retain, "as the goodbye a stopping plugin publishes");
    }

    #[tokio::test]
    async fn an_unregistered_device_s_alerts_are_cleared_and_not_held() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.test");
        p.client = AsyncClient::from_senders(tx);
        let alert: hc_types::alert::PluginAlert =
            serde_json::from_value(json!({"topic": "low_battery", "reason": "Low"})).unwrap();
        p.set_alerts("lock.a", &[alert]).await.unwrap();
        assert!(p
            .alerts
            .lock()
            .unwrap()
            .contains_key("homecore/devices/lock/a/alerts"));
        let _ = rx.drain();

        p.unregister_device("plugin.test", "lock.a").await.unwrap();

        // Not said again on the next reconnect.
        assert!(p.alerts.lock().unwrap().is_empty());
        let cleared = rx.try_iter().any(|r| {
            matches!(r, Request::Publish(pb)
                if pb.topic == "homecore/devices/lock/a/alerts" && pb.retain && pb.payload.is_empty())
        });
        assert!(cleared, "the retained alerts must be cleared");
    }

    /// A retired device's command topic is no longer tracked (a reconnect
    /// would subscribe it again) and is unsubscribed.
    #[tokio::test]
    async fn an_unregistered_device_s_commands_are_unsubscribed_and_not_tracked() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.test");
        p.client = AsyncClient::from_senders(tx);
        p.register_device_full("test.a", "A", None, None, None)
            .await
            .unwrap();
        p.subscribe_commands("test.a").await.unwrap();
        p.subscribe_commands("test.b").await.unwrap();
        let _ = rx.drain();

        p.unregister_device("plugin.test", "test.a").await.unwrap();

        let subs = p.subscriptions.lock().unwrap().clone();
        assert!(!subs.contains("homecore/devices/test/a/cmd"), "{subs:?}");
        assert!(subs.contains("homecore/devices/test/b/cmd"));
        let unsubscribed = rx.try_iter().any(|r| {
            matches!(r, Request::Unsubscribe(u)
                if u.topics.iter().any(|t| t == "homecore/devices/test/a/cmd"))
        });
        assert!(
            unsubscribed,
            "the retired device's cmd topic must be unsubscribed"
        );
    }

    #[tokio::test]
    async fn report_busy_publishes_a_busy_result_without_waiting() {
        let (tx, rx) = flume::unbounded();
        let mut p = DevicePublisher::test_instance("plugin.test");
        p.client = AsyncClient::from_senders(tx);
        p.report_busy("light.a", "Hue", None);
        let req = tokio::time::timeout(Duration::from_secs(2), rx.recv_async())
            .await
            .expect("published")
            .unwrap();
        match req {
            Request::Publish(pb) => {
                assert_eq!(pb.topic, "homecore/devices/light/a/cmd/result");
                let v: Value = serde_json::from_slice(&pb.payload).unwrap();
                assert_eq!(
                    v,
                    json!({"ok": false, "code": "busy",
                           "message": "Hue was too busy to take this command"})
                );
            }
            other => panic!("expected a publish, got {other:?}"),
        }
    }

    /// An empty retained state is a device that's gone, not a bad report:
    /// nothing for `on_state`, and no warning.
    #[test]
    fn an_empty_state_is_a_cleared_device_not_bad_json() {
        assert!(matches!(state_payload(b""), Ok(None)));
        assert_eq!(
            state_payload(br#"{"on":true}"#).unwrap(),
            Some(json!({"on": true}))
        );
        assert!(state_payload(b"on").is_err());
    }

    /// A refused subscription the plugin then drops is no longer one: the
    /// `subscription_refused` notice goes with it.
    #[tokio::test]
    async fn an_unsubscribed_refused_topic_takes_its_notice_with_it() {
        use rumqttc::{ConnAck, ConnectReturnCode, Event, Outgoing, SubAck, SubscribeReasonCode};
        let refused_codes = |n: &PluginNotices| {
            n.current()
                .iter()
                .filter(|x| x.code == telemetry::NOTICE_SUBSCRIPTION_REFUSED)
                .count()
        };
        for availability in [false, true] {
            let (tx, _rx) = flume::unbounded();
            let mut p = DevicePublisher::test_instance("plugin.test");
            p.client = AsyncClient::from_senders(tx);
            let notices = PluginNotices::test_instance();
            let none = std::collections::VecDeque::new();
            let seen = |e: Result<Event, rumqttc::ConnectionError>| {
                p.telemetry
                    .on_subscriptions("plugin.test", &e, &none, &notices)
            };
            seen(Ok(Event::Incoming(Packet::ConnAck(ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
            }))));
            if availability {
                p.subscribe_availability("light.a").await.unwrap();
            } else {
                p.subscribe_state("light.a").await.unwrap();
            }
            seen(Ok(Event::Outgoing(Outgoing::Subscribe(1))));
            seen(Ok(Event::Incoming(Packet::SubAck(SubAck::new(
                1,
                vec![SubscribeReasonCode::Failure],
            )))));
            assert_eq!(refused_codes(&notices), 1);

            if availability {
                p.unsubscribe_availability("light.a").await.unwrap();
            } else {
                p.unsubscribe_state("light.a").await.unwrap();
            }
            seen(Ok(Event::Outgoing(Outgoing::Unsubscribe(2))));
            assert_eq!(refused_codes(&notices), 0, "availability: {availability}");
        }
    }
}
