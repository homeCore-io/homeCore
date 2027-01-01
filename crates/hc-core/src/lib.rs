//! `hc-core` — rule engine, scheduler, and internal event bus.

use anyhow::Result;
use hc_notify::NotificationService;
use hc_topic_map::{DeviceTypeRegistry, EcosystemRouter};
use hc_types::event::Event;
use hc_types::rule::{Rule, Trigger};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::{broadcast, watch};
use tracing::{error, info, warn};

pub mod alert_links;
pub mod alerts;
pub mod battery_watcher;
pub mod calendar_store;
pub mod command_confirm;
pub mod config_problems;
pub mod core_ids;
pub mod core_mqtt;
pub mod device_naming;
pub mod device_uses;
pub mod engine;
pub mod executor;
pub mod glue;
pub mod household;
pub mod live_devices;
pub mod mode_manager;
pub mod pictures;
pub mod plugin_gone;
pub mod plugin_health;
pub mod plugin_identity;
pub mod plugin_remediation;
pub mod plugin_silence;
pub mod profiles;
pub mod room_lights;
pub mod rooms;
pub mod rotations;
pub(crate) mod rule_index;
pub mod rule_loader;
pub mod rule_resolver;
pub mod rule_set;
pub use rule_set::RuleSet;
pub mod scheduler;
pub mod state_bridge;
pub mod text;
pub mod timer_manager;
pub mod unit_ingest;
pub mod vocabulary_check;

pub use calendar_store::CalendarHandle;
pub use engine::{ConditionTrace, FireHistoryHandle, FireOutcome, RuleFiring};
pub use executor::{ActionOutcome, ActionTrace};

/// Shared handle to the internal event bus.
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Event>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    pub fn publish(&self, event: Event) -> Result<()> {
        let _ = self.tx.send(event);
        Ok(())
    }
}

/// The private channel plugin management replies travel on.
///
/// A reply on `homecore/plugins/{id}/manage/response` can carry a plugin's
/// whole config (`get_config` returns the raw TOML, broker password and API
/// keys included), so it must never reach the public [`EventBus`], whose
/// events go to `/events`, the event WebSocket and rule triggers. The state
/// bridge sends replies here and only the management RPC listens.
#[derive(Clone)]
pub struct ManagementResponses {
    tx: broadcast::Sender<serde_json::Value>,
}

impl ManagementResponses {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<serde_json::Value> {
        self.tx.subscribe()
    }

    /// Hand a reply to whoever is waiting. Dropped when no one listens.
    pub fn send(&self, response: serde_json::Value) {
        let _ = self.tx.send(response);
    }
}

impl Default for ManagementResponses {
    fn default() -> Self {
        Self::new(256)
    }
}

/// Location config for solar event calculations.
#[derive(Debug, Clone, Copy)]
pub struct LocationConfig {
    pub latitude: f64,
    pub longitude: f64,
}

impl Default for LocationConfig {
    fn default() -> Self {
        // Default: Washington D.C.
        Self {
            latitude: 38.9072,
            longitude: -77.0369,
        }
    }
}

/// Top-level core runtime.
pub struct Core {
    internal_bus: EventBus,
    pub_bus: EventBus,
    state: hc_state::StateStore,
    publish: Option<hc_mqtt_client::PublishHandle>,
    location: LocationConfig,
    router: Option<Arc<EcosystemRouter>>,
    device_types: Option<Arc<DeviceTypeRegistry>>,
    profiles: Option<Arc<profiles::ProfileSet>>,
    notify: Option<Arc<NotificationService>>,
    /// Where a Notify step's picture is fetched from, filled by the API layer.
    plugin_files: pictures::PluginFilesSlot,
    modes_path: Option<std::path::PathBuf>,
    glue_path: Option<std::path::PathBuf>,
    startup_delay_secs: u64,
    /// Minutes back from startup to search for missed time-based triggers.
    /// 0 disables catch-up entirely.  Default: 15.
    catchup_window_minutes: u32,
    scheduler_alive_file: Option<std::path::PathBuf>,
    alerts_sent_file: Option<std::path::PathBuf>,
    /// Optional shutdown receiver — when `true` is sent the engine and scheduler
    /// will stop gracefully.  If not provided a never-firing channel is created.
    shutdown_rx: Option<watch::Receiver<bool>>,
    /// Seconds to wait for in-flight tasks during graceful shutdown.  Default: 10.
    drain_timeout_secs: u64,
    /// Directory containing rule TOML files — used for cron validation write-back.
    rules_dir: Option<std::path::PathBuf>,
    /// Directory containing `.ics` calendar files.  When set, calendar triggers
    /// are enabled and the directory is hot-reloaded on file changes.
    calendar_dir: Option<std::path::PathBuf>,
    /// How many days forward to expand recurring calendar events.  Default: 400.
    calendar_expansion_days: u32,
    /// Log stream broadcast channel — forwarded to StateBridge so plugin logs
    /// received over MQTT are injected into `/logs/stream`.
    log_tx: Option<tokio::sync::broadcast::Sender<hc_types::LogLine>>,
    plugin_log_sink: Option<state_bridge::PluginLogSink>,
    log_ring:
        Option<std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<hc_types::LogLine>>>>,
    /// Live battery thresholds + optional notify channel. None disables the
    /// watcher entirely. The receiver is read on each event so REST patches
    /// take effect without restart.
    battery_config: Option<watch::Receiver<battery_watcher::BatteryConfig>>,
    /// Where the alert engine keeps its active alerts (H4). None runs none.
    alerts: Option<alerts::AlertsHandle>,
    /// `[alerts] notify_channel`: where new built-in alerts are sent.
    alert_channel: Option<String>,
    /// The rule engine's hub variables, shared with the API.
    hub_vars: engine::HubVars,
    /// Rules paused by other rules, shared with the API.
    pauses: engine::Pauses,
    /// Temperatures converted to °C as they arrived, shared with the API.
    unit_conversions: unit_ingest::Conversions,
    /// Where plugin management replies go, private to the management RPC.
    management_responses: Option<ManagementResponses>,
}

impl Core {
    pub fn new(
        internal_bus: EventBus,
        pub_bus: EventBus,
        state: hc_state::StateStore,
        publish: Option<hc_mqtt_client::PublishHandle>,
    ) -> Self {
        Self {
            internal_bus,
            pub_bus,
            state,
            publish,
            location: LocationConfig::default(),
            router: None,
            device_types: None,
            profiles: None,
            notify: None,
            plugin_files: Default::default(),
            modes_path: None,
            glue_path: None,
            startup_delay_secs: 10,
            catchup_window_minutes: 15,
            scheduler_alive_file: None,
            alerts_sent_file: None,
            shutdown_rx: None,
            drain_timeout_secs: 10,
            rules_dir: None,
            calendar_dir: None,
            calendar_expansion_days: 400,
            log_tx: None,
            plugin_log_sink: None,
            log_ring: None,
            battery_config: None,
            alerts: None,
            alert_channel: None,
            hub_vars: Default::default(),
            pauses: Default::default(),
            unit_conversions: Default::default(),
            management_responses: None,
        }
    }

    /// Send plugin management replies to `responses`, the channel the
    /// management RPC listens on. Without it replies are dropped: they are
    /// never put on the public bus.
    pub fn with_management_responses(mut self, responses: ManagementResponses) -> Self {
        self.management_responses = Some(responses);
        self
    }

    /// Run the alert engine (H4), keeping its alerts in `handle` — shared
    /// with the API, which lists them and tells the engine when rules change.
    pub fn with_alerts(mut self, handle: alerts::AlertsHandle) -> Self {
        self.alerts = Some(handle);
        self
    }

    /// Record the temperatures converted to °C as they arrive here, shared
    /// with the API's vocabulary check.
    pub fn with_unit_conversions(mut self, conversions: unit_ingest::Conversions) -> Self {
        self.unit_conversions = conversions;
        self
    }

    /// The hub variables the rule engine will keep, for the API to list.
    pub fn hub_vars_handle(&self) -> engine::HubVars {
        Arc::clone(&self.hub_vars)
    }

    pub fn pauses_handle(&self) -> engine::Pauses {
        Arc::clone(&self.pauses)
    }

    /// Send new built-in alerts to this notification channel.
    pub fn with_alert_channel(mut self, channel: Option<String>) -> Self {
        self.alert_channel = channel;
        self
    }

    /// Provide the live battery-watcher config receiver. When set, the
    /// watcher subscribes to the public bus and emits low/recovered events
    /// alongside optional hc-notify shortcuts.
    pub fn with_battery_config(
        mut self,
        rx: watch::Receiver<battery_watcher::BatteryConfig>,
    ) -> Self {
        self.battery_config = Some(rx);
        self
    }

    /// Override the plugin startup grace period (default: 10 s).
    ///
    /// During this window after startup the mode manager waits before
    /// publishing initial mode states, giving plugins time to connect and
    /// subscribe to their cmd topics.
    pub fn with_startup_delay(mut self, secs: u64) -> Self {
        self.startup_delay_secs = secs;
        self
    }

    pub fn with_location(mut self, lat: f64, lon: f64) -> Self {
        self.location = LocationConfig {
            latitude: lat,
            longitude: lon,
        };
        self
    }

    /// Attach an ecosystem router for profile-driven topic translation.
    pub fn with_router(mut self, router: EcosystemRouter) -> Self {
        self.router = Some(Arc::new(router));
        self
    }

    pub fn with_device_types(mut self, device_types: Arc<DeviceTypeRegistry>) -> Self {
        self.device_types = Some(device_types);
        self
    }

    /// The profiles from a folder, which can change while homeCore runs. Takes
    /// the place of [`Self::with_router`] and [`Self::with_device_types`].
    pub fn with_profiles(mut self, profiles: Arc<profiles::ProfileSet>) -> Self {
        self.profiles = Some(profiles);
        self
    }

    /// Attach the log stream so plugin logs from MQTT appear in `/logs/stream`.
    pub fn with_log_stream(
        mut self,
        tx: tokio::sync::broadcast::Sender<hc_types::LogLine>,
        ring: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<hc_types::LogLine>>>,
    ) -> Self {
        self.log_tx = Some(tx);
        self.log_ring = Some(ring);
        self
    }

    /// Where each plugin log line received over MQTT also goes (core keeps
    /// plugins' warnings on disk this way), once normalised.
    pub fn with_plugin_log_sink(mut self, sink: state_bridge::PluginLogSink) -> Self {
        self.plugin_log_sink = Some(sink);
        self
    }

    /// Attach a notification service so `Notify` rule actions are delivered.
    /// Takes an `Arc` rather than the service itself so the same instance can
    /// be shared with the API layer, which offers a send-test. Testing through
    /// a second instance would prove nothing about the one that delivers.
    pub fn with_notify(mut self, svc: Arc<NotificationService>) -> Self {
        self.notify = Some(svc);
        self
    }

    /// The slot a Notify step's pictures are fetched through: the API layer
    /// fills it once it can ask plugins (`PluginFiles`).
    pub fn plugin_files_slot(&self) -> pictures::PluginFilesSlot {
        Arc::clone(&self.plugin_files)
    }

    pub fn with_modes(mut self, path: std::path::PathBuf) -> Self {
        self.modes_path = Some(path);
        self
    }

    pub fn with_glue(mut self, path: std::path::PathBuf) -> Self {
        self.glue_path = Some(path);
        self
    }

    /// Set the catch-up window for missed time-based triggers on restart.
    /// Set to 0 to disable.  Default: 15 minutes.
    pub fn with_catchup_window(mut self, minutes: u32) -> Self {
        self.catchup_window_minutes = minutes;
        self
    }

    /// Where the scheduler notes the last minute it looked at, so a restart
    /// doesn't run again what ran just before it.
    /// Where the alert engine notes the alerts already standing, so a
    /// restart doesn't send them again.
    pub fn with_alerts_sent_file(mut self, path: std::path::PathBuf) -> Self {
        self.alerts_sent_file = Some(path);
        self
    }

    pub fn with_scheduler_alive_file(mut self, path: std::path::PathBuf) -> Self {
        self.scheduler_alive_file = Some(path);
        self
    }

    /// Attach a shutdown receiver.  When the sender sends `true`, the rule
    /// engine and scheduler will stop gracefully.
    pub fn with_shutdown(mut self, rx: watch::Receiver<bool>) -> Self {
        self.shutdown_rx = Some(rx);
        self
    }

    /// Override the graceful shutdown drain timeout for the rule engine (default: 10 s).
    pub fn with_drain_timeout(mut self, secs: u64) -> Self {
        self.drain_timeout_secs = secs;
        self
    }

    /// Set the rules directory path (used for cron validation write-back).
    pub fn with_rules_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.rules_dir = Some(dir);
        self
    }

    /// Set the calendar directory path.  When set, `.ics` files in the
    /// directory are loaded at startup and hot-reloaded on change.
    pub fn with_calendar_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.calendar_dir = Some(dir);
        self
    }

    /// Override the RRULE expansion window (default: 400 days).
    pub fn with_calendar_expansion_days(mut self, days: u32) -> Self {
        self.calendar_expansion_days = days;
        self
    }

    /// Start all background tasks.
    ///
    /// Returns `(rules_handle, fire_history_handle, calendar_handle)`:
    /// - `rules_handle`    — live rule set, updated by the API and hot-reload watcher
    /// - `fire_history`    — per-rule ring buffer of recent evaluation results
    /// - `calendar_handle` — live calendar store (None if no calendar dir configured)
    pub async fn start(
        self,
        rules: Vec<Rule>,
    ) -> Result<(
        std::sync::Arc<crate::RuleSet>,
        FireHistoryHandle,
        Option<CalendarHandle>,
        Arc<dyn Fn(&[Rule]) + Send + Sync>,
    )> {
        info!("Starting homeCore's core: devices, rules, modes, timers, helpers and alerts");

        // Core's own devices on MQTT like a plugin's (`core_mqtt`): started
        // before the managers, so it hears every change they announce. With
        // it, commands to core's devices are answered on `cmd/result`, so
        // they are held for confirmation like a plugin's.
        let answers = match &self.publish {
            Some(ph) => {
                let answers = core_mqtt::spawn(ph.clone(), &self.pub_bus, self.state.clone());
                if let Some(a) = &self.alerts {
                    a.commands().set_core_answers();
                }
                answers
            }
            None => core_mqtt::CoreAnswers::none(),
        };

        // State bridge: internal bus MqttMessage → DeviceStateChanged on public bus.
        let bridge_bus = self.internal_bus.clone();
        let bridge_pub_bus = self.pub_bus.clone();
        let bridge_state = self.state.clone();
        let bridge_router = self.router.clone();
        let bridge_device_types = self.device_types.clone();
        let bridge_profiles = self.profiles.clone();
        let bridge_publish = self.publish.clone();
        let bridge_log_tx = self.log_tx.clone();
        let bridge_log_ring = self.log_ring.clone();
        let bridge_plugin_log_sink = self.plugin_log_sink.clone();
        let bridge_conversions = self.unit_conversions.clone();
        let bridge_management = self.management_responses.clone();
        // Commands awaiting confirmation settle on state reports and results,
        // and those not confirmed are announced on the public bus.
        let bridge_commands = self.alerts.as_ref().map(|a| a.commands().clone());
        if let Some(c) = &bridge_commands {
            c.set_bus(self.pub_bus.clone());
        }
        tokio::spawn(async move {
            loop {
                let mut bridge = state_bridge::StateBridge::new(
                    bridge_bus.clone(),
                    bridge_pub_bus.clone(),
                    bridge_state.clone(),
                )
                .with_conversions(bridge_conversions.clone());
                if let Some(router) = bridge_router.clone() {
                    bridge = bridge.with_router(router);
                }
                if let Some(device_types) = bridge_device_types.clone() {
                    bridge = bridge.with_device_types(device_types);
                }
                if let Some(ph) = bridge_publish.clone() {
                    bridge = bridge.with_publish(ph);
                }
                if let Some(p) = bridge_profiles.clone() {
                    bridge = bridge.with_profiles(p);
                }
                if let (Some(tx), Some(ring)) = (bridge_log_tx.clone(), bridge_log_ring.clone()) {
                    bridge = bridge.with_log_stream(tx, ring);
                }
                if let Some(sink) = bridge_plugin_log_sink.clone() {
                    bridge = bridge.with_plugin_log_sink(sink);
                }
                if let Some(responses) = bridge_management.clone() {
                    bridge = bridge.with_management_responses(responses);
                }
                if let Some(c) = bridge_commands.clone() {
                    bridge = bridge.with_commands(c);
                }

                let handle = tokio::spawn(bridge.run());
                match handle.await {
                    Ok(()) => warn!("The state bridge (MQTT messages from plugins into device state) stopped on its own, usually because its event bus closed; starting it again in 1 s"),
                    Err(e) => error!(error = %e, "The state bridge (MQTT messages from plugins into device state) crashed: {e}. Starting it again in 1 s; device updates sent meanwhile may be missed"),
                }

                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });

        // If no external shutdown was provided, create a never-firing watch so
        // the engine and scheduler signatures remain uniform.
        let (_, default_rx) = watch::channel(false);
        let shutdown_rx = self.shutdown_rx.unwrap_or(default_rx);

        // ── Cron expression validation ────────────────────────────────────────
        //
        // Iterate loaded rules; for any Cron trigger with an invalid expression,
        // set rule.error and disable the rule, then persist to disk.
        let mut validated_rules = rules.clone();
        for rule in &mut validated_rules {
            let bad_cron = rule.all_triggers().find_map(|t| match t {
                Trigger::Cron { expression } if cron::Schedule::from_str(expression).is_err() => {
                    Some(expression.clone())
                }
                _ => None,
            });
            if let Some(expression) = bad_cron {
                let msg = format!("invalid cron expression: {expression}");
                warn!(rule_id = %rule.id, rule_name = %rule.name, error = %msg, "Rule {:?} ({}) has a cron trigger that is not a valid cron expression ({expression}); the rule is disabled until the expression is fixed", rule.name, rule.id);
                rule.error = Some(msg);
                rule.enabled = false;
                if let Some(ref dir) = self.rules_dir {
                    if let Err(e) = rule_loader::write_rule(dir, rule) {
                        warn!(rule_id = %rule.id, error = %e, "Could not save rule {:?} ({}) as disabled after its bad cron expression: {e}. It is disabled until homeCore stops; its file still says enabled, so this repeats at each start until the expression is fixed", rule.name, rule.id);
                    }
                }
            }
        }

        // Pre-create a shared calendar handle so the engine can reference it
        // even before calendar files are loaded.  Populated later.
        let early_calendar_handle: CalendarHandle = Arc::new(tokio::sync::RwLock::new(Vec::new()));

        // Rule engine: subscribes to both buses; publishes to public bus.
        let engine = engine::RuleEngine::new(
            self.internal_bus.clone(),
            self.pub_bus.clone(),
            validated_rules,
            self.state.clone(),
            self.publish.clone(),
            self.notify.clone(),
        )
        .with_drain_timeout(self.drain_timeout_secs)
        .with_calendars(Arc::clone(&early_calendar_handle))
        .with_hub_vars(Arc::clone(&self.hub_vars))
        .with_pauses(Arc::clone(&self.pauses))
        .with_plugin_files(Arc::clone(&self.plugin_files));
        let engine = match &self.alerts {
            Some(a) => engine.with_alerts(a.clone()),
            None => engine,
        };

        // Pre-populate the fire history ring buffer from the database so that
        // history survives server restarts.
        match self
            .state
            .load_recent_rule_firings(engine::HISTORY_RING_SIZE)
            .await
        {
            Ok(records) => engine.populate_fire_history(records),
            Err(e) => {
                warn!(error = %e, "Could not load the rule firing history from the database: {e}. The history starts empty; new firings are still recorded")
            }
        }

        let rules_handle = engine.rules_handle();
        let fire_history = engine.fire_history_handle();
        let engine_purge = engine.purge_callback();
        tokio::spawn(engine.run(shutdown_rx.clone()));

        // Timer manager: countdown timer devices (complex async logic stays here).
        let timer_mgr = timer_manager::TimerManager::new(
            self.internal_bus.clone(),
            self.pub_bus.clone(),
            self.state.clone(),
        )
        .with_answers(answers.clone());
        tokio::spawn(timer_mgr.start());

        // A plugin that goes offline takes its devices with it.
        plugin_gone::spawn(self.pub_bus.clone(), self.state.clone());

        // Battery watcher: synthesizes DeviceBatteryLow/Recovered events from
        // DeviceStateChanged with hysteresis, latched in the BatteryStore.
        // Alert engine: works out what needs attention from the stored
        // devices and the time rules, and announces the difference (H4).
        if let Some(handle) = self.alerts.clone() {
            // A profile in a plugin's instance is said as an alert.
            if let Some(p) = self.profiles.clone() {
                handle.watch_profiles(p);
            }
            alerts::spawn(
                self.pub_bus.clone(),
                self.state.clone(),
                handle,
                self.battery_config.clone(),
                alerts::AlertNotify {
                    service: self.notify.clone(),
                    channel: self.alert_channel.clone(),
                    sent_file: self.alerts_sent_file.clone(),
                },
            );
        }
        if let Some(cfg) = self.battery_config.clone() {
            battery_watcher::spawn(
                self.pub_bus.clone(),
                self.state.clone(),
                self.notify.clone(),
                cfg,
            );
        }

        // Load glue device definitions from config/glue.toml (seed-only).
        if let Some(glue_path) = self.glue_path.as_ref() {
            let problems = glue::config::load_and_check(glue_path, &self.state).await;
            if let Some(a) = &self.alerts {
                a.set_config_problems(&glue::config::file_name_of(glue_path), problems);
            }
        }

        // Glue manager: unified handler for switches, counters, and all other
        // glue device types. Replaces the old SwitchManager.
        let mut glue_mgr = glue::GlueManager::new(
            self.internal_bus.clone(),
            self.pub_bus.clone(),
            self.state.clone(),
        )
        .with_answers(answers.clone());
        if let Some(ref path) = self.glue_path {
            glue_mgr = glue_mgr.with_config_path(path.clone());
        }
        if let Some(a) = &self.alerts {
            glue_mgr = glue_mgr.with_alerts(a.clone());
        }
        tokio::spawn(glue_mgr.start());

        // On startup: schemas for core's own devices, and groups worked out again.
        {
            let store = self.state.clone();
            let bus = self.pub_bus.clone();
            tokio::spawn(async move {
                // Core's own devices never had schemas, so every client
                // inferred them — a timer's `state` became a text box wanting
                // `"finished"` with the quotes.
                glue::publish_core_device_schemas(&store).await;
                // A group only recalculates when a member changes, so one
                // whose members did not move while the hub was down reads as
                // "nothing matches" when it may be fully satisfied.
                glue::recalculate_all_groups(&store, &bus).await;
            });
        }

        // Normalize any device.area still holding a raw plugin label
        // ("Living Room" → "living_room"). Registrations are normalized at
        // ingest now, so live plugins heal their own devices on the next
        // registration — but devices whose plugin is stopped or gone would stay
        // split from the rest of their room, so sweep them once here.
        {
            let store = self.state.clone();
            tokio::spawn(async move {
                match device_naming::migrate_area_names(&store).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(devices = n, "Changed the area of {n} devices from a plugin's raw label to homeCore's area id (\"Living Room\" to \"living_room\"), so they join the rest of their room"),
                    Err(e) => tracing::warn!(error = %e, "Could not change devices' raw area labels to homeCore's area ids at startup: {e}. Devices still holding a raw label show apart from their room until their plugin registers them again"),
                }
            });
        }

        // Mode manager: solar + manual named boolean modes.
        if let Some(modes_path) = self.modes_path.clone() {
            let mut mode_mgr = mode_manager::ModeManager::new(
                self.internal_bus.clone(),
                self.pub_bus.clone(),
                self.state.clone(),
                self.location,
                modes_path,
                self.startup_delay_secs,
            )
            .with_answers(answers.clone());
            if let Some(a) = &self.alerts {
                mode_mgr = mode_mgr.with_alerts(a.clone());
            }
            tokio::spawn(mode_mgr.start());
        }

        // ── Calendar store ────────────────────────────────────────────────
        // Load `.ics` files from the calendar directory (if configured), start
        // the file watcher, and schedule auto-refresh for URL-sourced calendars.
        let calendar_handle: Option<CalendarHandle> = if let Some(ref cal_dir) = self.calendar_dir {
            let expansion_days = self.calendar_expansion_days;
            let dir = cal_dir.clone();

            let initial = match tokio::task::spawn_blocking(move || {
                calendar_store::load_dir(&dir, expansion_days)
            })
            .await
            {
                Ok(Ok(entries)) => {
                    info!(
                        count          = entries.len(),
                        dir            = %cal_dir.display(),
                        expansion_days = expansion_days,
                        "Loaded {} calendars from {}, with events up to {expansion_days} days ahead",
                        entries.len(),
                        cal_dir.display()
                    );
                    entries
                }
                Ok(Err(e)) => {
                    warn!(dir = %cal_dir.display(), error = %e, "Could not load calendars from {}: {e}. homeCore starts with no calendars; they load when a file there changes", cal_dir.display());
                    vec![]
                }
                Err(e) => {
                    warn!(dir = %cal_dir.display(), error = %e, "Loading calendars from {} crashed: {e}. homeCore starts with no calendars; they load when a file there changes", cal_dir.display());
                    vec![]
                }
            };

            // Populate the pre-created handle (shared with the engine).
            *early_calendar_handle.write().await = initial;
            let handle = Arc::clone(&early_calendar_handle);

            // Hot-reload watcher (keep alive in the process).
            match calendar_store::watch(cal_dir.clone(), Arc::clone(&handle), expansion_days) {
                Ok(_watcher) => {
                    // Intentionally leak the watcher so it stays alive for the
                    // lifetime of the process.  This mirrors how RuleWatcher is
                    // handled in main.rs.
                    std::mem::forget(_watcher);
                }
                Err(e) => {
                    warn!(dir = %cal_dir.display(), error = %e, "Could not watch the calendar folder {} for changes: {e}. Calendar files changed there load only after homeCore restarts", cal_dir.display())
                }
            }

            // Auto-refresh task for URL-sourced calendars.
            calendar_store::spawn_auto_refresh(
                cal_dir.clone(),
                Arc::clone(&handle),
                expansion_days,
            );

            Some(handle)
        } else {
            None
        };

        // Scheduler: time-based and solar triggers; publishes to public bus only.
        let mut sched = scheduler::Scheduler::new(
            self.pub_bus.clone(),
            self.location.latitude,
            self.location.longitude,
            Arc::clone(&rules_handle),
            self.catchup_window_minutes,
        );
        if let Some(path) = &self.scheduler_alive_file {
            sched = sched.with_alive_file(path.clone());
        }
        if let Some(ref cal) = calendar_handle {
            sched = sched.with_calendar(Arc::clone(cal));
        }
        if let Some(a) = &self.alerts {
            sched = sched.with_alerts(a.clone());
        }
        let sched_periodic = Arc::clone(&sched.last_periodic_fire);
        tokio::spawn(sched.run(shutdown_rx.clone()));

        // Combined purge callback: cleans engine DashMaps + scheduler periodic map.
        let purge_fn: rule_loader::RulesReloadCallback = Arc::new(move |rules: &[Rule]| {
            engine_purge(rules);
            let live_ids: std::collections::HashSet<uuid::Uuid> =
                rules.iter().map(|r| r.id).collect();
            sched_periodic.retain(|id, _| live_ids.contains(id));
        });

        Ok((rules_handle, fire_history, calendar_handle, purge_fn))
    }
}
