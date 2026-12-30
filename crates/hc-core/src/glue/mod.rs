//! Glue Devices — utility devices for automation logic.
//!
//! Unified manager for all virtual/helper device types: timers, switches,
//! counters, input numbers, input selects, input text, buttons, etc.
//!
//! Each glue device:
//! - Registers as `plugin_id = "core.glue"` with `device_type` set to the subtype
//! - Has the id `core.<type>_<name>` (`core.switch_porch`)
//! - Listens for commands on `homecore/devices/core/<type>_<name>/cmd`
//! - Persists state in redb (survives restarts)
//! - Emits `DeviceStateChanged` events (triggers rules like any other device)
//! - Is on MQTT like a plugin's device: its state, availability and schema
//!   retained on `homecore/devices/core/<type>_<name>/…`, and each command
//!   answered on its `cmd/result` (see [`crate::core_mqtt`])

pub mod button;
pub mod config;
pub mod counter;
pub mod datetime;
pub mod group;
pub mod number;
pub mod schedule;
pub mod schema;
pub mod select;
pub mod switch;
pub mod text;
pub mod threshold;
pub mod timer;

use crate::core_mqtt::{CmdFailure, CmdOutcome, CoreAnswers};
use crate::EventBus;
use chrono::Utc;
use hc_state::StateStore;
use hc_types::device::{DeviceChange, DeviceState};
use hc_types::event::Event;
use notify::{Event as NotifyEvent, EventKind, RecursiveMode, Watcher};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tracing::{info, warn};

pub const GLUE_PLUGIN_ID: &str = "core.glue";

// ── Shared helpers ───────────────────────────────────────────────────────────

/// Publish a state change event with computed diff.
pub(crate) fn publish_state_change(
    pub_bus: &EventBus,
    device_id: &str,
    device_name: &str,
    previous: HashMap<String, Value>,
    current: HashMap<String, Value>,
    change: DeviceChange,
) {
    let changed: Vec<String> = current
        .keys()
        .filter(|k| previous.get(*k) != current.get(*k))
        .chain(previous.keys().filter(|k| !current.contains_key(*k)))
        .cloned()
        .collect();
    if changed.is_empty() {
        return;
    }
    let _ = pub_bus.publish(Event::DeviceStateChanged {
        timestamp: Utc::now(),
        device_id: device_id.to_string(),
        device_name: Some(device_name.to_string()),
        previous,
        current,
        changed,
        change,
    });
}

/// Read device from store, apply a state mutation, persist, and emit event.
/// An error when the device isn't there or can't be read or written (the
/// caller says so: a command's result, or a warning).
pub(crate) async fn apply_state_update(
    state: &StateStore,
    pub_bus: &EventBus,
    device_id: &str,
    change: DeviceChange,
    mutate: impl FnOnce(&mut HashMap<String, Value>),
) -> CmdOutcome {
    let mut dev = match state.get_device(device_id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return Err(CmdFailure::not_found(format!("no device {device_id}")));
        }
        Err(e) => {
            return Err(CmdFailure::internal(format!(
                "could not read the device: {e}"
            )));
        }
    };

    let previous = dev.attributes.clone();
    mutate(&mut dev.attributes);
    dev.last_seen = Utc::now();
    dev.last_change = Some(change.clone());

    if let Err(e) = state.write_device_state(&dev).await {
        return Err(CmdFailure::internal(format!(
            "could not save the device's state: {e}"
        )));
    }

    publish_state_change(
        pub_bus,
        device_id,
        &dev.name,
        previous,
        dev.attributes,
        change,
    );
    Ok(())
}

/// `{"action": "start", …}` as the `{"command": "start", …}` homeCore's own
/// devices parse. The action shape is the one the app, automations and every
/// plugin use; `command` is the retired spelling, still taken.
pub(crate) fn action_as_command(payload: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let Ok(serde_json::Value::Object(mut map)) = serde_json::from_slice(payload) else {
        return std::borrow::Cow::Borrowed(payload);
    };
    if map.contains_key("command") {
        return std::borrow::Cow::Borrowed(payload);
    }
    let Some(action) = map.remove("action") else {
        return std::borrow::Cow::Borrowed(payload);
    };
    map.insert("command".into(), action);
    std::borrow::Cow::Owned(serde_json::to_vec(&map).unwrap_or_else(|_| payload.to_vec()))
}

/// Where core's devices of a kind start in the store: `core.group_` for
/// `group_`.
fn core_prefix(kind_prefix: &str) -> String {
    format!("{}.{kind_prefix}", crate::core_ids::CORE)
}

// ── GlueManager ──────────────────────────────────────────────────────────────

pub struct GlueManager {
    internal_bus: EventBus,
    pub_bus: EventBus,
    state: StateStore,
    glue_path: Option<PathBuf>,
    answers: CoreAnswers,
    /// Where what glue.toml's reload leaves out is reported.
    alerts: Option<crate::alerts::AlertsHandle>,
}

impl GlueManager {
    pub fn new(internal_bus: EventBus, pub_bus: EventBus, state: StateStore) -> Self {
        Self {
            internal_bus,
            pub_bus,
            state,
            glue_path: None,
            answers: CoreAnswers::none(),
            alerts: None,
        }
    }

    /// Where how each command went is said (its `cmd/result`).
    pub fn with_answers(mut self, answers: CoreAnswers) -> Self {
        self.answers = answers;
        self
    }

    /// Report what a reload of glue.toml leaves out as alerts.
    pub fn with_alerts(mut self, alerts: crate::alerts::AlertsHandle) -> Self {
        self.alerts = Some(alerts);
        self
    }

    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.glue_path = Some(path);
        self
    }

    /// A command on one of core's devices' topics, other than a timer's
    /// (TimerManager's) or a mode's (ModeManager's): carried out, and how it
    /// went said on the device's `cmd/result`. A core device of a kind that
    /// takes no commands (a threshold, a schedule) says so rather than
    /// leaving the command unanswered.
    async fn handle_command(&self, topic: &str, payload: &[u8]) {
        let Some(t) = hc_types::device_id::parse_device_topic(topic) else {
            return;
        };
        if t.kind != "cmd" || t.instance != crate::core_ids::CORE {
            return;
        }
        let device_id = t.device_id();
        if crate::core_ids::is_core_kind(&device_id, crate::timer_manager::TIMER_ID_PREFIX)
            || crate::core_ids::is_core_kind(&device_id, crate::mode_manager::MODE_PREFIX)
        {
            return;
        }
        let raw = payload;
        let payload = action_as_command(payload);
        let (state, bus, id, p) = (&self.state, &self.pub_bus, device_id.as_str(), &*payload);
        let kind = |prefix: &str| crate::core_ids::is_core_kind(id, prefix);
        let outcome = if kind(switch::SWITCH_ID_PREFIX) {
            switch::handle_cmd(state, bus, id, p).await
        } else if kind(counter::COUNTER_ID_PREFIX) {
            counter::handle_cmd(state, bus, id, p).await
        } else if kind(number::NUMBER_ID_PREFIX) {
            number::handle_cmd(state, bus, id, p).await
        } else if kind(select::SELECT_ID_PREFIX) {
            select::handle_cmd(state, bus, id, p).await
        } else if kind(text::TEXT_ID_PREFIX) {
            text::handle_cmd(state, bus, id, p).await
        } else if kind(button::BUTTON_ID_PREFIX) {
            button::handle_cmd(state, bus, id, p).await
        } else if kind(datetime::DATETIME_ID_PREFIX) {
            datetime::handle_cmd(state, bus, id, p).await
        } else if kind(group::GROUP_ID_PREFIX) {
            group::handle_cmd(state, bus, id, p).await
        } else {
            match state.get_device(id).await {
                Ok(Some(_)) => Err(CmdFailure::unsupported(format!("{id} takes no commands"))),
                Ok(None) => Err(CmdFailure::not_found(format!("no device {id}"))),
                Err(e) => Err(CmdFailure::internal(format!(
                    "could not read the device: {e}"
                ))),
            }
        };
        self.answers.answer(id, raw, outcome);
    }

    /// Drive the glue device event loop. Dispatches commands to type-specific handlers
    /// and recalculates reactive devices (groups, thresholds) on state changes.
    pub async fn start(self) {
        // Commands arrive as raw MQTT on the internal bus; device changes are
        // announced on the public bus, so groups and thresholds follow their
        // members from there. (They used to be looked for on the internal
        // bus, which never carries them, so groups and thresholds never
        // followed their members.)
        let mut rx = self.internal_bus.subscribe();
        let mut changes = self.pub_bus.subscribe();

        // Schedule tick — check schedule devices every 30 seconds.
        let mut schedule_tick = tokio::time::interval(std::time::Duration::from_secs(30));
        schedule_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Hot-reload watcher for glue.toml.
        let (reload_tx, mut reload_rx) = mpsc::channel::<()>(4);
        let _watcher = self.glue_path.as_ref().and_then(|path| {
            let parent = path.parent().unwrap_or(path).to_path_buf();
            let tx = reload_tx.clone();
            let filename = path.file_name().map(|f| f.to_os_string());
            let mut watcher =
                notify::recommended_watcher(move |res: notify::Result<NotifyEvent>| {
                    let Ok(event) = res else { return };
                    let relevant =
                        matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
                            && filename
                                .as_ref()
                                .map(|f| event.paths.iter().any(|p| p.file_name() == Some(f)))
                                .unwrap_or(false);
                    if relevant {
                        let _ = tx.blocking_send(());
                    }
                })
                .map_err(|e| warn!(path = %path.display(), error = %e, "Could not set up a watch for changes to {}: {e}. Edits to it take effect only after homeCore restarts", path.display()))
                .ok()?;
            watcher
                .watch(&parent, RecursiveMode::NonRecursive)
                .map_err(|e| warn!(dir = %parent.display(), error = %e, "Could not watch {} for changes to {}: {e}. Edits to it take effect only after homeCore restarts", parent.display(), path.display()))
                .ok()?;
            info!(dir = %parent.display(), "Watching {} for changes; edits there are loaded without a restart", path.display());
            Some(watcher)
        });

        // A threshold is made saying "not above", whatever its source
        // reads, and was only worked out when the source next changed: one
        // on a setpoint or a number helper stayed wrong for as long as that
        // took. The ones glue.toml made at start are worked out here.
        self.recalculate_thresholds().await;

        info!("Helper devices started (switches, counters, numbers, selects, text, buttons, date and time, groups, thresholds, schedules): they take commands and follow their source devices from now on");
        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        // Only commands concern glue here: every state report
                        // comes through too, and its payload isn't parsed.
                        Ok(Event::MqttMessage { topic, payload, .. }) if topic.ends_with("/cmd") => {
                            self.handle_command(&topic, &payload).await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Helper devices fell behind the event bus by {n} events; commands to helpers among those are lost and must be sent again");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                event = changes.recv() => {
                    match event {
                        Ok(Event::DeviceStateChanged { device_id, .. }) => {
                            // Reactive recalculation: when any device's state changes,
                            // check if it's a member of a group or source of a threshold.
                            // Skip if the changed device is itself a group/threshold
                            // (avoid infinite loops).
                            if !crate::core_ids::is_core_kind(&device_id, group::GROUP_ID_PREFIX)
                                && !crate::core_ids::is_core_kind(&device_id, threshold::THRESHOLD_ID_PREFIX)
                            {
                                self.recalculate_dependents(&device_id).await;
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Groups and thresholds fell behind by {n} device changes; those that depend on the missed devices update at their next change");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = schedule_tick.tick() => {
                    self.tick_schedules().await;
                }
                _ = reload_rx.recv() => {
                    // Debounce: wait 200ms then drain any extra signals.
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    while reload_rx.try_recv().is_ok() {}
                    if let Some(ref path) = self.glue_path {
                        info!(path = %path.display(), "{} changed; loading it again", path.display());
                        let problems = config::load_and_check(path, &self.state).await;
                        if let Some(a) = &self.alerts {
                            a.set_config_problems(&config::file_name_of(path), problems);
                        }
                        // A new threshold, or one whose line the file moved,
                        // says where its source is now, not at its next change.
                        self.recalculate_thresholds().await;
                    }
                }
            }
        }
    }

    /// Recalculate groups and thresholds that depend on a changed device.
    async fn recalculate_dependents(&self, changed_device_id: &str) {
        // Scan the group and threshold devices only (a key range in the
        // store's memory), not every device: this runs on every change.
        let mut devices = self
            .state
            .list_devices_with_prefix(&core_prefix(group::GROUP_ID_PREFIX));
        devices.extend(
            self.state
                .list_devices_with_prefix(&core_prefix(threshold::THRESHOLD_ID_PREFIX)),
        );

        if devices.is_empty() {
            return;
        }
        // A group member may be recorded under its canonical name (the UI
        // picks that form), as `group::recalculate` resolves it.
        let canonical = self
            .state
            .get_device(changed_device_id)
            .await
            .ok()
            .flatten()
            .and_then(|d| d.canonical_name);

        for dev in &devices {
            if crate::core_ids::is_core_kind(&dev.device_id, group::GROUP_ID_PREFIX) {
                let is_member = dev
                    .attributes
                    .get("member_ids")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter().any(|v| {
                            v.as_str().is_some_and(|m| {
                                m == changed_device_id || canonical.as_deref() == Some(m)
                            })
                        })
                    })
                    .unwrap_or(false);
                if is_member {
                    if let Err(e) =
                        group::recalculate(&self.state, &self.pub_bus, &dev.device_id).await
                    {
                        warn!(device_id = %dev.device_id, member = changed_device_id, error = %e, "Group {} not updated after its member {changed_device_id} changed: {e}. It shows its old counts until the next member change", dev.device_id);
                    }
                }
            } else if crate::core_ids::is_core_kind(&dev.device_id, threshold::THRESHOLD_ID_PREFIX)
            {
                let is_source = dev
                    .attributes
                    .get("source_device_id")
                    .and_then(|v| v.as_str())
                    == Some(changed_device_id);
                if is_source {
                    threshold::recalculate(&self.state, &self.pub_bus, &dev.device_id).await;
                }
            }
        }
    }

    /// Work out every threshold from its source as it reads now.
    async fn recalculate_thresholds(&self) {
        for dev in self
            .state
            .list_devices_with_prefix(&core_prefix(threshold::THRESHOLD_ID_PREFIX))
        {
            threshold::recalculate(&self.state, &self.pub_bus, &dev.device_id).await;
        }
    }

    /// Tick all schedule devices to update their active state.
    async fn tick_schedules(&self) {
        for dev in self
            .state
            .list_devices_with_prefix(&core_prefix(schedule::SCHEDULE_ID_PREFIX))
        {
            schedule::recalculate(&self.state, &self.pub_bus, &dev.device_id).await;
        }
    }
}

// ── Migration ────────────────────────────────────────────────────────────────

/// Give core's own devices the schema they never had.
///
/// Write the schema for a core-owned device, unless it already has one.
///
/// Cheap enough to call on any path that writes a device: a device that has
/// its schema costs one read, and a device whose type we do not model costs
/// nothing at all.
/// No `device_schema_changed` event: this runs at device *creation*, which a
/// client learns about by the device appearing. The event exists for a device
/// that already exists changing its declaration, which is the plugin path.
pub async fn ensure_device_schema(store: &StateStore, dev: &DeviceState) {
    if matches!(store.get_device_schema(&dev.device_id).await, Ok(Some(_))) {
        return;
    }
    let Some(schema) = schema::for_device(&dev.plugin_id, dev.device_type.as_deref()) else {
        return;
    };
    if let Err(e) = store.upsert_device_schema(&dev.device_id, &schema).await {
        warn!(device_id = %dev.device_id, error = %e, "Could not save the schema of {} while creating it: {e}. Clients guess its attributes until homeCore restarts and writes it again", dev.device_id);
    }
}

/// Create or update a core-owned device together with its schema.
///
/// Every creation path goes through here so the two never drift apart.
/// [`publish_core_device_schemas`] only sees devices that already exist when
/// it runs, so a device created after it — a timer added through the API, or
/// one seeded from config while the sweep was already listing — would
/// otherwise stay schema-less until the next restart, and clients would infer
/// its attributes: a timer's `state` became a text box wanting `"finished"`
/// with the quotes.
pub async fn upsert_device_with_schema(
    store: &StateStore,
    dev: &DeviceState,
) -> anyhow::Result<()> {
    // A helper or mode made through the API has no plugin registration to
    // give it the name rules call it by, so it had none until the next
    // start's backfill: rules naming it by that name couldn't find it.
    if dev.canonical_name.is_none() {
        let mut named = dev.clone();
        let devices = store.list_devices().await?;
        named.canonical_name = Some(crate::device_naming::ensure_unique_canonical_name(
            &named, &devices,
        ));
        store.upsert_device(&named).await?;
        ensure_device_schema(store, &named).await;
        return Ok(());
    }
    store.upsert_device(dev).await?;
    ensure_device_schema(store, dev).await;
    Ok(())
}

/// Glue devices are created directly in the state store rather than registered
/// over MQTT, so the schema-publishing path plugins use never applied to them
/// and clients were left inferring every attribute. Runs on startup, and is
/// idempotent: the schema is derived
/// from the device type, so re-running writes the same bytes.
pub async fn publish_core_device_schemas(store: &StateStore) {
    let devices = match store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            warn!(error = %e, "Could not list devices to write schemas for homeCore's own devices at startup: {e}. Clients guess their attributes until the next restart");
            return;
        }
    };

    let mut written = 0u32;
    for dev in devices {
        let Some(schema) = schema::for_device(&dev.plugin_id, dev.device_type.as_deref()) else {
            continue;
        };

        if let Err(e) = store.upsert_device_schema(&dev.device_id, &schema).await {
            warn!(device_id = %dev.device_id, error = %e,
                  "Could not save the schema of {} at startup: {e}. Clients guess its attributes until the next restart", dev.device_id);
        } else {
            written += 1;
        }
    }

    if written > 0 {
        info!(
            written,
            "Wrote schemas for {written} of homeCore's own devices (helpers and modes)"
        );
    }
}

/// Evaluate every group once at startup.
///
/// A group recalculates when a member changes. One created before that
/// evaluation existed — or whose members happened not to move while the hub
/// was down — sits at `active_count: 0, member_count: 0`, which reads as
/// "nothing matches" when it may be fully satisfied. A group of doors that are
/// all shut looked wrong until someone opened one.
///
/// Cheap and idempotent: it reads each member and writes the counts it derives.
pub async fn recalculate_all_groups(state: &StateStore, pub_bus: &EventBus) {
    let devices = match state.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            warn!(error = %e, "Could not list devices to update groups at startup: {e}. Each group updates when one of its members next changes");
            return;
        }
    };

    let mut done = 0u32;
    for dev in devices {
        if dev.plugin_id != GLUE_PLUGIN_ID || dev.device_type.as_deref() != Some("group") {
            continue;
        }
        match group::recalculate(state, pub_bus, &dev.device_id).await {
            Ok(()) => done += 1,
            Err(e) => {
                warn!(device_id = %dev.device_id, error = %e, "Could not update group {} at startup: {e}. It shows its old counts until one of its members changes", dev.device_id)
            }
        }
    }

    if done > 0 {
        info!(
            groups = done,
            "Updated {done} groups from their members' current state at startup"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn store() -> StateStore {
        let tmp = std::env::temp_dir().join(format!("hc_glue_schema_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("temp dir");
        StateStore::open(
            tmp.join("state.redb").to_str().unwrap(),
            tmp.join("history.db").to_str().unwrap(),
        )
        .await
        .expect("store opens")
    }

    fn glue(device_id: &str, device_type: &str) -> DeviceState {
        let mut dev = DeviceState::new(device_id, device_id, GLUE_PLUGIN_ID);
        dev.device_type = Some(device_type.to_string());
        dev
    }

    /// A threshold made from glue.toml said "not above" until its source
    /// next changed, however high the source already read; and one whose
    /// line the file moved kept its old answer the same way.
    #[tokio::test]
    async fn a_threshold_from_glue_toml_is_worked_out_when_it_is_loaded() {
        let state = store().await;
        let mut source = DeviceState::new("test.tank", "Tank", "plugin.test");
        source
            .attributes
            .insert("level".into(), serde_json::json!(80));
        state.upsert_device(&source).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("glue.toml");
        let entry = |line: u32| {
            format!(
                "[[glue]]\ntype = \"threshold\"\nid = \"core.threshold_tank\"\nname = \"Tank high\"\n\
                 source_device_id = \"test.tank\"\nsource_attribute = \"level\"\nthreshold = {line}.0\n\
                 override_from_config = true\n"
            )
        };
        std::fs::write(&path, entry(50)).unwrap();
        assert!(config::load_and_check(&path, &state).await.is_empty());
        let above = |state: StateStore| async move {
            state
                .get_device("core.threshold_tank")
                .await
                .unwrap()
                .unwrap()
                .attributes["above"]
                .clone()
        };
        assert_eq!(above(state.clone()).await, false, "as it is made");

        let manager = GlueManager::new(EventBus::new(16), EventBus::new(16), state.clone())
            .with_config_path(path.clone());
        let task = tokio::spawn(manager.start());
        let becomes = |want: bool| {
            let state = state.clone();
            async move {
                for _ in 0..200 {
                    if above(state.clone()).await == want {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                panic!("the threshold never read above = {want}");
            }
        };
        becomes(true).await;
        // The line moved above the reading, in the file.
        std::fs::write(&path, entry(90)).unwrap();
        becomes(false).await;
        task.abort();
    }

    /// A helper glue.toml leaves out — a bare id, an unknown type, or the
    /// whole file when it doesn't parse — is reported for an alert, on a
    /// reload too, and no longer once the file is fixed.
    #[tokio::test]
    async fn helpers_left_out_of_glue_toml_are_reported_on_reload() {
        let state = store().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("glue.toml");
        std::fs::write(
            &path,
            "[[glue]]\ntype = \"timer\"\nid = \"timer_tea\"\nname = \"Tea\"\n\n\
             [[glue]]\ntype = \"gizmo\"\nid = \"core.gizmo_x\"\nname = \"X\"\n\n\
             [[glue]]\ntype = \"switch\"\nid = \"core.switch_ok\"\nname = \"Ok\"\n",
        )
        .unwrap();
        let p = config::load_and_check(&path, &state).await;
        assert_eq!(p.len(), 2, "{p:?}");
        assert_eq!(p[0].entry, "timer_tea");
        assert_eq!(p[0].fix, "use core.timer_tea");
        assert_eq!(p[1].entry, "core.gizmo_x");
        assert!(state.get_device("core.switch_ok").await.unwrap().is_some());

        std::fs::write(&path, "[[glue]\n").unwrap();
        let p = config::load_and_check(&path, &state).await;
        assert_eq!(p.len(), 1);
        assert!(p[0].entry.is_empty(), "{p:?}");

        // Hot reload: the manager reports what each reload leaves out.
        let alerts = crate::alerts::AlertsHandle::new();
        let manager = GlueManager::new(EventBus::new(16), EventBus::new(16), state.clone())
            .with_config_path(path.clone())
            .with_alerts(alerts.clone());
        let task = tokio::spawn(manager.start());
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let reported = |want: &'static [&'static str]| {
            let alerts = alerts.clone();
            async move {
                for _ in 0..100 {
                    let entries: Vec<String> = alerts
                        .list_config_problems()
                        .into_iter()
                        .map(|p| p.entry)
                        .collect();
                    if entries == want {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                panic!(
                    "never reported {want:?}: {:?}",
                    alerts.list_config_problems()
                );
            }
        };
        std::fs::write(
            &path,
            "[[glue]]\ntype = \"timer\"\nid = \"timer_tea\"\nname = \"Tea\"\n",
        )
        .unwrap();
        reported(&["timer_tea"]).await;
        std::fs::write(
            &path,
            "[[glue]]\ntype = \"timer\"\nid = \"core.timer_tea\"\nname = \"Tea\"\n",
        )
        .unwrap();
        reported(&[]).await;
        task.abort();
    }

    /// A member's change is announced on the public bus; the group must
    /// follow it from there. It used to listen for it on the internal bus,
    /// which never carries it, so groups never followed their members. The
    /// member is recorded by canonical name, as the app records it.
    #[tokio::test]
    async fn a_group_follows_its_members_changes() {
        let state = store().await;
        let mut lamp = DeviceState::new("hue.lamp_1", "Lamp", "plugin.hue");
        lamp.canonical_name = Some("kitchen.lamp".into());
        lamp.attributes.insert("on".into(), json!(true));
        state.upsert_device(&lamp).await.unwrap();
        let mut group = glue("core.group_kitchen", "group");
        group
            .attributes
            .insert("member_ids".into(), json!(["kitchen.lamp"]));
        group.attributes.insert("attribute".into(), json!("on"));
        group.attributes.insert("on".into(), json!(false));
        state.upsert_device(&group).await.unwrap();

        let internal = EventBus::new(16);
        let public = EventBus::new(16);
        let manager = GlueManager::new(internal, public.clone(), state.clone());
        let task = tokio::spawn(manager.start());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        public
            .publish(Event::DeviceStateChanged {
                timestamp: chrono::Utc::now(),
                device_id: "hue.lamp_1".into(),
                device_name: None,
                previous: [("on".to_string(), json!(false))].into(),
                current: [("on".to_string(), json!(true))].into(),
                changed: vec!["on".into()],
                change: DeviceChange::homecore("test"),
            })
            .unwrap();

        let mut on = None;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let g = state
                .get_device("core.group_kitchen")
                .await
                .unwrap()
                .unwrap();
            on = g.attributes.get("on").cloned();
            if on == Some(json!(true)) {
                break;
            }
        }
        task.abort();
        assert_eq!(
            on,
            Some(json!(true)),
            "the group took in its member's change"
        );
    }

    #[tokio::test]
    async fn a_helper_made_now_has_its_rule_name_at_once() {
        let store = store().await;
        upsert_device_with_schema(&store, &glue("core.counter_cups", "counter"))
            .await
            .unwrap();
        let d = store
            .get_device("core.counter_cups")
            .await
            .unwrap()
            .unwrap();
        assert!(
            d.canonical_name.is_some(),
            "named when made, not at the next start"
        );
    }

    #[tokio::test]
    async fn a_timer_created_after_the_startup_sweep_still_gets_its_schema() {
        let store = store().await;
        // The sweep runs against an empty store, as it does when it wins the
        // race with the GlueManager.
        publish_core_device_schemas(&store).await;

        upsert_device_with_schema(&store, &glue("core.timer_kettle", "timer"))
            .await
            .expect("timer is written");

        let schema = store
            .get_device_schema("core.timer_kettle")
            .await
            .expect("schema reads")
            .expect("a timer created later still has a schema");
        assert!(
            schema.attributes.contains_key("state"),
            "a timer declares the state it reports"
        );
    }

    #[tokio::test]
    async fn a_mode_is_core_owned_too() {
        let store = store().await;
        let dev = DeviceState::new("core.mode_night", "Night", "core.mode");
        upsert_device_with_schema(&store, &dev)
            .await
            .expect("mode is written");
        assert!(store
            .get_device_schema("core.mode_night")
            .await
            .expect("schema reads")
            .is_some());
    }

    #[tokio::test]
    async fn a_plugin_device_is_left_to_publish_its_own() {
        let store = store().await;
        let dev = DeviceState::new("lutron.9", "Sconce", "plugin.lutron");
        upsert_device_with_schema(&store, &dev)
            .await
            .expect("device is written");
        assert!(
            store
                .get_device_schema("lutron.9")
                .await
                .expect("schema reads")
                .is_none(),
            "core must not invent a schema for a device it does not own"
        );
    }

    #[tokio::test]
    async fn a_published_schema_is_not_overwritten() {
        let store = store().await;
        let dev = glue("core.switch_porch", "switch");
        store.upsert_device(&dev).await.expect("device is written");

        let mut mine = hc_types::DeviceSchema::default();
        mine.attributes
            .insert("on".into(), hc_types::AttributeSchema::default());
        store
            .upsert_device_schema("core.switch_porch", &mine)
            .await
            .expect("schema is written");

        ensure_device_schema(&store, &dev).await;

        let after = store
            .get_device_schema("core.switch_porch")
            .await
            .expect("schema reads")
            .expect("schema survives");
        assert_eq!(
            after.attributes.len(),
            1,
            "an existing schema is left as it was found"
        );
    }

    #[test]
    fn an_action_is_read_as_the_command_it_names() {
        let out = action_as_command(br#"{"action":"start","duration_secs":600}"#);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"command": "start", "duration_secs": 600})
        );
        // The old shape, and anything else, passes through untouched.
        for raw in [
            &br#"{"command":"cancel"}"#[..],
            br#"{"on":true}"#,
            b"not json",
        ] {
            assert_eq!(&*action_as_command(raw), raw);
        }
    }
}
