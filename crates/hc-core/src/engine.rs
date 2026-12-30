//! Rule engine — listens on the event bus, evaluates rules, dispatches actions.
//!
//! # In-memory device cache
//! [`LiveDevices`] is populated at startup from the state store and updated
//! synchronously on every `DeviceStateChanged` event *before* rule evaluation
//! begins. Condition checks never call `spawn_blocking` or touch redb. A
//! firing takes the devices as they are by reference count, not by copying
//! them (see `hc_scripting::DeviceSnapshot`).
//!
//! # Rules, indexed
//! The rules are filed by the kind of event their moments wait for and the
//! devices they name ([`crate::rule_index`]), shared rather than copied, and
//! refiled only after the list is edited. An event looks at the rules it can
//! start and no others, so dispatch does not slow down as rules are added.
//! No lock is held while rules are evaluated, so hot-reload is never blocked.
//!
//! # Advanced rule features
//! - `required_expression` — Rhai gate evaluated before trigger fires
//! - `trigger_condition` — per-rule Rhai gate evaluated after trigger fires
//! - `from` / `not_from` / `not_to` / `device_ids` on DeviceStateChanged
//! - `ButtonEvent` and `NumericThreshold` trigger variants
//! - `Periodic` trigger (handled by scheduler, see scheduler.rs)
//! - `And` / `Or` / `Xor` / `PrivateBooleanIs` conditions
//! - `for_duration_secs` on state triggers — deferred fire via synthetic event
//! - Per-rule logging levels (`log_events`, `log_triggers`, `log_actions`)
//! - Pause state check before action dispatch

use crate::calendar_store::CalendarHandle;
use crate::command_confirm::StepConfirmation;
use crate::executor::{execute_actions, ActionOutcome, ActionTrace, ExecutorContext};
use crate::live_devices::LiveDevices;
use crate::rule_index::RuleIndex;
use crate::EventBus;
use crate::RuleSet;
use anyhow::Result;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use hc_notify::NotificationService;
use hc_scripting::{DeviceSnapshot, ScriptRuntime, AST};
use hc_state::StateStore;
use hc_types::event::Event;
use hc_types::rule::{
    ButtonEventType, CompareOp, Condition, Rule, RunMode, ThresholdOp, Trigger, TriggerContext,
};
use serde_json::Value as JsonValue;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tracing::{debug, info, warn};
use uuid::Uuid;

pub const HISTORY_RING_SIZE: usize = 20;

async fn device_log_name(state: &StateStore, device_id: &str) -> String {
    match state.get_device_shared(device_id) {
        Some(device) => device
            .canonical_name
            .clone()
            .or_else(|| (!device.name.is_empty()).then(|| device.name.clone()))
            .unwrap_or_else(|| device_id.to_string()),
        None => device_id.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Trace types
// ---------------------------------------------------------------------------

/// Overall outcome of a single rule evaluation attempt.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum FireOutcome {
    /// All conditions passed and actions were dispatched.
    Fired,
    /// A condition failed — evaluation stopped at `at_index`.
    ConditionFailed { at_index: usize, reason: String },
    /// Rule skipped because it fired within `cooldown_secs`.
    Cooldown { remaining_secs: u64 },
    /// Rule is currently paused via `PauseRule` action.
    Paused,
    /// `required_expression` evaluated to `false`.
    RequiredExpressionFailed,
    /// `trigger_condition` evaluated to `false`.
    TriggerGateFailed,
    /// Rule was skipped due to `run_mode` concurrency policy (Single or Queued).
    Skipped { reason: String },
}

/// Per-condition evaluation result within a rule firing.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConditionTrace {
    /// Condition variant name (e.g. "DeviceState", "TimeWindow").
    pub condition_type: String,
    pub passed: bool,
    /// Actual value read at evaluation time (device attribute, elapsed seconds, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<JsonValue>,
    /// Expected value or constraint from the rule definition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<JsonValue>,
    /// Human-readable one-line summary, e.g. `"open == false (actual: true) → FAIL"`.
    pub reason: String,
}

/// A single recorded rule evaluation attempt (conditions + actions).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RuleFiring {
    pub timestamp: chrono::DateTime<Utc>,
    /// Trigger variant that produced this firing attempt.
    pub trigger_type: String,
    /// Context captured from the triggering event.
    pub trigger_context: hc_types::rule::TriggerContext,
    /// Overall outcome of this attempt.
    pub outcome: FireOutcome,
    /// Per-condition results (in order; stops at first failure).
    pub conditions: Vec<ConditionTrace>,
    /// Per-action results (top-level actions only).
    pub actions: Vec<ActionTrace>,
    /// Milliseconds spent evaluating conditions.
    pub eval_ms: u64,
}

/// Per-rule ring buffer of recent firings; keyed by rule `Uuid`.
pub type FireHistoryHandle = Arc<DashMap<Uuid, VecDeque<RuleFiring>>>;

/// A run read back from the database whose steps were stored `pending`
/// (core stopped within their window): how its commands settled is unknown,
/// and nothing will settle them now.
fn forget_unsettled(firing: &mut RuleFiring) {
    for t in &mut firing.actions {
        if t.confirmation == Some(StepConfirmation::Pending) {
            t.confirmation = None;
        }
    }
}

#[derive(Clone)]
pub struct RuleEngine {
    internal_bus: EventBus,
    pub_bus: EventBus,
    rules: Arc<RuleSet>,
    /// The rules filed for dispatch, rebuilt after the list is edited.
    rule_index: Arc<std::sync::Mutex<Option<Arc<RuleIndex>>>>,
    state: StateStore,
    publish: Option<hc_mqtt_client::PublishHandle>,
    notify: Option<Arc<NotificationService>>,
    plugin_files: crate::pictures::PluginFilesSlot,
    /// In-memory device attribute cache.
    device_cache: Arc<LiveDevices>,
    /// Per-attribute last-changed timestamps for `Condition::TimeElapsed`.
    attr_changed_at: Arc<DashMap<String, HashMap<String, DateTime<Utc>>>>,
    /// Per-rule ring buffer of the last `HISTORY_RING_SIZE` evaluation attempts.
    fire_history: FireHistoryHandle,
    /// Count of rule action tasks currently executing.
    in_flight: Arc<AtomicUsize>,
    /// Per-rule last-fire timestamps for cooldown enforcement.
    cooldown_map: Arc<DashMap<Uuid, Instant>>,
    /// Active cancellable delays shared with executor contexts.
    delay_registry: Arc<DashMap<String, Arc<tokio::sync::Notify>>>,
    /// Pause state per rule — checked before dispatching actions.
    pause_state: Arc<DashMap<Uuid, bool>>,
    /// Rule-local variable store; key = (rule_id, variable_name).
    rule_vars: Arc<DashMap<(Uuid, String), JsonValue>>,
    /// Private boolean store; key = (rule_id, boolean_name).
    priv_bools: Arc<DashMap<(Uuid, String), bool>>,
    /// Per-rule device state capture store for `CaptureDeviceState` /
    /// `RestoreDeviceState`.  Key: `(rule_id, capture_key)`.
    capture_store: crate::executor::CaptureStore,
    /// Cross-rule hub variable store.  Key: variable name.
    hub_vars: Arc<DashMap<String, JsonValue>>,
    /// Per rule: its runs in flight, for the run modes.
    rule_in_flight: Arc<DashMap<Uuid, Arc<RuleRuns>>>,
    /// Seconds to wait for in-flight tasks during graceful shutdown.
    drain_timeout_secs: u64,
    /// Shared calendar store for `Condition::CalendarActive`.
    calendars: Option<CalendarHandle>,
    /// The active alerts, for the alert checks and steps.
    alerts: Option<crate::alerts::AlertsHandle>,
    /// Per-script compiled Rhai ASTs, keyed by script text. Populated on first
    /// use and retained for the lifetime of the engine. Stale entries are
    /// harmless — they're simply never referenced again after a rule reload.
    script_cache: Arc<DashMap<String, Arc<AST>>>,
    /// `for_duration_secs` waits in progress, one per rule, moment and device.
    deferred: Arc<DashMap<DeferKey, Deferred>>,
    /// Numbers each wait, so one that was called off doesn't fire.
    deferred_seq: Arc<std::sync::atomic::AtomicU64>,
}

/// A `for_duration_secs` wait: the rule, the index of its moment, and the
/// device that changed (empty when the event names none).
type DeferKey = (Uuid, usize, String);

/// One wait in progress: what must keep holding until it is up.
struct Deferred {
    seq: u64,
    trigger: Trigger,
    /// For an availability moment, the availability that must hold.
    held: Option<bool>,
}

impl RuleEngine {
    pub fn new(
        internal_bus: EventBus,
        pub_bus: EventBus,
        rules: Vec<Rule>,
        state: StateStore,
        publish: Option<hc_mqtt_client::PublishHandle>,
        notify: Option<Arc<NotificationService>>,
    ) -> Self {
        // Initialise rule-local variables from each rule's `variables` map.
        let rule_vars: Arc<DashMap<(Uuid, String), JsonValue>> = Arc::new(DashMap::new());
        for rule in &rules {
            for (name, initial) in &rule.variables {
                rule_vars.insert((rule.id, name.clone()), initial.clone());
            }
        }

        Self {
            internal_bus,
            pub_bus,
            rules: Arc::new(RuleSet::new(rules)),
            rule_index: Default::default(),
            state,
            publish,
            notify,
            plugin_files: Default::default(),
            device_cache: Arc::new(LiveDevices::new()),
            attr_changed_at: Arc::new(DashMap::new()),
            fire_history: Arc::new(DashMap::new()),
            in_flight: Arc::new(AtomicUsize::new(0)),
            cooldown_map: Arc::new(DashMap::new()),
            delay_registry: Arc::new(DashMap::new()),
            pause_state: Arc::new(DashMap::new()),
            rule_vars,
            priv_bools: Arc::new(DashMap::new()),
            capture_store: Arc::new(DashMap::new()),
            hub_vars: Arc::new(DashMap::new()),
            rule_in_flight: Arc::new(DashMap::new()),
            drain_timeout_secs: 10,
            calendars: None,
            alerts: None,
            script_cache: Arc::new(DashMap::new()),
            deferred: Arc::new(DashMap::new()),
            deferred_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// The rules filed for dispatch, as of the list's latest edit.
    async fn rule_index(&self) -> Arc<RuleIndex> {
        let edits = self.rules.edits();
        if let Some(index) = self.rule_index.lock().unwrap().as_ref() {
            if index.edits == edits {
                return Arc::clone(index);
            }
        }
        let index = Arc::new(RuleIndex::build(&self.rules.read().await, edits));
        *self.rule_index.lock().unwrap() = Some(Arc::clone(&index));
        index
    }

    /// Get-or-compile a script AST, caching the result for later reuse.
    ///
    /// `as_expression = true` uses Rhai's stricter expression parser (no
    /// statements, no trailing semicolon); used for condition gates.
    fn get_or_compile_ast(&self, script: &str, as_expression: bool) -> Result<Arc<AST>> {
        if let Some(entry) = self.script_cache.get(script) {
            let arc: &Arc<AST> = entry.value();
            return Ok(Arc::clone(arc));
        }
        let runtime = ScriptRuntime::new();
        let ast = if as_expression {
            runtime.compile_expression(script)?
        } else {
            runtime.compile(script)?
        };
        let arc: Arc<AST> = Arc::new(ast);
        self.script_cache
            .insert(script.to_string(), Arc::clone(&arc));
        Ok(arc)
    }

    /// Attach a calendar handle for `Condition::CalendarActive` evaluation.
    pub fn with_calendars(mut self, handle: CalendarHandle) -> Self {
        self.calendars = Some(handle);
        self
    }

    /// Read the active alerts from `handle`, for the alert checks and steps.
    pub fn with_alerts(mut self, handle: crate::alerts::AlertsHandle) -> Self {
        self.alerts = Some(handle);
        self
    }

    /// Keep rule pauses (`PauseRule`) in `handle`, shared with the API, so a
    /// paused rule can be seen and resumed by hand.
    pub fn with_pauses(mut self, handle: Pauses) -> Self {
        self.pause_state = handle;
        self
    }

    /// Keep hub variables in `handle`, shared with whoever lists them.
    /// Where Notify steps fetch their pictures.
    pub fn with_plugin_files(mut self, slot: crate::pictures::PluginFilesSlot) -> Self {
        self.plugin_files = slot;
        self
    }

    pub fn with_hub_vars(mut self, handle: HubVars) -> Self {
        self.hub_vars = handle;
        self
    }

    /// Override the graceful shutdown drain timeout (default: 10 s).
    pub fn with_drain_timeout(mut self, secs: u64) -> Self {
        self.drain_timeout_secs = secs;
        self
    }

    /// Returns a handle to update the live rule set without restart.
    pub fn rules_handle(&self) -> Arc<RuleSet> {
        Arc::clone(&self.rules)
    }

    /// Returns a handle to the rule fire history ring buffers.
    pub fn fire_history_handle(&self) -> FireHistoryHandle {
        Arc::clone(&self.fire_history)
    }

    /// Returns a handle to the in-flight task counter, used for graceful shutdown.
    pub fn in_flight_handle(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.in_flight)
    }

    /// Returns a closure that purges state for rule IDs no longer in the live set.
    /// Pass this to `RuleWatcher` as the post-reload callback.
    pub fn purge_callback(&self) -> impl Fn(&[Rule]) + Send + Sync + 'static {
        let cooldown_map = Arc::clone(&self.cooldown_map);
        let pause_state = Arc::clone(&self.pause_state);
        let rule_vars = Arc::clone(&self.rule_vars);
        let priv_bools = Arc::clone(&self.priv_bools);
        let capture_store = Arc::clone(&self.capture_store);
        let rule_in_flight = Arc::clone(&self.rule_in_flight);
        let fire_history = Arc::clone(&self.fire_history);
        let delay_registry = Arc::clone(&self.delay_registry);
        let deferred = Arc::clone(&self.deferred);
        let script_cache = Arc::clone(&self.script_cache);

        move |live_rules: &[Rule]| {
            let live_ids: std::collections::HashSet<Uuid> =
                live_rules.iter().map(|r| r.id).collect();

            // A rule switched off or deleted stops its runs in flight. They
            // carried on: "off in 10 minutes" still turned the light off
            // after the rule was switched off to stop exactly that.
            let enabled: std::collections::HashSet<Uuid> = live_rules
                .iter()
                .filter(|r| r.enabled)
                .map(|r| r.id)
                .collect();
            for entry in rule_in_flight.iter() {
                let id = *entry.key();
                if !enabled.contains(&id) && entry.value().count.load(Ordering::SeqCst) > 0 {
                    info!(rule_id = %id, "Rule {id} was switched off or deleted while it had runs in flight; homeCore is stopping those runs and cancelling their pending delays");
                    entry.value().stop_all();
                    cancel_delays(&delay_registry, id);
                }
            }
            // Its `for_duration_secs` waits go too.
            deferred.retain(|(id, _, _), _| enabled.contains(id));
            // Scripts are cached by their text, so an edited one left the old
            // text's entry behind for good.
            script_cache.clear();

            let before =
                cooldown_map.len() + pause_state.len() + rule_in_flight.len() + fire_history.len();

            cooldown_map.retain(|id, _| live_ids.contains(id));
            pause_state.retain(|id, _| live_ids.contains(id));
            rule_in_flight.retain(|id, _| live_ids.contains(id));
            fire_history.retain(|id, _| live_ids.contains(id));
            rule_vars.retain(|(id, _), _| live_ids.contains(id));
            // A rule's `variables` start at their declared values. Only the
            // rules there at startup were seeded, so a rule made or given a
            // new variable later read it as unset and counted from 0.
            // Values a rule has already set are kept.
            for rule in live_rules {
                for (name, initial) in &rule.variables {
                    rule_vars
                        .entry((rule.id, name.clone()))
                        .or_insert_with(|| initial.clone());
                }
            }
            priv_bools.retain(|(id, _), _| live_ids.contains(id));
            capture_store.retain(|(id, _), _| live_ids.contains(id));

            let after =
                cooldown_map.len() + pause_state.len() + rule_in_flight.len() + fire_history.len();
            let purged = before.saturating_sub(after);
            if purged > 0 {
                tracing::debug!(purged, "Purged stale rule state entries after hot-reload");
            }
        }
    }

    /// Drive the rule engine until the bus is dropped or `shutdown` fires.
    /// Listens from the moment this is called, not from when the task first
    /// runs: the device cache below loads before the loop starts, and the
    /// scheduler's startup catch-up, published in the meantime, went to no
    /// one and was lost.
    pub fn run(
        self,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> impl std::future::Future<Output = ()> + Send {
        let internal_rx = self.internal_bus.subscribe();
        let pub_rx = self.pub_bus.subscribe();
        self.run_listening(internal_rx, pub_rx, shutdown)
    }

    async fn run_listening(
        self,
        mut internal_rx: tokio::sync::broadcast::Receiver<Event>,
        mut pub_rx: tokio::sync::broadcast::Receiver<Event>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        // Pre-populate device cache from current state store.
        match self.load_device_cache().await {
            Ok(count) => {
                info!(count, "Rule engine loaded the current state of {count} devices from the state store, so conditions see them from the start");
            }
            Err(e) => {
                warn!(error = %e, "Rule engine could not load device states from the state store at start: {e}. Conditions see a device only after its next state change")
            }
        }

        let _ = self.pub_bus.publish(Event::Custom {
            timestamp: Utc::now(),
            event_type: "system_started".to_string(),
            payload: serde_json::json!({}),
        });
        info!("Rule engine started; it now listens for events and runs rules whose triggers match");

        // When no external shutdown sender was provided, `lib.rs` creates a
        // watch channel but immediately drops the sender.  A dropped sender
        // causes `shutdown.changed()` to return `Err(Closed)` on every poll,
        // which — combined with `biased` — would starve the recv branches.
        // Track whether the shutdown channel is still active so we can fall back
        // to an event-only loop once it's closed.
        let mut shutdown_active = true;

        loop {
            if shutdown_active {
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        match changed {
                            Ok(()) => {
                                if *shutdown.borrow() {
                                    info!("Rule engine received the shutdown signal; it stops taking events and waits for runs in flight to finish");
                                    break;
                                }
                            }
                            Err(_) => {
                                // Sender dropped — no more shutdown signals possible.
                                // Switch to the event-only path below.
                                shutdown_active = false;
                            }
                        }
                    }
                    result = internal_rx.recv() => {
                        match result {
                            Ok(event) => {
                                if let Err(e) = self.handle_event(&event).await {
                                    warn!(error = %e, "Rule engine could not handle an event from the internal bus: {e}. Rules for that event may not have run; the engine carries on with the next event");
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                self.fell_behind("internal", n).await;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    result = pub_rx.recv() => {
                        match result {
                            Ok(event) => {
                                if let Err(e) = self.handle_event(&event).await {
                                    warn!(error = %e, "Rule engine could not handle an event from the public bus: {e}. Rules for that event may not have run; the engine carries on with the next event");
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                self.fell_behind("public", n).await;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            } else {
                // Shutdown channel is gone — just wait for bus events.
                tokio::select! {
                    result = internal_rx.recv() => {
                        match result {
                            Ok(event) => {
                                if let Err(e) = self.handle_event(&event).await {
                                    warn!(error = %e, "Rule engine could not handle an event from the internal bus: {e}. Rules for that event may not have run; the engine carries on with the next event");
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                self.fell_behind("internal", n).await;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    result = pub_rx.recv() => {
                        match result {
                            Ok(event) => {
                                if let Err(e) = self.handle_event(&event).await {
                                    warn!(error = %e, "Rule engine could not handle an event from the public bus: {e}. Rules for that event may not have run; the engine carries on with the next event");
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                self.fell_behind("public", n).await;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        }

        // Drain in-flight tasks (up to drain_timeout_secs).
        let deadline = Instant::now() + Duration::from_secs(self.drain_timeout_secs);
        loop {
            let n = self.in_flight.load(Ordering::SeqCst);
            if n == 0 {
                break;
            }
            if Instant::now() >= deadline {
                warn!(
                    in_flight = n,
                    "Rule engine stopped with {n} rule runs still in flight: they did not finish within the {} s shutdown wait and are cut off",
                    self.drain_timeout_secs
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        info!("Rule engine stopped; no rules run until homeCore starts again");
    }

    /// Fill what rules read of every device from the state store: at start,
    /// and after events were skipped. Returns how many devices there are.
    async fn load_device_cache(&self) -> Result<usize> {
        let devices = self.state.list_devices().await?;
        let count = devices.len();
        let known: std::collections::HashSet<&str> =
            devices.iter().map(|d| d.device_id.as_str()).collect();
        // One removed meanwhile (its `DeviceRemoved` among the skipped).
        for gone in self
            .device_cache
            .ids()
            .into_iter()
            .filter(|id| !known.contains(id.as_str()))
        {
            self.device_cache.remove(&gone);
            self.attr_changed_at.remove(&gone);
        }
        for d in devices {
            // **What the device record remembers beats what this
            // process just started.** Seeding every attribute with
            // `last_seen` made a `TimeElapsed` condition read as if
            // the whole house had changed at boot, so "no motion for
            // 20 minutes" could not be true until 20 minutes after a
            // restart. `attributes_changed_at` is persisted for
            // exactly this; `last_seen` remains the fallback for an
            // attribute that has not moved since the field existed.
            let baseline = d.last_seen;
            let ts_map: HashMap<String, DateTime<Utc>> = d
                .attributes
                .keys()
                .map(|k| {
                    let at = d.attributes_changed_at.get(k).copied().unwrap_or(baseline);
                    (k.clone(), at)
                })
                .collect();
            self.attr_changed_at.insert(d.device_id.clone(), ts_map);
            self.device_cache
                .insert(d.device_id, d.attributes.into_iter().collect());
        }
        Ok(count)
    }

    /// Events were skipped (`n` of them, on `bus`): say so, and read every
    /// device's state from the store again. A device whose change was among
    /// the skipped kept its old state in what conditions read until it next
    /// reported, which for a door that had just closed could be hours.
    async fn fell_behind(&self, bus: &str, n: u64) {
        warn!(skipped = n, "Rule engine fell behind and skipped {n} events on the {bus} bus; rules those events would have triggered did not run. The system may be overloaded. Device states are read from the state store again, so conditions go by what each device says now");
        if let Err(e) = self.load_device_cache().await {
            warn!(error = %e, "Rule engine could not read device states from the state store after skipping events: {e}. A condition may go by a device's old state until that device next reports");
        }
    }

    async fn handle_event(&self, event: &Event) -> Result<()> {
        // ── 1. Update device cache ─────────────────────────────────────────────
        if let Event::DeviceStateChanged {
            device_id, current, ..
        } = event
        {
            let now = Utc::now();
            {
                let prev_attrs = self.device_cache.get(device_id.as_str());
                let mut ts_entry = self.attr_changed_at.entry(device_id.clone()).or_default();
                for (k, new_v) in current {
                    let changed =
                        prev_attrs.as_ref().and_then(|p| p.get(k.as_str())) != Some(new_v);
                    if changed {
                        ts_entry.insert(k.clone(), now);
                    }
                }
            }
            // `current` is the device's whole state: an attribute it no longer
            // reports is gone from it, so it goes from here too. Merging kept
            // it, and conditions went on reading a value the API no longer had.
            self.device_cache.insert(device_id.clone(), current.clone());
            // A `for_duration_secs` wait on this device whose state no longer
            // holds is over: "open for 5 minutes" means open all along.
            self.deferred.retain(|(_, _, dev), d| {
                dev != device_id
                    || d.held.is_some()
                    || still_matches_for_duration(&d.trigger, &self.device_cache, Some(dev))
            });
        }
        // A device removed is gone from what rules read: kept, a check on a
        // removed mode, or a script's `device_state`, read its last state
        // (a mode left "on") until core restarted.
        if let Event::DeviceRemoved { device_id, .. } = event {
            self.device_cache.remove(device_id);
            self.attr_changed_at.remove(device_id);
        }
        // A device added while core runs is in what rules read from the start.
        // A helper made through the API is written straight to the store with
        // no state change behind it, so a check on a new switch failed with
        // "not found" until the switch first changed or core restarted. A
        // state report that got here first is newer, so it is kept.
        if let Event::DeviceAdded { device, .. } = event {
            if self.device_cache.get(device.device_id.as_str()).is_none() {
                let baseline = device.last_seen;
                let ts_map: HashMap<String, DateTime<Utc>> = device
                    .attributes
                    .keys()
                    .map(|k| {
                        let at = device
                            .attributes_changed_at
                            .get(k)
                            .copied()
                            .unwrap_or(baseline);
                        (k.clone(), at)
                    })
                    .collect();
                self.attr_changed_at
                    .insert(device.device_id.clone(), ts_map);
                self.device_cache.insert(
                    device.device_id.clone(),
                    device.attributes.clone().into_iter().collect(),
                );
            }
        }
        if let Event::DeviceAvailabilityChanged {
            device_id,
            available,
            ..
        } = event
        {
            self.deferred.retain(|(_, _, dev), d| {
                dev != device_id || d.held.is_none_or(|h| h == *available)
            });
        }

        // ── 2. The rules, indexed ─────────────────────────────────────────────
        // Shared, so no lock is held across the awaits below and nothing is
        // copied: this runs for every device report and every MQTT message.
        let index = self.rule_index().await;

        // ── 3. Scheduler tick (pass-through to fire_rule) ─────────────────────
        if let Event::Custom {
            event_type,
            payload,
            ..
        } = event
        {
            if event_type == "scheduler_tick" {
                if let Some(rule_id_str) = payload.get("rule_id").and_then(|v| v.as_str()) {
                    if let Ok(rule_id) = Uuid::parse_str(rule_id_str) {
                        if let Some(rule) = index.rule(rule_id).filter(|r| r.enabled) {
                            debug!(rule_name = %rule.name, rule_id = %rule.id, "rule.trigger: scheduler_tick matched");
                            // An alert that has lasted long enough rides along.
                            let tctx = match payload
                                .get("alert")
                                .and_then(|a| serde_json::from_value(a.clone()).ok())
                            {
                                Some(alert) => alert_trigger_ctx(
                                    &alert,
                                    "alert_active_for",
                                    rule.trigger_label.clone(),
                                ),
                                None => TriggerContext::default(),
                            };
                            let _ = self.fire_rule(rule, tctx).await?;
                        }
                    }
                }
                return Ok(());
            }

            // Someone asked for the rule to run now (POST /automations/{id}/run):
            // off or on, whatever its moments, with or without its checks.
            if event_type == MANUAL_RUN_EVENT {
                let rule_id = payload
                    .get("rule_id")
                    .and_then(|v| v.as_str())
                    .and_then(|v| Uuid::parse_str(v).ok());
                if let Some(rule) = rule_id.and_then(|id| index.rule(id)) {
                    let checks = payload
                        .get("checks")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let tctx = TriggerContext {
                        event_type: Some(MANUAL_RUN.into()),
                        change_actor_id: payload
                            .get("actor_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        change_actor_name: payload
                            .get("actor_name")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        trigger_label: rule.trigger_label.clone(),
                        ..TriggerContext::default()
                    };
                    info!(rule_name = %rule.name, rule_id = %rule.id, checks, "Rule \"{}\" ({}) was asked to run now (conditions checked: {checks})", rule.name, rule.id);
                    let _ = self.fire(rule, tctx, Run::Asked { checks }).await?;
                }
                return Ok(());
            }

            // Deferred for_duration_secs re-check
            if event_type == "deferred_rule_fire" {
                if let Some(rule_id_str) = payload.get("rule_id").and_then(|v| v.as_str()) {
                    if let Ok(rule_id) = Uuid::parse_str(rule_id_str) {
                        if let Some(rule) = index.rule(rule_id).filter(|r| r.enabled) {
                            debug!(rule_name = %rule.name, rule_id = %rule.id, "rule.trigger: deferred_rule_fire — re-checking");
                            let index = payload
                                .get("trigger_index")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0) as usize;
                            let trigger = rule.all_triggers().nth(index).unwrap_or(&rule.trigger);
                            let held = payload.get("available").and_then(|v| v.as_bool());
                            let changed = payload.get("device_id").and_then(|v| v.as_str());
                            if still_matches_for_duration(trigger, &self.device_cache, changed)
                                && availability_held(&self.state, trigger, held).await
                            {
                                let tctx = payload
                                    .get("context")
                                    .and_then(|c| {
                                        serde_json::from_value::<TriggerContext>(c.clone()).ok()
                                    })
                                    .unwrap_or_else(|| TriggerContext {
                                        trigger_index: (!rule.triggers.is_empty()).then_some(index),
                                        ..TriggerContext::default()
                                    });
                                let _ = self.fire_rule(rule, tctx).await?;
                            } else {
                                debug!(rule_name = %rule.name, "deferred_rule_fire: device state changed, not firing");
                            }
                        }
                    }
                }
                return Ok(());
            }
        }

        log_incoming_event(&self.state, event).await;

        // ── 4. Trigger matching ────────────────────────────────────────────────
        let mut matching: Vec<(&Rule, TriggerContext, bool /* deferred */)> = Vec::new();
        let candidates = index.candidates(event);
        for rule in candidates.iter().map(|r| r.as_ref()) {
            if !rule.enabled {
                debug!(rule_name = %rule.name, "rule.trigger: SKIP (disabled)");
                continue;
            }
            // The first of the rule's moments that matches starts it; a rule
            // runs once for an event however many of its moments match.
            let mut found: Option<(usize, &Trigger)> = None;
            for (index, trigger) in rule.all_triggers().enumerate() {
                if !trigger_kind_can_match_event(trigger, event) {
                    continue;
                }
                match trigger_check(trigger, event) {
                    TriggerResult::Matched => {
                        found = Some((index, trigger));
                        break;
                    }
                    TriggerResult::NoMatch(reason) => {
                        debug!(
                            rule_name = %rule.name, rule_id = %rule.id,
                            trigger   = trigger_type(trigger),
                            matched   = false, reason, "rule.trigger"
                        );
                    }
                }
            }
            let Some((index, trigger)) = found else {
                continue;
            };
            if rule.log_events {
                info!(
                    rule_name = %rule.name, rule_id = %rule.id,
                    trigger   = trigger_type(trigger),
                    "Rule \"{}\" ({}): its {} trigger matched this event",
                    rule.name, rule.id, trigger_type(trigger)
                );
            } else {
                debug!(
                    rule_name = %rule.name, rule_id = %rule.id,
                    trigger   = trigger_type(trigger),
                    matched   = true, "rule.trigger"
                );
            }
            let tctx = extract_trigger_ctx(event, rule, trigger, index);
            // Check for_duration_secs — if set, defer the fire
            let for_dur = trigger_for_duration(trigger);
            // What started the wait goes with it, to be the run's context:
            // "either door open for 5 minutes" ran knowing neither which
            // door nor its value, so `{{trigger.device_id}}` was empty.
            let held_ctx = serde_json::to_value(&tctx).unwrap_or(JsonValue::Null);
            matching.push((rule, tctx, for_dur.is_some()));

            if let Some(dur_secs) = for_dur {
                let rule_id = rule.id;
                let rule_name = rule.name.clone();
                let trigger = trigger.clone();
                let bus = self.pub_bus.clone();
                let cache = Arc::clone(&self.device_cache);
                let state = self.state.clone();
                // The availability the device changed to, which must still hold.
                let held = match event {
                    Event::DeviceAvailabilityChanged { available, .. } => Some(*available),
                    _ => None,
                };
                // The device that changed: of several a trigger names, the one
                // whose state must still hold. Reading only the first, a rule
                // on two doors "open for 5 minutes" checked the wrong door.
                let changed = match event {
                    Event::DeviceStateChanged { device_id, .. } => Some(device_id.clone()),
                    _ => None,
                };
                // One wait per rule, moment and device. A wait already under
                // way keeps its start: each report "still above 30" started
                // another, and the rule fired once per report. A wait whose
                // state stopped holding was called off above, so the door
                // that closed and opened again waits afresh — before, the
                // first wait fired, early, and then the second fired again.
                let device = match event {
                    Event::DeviceStateChanged { device_id, .. }
                    | Event::DeviceAvailabilityChanged { device_id, .. } => device_id.clone(),
                    _ => String::new(),
                };
                let key: DeferKey = (rule_id, index, device);
                if self.deferred.contains_key(&key) {
                    debug!(rule_name = %rule_name, "for_duration_secs: already waiting");
                    continue;
                }
                let seq = self.deferred_seq.fetch_add(1, Ordering::SeqCst);
                self.deferred.insert(
                    key.clone(),
                    Deferred {
                        seq,
                        trigger: trigger.clone(),
                        held,
                    },
                );
                let deferred = Arc::clone(&self.deferred);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(dur_secs)).await;
                    if deferred.remove_if(&key, |_, d| d.seq == seq).is_none() {
                        debug!(rule_name = %rule_name, "for_duration_secs: called off, not firing");
                        return;
                    }
                    if still_matches_for_duration(&trigger, &cache, changed.as_deref())
                        && availability_held(&state, &trigger, held).await
                    {
                        let _ = bus.publish(Event::Custom {
                            timestamp: Utc::now(),
                            event_type: "deferred_rule_fire".into(),
                            payload: serde_json::json!({
                                "rule_id": rule_id,
                                "trigger_index": index,
                                "available": held,
                                "device_id": changed,
                                "context": held_ctx,
                            }),
                        });
                    } else {
                        debug!(rule_name = %rule_name, "for_duration_secs: state changed, not firing");
                    }
                });
            }
        }

        if matching.is_empty() {
            debug!("rule.trigger: no rules matched this event");
            return Ok(());
        }

        debug!(
            count = matching.len(),
            "rule.trigger: {} rule(s) matched, evaluating",
            matching.len()
        );

        for (rule, tctx, deferred) in matching {
            if deferred {
                // Deferred rules are handled by the spawned task above
                continue;
            }
            let stop = self.fire_rule(rule, tctx).await?;
            if stop {
                debug!(
                    rule_name = %rule.name, rule_id = %rule.id,
                    "rule.trigger: StopRuleChain — halting further evaluation"
                );
                break;
            }
        }
        Ok(())
    }

    /// Push a `RuleFiring` into the in-memory ring buffer and persist to DB.
    fn push_history(&self, rule_id: Uuid, firing: RuleFiring) {
        {
            let mut buf = self.fire_history.entry(rule_id).or_default();
            if buf.len() >= HISTORY_RING_SIZE {
                buf.pop_front();
            }
            buf.push_back(firing.clone());
        }
        Self::persist_firing(self.state.clone(), rule_id, firing);
    }

    /// Store a run whose commands are still settling, wait for them, put the
    /// result into its steps — in the history held in memory, if it is still
    /// there — and update the stored record.
    async fn settle_firing(
        fire_history: FireHistoryHandle,
        store: StateStore,
        rule_id: Uuid,
        mut firing: RuleFiring,
        unsettled: Vec<crate::command_confirm::StepCommands>,
    ) {
        let rid = rule_id.to_string();
        let ts = firing.timestamp.to_rfc3339();
        match serde_json::to_string(&firing) {
            Ok(json) => {
                if let Err(e) = store
                    .append_rule_firing(rid.clone(), ts.clone(), json)
                    .await
                {
                    warn!(rule_id = %rule_id, error = %e, "Could not save a run of rule {rule_id} to the history database: {e}. The run stays in the in-memory history but is lost when homeCore restarts");
                }
            }
            Err(e) => {
                warn!(rule_id = %rule_id, error = %e, "Could not encode a run of rule {rule_id} for the history database: {e}. The run is not saved there; it stays in the in-memory history only")
            }
        }
        let positions: Vec<usize> = unsettled.iter().map(|(p, _)| *p).collect();
        let settled = crate::command_confirm::settle(unsettled).await;
        for pos in positions {
            if let Some(t) = firing.actions.get_mut(pos) {
                // A step whose every answer was lost settles to nothing.
                t.confirmation = None;
            }
        }
        for (pos, s) in &settled {
            if let Some(t) = firing.actions.get_mut(*pos) {
                t.settle(s);
            }
        }
        if let Some(mut buf) = fire_history.get_mut(&rule_id) {
            if let Some(held) = buf
                .iter_mut()
                .rev()
                .find(|f| f.timestamp == firing.timestamp)
            {
                *held = firing.clone();
            }
        }
        let json = match serde_json::to_string(&firing) {
            Ok(j) => j,
            Err(e) => {
                warn!(rule_id = %rule_id, error = %e, "Could not encode a run of rule {rule_id} for the history database: {e}. The run is not saved there; it stays in the in-memory history only");
                return;
            }
        };
        match store
            .update_rule_firing(rid.clone(), ts.clone(), json.clone())
            .await
        {
            Ok(true) => {}
            // The first write failed; this one may not.
            Ok(false) => {
                if let Err(e) = store.append_rule_firing(rid, ts, json).await {
                    warn!(rule_id = %rule_id, error = %e, "Could not save a run of rule {rule_id} to the history database: {e}. The run stays in the in-memory history but is lost when homeCore restarts");
                }
            }
            Err(e) => {
                warn!(rule_id = %rule_id, error = %e, "Could not update a saved run of rule {rule_id} with its settled command results: {e}. The stored run keeps those steps as pending (loaded as unknown after a restart)")
            }
        }
    }

    /// Spawn a background task to write `firing` to the SQLite history table.
    fn persist_firing(store: StateStore, rule_id: Uuid, firing: RuleFiring) {
        tokio::spawn(async move {
            match serde_json::to_string(&firing) {
                Ok(json) => {
                    let rid = rule_id.to_string();
                    let ts = firing.timestamp.to_rfc3339();
                    if let Err(e) = store.append_rule_firing(rid, ts, json).await {
                        warn!(rule_id = %rule_id, error = %e, "Could not save a run of rule {rule_id} to the history database: {e}. The run stays in the in-memory history but is lost when homeCore restarts");
                    }
                }
                Err(e) => {
                    warn!(rule_id = %rule_id, error = %e, "Could not encode a run of rule {rule_id} for the history database: {e}. The run is not saved there; it stays in the in-memory history only")
                }
            }
        });
    }

    /// Pre-populate the in-memory ring buffer from DB records loaded at startup.
    /// A step stored `pending` — core stopped before its commands settled —
    /// is loaded as unknown: nothing will settle it now.
    ///
    /// `records` maps rule_id strings to ordered (oldest-first) JSON strings.
    pub fn populate_fire_history(&self, records: HashMap<String, Vec<String>>) {
        let mut loaded = 0usize;
        for (rule_id_str, jsons) in records {
            if let Ok(rule_id) = Uuid::parse_str(&rule_id_str) {
                let mut buf = self.fire_history.entry(rule_id).or_default();
                for json in jsons {
                    match serde_json::from_str::<RuleFiring>(&json) {
                        Ok(mut firing) => {
                            forget_unsettled(&mut firing);
                            if buf.len() >= HISTORY_RING_SIZE {
                                buf.pop_front();
                            }
                            buf.push_back(firing);
                            loaded += 1;
                        }
                        Err(e) => {
                            warn!(rule_id = %rule_id_str, error = %e, "Skipped a saved run of rule {rule_id_str} while loading run history from the database: it does not parse ({e}). The other runs load normally");
                        }
                    }
                }
            }
        }
        info!(
            entries = loaded,
            "Loaded {loaded} saved rule runs from the history database into the run history"
        );
    }

    /// Build a minimal `RuleFiring` for an early-exit (pre-condition) case.
    fn early_firing(
        &self,
        rule: &Rule,
        trigger_ctx: &TriggerContext,
        outcome: FireOutcome,
    ) -> RuleFiring {
        RuleFiring {
            timestamp: Utc::now(),
            trigger_type: fired_by(rule, trigger_ctx),
            trigger_context: trigger_ctx.clone(),
            outcome,
            conditions: vec![],
            actions: vec![],
            eval_ms: 0,
        }
    }

    /// Fire a rule, returning `Ok(true)` if the rule chain should stop.
    ///
    /// A rule that cannot be checked (a script that does not compile, or
    /// fails on a value that is not there) is that rule's failure alone: it
    /// is logged by name and recorded in the rule's own history, and the
    /// answer is "did not run". Passed up as an error, it ended the whole
    /// event: every other rule the event matched was never looked at, and
    /// the log named no rule.
    async fn fire_rule(&self, rule: &Rule, trigger_ctx: TriggerContext) -> Result<bool> {
        match self.fire(rule, trigger_ctx.clone(), Run::Event).await {
            Ok(stop) => Ok(stop),
            Err(e) => {
                warn!(
                    rule_name = %rule.name, rule_id = %rule.id, error = %format!("{e:#}"),
                    "Rule \"{}\" ({}) did not run: checking it failed: {e:#}. Other rules this event matched run as usual. Fix its script or the value it reads; it is tried again at its next trigger",
                    rule.name, rule.id
                );
                let firing = self.early_firing(
                    rule,
                    &trigger_ctx,
                    FireOutcome::Skipped {
                        reason: format!("could not be checked: {e:#}"),
                    },
                );
                self.push_history(rule.id, firing);
                Ok(false)
            }
        }
    }

    /// Fire a rule because its moment came, or because someone asked.
    async fn fire(&self, rule: &Rule, trigger_ctx: TriggerContext, run: Run) -> Result<bool> {
        let checks = run.checks();
        // ── Pause check ───────────────────────────────────────────────────────
        // Pausing and resting stop a rule running by itself, not when asked.
        if run == Run::Event && self.pause_state.get(&rule.id).map(|v| *v).unwrap_or(false) {
            debug!(rule_name = %rule.name, rule_id = %rule.id, "rule.fire: skipping — rule is paused");
            let firing = self.early_firing(rule, &trigger_ctx, FireOutcome::Paused);
            self.push_history(rule.id, firing);
            return Ok(false);
        }

        // ── Cooldown check ────────────────────────────────────────────────────
        if let Some(cooldown_secs) = rule.cooldown_secs.filter(|_| run == Run::Event) {
            if let Some(last_fire) = self.cooldown_map.get(&rule.id) {
                let elapsed = last_fire.elapsed().as_secs();
                if elapsed < cooldown_secs {
                    let remaining_secs = cooldown_secs - elapsed;
                    debug!(
                        rule_name = %rule.name, rule_id = %rule.id,
                        elapsed_secs = elapsed, cooldown_secs,
                        "rule.cooldown: skipping — within cooldown window"
                    );
                    let firing = self.early_firing(
                        rule,
                        &trigger_ctx,
                        FireOutcome::Cooldown { remaining_secs },
                    );
                    self.push_history(rule.id, firing);
                    return Ok(false);
                }
            }
        }

        // Build the device snapshot once for this entire rule evaluation.
        let snapshot = self.snapshot_from_cache();

        // ── Required Expression gate ──────────────────────────────────────────
        if let Some(expr) = rule.required_expression.as_ref().filter(|_| checks) {
            let snap = snapshot.clone();
            let tctx = trigger_ctx.clone();
            let ast = self.get_or_compile_ast(expr, true)?;
            let passes = tokio::task::spawn_blocking(move || {
                ScriptRuntime::new_with_devices(snap)
                    .with_trigger_context(&tctx)
                    .eval_condition_ast(ast.as_ref())
            })
            .await??;
            if !passes {
                if rule.cancel_on_false {
                    let prefix = format!("{}/", rule.id);
                    let keys: Vec<String> = self
                        .delay_registry
                        .iter()
                        .filter(|e| e.key().starts_with(&prefix))
                        .map(|e| e.key().clone())
                        .collect();
                    for k in keys {
                        if let Some((_, n)) = self.delay_registry.remove(&k) {
                            n.notify_one();
                        }
                    }
                }
                debug!(rule_name = %rule.name, rule_id = %rule.id, "rule.required_expression: false — skipping");
                let firing =
                    self.early_firing(rule, &trigger_ctx, FireOutcome::RequiredExpressionFailed);
                self.push_history(rule.id, firing);
                return Ok(false);
            }
        }

        // ── Trigger Condition gate ────────────────────────────────────────────
        if let Some(expr) = rule.trigger_condition.as_ref().filter(|_| checks) {
            let snap = snapshot.clone();
            let tctx = trigger_ctx.clone();
            let ast = self.get_or_compile_ast(expr, true)?;
            let passes = tokio::task::spawn_blocking(move || {
                ScriptRuntime::new_with_devices(snap)
                    .with_trigger_context(&tctx)
                    .eval_condition_ast(ast.as_ref())
            })
            .await??;
            if !passes {
                debug!(rule_name = %rule.name, rule_id = %rule.id, "rule.trigger_condition: false — skipping");
                let firing = self.early_firing(rule, &trigger_ctx, FireOutcome::TriggerGateFailed);
                self.push_history(rule.id, firing);
                return Ok(false);
            }
        }

        // ── Run mode concurrency check ────────────────────────────────────────
        let runs = self
            .rule_in_flight
            .entry(rule.id)
            .or_insert_with(|| Arc::new(RuleRuns::default()))
            .clone();
        let rule_counter = &runs.count;

        match &rule.run_mode {
            RunMode::Parallel => {} // always proceed
            RunMode::Single => {
                if rule_counter.load(Ordering::SeqCst) > 0 {
                    debug!(
                        rule_name = %rule.name, rule_id = %rule.id,
                        "run_mode=single: already in-flight, skipping"
                    );
                    let firing = self.early_firing(
                        rule,
                        &trigger_ctx,
                        FireOutcome::Skipped {
                            reason: "single: already in-flight".into(),
                        },
                    );
                    self.push_history(rule.id, firing);
                    return Ok(false);
                }
            }
            RunMode::Queued { max_queue } => {
                if rule_counter.load(Ordering::SeqCst) >= *max_queue {
                    debug!(
                        rule_name = %rule.name, rule_id = %rule.id,
                        max_queue, "run_mode=queued: queue full, skipping"
                    );
                    let firing = self.early_firing(
                        rule,
                        &trigger_ctx,
                        FireOutcome::Skipped {
                            reason: format!("queued: queue full (max {})", max_queue),
                        },
                    );
                    self.push_history(rule.id, firing);
                    return Ok(false);
                }
            }
            // Restart stops the run in flight, but only once this firing is
            // known to run: see below, after the conditions.
            RunMode::Restart => {}
        }

        let eval_start = Instant::now();
        let condition_traces = if checks {
            self.evaluate_conditions(rule, &snapshot, trigger_alert_id(&trigger_ctx).as_deref())
                .await?
        } else {
            Vec::new()
        };
        let conditions_passed = !checks
            || rule.conditions.is_empty()
            || (condition_traces.len() == rule.conditions.len()
                && condition_traces.iter().all(|t| t.passed));
        let eval_ms = eval_start.elapsed().as_millis() as u64;

        if !conditions_passed {
            let failed_idx = condition_traces.iter().position(|t| !t.passed).unwrap_or(0);
            let reason = condition_traces
                .get(failed_idx)
                .map(|t| t.reason.clone())
                .unwrap_or_default();
            if rule.log_triggers {
                info!(
                    rule_name = %rule.name, rule_id = %rule.id, fired = false,
                    reason = "condition_failed", failed_cond = failed_idx, eval_ms,
                    "Rule \"{}\" ({}) did not run: its condition at position {failed_idx} (counting from 0) was not met: {reason}",
                    rule.name, rule.id
                );
            } else {
                debug!(
                    rule_name = %rule.name, rule_id = %rule.id, fired = false,
                    reason = "condition_failed", failed_cond = failed_idx, eval_ms,
                    "rule.eval"
                );
            }
            let firing = RuleFiring {
                timestamp: Utc::now(),
                trigger_type: fired_by(rule, &trigger_ctx),
                trigger_context: trigger_ctx,
                outcome: FireOutcome::ConditionFailed {
                    at_index: failed_idx,
                    reason: reason.clone(),
                },
                conditions: condition_traces,
                actions: vec![],
                eval_ms,
            };
            self.push_history(rule.id, firing);

            // Normal condition mismatches are expected — already logged at
            // debug level and recorded in per-rule fire history.  No need to
            // emit a bus event; real failures surface via ActionFailed.

            return Ok(false);
        }

        if rule.log_triggers {
            info!(
                rule_name  = %rule.name, rule_id = %rule.id, fired = true,
                conditions = rule.conditions.len(), actions = rule.actions.len(), eval_ms,
                "Rule \"{}\" ({}) runs: its trigger matched and all {} conditions passed; running {} actions",
                rule.name, rule.id, rule.conditions.len(), rule.actions.len()
            );
        } else {
            debug!(
                rule_name  = %rule.name, rule_id = %rule.id, fired = true,
                conditions = rule.conditions.len(), actions = rule.actions.len(), eval_ms,
                "rule.eval"
            );
        }

        if matches!(rule.run_mode, RunMode::Restart) {
            // Stop the run in flight at its next step, then cut its
            // cancellable delays short so it gets there now. Without the
            // stop, the old run carried on after its delay was cut: "off
            // in 5 minutes" turned the light off at once.
            //
            // Only here, with the conditions passed. Done before them, a
            // second trigger whose condition failed ("the light is off",
            // and by now it is on) stopped the first run and started
            // nothing: its "off" never came and the light stayed on.
            if let Some(old) = runs.latest.lock().unwrap().as_ref() {
                old.store(true, Ordering::SeqCst);
            }
            let prefix = format!("{}/", rule.id);
            let keys: Vec<String> = self
                .delay_registry
                .iter()
                .filter(|e| e.key().starts_with(&prefix))
                .map(|e| e.key().clone())
                .collect();
            if !keys.is_empty() {
                debug!(
                    rule_name = %rule.name, rule_id = %rule.id,
                    cancelled = keys.len(),
                    "run_mode=restart: cancelling in-flight delays"
                );
                for k in keys {
                    if let Some((_, n)) = self.delay_registry.remove(&k) {
                        n.notify_one();
                    }
                }
            }
        }

        let stop_chain = stops_the_chain(rule);

        // Update cooldown map immediately after confirming the rule fires.
        if rule.cooldown_secs.is_some() {
            self.cooldown_map.insert(rule.id, Instant::now());
        }

        let actions = rule.actions.clone();
        let action_count = actions.len();
        let trigger_type_str = fired_by(rule, &trigger_ctx);
        let bus = self.pub_bus.clone();
        let rule_id = rule.id;
        let rule_name = rule.name.clone();
        // Per-firing correlation ID threaded through actions → device commands → events.
        let firing_correlation_id = Uuid::new_v4().to_string();
        let in_flight = Arc::clone(&self.in_flight);
        let runs_spawn = Arc::clone(&runs);
        let queued = matches!(rule.run_mode, RunMode::Queued { .. });
        let device_cache = Arc::clone(&self.device_cache);
        let exit_flag = Arc::new(AtomicBool::new(false));
        runs.started(&exit_flag);
        let fire_history = Arc::clone(&self.fire_history);
        let state_for_persist = self.state.clone();

        // Trace accumulator shared between ExecutorContext and the history entry
        // pushed after actions complete.
        let action_trace_buf = Arc::new(std::sync::Mutex::new(Vec::<ActionTrace>::new()));

        // Build the executor context for this firing.
        let ctx = Arc::new(ExecutorContext {
            publish: self.publish.clone(),
            notify: self.notify.clone(),
            plugin_files: Arc::clone(&self.plugin_files),
            event_bus: Some(self.pub_bus.clone()),
            device_cache: Arc::clone(&self.device_cache),
            delay_registry: Arc::clone(&self.delay_registry),
            pause_state: Arc::clone(&self.pause_state),
            rule_vars: Arc::clone(&self.rule_vars),
            priv_bools: Arc::clone(&self.priv_bools),
            capture_store: Arc::clone(&self.capture_store),
            hub_vars: Arc::clone(&self.hub_vars),
            state: Some(self.state.clone()),
            rules_handle: Arc::clone(&self.rules),
            trigger_ctx: trigger_ctx.clone(),
            rule_id: rule.id,
            rule_name: rule.name.clone(),
            log_actions: rule.log_actions,
            exit_flag,
            trace: Some(Arc::clone(&action_trace_buf)),
            correlation_id: Some(firing_correlation_id.clone()),
            judge: Some(self.judge_for(rule, trigger_alert_id(&trigger_ctx))),
            alerts: self.alerts.clone(),
            current_alert: Default::default(),
            warnings: Default::default(),
            confirm: Default::default(),
        });
        let run_confirm = ctx.confirm.clone();

        in_flight.fetch_add(1, Ordering::SeqCst);
        runs_spawn.count.fetch_add(1, Ordering::SeqCst);
        // Released however the task ends, a panic included: otherwise the
        // rule reads "already in-flight" for good and shutdown waits it out.
        let run_guard = RunCountGuard {
            runs: Arc::clone(&runs_spawn),
            in_flight,
        };
        tokio::spawn(async move {
            let _run_guard = run_guard;
            // Queued: one run at a time, in the order they fired, each seeing
            // device states as they are when its turn comes.
            let (_turn, snapshot) = if queued {
                let turn = Arc::clone(&runs_spawn.queue).acquire_owned().await.ok();
                (turn, device_cache.snapshot())
            } else {
                (None, snapshot)
            };
            let action_start = Instant::now();
            debug!(rule_name = %rule_name, rule_id = %rule_id, count = action_count, "rule.actions: starting");
            // Run in a task of its own so a panic in a step comes back here
            // as an error and the run is still recorded.
            #[cfg(test)]
            let panics = test_panic_runs().lock().unwrap().contains(&rule_id);
            let run = tokio::spawn(async move {
                #[cfg(test)]
                if panics {
                    panic!("test: this run panics");
                }
                execute_actions(actions, ctx, snapshot).await
            });
            let mut panicked = None;
            match run.await {
                Ok(Ok(())) => {
                    let action_ms = action_start.elapsed().as_millis();
                    debug!(rule_name = %rule_name, rule_id = %rule_id, action_ms, "rule.actions: completed");
                }
                Ok(Err(e)) => {
                    warn!(rule_name = %rule_name, rule_id = %rule_id, error = %e, "Rule \"{rule_name}\" ({rule_id}): an action failed during the run: {e}. The run and its steps are recorded in the rule's history");
                }
                Err(e) => {
                    warn!(rule_name = %rule_name, rule_id = %rule_id, error = %e, "Rule \"{rule_name}\" ({rule_id}): the run stopped unexpectedly (internal panic: {e}). The run is recorded in the rule's history as failed; the rule stays enabled");
                    panicked = Some(e.to_string());
                }
            }

            // Record completed firing with full condition + action traces.
            let mut action_traces = action_trace_buf
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(message) = panicked {
                action_traces.push(ActionTrace {
                    index: action_traces.last().map_or(0, |t| t.index + 1),
                    action_type: "Run".into(),
                    description: "the run stopped".into(),
                    outcome: ActionOutcome::Error {
                        message: format!("the run failed unexpectedly: {message}"),
                    },
                    duration_ms: 0,
                    confirmation: None,
                });
            }
            // Steps whose commands are still settling show as pending.
            let unsettled = run_confirm.take();
            for (pos, _) in &unsettled {
                if let Some(t) = action_traces.get_mut(*pos) {
                    t.confirmation = Some(StepConfirmation::Pending);
                }
            }
            let firing = RuleFiring {
                timestamp: Utc::now(),
                trigger_type: trigger_type_str.clone(),
                trigger_context: trigger_ctx,
                outcome: FireOutcome::Fired,
                conditions: condition_traces,
                actions: action_traces,
                eval_ms,
            };
            {
                let mut buf = fire_history.entry(rule_id).or_default();
                if buf.len() >= HISTORY_RING_SIZE {
                    buf.pop_front();
                }
                buf.push_back(firing.clone());
            }
            if unsettled.is_empty() {
                Self::persist_firing(state_for_persist, rule_id, firing);
            } else {
                // Never holds up the run: it is stored now with those steps
                // pending, and that record is updated once its commands
                // settle (within their windows), so a shutdown in between keeps the run.
                tokio::spawn(Self::settle_firing(
                    Arc::clone(&fire_history),
                    state_for_persist,
                    rule_id,
                    firing,
                    unsettled,
                ));
            }

            let total_ms = eval_ms + action_start.elapsed().as_millis() as u64;
            let _ = bus.publish(Event::RuleFired {
                timestamp: chrono::Utc::now(),
                rule_id: rule_id.to_string(),
                rule_name,
                trigger_type: trigger_type_str,
                action_count,
                elapsed_ms: Some(total_ms),
                correlation_id: Some(firing_correlation_id),
            });
        });
        Ok(stop_chain)
    }

    /// Evaluate all conditions for a rule.
    ///
    /// Returns a `Vec<ConditionTrace>` in evaluation order, stopping at the
    /// first failure (short-circuit AND).  The caller determines pass/fail by
    /// checking whether all conditions are present and all have `passed = true`.
    async fn evaluate_conditions(
        &self,
        rule: &Rule,
        snapshot: &DeviceSnapshot,
        trig: Option<&str>,
    ) -> Result<Vec<ConditionTrace>> {
        if rule.conditions.is_empty() {
            debug!(rule_name = %rule.name, "rule.conditions: none — auto-pass");
            return Ok(vec![]);
        }

        debug!(rule_name = %rule.name, count = rule.conditions.len(), "rule.conditions: evaluating");

        let mut traces = Vec::with_capacity(rule.conditions.len());
        for (i, cond) in rule.conditions.iter().enumerate() {
            let (passed, trace) = self
                .evaluate_one(rule, i, rule.conditions.len(), cond, snapshot, trig)
                .await?;
            traces.push(trace);
            if !passed {
                break; // short-circuit; remaining conditions are "not evaluated"
            }
        }

        if traces.iter().all(|t| t.passed) {
            debug!(rule_name = %rule.name, "rule.conditions: all passed");
        }
        Ok(traces)
    }

    /// A judge for this rule's if/otherwise checks: any check, decided as
    /// the rule's own conditions are — calendars, hub values, private
    /// booleans, time since a change, who changed it last.
    fn judge_for(&self, rule: &Rule, trig: Option<String>) -> crate::executor::Judge {
        let engine = self.clone();
        let rule = rule.clone();
        Arc::new(move |cond, snapshot| {
            let (engine, rule, trig) = (engine.clone(), rule.clone(), trig.clone());
            Box::pin(async move {
                engine
                    .evaluate_one(&rule, 0, 1, &cond, &snapshot, trig.as_deref())
                    .await
                    .map(|(passed, _)| passed)
            })
        })
    }

    async fn evaluate_one(
        &self,
        rule: &Rule,
        idx: usize,
        total: usize,
        condition: &Condition,
        snapshot: &DeviceSnapshot,
        trig: Option<&str>,
    ) -> Result<(bool, ConditionTrace)> {
        let cond_label = format!("{}/{}", idx + 1, total);

        match condition {
            Condition::AlertActive { .. }
            | Condition::NoAlertActive { .. }
            | Condition::TriggerAlertActive => {
                let active = self.alerts.as_ref().map(|a| a.list()).unwrap_or_default();
                let (passed, trace) = alert_check(condition, &active, trig);
                debug!(
                    rule_name = %rule.name, cond = %cond_label, passed,
                    reason = %trace.reason, "rule.condition: alerts"
                );
                Ok((passed, trace))
            }
            Condition::DeviceState {
                device_id,
                attribute,
                op,
                value,
            } => {
                let device = device_log_name(&self.state, device_id).await;
                let entry = self.device_cache.get(device_id.as_str());
                let Some(attrs) = entry else {
                    debug!(
                        rule_name = %rule.name, cond = %cond_label,
                        device = %device, "rule.condition: FAIL — device not found in cache"
                    );
                    return Ok((
                        false,
                        ConditionTrace {
                            condition_type: "device_state".into(),
                            passed: false,
                            actual: None,
                            expected: Some(value.clone()),
                            reason: format!("device '{}' not found in cache", device),
                        },
                    ));
                };
                let Some(actual) = attrs.get(attribute.as_str()) else {
                    debug!(
                        rule_name = %rule.name, cond = %cond_label,
                        device = %device, attribute, "rule.condition: FAIL — attribute not present"
                    );
                    return Ok((
                        false,
                        ConditionTrace {
                            condition_type: "device_state".into(),
                            passed: false,
                            actual: None,
                            expected: Some(value.clone()),
                            reason: format!("device '{}' has no attribute '{}'", device, attribute),
                        },
                    ));
                };
                let result = compare(actual, op, value);
                let op_sym = compare_op_symbol(op);
                if result {
                    debug!(
                        rule_name = %rule.name, cond = %cond_label,
                        device = %device, attribute, op = ?op, expected = %value, actual = %actual,
                        "rule.condition: pass"
                    );
                } else {
                    debug!(
                        rule_name = %rule.name, cond = %cond_label,
                        device = %device, attribute, op = ?op, expected = %value, actual = %actual,
                        "rule.condition: FAIL"
                    );
                }
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "device_state".into(),
                        passed: result,
                        actual: Some(actual.clone()),
                        expected: Some(value.clone()),
                        reason: format!(
                            "{}.{} {} {} (actual: {}) → {}",
                            device,
                            attribute,
                            op_sym,
                            value,
                            actual,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::TimeWindow { start, end } => {
                let now = hc_time::now_local().time();
                let result = if start <= end {
                    now >= *start && now <= *end
                } else {
                    now >= *start || now <= *end
                };
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    %start, %end, now = %now, result, "rule.condition: TimeWindow"
                );
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "time_window".into(),
                        passed: result,
                        actual: Some(JsonValue::String(now.format("%H:%M:%S").to_string())),
                        expected: Some(JsonValue::String(format!("{}-{}", start, end))),
                        reason: format!(
                            "now {} within [{}, {}] → {}",
                            now.format("%H:%M:%S"),
                            start,
                            end,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::ScriptExpression { script } => {
                let snippet = crate::text::head(script, 80);
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    script = %snippet, "rule.condition: ScriptExpression — evaluating"
                );
                let snap = snapshot.clone();
                let ast = self.get_or_compile_ast(script, true)?;
                let hub_snap: HashMap<String, JsonValue> = self
                    .hub_vars
                    .iter()
                    .map(|e| (e.key().clone(), e.value().clone()))
                    .collect();
                let tctx = TriggerContext::default(); // conditions don't use trigger ctx
                let result = tokio::task::spawn_blocking(move || {
                    ScriptRuntime::new_with_devices(snap)
                        .with_hub_vars(hub_snap)
                        .with_trigger_context(&tctx)
                        .eval_condition_ast(ast.as_ref())
                })
                .await??;
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    result, "rule.condition: ScriptExpression"
                );
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "script_expression".into(),
                        passed: result,
                        actual: None,
                        expected: Some(JsonValue::String(snippet.to_string())),
                        reason: format!(
                            "script → {} → {}",
                            result,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::Not { condition } => {
                let (inner, _) =
                    Box::pin(self.evaluate_one(rule, idx, total, condition, snapshot, trig))
                        .await?;
                let result = !inner;
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    inner, result, "rule.condition: Not"
                );
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "not".into(),
                        passed: result,
                        actual: None,
                        expected: None,
                        reason: format!(
                            "not({}) → {}",
                            inner,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::And { conditions } => {
                let mut all_passed = true;
                for (i, c) in conditions.iter().enumerate() {
                    let (passed, _) =
                        Box::pin(self.evaluate_one(rule, i, conditions.len(), c, snapshot, trig))
                            .await?;
                    if !passed {
                        all_passed = false;
                        debug!(rule_name = %rule.name, "rule.condition: And — short-circuit false at {}", i);
                        break;
                    }
                }
                debug!(rule_name = %rule.name, all_passed, "rule.condition: And");
                Ok((
                    all_passed,
                    ConditionTrace {
                        condition_type: "and".into(),
                        passed: all_passed,
                        actual: None,
                        expected: None,
                        reason: format!(
                            "and({} conditions) → {}",
                            conditions.len(),
                            if all_passed { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::Or { conditions } => {
                let mut any_passed = false;
                for (i, c) in conditions.iter().enumerate() {
                    let (passed, _) =
                        Box::pin(self.evaluate_one(rule, i, conditions.len(), c, snapshot, trig))
                            .await?;
                    if passed {
                        any_passed = true;
                        debug!(rule_name = %rule.name, "rule.condition: Or — short-circuit true at {}", i);
                        break;
                    }
                }
                debug!(rule_name = %rule.name, any_passed, "rule.condition: Or");
                Ok((
                    any_passed,
                    ConditionTrace {
                        condition_type: "or".into(),
                        passed: any_passed,
                        actual: None,
                        expected: None,
                        reason: format!(
                            "or({} conditions) → {}",
                            conditions.len(),
                            if any_passed { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::Xor { conditions } => {
                let mut count = 0usize;
                for (i, c) in conditions.iter().enumerate() {
                    let (passed, _) =
                        Box::pin(self.evaluate_one(rule, i, conditions.len(), c, snapshot, trig))
                            .await?;
                    if passed {
                        count += 1;
                    }
                }
                let result = count == 1;
                debug!(rule_name = %rule.name, count, result, "rule.condition: Xor");
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "xor".into(),
                        passed: result,
                        actual: Some(JsonValue::Number(count.into())),
                        expected: Some(JsonValue::Number(1u64.into())),
                        reason: format!(
                            "xor({} conditions): {} passed → {}",
                            conditions.len(),
                            count,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::PrivateBooleanIs { name, value } => {
                let actual = self
                    .priv_bools
                    .get(&(rule.id, name.clone()))
                    .map(|v| *v)
                    .unwrap_or(false);
                let result = actual == *value;
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    boolean = name, expected = value, actual, result,
                    "rule.condition: PrivateBooleanIs"
                );
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "private_boolean_is".into(),
                        passed: result,
                        actual: Some(JsonValue::Bool(actual)),
                        expected: Some(JsonValue::Bool(*value)),
                        reason: format!(
                            "priv_bool.{} == {} (actual: {}) → {}",
                            name,
                            value,
                            actual,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::HubVariable { name, op, value } => {
                let actual = self.hub_vars.get(name.as_str()).map(|v| v.clone());
                let (result, actual_display) = match &actual {
                    Some(a) => (compare(a, op, value), a.clone()),
                    None => (false, JsonValue::Null),
                };
                let op_sym = compare_op_symbol(op);
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    name, op = ?op, expected = %value, actual = %actual_display, result,
                    "rule.condition: HubVariable"
                );
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "hub_variable".into(),
                        passed: result,
                        actual: Some(actual_display),
                        expected: Some(value.clone()),
                        reason: format!(
                            "hub.{} {} {} (actual: {}) → {}",
                            name,
                            op_sym,
                            value,
                            actual.as_ref().unwrap_or(&JsonValue::Null),
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::ModeIs {
                mode_id,
                on: expected_on,
            } => {
                let actual_on = self
                    .device_cache
                    .get(mode_id.as_str())
                    .and_then(|attrs| attrs.get("on").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                let result = actual_on == *expected_on;
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    mode_id, expected = expected_on, actual = actual_on, result,
                    "rule.condition: ModeIs"
                );
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "mode_is".into(),
                        passed: result,
                        actual: Some(JsonValue::Bool(actual_on)),
                        expected: Some(JsonValue::Bool(*expected_on)),
                        reason: format!(
                            "mode.{}.on == {} (actual: {}) → {}",
                            mode_id,
                            expected_on,
                            actual_on,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::TimeElapsed {
                device_id,
                attribute,
                duration_secs,
            } => {
                let device = device_log_name(&self.state, device_id).await;
                let changed_at = self
                    .attr_changed_at
                    .get(device_id.as_str())
                    .and_then(|ts| ts.get(attribute.as_str()).copied());

                let Some(changed_at) = changed_at else {
                    debug!(
                        rule_name = %rule.name, cond = %cond_label,
                        device = %device, attribute,
                        "rule.condition: TimeElapsed FAIL — attribute not tracked"
                    );
                    return Ok((
                        false,
                        ConditionTrace {
                            condition_type: "time_elapsed".into(),
                            passed: false,
                            actual: None,
                            expected: Some(JsonValue::Number((*duration_secs).into())),
                            reason: format!(
                                "{}.{} not tracked — no change recorded since startup",
                                device, attribute
                            ),
                        },
                    ));
                };

                let elapsed_secs = (Utc::now() - changed_at).num_seconds().max(0) as u64;
                let result = elapsed_secs >= *duration_secs;
                if result {
                    debug!(
                        rule_name = %rule.name, cond = %cond_label,
                        device = %device, attribute, elapsed_secs, duration_secs,
                        "rule.condition: TimeElapsed pass"
                    );
                } else {
                    debug!(
                        rule_name = %rule.name, cond = %cond_label,
                        device = %device, attribute, elapsed_secs, duration_secs,
                        "rule.condition: TimeElapsed FAIL"
                    );
                }
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "time_elapsed".into(),
                        passed: result,
                        actual: Some(JsonValue::Number(elapsed_secs.into())),
                        expected: Some(JsonValue::Number((*duration_secs).into())),
                        reason: format!(
                            "{}.{}: elapsed {}s {} {}s → {}",
                            device,
                            attribute,
                            elapsed_secs,
                            if result { ">=" } else { "<" },
                            duration_secs,
                            if result { "pass" } else { "FAIL" }
                        ),
                    },
                ))
            }

            Condition::DeviceLastChange {
                device_id,
                kind,
                source,
                actor_id,
                actor_name,
            } => {
                let device = device_log_name(&self.state, device_id).await;
                let Ok(Some(device_state)) = self.state.get_device(device_id).await else {
                    return Ok((
                        false,
                        ConditionTrace {
                            condition_type: "device_last_change".into(),
                            passed: false,
                            actual: None,
                            expected: None,
                            reason: format!("device '{}' not found", device),
                        },
                    ));
                };

                let Some(change) = device_state.last_change else {
                    return Ok((
                        false,
                        ConditionTrace {
                            condition_type: "device_last_change".into(),
                            passed: false,
                            actual: None,
                            expected: None,
                            reason: format!("device '{}' has no last_change metadata", device),
                        },
                    ));
                };

                let passed = kind.as_ref().map(|v| *v == change.kind).unwrap_or(true)
                    && source
                        .as_deref()
                        .map(|v| change.source.as_deref() == Some(v))
                        .unwrap_or(true)
                    && actor_id
                        .as_deref()
                        .map(|v| change.actor_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && actor_name
                        .as_deref()
                        .map(|v| change.actor_name.as_deref() == Some(v))
                        .unwrap_or(true);

                Ok((
                    passed,
                    ConditionTrace {
                        condition_type: "device_last_change".into(),
                        passed,
                        actual: serde_json::to_value(&change).ok(),
                        expected: Some(serde_json::json!({
                            "kind": kind,
                            "source": source,
                            "actor_id": actor_id,
                            "actor_name": actor_name,
                        })),
                        reason: if passed {
                            format!("{}.last_change matched requested provenance", device)
                        } else {
                            format!("{}.last_change did not match requested provenance", device)
                        },
                    },
                ))
            }

            Condition::CalendarActive {
                calendar_id,
                title_contains,
            } => {
                let Some(ref cal_handle) = self.calendars else {
                    return Ok((
                        false,
                        ConditionTrace {
                            condition_type: "calendar_active".into(),
                            passed: false,
                            actual: None,
                            expected: None,
                            reason: "no calendar store configured".into(),
                        },
                    ));
                };
                let now = Utc::now();
                let entries = cal_handle.read().await;
                let mut matched_summary: Option<String> = None;

                'outer: for entry in entries.iter() {
                    if let Some(ref cid) = calendar_id {
                        if entry.id != *cid {
                            continue;
                        }
                    }
                    for ev in &entry.events {
                        if ev.start > now {
                            // Events are sorted by start; no later ones can be active.
                            break;
                        }
                        if ev.end <= now {
                            continue;
                        }
                        // Event is active: start <= now < end
                        if let Some(ref substr) = title_contains {
                            if !ev.summary.to_lowercase().contains(&substr.to_lowercase()) {
                                continue;
                            }
                        }
                        matched_summary = Some(ev.summary.clone());
                        break 'outer;
                    }
                }

                let result = matched_summary.is_some();
                debug!(
                    rule_name = %rule.name, cond = %cond_label,
                    calendar_id = ?calendar_id, title_contains = ?title_contains,
                    matched = ?matched_summary, result,
                    "rule.condition: CalendarActive"
                );
                Ok((
                    result,
                    ConditionTrace {
                        condition_type: "calendar_active".into(),
                        passed: result,
                        actual: matched_summary.map(JsonValue::String),
                        expected: Some(serde_json::json!({
                            "calendar_id": calendar_id,
                            "title_contains": title_contains,
                        })),
                        reason: if result {
                            "calendar event currently active".into()
                        } else {
                            "no matching calendar event active right now".into()
                        },
                    },
                ))
            }
        }
    }

    /// Every device as it is now, for a firing to keep: shared, not copied.
    fn snapshot_from_cache(&self) -> DeviceSnapshot {
        self.device_cache.snapshot()
    }
}
/// A rule's runs in flight: how many, the newest one's stop flag (for
/// `Restart`), and the turn that `Queued` runs take one at a time.
struct RuleRuns {
    count: AtomicUsize,
    latest: std::sync::Mutex<Option<Arc<AtomicBool>>>,
    /// Every run's stop flag, for stopping them all; a finished run's is
    /// dropped with it.
    all: std::sync::Mutex<Vec<std::sync::Weak<AtomicBool>>>,
    queue: Arc<tokio::sync::Semaphore>,
}

impl Default for RuleRuns {
    fn default() -> Self {
        Self {
            count: AtomicUsize::new(0),
            latest: std::sync::Mutex::new(None),
            all: std::sync::Mutex::new(Vec::new()),
            queue: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

impl RuleRuns {
    /// A run with stop flag `flag` is starting.
    fn started(&self, flag: &Arc<AtomicBool>) {
        let mut all = self.all.lock().unwrap();
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(flag));
        drop(all);
        *self.latest.lock().unwrap() = Some(Arc::clone(flag));
    }

    /// Stop every run in flight at its next step.
    fn stop_all(&self) {
        for flag in self.all.lock().unwrap().iter().filter_map(|w| w.upgrade()) {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

/// Holds one run's place in the engine's and its rule's in-flight counts,
/// giving it back when dropped, however the run ends.
struct RunCountGuard {
    runs: Arc<RuleRuns>,
    in_flight: Arc<AtomicUsize>,
}

impl Drop for RunCountGuard {
    fn drop(&mut self) {
        self.runs.count.fetch_sub(1, Ordering::SeqCst);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Rules whose runs panic, for testing that a panicking run is let go.
#[cfg(test)]
fn test_panic_runs() -> &'static std::sync::Mutex<std::collections::HashSet<Uuid>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<Uuid>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(Default::default)
}

/// Cut short every cancellable delay `rule_id`'s runs are waiting in.
fn cancel_delays(registry: &DashMap<String, Arc<tokio::sync::Notify>>, rule_id: Uuid) {
    let prefix = format!("{rule_id}/");
    let keys: Vec<String> = registry
        .iter()
        .filter(|e| e.key().starts_with(&prefix))
        .map(|e| e.key().clone())
        .collect();
    for k in keys {
        if let Some((_, n)) = registry.remove(&k) {
            n.notify_one();
        }
    }
}

/// Whether firing this rule stops the lower-priority rules on the same event.
/// A StopRuleChain step that is switched off doesn't.
fn stops_the_chain(rule: &Rule) -> bool {
    rule.actions
        .iter()
        .any(|ra| ra.enabled && matches!(ra.action, hc_types::rule::Action::StopRuleChain))
}

// ---------------------------------------------------------------------------
// TriggerContext extraction
// ---------------------------------------------------------------------------

/// Build a `TriggerContext` from the matching event and the rule's moment
/// that matched it — `index` of `Rule::all_triggers`.
fn extract_trigger_ctx(
    event: &Event,
    rule: &Rule,
    trigger: &Trigger,
    index: usize,
) -> TriggerContext {
    let mut tctx = trigger_ctx_of(event, trigger, rule.trigger_label.clone());
    if !rule.triggers.is_empty() {
        tctx.trigger_index = Some(index);
    }
    tctx
}

/// The id of the alert that started a firing, if one did.
pub(crate) fn trigger_alert_id(tctx: &TriggerContext) -> Option<String> {
    tctx.extra
        .as_ref()?
        .get("alert")?
        .get("id")?
        .as_str()
        .map(str::to_string)
}

/// A firing started by an alert: the alert rides in `extra.alert`, for the
/// alert steps and `{alert.*}` in messages.
fn alert_trigger_ctx(
    alert: &hc_types::alert::Alert,
    event_type: &str,
    label: Option<String>,
) -> TriggerContext {
    TriggerContext {
        device_id: Some(alert.device_id.clone()),
        event_type: Some(event_type.into()),
        extra: Some(serde_json::json!({ "alert": alert })),
        trigger_label: label,
        ..Default::default()
    }
}

/// The alert checks, judged against the active alerts. `trig` is the id of
/// the alert that started the rule, for `TriggerAlertActive`.
pub fn alert_check(
    cond: &Condition,
    active: &[hc_types::alert::Alert],
    trig: Option<&str>,
) -> (bool, ConditionTrace) {
    let trace =
        |kind: &str, passed: bool, actual: Option<JsonValue>, reason: String| ConditionTrace {
            condition_type: kind.into(),
            passed,
            actual,
            expected: None,
            reason,
        };
    let names = |alerts: &[&hc_types::alert::Alert]| {
        alerts
            .iter()
            .map(|a| a.message.clone())
            .collect::<Vec<_>>()
            .join("; ")
    };
    match cond {
        Condition::AlertActive { filter, at_least } => {
            let found: Vec<_> = active.iter().filter(|a| filter.matches(a)).collect();
            let passed = found.len() as u32 >= (*at_least).max(1);
            let reason = match (passed, found.len()) {
                (true, _) => format!("active: {}", names(&found)),
                (false, 0) => "no alert like that is active".into(),
                (false, n) => format!("only {n} like that active, not {at_least}"),
            };
            (
                passed,
                trace("alert_active", passed, Some(found.len().into()), reason),
            )
        }
        Condition::NoAlertActive { filter } => {
            let found: Vec<_> = active.iter().filter(|a| filter.matches(a)).collect();
            let passed = found.is_empty();
            let reason = if passed {
                "no alert like that is active".into()
            } else {
                format!("active: {}", names(&found))
            };
            (
                passed,
                trace("no_alert_active", passed, Some(found.len().into()), reason),
            )
        }
        Condition::TriggerAlertActive => {
            let Some(id) = trig else {
                return (
                    false,
                    trace(
                        "trigger_alert_active",
                        false,
                        None,
                        "no alert started this".into(),
                    ),
                );
            };
            let passed = active.iter().any(|a| a.id == id);
            let reason = if passed {
                "the alert that started this is still active".into()
            } else {
                "the alert that started this has cleared".into()
            };
            (passed, trace("trigger_alert_active", passed, None, reason))
        }
        _ => (
            false,
            trace("alert", false, None, "not an alert check".into()),
        ),
    }
}

fn trigger_ctx_of(event: &Event, trigger: &Trigger, label: Option<String>) -> TriggerContext {
    match event {
        Event::DeviceStateChanged {
            device_id,
            current,
            previous,
            change,
            ..
        } => {
            // Find the attribute specified in this rule's trigger (if any).
            let attr = match trigger {
                Trigger::DeviceStateChanged { attribute, .. } => attribute.clone(),
                Trigger::ButtonEvent { event, .. } => Some(match event {
                    ButtonEventType::Pushed => "pushed".into(),
                    ButtonEventType::Held => "held".into(),
                    ButtonEventType::DoubleTapped => "double_tapped".into(),
                    ButtonEventType::Released => "released".into(),
                }),
                Trigger::NumericThreshold { attribute, .. } => Some(attribute.clone()),
                _ => None,
            };
            let (value, prev_value) = if let Some(ref a) = attr {
                (
                    current.get(a.as_str()).cloned(),
                    previous.get(a.as_str()).cloned(),
                )
            } else {
                // Pick first changed attribute value
                let first_changed = current.iter().find(|(k, v)| previous.get(*k) != Some(v));
                if let Some((_, v)) = first_changed {
                    (Some(v.clone()), None)
                } else {
                    (None, None)
                }
            };
            TriggerContext {
                device_id: Some(device_id.clone()),
                attribute: attr,
                value,
                prev_value,
                event_type: Some("device_state_changed".into()),
                change_kind: Some(change.kind.clone()),
                change_source: change.source.clone(),
                change_actor_id: change.actor_id.clone(),
                change_actor_name: change.actor_name.clone(),
                correlation_id: change.correlation_id.clone(),
                extra: None,
                trigger_label: label,
                trigger_index: None,
            }
        }
        Event::MqttMessage { topic, payload, .. } => TriggerContext {
            device_id: None,
            attribute: None,
            value: Some(JsonValue::String(
                String::from_utf8_lossy(payload).into_owned(),
            )),
            prev_value: None,
            event_type: Some(format!("mqtt:{topic}")),
            change_kind: None,
            change_source: None,
            change_actor_id: None,
            change_actor_name: None,
            correlation_id: None,
            extra: None,
            trigger_label: label,
            trigger_index: None,
        },
        // Webhook events: expose body as trigger_value(), query params as trigger_extra().
        Event::Custom {
            event_type,
            payload,
            ..
        } if event_type == "webhook" => TriggerContext {
            device_id: None,
            attribute: None,
            value: payload.get("body").cloned(),
            prev_value: None,
            event_type: Some(event_type.clone()),
            change_kind: None,
            change_source: None,
            change_actor_id: None,
            change_actor_name: None,
            correlation_id: None,
            extra: payload.get("query").cloned(),
            trigger_label: label,
            trigger_index: None,
        },
        Event::Custom {
            event_type,
            payload,
            ..
        } => TriggerContext {
            device_id: None,
            attribute: None,
            value: Some(payload.clone()),
            prev_value: None,
            event_type: Some(event_type.clone()),
            change_kind: None,
            change_source: None,
            change_actor_id: None,
            change_actor_name: None,
            correlation_id: None,
            extra: None,
            trigger_label: label,
            trigger_index: None,
        },
        Event::AlertRaised { alert, .. } => alert_trigger_ctx(alert, "alert_raised", label),
        Event::AlertAcknowledged { alert, .. } => {
            alert_trigger_ctx(alert, "alert_acknowledged", label)
        }
        Event::AlertCleared {
            alert: Some(alert), ..
        } => alert_trigger_ctx(alert, "alert_cleared", label),
        Event::DeviceAvailabilityChanged {
            device_id,
            available,
            ..
        } => TriggerContext {
            device_id: Some(device_id.clone()),
            attribute: Some("available".into()),
            value: Some(JsonValue::Bool(*available)),
            prev_value: None,
            event_type: Some("device_availability_changed".into()),
            change_kind: None,
            change_source: None,
            change_actor_id: None,
            change_actor_name: None,
            correlation_id: None,
            extra: None,
            trigger_label: label,
            trigger_index: None,
        },
        Event::DeviceBatteryLow {
            device_id,
            battery_pct,
            threshold_pct,
            ..
        } => TriggerContext {
            device_id: Some(device_id.clone()),
            attribute: Some("battery".into()),
            value: serde_json::Number::from_f64(*battery_pct).map(JsonValue::Number),
            prev_value: serde_json::Number::from_f64(*threshold_pct).map(JsonValue::Number),
            event_type: Some("device_battery_low".into()),
            change_kind: None,
            change_source: None,
            change_actor_id: None,
            change_actor_name: None,
            correlation_id: None,
            extra: None,
            trigger_label: label,
            trigger_index: None,
        },
        Event::DeviceBatteryRecovered {
            device_id,
            battery_pct,
            ..
        } => TriggerContext {
            device_id: Some(device_id.clone()),
            attribute: Some("battery".into()),
            value: serde_json::Number::from_f64(*battery_pct).map(JsonValue::Number),
            prev_value: None,
            event_type: Some("device_battery_recovered".into()),
            change_kind: None,
            change_source: None,
            change_actor_id: None,
            change_actor_name: None,
            correlation_id: None,
            extra: None,
            trigger_label: label,
            trigger_index: None,
        },
        _ => TriggerContext::default(),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The rule's moment that started this firing (its first, when unknown).
/// Hub variables — values every rule can read and set — by name. In memory:
/// a restart starts them empty.
pub type HubVars = Arc<DashMap<String, JsonValue>>;

/// Rules paused by a `PauseRule` step, until a `ResumeRule` (or a person).
pub type Pauses = Arc<DashMap<Uuid, bool>>;

/// `TriggerContext.event_type` of a run someone asked for.
pub const MANUAL_RUN: &str = "manual_run";
/// The bus event that asks the engine to run a rule now.
pub const MANUAL_RUN_EVENT: &str = "manual_rule_fire";

/// Why a rule is firing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// One of its moments came.
    Event,
    /// Someone asked; `checks` says whether its only-ifs still apply.
    Asked { checks: bool },
}

impl Run {
    fn checks(self) -> bool {
        match self {
            Run::Event => true,
            Run::Asked { checks } => checks,
        }
    }
}

/// What started a firing, for its history: the moment, or `ManualRun`.
fn fired_by(rule: &Rule, tctx: &TriggerContext) -> String {
    if tctx.event_type.as_deref() == Some(MANUAL_RUN) {
        return "ManualRun".into();
    }
    trigger_type(matched_trigger(rule, tctx)).to_string()
}

fn matched_trigger<'a>(rule: &'a Rule, tctx: &TriggerContext) -> &'a Trigger {
    rule.all_triggers()
        .nth(tctx.trigger_index.unwrap_or(0))
        .unwrap_or(&rule.trigger)
}

/// Returns the `for_duration_secs` value if the trigger has one.
fn trigger_for_duration(trigger: &Trigger) -> Option<u64> {
    match trigger {
        Trigger::DeviceStateChanged {
            for_duration_secs, ..
        } => *for_duration_secs,
        Trigger::DeviceAvailabilityChanged {
            for_duration_secs, ..
        } => *for_duration_secs,
        Trigger::NumericThreshold {
            for_duration_secs, ..
        } => *for_duration_secs,
        _ => None,
    }
}

/// Re-check whether the device state still satisfies the trigger after a
/// `for_duration_secs` delay has elapsed.
fn still_matches_for_duration(
    trigger: &Trigger,
    device_cache: &LiveDevices,
    changed: Option<&str>,
) -> bool {
    match trigger {
        Trigger::DeviceStateChanged {
            device_id,
            device_ids,
            attribute,
            to,
            not_to,
            ..
        } => {
            // The device that changed, when it is one this trigger names.
            let device = match changed {
                Some(c) if c == device_id || device_ids.iter().any(|d| d == c) => c,
                _ => device_id.as_str(),
            };
            let Some(attrs) = device_cache.get(device) else {
                return false;
            };
            let Some(attr) = attribute else {
                return true;
            };
            let Some(curr) = attrs.get(attr.as_str()) else {
                return false;
            };
            if let Some(expected) = to {
                if !same_value(curr, expected) {
                    return false;
                }
            }
            if let Some(excluded) = not_to {
                if same_value(curr, excluded) {
                    return false;
                }
            }
            true
        }
        Trigger::NumericThreshold {
            device_id,
            attribute,
            op,
            value,
            ..
        } => {
            let Some(attrs) = device_cache.get(device_id.as_str()) else {
                return false;
            };
            let Some(curr_f) = attrs.get(attribute.as_str()).and_then(|v| v.as_f64()) else {
                return false;
            };
            let threshold = *value;
            match op {
                ThresholdOp::Above | ThresholdOp::CrossesAbove => curr_f > threshold,
                ThresholdOp::Below | ThresholdOp::CrossesBelow => curr_f < threshold,
            }
        }
        // DeviceAvailabilityChanged is checked by `availability_held`, which
        // needs the state store; others have nothing to re-check.
        _ => true,
    }
}

/// For a DeviceAvailabilityChanged trigger with `for_duration_secs`: whether
/// the device still has the availability it changed to (`held`). A device
/// that went offline for a moment and came back doesn't fire "offline for 5
/// minutes". Other triggers pass.
async fn availability_held(state: &StateStore, trigger: &Trigger, held: Option<bool>) -> bool {
    let Trigger::DeviceAvailabilityChanged { device_id, .. } = trigger else {
        return true;
    };
    let Some(held) = held else {
        return false;
    };
    matches!(state.get_device(device_id).await, Ok(Some(d)) if d.available == held)
}

/// Short human-readable label for the trigger variant (for log fields).
fn trigger_type(trigger: &Trigger) -> &'static str {
    match trigger {
        Trigger::DeviceStateChanged { .. } => "DeviceStateChanged",
        Trigger::MqttMessage { .. } => "MqttMessage",
        Trigger::TimeOfDay { .. } => "TimeOfDay",
        Trigger::SunEvent { .. } => "SunEvent",
        Trigger::WebhookReceived { .. } => "WebhookReceived",
        Trigger::ManualTrigger => "ManualTrigger",
        Trigger::CustomEvent { .. } => "CustomEvent",
        Trigger::SystemStarted => "SystemStarted",
        Trigger::Cron { .. } => "Cron",
        Trigger::DeviceAvailabilityChanged { .. } => "DeviceAvailabilityChanged",
        Trigger::ButtonEvent { .. } => "ButtonEvent",
        Trigger::NumericThreshold { .. } => "NumericThreshold",
        Trigger::Periodic { .. } => "Periodic",
        Trigger::HubVariableChanged { .. } => "HubVariableChanged",
        Trigger::CalendarEvent { .. } => "CalendarEvent",
        Trigger::ModeChanged { .. } => "ModeChanged",
        Trigger::DeviceBatteryLow { .. } => "DeviceBatteryLow",
        Trigger::DeviceBatteryRecovered { .. } => "DeviceBatteryRecovered",
        Trigger::AlertRaised { .. } => "AlertRaised",
        Trigger::AlertCleared { .. } => "AlertCleared",
        Trigger::AlertAcknowledged { .. } => "AlertAcknowledged",
        Trigger::AlertActiveFor { .. } => "AlertActiveFor",
    }
}

/// Log key fields from the incoming event.
async fn log_incoming_event(state: &StateStore, event: &Event) {
    // Every device report comes through here. Building these lines (a device
    // read and every changed value formatted) is wasted when debug logging is
    // off, as it nearly always is.
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    match event {
        Event::DeviceStateChanged {
            device_id,
            current,
            previous,
            ..
        } => {
            let changes: Vec<String> = current
                .keys()
                .filter(|k| previous.get(*k) != current.get(*k))
                .map(|k| {
                    let prev = previous
                        .get(k)
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "(none)".into());
                    let curr = current
                        .get(k)
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "(none)".into());
                    format!("{k}: {prev} → {curr}")
                })
                .collect();
            let device = device_log_name(state, device_id).await;
            debug!(device = %device, changes = %changes.join(", "), "rule.event: DeviceStateChanged");
        }
        Event::DeviceAvailabilityChanged {
            device_id,
            available,
            ..
        } => {
            let device = device_log_name(state, device_id).await;
            debug!(
                device = %device,
                available, "rule.event: DeviceAvailabilityChanged"
            );
        }
        Event::MqttMessage { topic, .. } => {
            debug!(topic, "rule.event: MqttMessage");
        }
        Event::Custom { event_type, .. } => {
            debug!(event_type, "rule.event: Custom");
        }
        _ => {}
    }
}

enum TriggerResult {
    Matched,
    NoMatch(&'static str),
}

/// Fast discriminant-level pre-filter for the dispatch loop.
///
/// Returns `false` when the event's variant (and, for `Custom`, its event_type)
/// cannot possibly match this trigger kind — lets the dispatcher skip
/// `trigger_check` entirely for rules whose trigger type is unrelated to the
/// incoming event. Should remain conservative: return `true` on any uncertainty
/// so rules that could match never get silently dropped.
fn trigger_kind_can_match_event(trigger: &Trigger, event: &Event) -> bool {
    crate::rule_index::can_match(trigger, event)
}

/// Check whether an event matches a trigger.
fn trigger_check(trigger: &Trigger, event: &Event) -> TriggerResult {
    use TriggerResult::*;
    match (trigger, event) {
        // ── DeviceStateChanged ──────────────────────────────────────────────
        (
            Trigger::DeviceStateChanged {
                device_id,
                device_ids,
                attribute,
                to,
                from,
                not_from,
                not_to,
                change_kind,
                change_source,
                ..
            },
            Event::DeviceStateChanged {
                device_id: eid,
                current,
                previous,
                change,
                ..
            },
        ) => {
            // Match if device_id equals OR any of device_ids equals
            let dev_matches = device_id == eid || device_ids.iter().any(|d| d == eid);
            if !dev_matches {
                return NoMatch("device_id mismatch");
            }
            match attribute {
                None => {}
                Some(attr) => {
                    let Some(curr_val) = current.get(attr.as_str()) else {
                        return NoMatch("attribute not in current state");
                    };
                    let prev_val = previous.get(attr.as_str());
                    // Must have changed
                    if prev_val.is_some_and(|p| same_value(p, curr_val)) {
                        return NoMatch("attribute value unchanged");
                    }
                    if let Some(expected) = to {
                        if !same_value(curr_val, expected) {
                            return NoMatch("attribute did not change to expected value (to)");
                        }
                    }
                    if let Some(excluded) = not_to {
                        if same_value(curr_val, excluded) {
                            return NoMatch("attribute changed to excluded value (not_to)");
                        }
                    }
                    if let Some(expected_from) = from {
                        if !prev_val.is_some_and(|p| same_value(p, expected_from)) {
                            return NoMatch("previous value does not match 'from' filter");
                        }
                    }
                    if let Some(excluded_from) = not_from {
                        if prev_val.is_some_and(|p| same_value(p, excluded_from)) {
                            return NoMatch("previous value matches 'not_from' exclusion");
                        }
                    }
                }
            }
            if let Some(expected_kind) = change_kind {
                if change.kind != *expected_kind {
                    return NoMatch("change_kind mismatch");
                }
            }
            if let Some(expected_source) = change_source {
                if change.source.as_deref() != Some(expected_source.as_str()) {
                    return NoMatch("change_source mismatch");
                }
            }
            Matched
        }
        // ── ButtonEvent ───────────────────────────────────────────────────
        (
            Trigger::ButtonEvent {
                device_id,
                button_number,
                event: btn_event,
            },
            Event::DeviceStateChanged {
                device_id: eid,
                current,
                previous,
                ..
            },
        ) => {
            if device_id != eid {
                return NoMatch("device_id mismatch");
            }
            let attr = match btn_event {
                ButtonEventType::Pushed => "pushed",
                ButtonEventType::Held => "held",
                ButtonEventType::DoubleTapped => "double_tapped",
                ButtonEventType::Released => "released",
            };
            let Some(new_val) = current.get(attr) else {
                return NoMatch("button attribute not in current state");
            };
            // Must have changed (button events are momentary)
            if previous.get(attr) == Some(new_val) {
                return NoMatch("button attribute value unchanged");
            }
            if let Some(expected_btn) = button_number {
                let actual_btn = new_val.as_u64().unwrap_or(0) as u32;
                if actual_btn != *expected_btn {
                    return NoMatch("button number mismatch");
                }
            }
            Matched
        }

        // ── NumericThreshold ──────────────────────────────────────────────
        (
            Trigger::NumericThreshold {
                device_id,
                attribute,
                op,
                value,
                ..
            },
            Event::DeviceStateChanged {
                device_id: eid,
                current,
                previous,
                ..
            },
        ) => {
            if device_id != eid {
                return NoMatch("device_id mismatch");
            }
            let Some(curr_f) = current.get(attribute.as_str()).and_then(|v| v.as_f64()) else {
                return NoMatch("attribute not numeric in current state");
            };
            let prev_f = previous.get(attribute.as_str()).and_then(|v| v.as_f64());
            let threshold = *value;
            let fires = match op {
                ThresholdOp::Above => curr_f > threshold,
                ThresholdOp::Below => curr_f < threshold,
                ThresholdOp::CrossesAbove => {
                    prev_f.is_some_and(|p| p <= threshold) && curr_f > threshold
                }
                ThresholdOp::CrossesBelow => {
                    prev_f.is_some_and(|p| p >= threshold) && curr_f < threshold
                }
            };
            if fires {
                Matched
            } else {
                NoMatch("threshold condition not met")
            }
        }

        (_, Event::DeviceStateChanged { .. }) => {
            NoMatch("wrong trigger type for DeviceStateChanged")
        }

        // ── MqttMessage ────────────────────────────────────────────────────
        (
            Trigger::MqttMessage {
                topic_pattern,
                payload: expected_payload,
                value_path,
                value_op,
                value_cmp,
            },
            Event::MqttMessage {
                topic,
                payload: msg_payload,
                ..
            },
        ) => {
            if !mqtt_topic_matches(topic_pattern, topic) {
                return NoMatch("topic pattern mismatch");
            }
            let payload_str = String::from_utf8_lossy(msg_payload);
            if let Some(expected) = expected_payload {
                if payload_str.as_ref() != expected.as_str() {
                    return NoMatch("payload mismatch");
                }
            }
            if let (Some(path), Some(op), Some(cmp)) = (value_path, value_op, value_cmp) {
                let Ok(json) = serde_json::from_str::<JsonValue>(&payload_str) else {
                    return NoMatch("payload is not valid JSON for value_path match");
                };
                let Some(actual) = json.pointer(path.as_str()) else {
                    return NoMatch("value_path not found in payload");
                };
                if !compare(actual, op, cmp) {
                    return NoMatch("value_path comparison failed");
                }
            }
            Matched
        }

        // ── Time-based + calendar (handled by scheduler) ──────────────────
        (
            Trigger::TimeOfDay { .. }
            | Trigger::SunEvent { .. }
            | Trigger::Cron { .. }
            | Trigger::Periodic { .. }
            | Trigger::CalendarEvent { .. },
            _,
        ) => NoMatch("handled by scheduler"),

        // ── WebhookReceived ────────────────────────────────────────────────
        (
            Trigger::WebhookReceived { path: trigger_path },
            Event::Custom {
                event_type,
                payload,
                ..
            },
        ) => {
            if event_type != "webhook" {
                return NoMatch("not a webhook event");
            }
            if payload.get("path").and_then(|v| v.as_str()) == Some(trigger_path.as_str()) {
                Matched
            } else {
                NoMatch("webhook path mismatch")
            }
        }

        // ── CustomEvent ────────────────────────────────────────────────────
        (Trigger::CustomEvent { event_type }, Event::Custom { event_type: et, .. }) => {
            if event_type == et {
                Matched
            } else {
                NoMatch("event_type mismatch")
            }
        }

        // ── SystemStarted ──────────────────────────────────────────────────
        (Trigger::SystemStarted, Event::Custom { event_type, .. }) => {
            if event_type == "system_started" {
                Matched
            } else {
                NoMatch("not system_started")
            }
        }

        // ── HubVariableChanged ─────────────────────────────────────────────
        (
            Trigger::HubVariableChanged { name: filter },
            Event::Custom {
                event_type,
                payload,
                ..
            },
        ) if event_type == "hub_variable_changed" => match filter {
            None => Matched,
            Some(n) => {
                if payload.get("name").and_then(|v| v.as_str()) == Some(n.as_str()) {
                    Matched
                } else {
                    NoMatch("hub variable name mismatch")
                }
            }
        },

        // ── ModeChanged ────────────────────────────────────────────────────
        (
            Trigger::ModeChanged {
                mode_id: filter,
                to,
            },
            Event::Custom {
                event_type,
                payload,
                ..
            },
        ) if event_type == "mode_changed" => {
            if let Some(expected_id) = filter {
                if payload.get("mode_id").and_then(|v| v.as_str()) != Some(expected_id.as_str()) {
                    return NoMatch("mode_id mismatch");
                }
            }
            if let Some(expected_on) = to {
                let actual = payload.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                if actual != *expected_on {
                    return NoMatch("mode 'to' state mismatch");
                }
            }
            Matched
        }

        // ── ManualTrigger ──────────────────────────────────────────────────
        (Trigger::ManualTrigger, _) => NoMatch("manual trigger only fires via API"),

        // ── DeviceAvailabilityChanged ──────────────────────────────────────
        (
            Trigger::DeviceAvailabilityChanged { device_id, to, .. },
            Event::DeviceAvailabilityChanged {
                device_id: ev_device,
                available,
                ..
            },
        ) => {
            if device_id != ev_device {
                return NoMatch("device_id mismatch");
            }
            if let Some(expected) = to {
                if expected != available {
                    return NoMatch("availability mismatch");
                }
            }
            Matched
        }
        (_, Event::DeviceAvailabilityChanged { .. }) => {
            NoMatch("wrong trigger type for DeviceAvailabilityChanged")
        }

        // ── DeviceBatteryLow ───────────────────────────────────────────────
        (
            Trigger::DeviceBatteryLow { device_id },
            Event::DeviceBatteryLow {
                device_id: ev_device,
                ..
            },
        ) => match device_id {
            Some(want) if want != ev_device => NoMatch("device_id mismatch"),
            _ => Matched,
        },
        (_, Event::DeviceBatteryLow { .. }) => NoMatch("wrong trigger type for DeviceBatteryLow"),

        // ── DeviceBatteryRecovered ─────────────────────────────────────────
        (
            Trigger::DeviceBatteryRecovered { device_id },
            Event::DeviceBatteryRecovered {
                device_id: ev_device,
                ..
            },
        ) => match device_id {
            Some(want) if want != ev_device => NoMatch("device_id mismatch"),
            _ => Matched,
        },
        (_, Event::DeviceBatteryRecovered { .. }) => {
            NoMatch("wrong trigger type for DeviceBatteryRecovered")
        }

        // ── Alerts ─────────────────────────────────────────────────────────
        (Trigger::AlertRaised { filter }, Event::AlertRaised { alert, update, .. }) => {
            if *update {
                NoMatch("an alert already active changed, not a new one")
            } else if filter.matches(alert) {
                Matched
            } else {
                NoMatch("not an alert like that")
            }
        }
        // Ignored, or its alert rule turned off: gone from the list, but the
        // leak is still a leak. "When the wet alert clears, open the valve"
        // ran on a person pressing Ignore, with the sensor wet.
        (
            Trigger::AlertCleared { .. },
            Event::AlertCleared {
                reason: Some(_), ..
            },
        ) => NoMatch("the alert was hidden, its condition did not end"),
        (Trigger::AlertCleared { filter }, Event::AlertCleared { alert, .. }) => {
            match alert.as_deref() {
                Some(a) if filter.matches(a) => Matched,
                // Who knows which kind, from a core that didn't say: only a
                // rule that asked for any alert matches.
                None if *filter == hc_types::alert::AlertFilter::default() => Matched,
                _ => NoMatch("not an alert like that"),
            }
        }
        (Trigger::AlertAcknowledged { filter }, Event::AlertAcknowledged { alert, .. }) => {
            if filter.matches(alert) {
                Matched
            } else {
                NoMatch("not an alert like that")
            }
        }

        _ => NoMatch("event type does not match trigger type"),
    }
}

/// MQTT wildcard topic matching (`+` = single level, `#` = multi-level).
fn mqtt_topic_matches(pattern: &str, topic: &str) -> bool {
    let mut pparts = pattern.split('/');
    let mut tparts = topic.split('/');
    loop {
        match (pparts.next(), tparts.next()) {
            (Some("#"), _) => return true,
            (Some("+"), Some(_)) => continue,
            (Some(p), Some(t)) if p == t => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn compare_op_symbol(op: &CompareOp) -> &'static str {
    match op {
        CompareOp::Eq => "==",
        CompareOp::Ne => "!=",
        CompareOp::Gt => ">",
        CompareOp::Gte => ">=",
        CompareOp::Lt => "<",
        CompareOp::Lte => "<=",
    }
}

pub(crate) fn compare(actual: &JsonValue, op: &CompareOp, expected: &JsonValue) -> bool {
    match op {
        CompareOp::Eq => same_value(actual, expected),
        CompareOp::Ne => !same_value(actual, expected),
        CompareOp::Gt => num_cmp(actual, expected) == Some(std::cmp::Ordering::Greater),
        CompareOp::Gte => matches!(
            num_cmp(actual, expected),
            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
        ),
        CompareOp::Lt => num_cmp(actual, expected) == Some(std::cmp::Ordering::Less),
        CompareOp::Lte => matches!(
            num_cmp(actual, expected),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        ),
    }
}

/// Equal as a person means it: two numbers are equal by value. As JSON, 20
/// and 20.0 are different numbers, so "setpoint == 20" never held for a
/// device that reports 20.0 (and "!= 20" always did).
fn same_value(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Number(_), JsonValue::Number(_)) => {
            num_cmp(a, b) == Some(std::cmp::Ordering::Equal)
        }
        _ => a == b,
    }
}

fn num_cmp(a: &JsonValue, b: &JsonValue) -> Option<std::cmp::Ordering> {
    let af = a.as_f64()?;
    let bf = b.as_f64()?;
    af.partial_cmp(&bf)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use hc_types::device::{DeviceChange, DeviceChangeKind};
    use serde_json::json;

    /// "Either door open for 5 minutes" checks the door that opened when the
    /// 5 minutes are up. It read only the first door named, so the second
    /// door held open never fired, and the first one open fired for it.
    #[test]
    fn a_duration_rechecks_the_device_that_changed() {
        let trigger: Trigger = serde_json::from_value(json!({ "DeviceStateChanged": {
            "device_id": "front_door",
            "device_ids": ["front_door", "back_door"],
            "attribute": "open",
            "to": true,
            "for_duration_secs": 300
        }}))
        .unwrap();
        let cache = LiveDevices::new();
        cache.insert(
            "front_door".into(),
            HashMap::from([("open".into(), json!(false))]),
        );
        cache.insert(
            "back_door".into(),
            HashMap::from([("open".into(), json!(true))]),
        );
        assert!(still_matches_for_duration(
            &trigger,
            &cache,
            Some("back_door")
        ));
        assert!(!still_matches_for_duration(
            &trigger,
            &cache,
            Some("front_door")
        ));
        // A device the trigger doesn't name is never the one checked.
        assert!(!still_matches_for_duration(
            &trigger,
            &cache,
            Some("garage")
        ));
        assert!(!still_matches_for_duration(&trigger, &cache, None));
    }

    /// "Offline for 5 minutes" fires only if the device is still offline when
    /// the 5 minutes are up. It used to fire whatever happened in between.
    #[tokio::test]
    async fn an_availability_trigger_rechecks_after_its_duration() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let mut dev = hc_types::device::DeviceState::new("lamp", "Lamp", "test");
        dev.available = false;
        state.upsert_device(&dev).await.unwrap();
        let trigger: Trigger = ron::from_str(
            r#"DeviceAvailabilityChanged(device_id: "lamp", to: Some(false), for_duration_secs: Some(300))"#,
        )
        .unwrap();

        assert!(availability_held(&state, &trigger, Some(false)).await);
        dev.available = true;
        state.upsert_device(&dev).await.unwrap();
        assert!(!availability_held(&state, &trigger, Some(false)).await);
        // Other triggers have nothing to re-check here.
        let other: Trigger = ron::from_str("ManualTrigger").unwrap();
        assert!(availability_held(&state, &other, None).await);
    }

    #[test]
    fn a_switched_off_stop_rule_chain_stops_nothing() {
        let rule = |enabled: bool| -> Rule {
            ron::from_str(&format!(
                r#"Rule(id: "{}", name: "r", enabled: true, priority: 0,
                    trigger: ManualTrigger,
                    actions: [RuleAction(enabled: {enabled}, action: StopRuleChain)])"#,
                uuid::Uuid::new_v4()
            ))
            .unwrap()
        };
        assert!(stops_the_chain(&rule(true)));
        assert!(!stops_the_chain(&rule(false)));
    }

    fn an_alert(
        id: &str,
        topic: Option<&str>,
        severity: hc_types::event::AlertSeverity,
    ) -> hc_types::alert::Alert {
        hc_types::alert::Alert {
            id: id.into(),
            kind: if topic.is_some() {
                hc_types::alert::AlertKind::Plugin
            } else {
                hc_types::alert::AlertKind::Offline
            },
            device_id: "wled_1".into(),
            rule_id: None,
            message: format!("Eaves lights: {id}"),
            reason: id.into(),
            severity,
            raised_at: Utc::now(),
            acknowledged: None,
            plugin_id: topic.map(|_| "plugin.wled".into()),
            topic: topic.map(Into::into),
            key: topic.map(|_| "17.0.0".into()),
            action: None,
            device_plugin_id: Some("plugin.wled".into()),
            quiet: false,
        }
    }

    #[test]
    fn an_alert_trigger_fires_on_a_new_alert_like_it_only() {
        use hc_types::alert::AlertFilter;
        use hc_types::event::AlertSeverity::*;
        let update = an_alert("fw", Some("firmware_update"), Info);
        let trigger = Trigger::AlertRaised {
            filter: AlertFilter {
                plugin_id: Some("plugin.wled".into()),
                topic: Some("firmware_update".into()),
                ..Default::default()
            },
        };
        let raised = |alert: &hc_types::alert::Alert, update: bool| Event::AlertRaised {
            timestamp: Utc::now(),
            alert: alert.clone(),
            update,
        };
        assert!(matches!(
            trigger_check(&trigger, &raised(&update, false)),
            TriggerResult::Matched
        ));
        // The same alert, seen: not a new one.
        assert!(matches!(
            trigger_check(&trigger, &raised(&update, true)),
            TriggerResult::NoMatch(_)
        ));
        // Another kind.
        let offline = an_alert("off", None, Warning);
        assert!(matches!(
            trigger_check(&trigger, &raised(&offline, false)),
            TriggerResult::NoMatch(_)
        ));
        // At least a warning: info doesn't count.
        let serious = Trigger::AlertRaised {
            filter: AlertFilter {
                min_severity: Some(Warning),
                ..Default::default()
            },
        };
        assert!(matches!(
            trigger_check(&serious, &raised(&update, false)),
            TriggerResult::NoMatch(_)
        ));
        assert!(matches!(
            trigger_check(&serious, &raised(&offline, false)),
            TriggerResult::Matched
        ));
        // Cleared, with the alert carried; and the context carries it on.
        let cleared = Event::AlertCleared {
            timestamp: Utc::now(),
            alert_id: "fw".into(),
            device_id: "wled_1".into(),
            alert: Some(Box::new(update.clone())),
            reason: None,
        };
        let hidden = Event::AlertCleared {
            timestamp: Utc::now(),
            alert_id: "fw".into(),
            device_id: "wled_1".into(),
            alert: Some(Box::new(update.clone())),
            reason: Some("ignored".into()),
        };
        assert!(
            !matches!(
                trigger_check(
                    &Trigger::AlertCleared {
                        filter: AlertFilter::default()
                    },
                    &hidden
                ),
                TriggerResult::Matched
            ),
            "an ignored alert is not a cleared one"
        );
        let on_clear = Trigger::AlertCleared {
            filter: AlertFilter {
                topic: Some("firmware_update".into()),
                ..Default::default()
            },
        };
        assert!(matches!(
            trigger_check(&on_clear, &cleared),
            TriggerResult::Matched
        ));
        let tctx = trigger_ctx_of(&cleared, &on_clear, None);
        assert_eq!(trigger_alert_id(&tctx).as_deref(), Some("fw"));
        assert_eq!(tctx.device_id.as_deref(), Some("wled_1"));
        // Only the scheduler fires "active for".
        let lasting = Trigger::AlertActiveFor {
            filter: AlertFilter::default(),
            minutes: 10,
        };
        assert!(!trigger_kind_can_match_event(
            &lasting,
            &raised(&update, false)
        ));
    }

    #[test]
    fn the_alert_checks_count_what_is_active() {
        use hc_types::alert::AlertFilter;
        use hc_types::event::AlertSeverity::*;
        let active = vec![
            an_alert("fw", Some("firmware_update"), Info),
            an_alert("off", None, Warning),
        ];
        let fw = AlertFilter {
            topic: Some("firmware_update".into()),
            ..Default::default()
        };
        let pass = |c: Condition, trig: Option<&str>| alert_check(&c, &active, trig).0;
        assert!(pass(
            Condition::AlertActive {
                filter: fw.clone(),
                at_least: 1
            },
            None
        ));
        assert!(!pass(
            Condition::AlertActive {
                filter: fw.clone(),
                at_least: 2
            },
            None
        ));
        assert!(pass(
            Condition::AlertActive {
                filter: AlertFilter::default(),
                at_least: 2
            },
            None
        ));
        assert!(!pass(Condition::NoAlertActive { filter: fw.clone() }, None));
        let serious = AlertFilter {
            min_severity: Some(Error),
            ..Default::default()
        };
        assert!(pass(Condition::NoAlertActive { filter: serious }, None));
        assert!(pass(Condition::TriggerAlertActive, Some("fw")));
        assert!(!pass(Condition::TriggerAlertActive, Some("gone")));
        assert!(!pass(Condition::TriggerAlertActive, None));
        // Why not, in the alert's own words.
        let (_, t) = alert_check(&Condition::NoAlertActive { filter: fw }, &active, None);
        assert_eq!(t.reason, "active: Eaves lights: fw");
    }

    fn dsc_event(device_id: &str, attr: &str, prev: JsonValue, curr: JsonValue) -> Event {
        let mut previous = HashMap::new();
        previous.insert(attr.into(), prev);
        let mut current = HashMap::new();
        current.insert(attr.into(), curr);
        Event::DeviceStateChanged {
            timestamp: Utc::now(),
            device_id: device_id.into(),
            device_name: None,
            previous,
            current,
            changed: vec![attr.into()],
            change: DeviceChange::unknown(),
        }
    }

    #[test]
    fn webhook_trigger_matches_correct_path() {
        let trigger = Trigger::WebhookReceived {
            path: "doorbell".into(),
        };
        let event = Event::Custom {
            timestamp: Utc::now(),
            event_type: "webhook".into(),
            payload: json!({ "path": "doorbell", "body": {} }),
        };
        assert!(matches!(
            trigger_check(&trigger, &event),
            TriggerResult::Matched
        ));
    }

    #[test]
    fn webhook_trigger_does_not_match_wrong_path() {
        let trigger = Trigger::WebhookReceived {
            path: "doorbell".into(),
        };
        let event = Event::Custom {
            timestamp: Utc::now(),
            event_type: "webhook".into(),
            payload: json!({ "path": "motion", "body": {} }),
        };
        assert!(matches!(
            trigger_check(&trigger, &event),
            TriggerResult::NoMatch(_)
        ));
    }

    #[test]
    fn mqtt_wildcard_hash_matches_any_suffix() {
        assert!(mqtt_topic_matches(
            "homecore/#",
            "homecore/devices/light/state"
        ));
        assert!(mqtt_topic_matches(
            "homecore/#",
            "homecore/events/rule_fired"
        ));
        assert!(!mqtt_topic_matches("homecore/#", "other/topic"));
    }

    #[test]
    fn mqtt_wildcard_plus_matches_single_level() {
        assert!(mqtt_topic_matches(
            "homecore/devices/+/state",
            "homecore/devices/light/state"
        ));
        assert!(!mqtt_topic_matches(
            "homecore/devices/+/state",
            "homecore/devices/light/cmd"
        ));
        assert!(!mqtt_topic_matches(
            "homecore/devices/+/state",
            "homecore/devices/a/b/state"
        ));
    }

    #[test]
    fn device_state_trigger_from_filter() {
        let trigger = Trigger::DeviceStateChanged {
            device_id: "door_1".into(),
            device_ids: vec![],
            attribute: Some("locked".into()),
            to: None,
            from: Some(json!(true)),
            not_from: None,
            not_to: None,
            for_duration_secs: None,
            change_kind: None,
            change_source: None,
        };
        // from = true (was locked), now false (unlocked) — matches
        let ev = dsc_event("door_1", "locked", json!(true), json!(false));
        assert!(matches!(
            trigger_check(&trigger, &ev),
            TriggerResult::Matched
        ));
        // from = false (was unlocked), now true (locked) — does NOT match
        let ev2 = dsc_event("door_1", "locked", json!(false), json!(true));
        assert!(matches!(
            trigger_check(&trigger, &ev2),
            TriggerResult::NoMatch(_)
        ));
    }

    #[test]
    fn device_state_trigger_multi_device_ids() {
        let trigger = Trigger::DeviceStateChanged {
            device_id: "motion_1".into(),
            device_ids: vec!["motion_2".into(), "motion_3".into()],
            attribute: Some("motion".into()),
            to: Some(json!("active")),
            from: None,
            not_from: None,
            not_to: None,
            for_duration_secs: None,
            change_kind: None,
            change_source: None,
        };
        // Fires for motion_2 (in device_ids)
        let ev = dsc_event("motion_2", "motion", json!("inactive"), json!("active"));
        assert!(matches!(
            trigger_check(&trigger, &ev),
            TriggerResult::Matched
        ));
        // Does not fire for unknown device
        let ev2 = dsc_event("motion_99", "motion", json!("inactive"), json!("active"));
        assert!(matches!(
            trigger_check(&trigger, &ev2),
            TriggerResult::NoMatch(_)
        ));
    }

    #[test]
    fn device_state_trigger_matches_change_provenance_filters() {
        let trigger = Trigger::DeviceStateChanged {
            device_id: "hall_switch".into(),
            device_ids: vec![],
            attribute: Some("on".into()),
            to: Some(json!(true)),
            from: None,
            not_from: None,
            not_to: None,
            for_duration_secs: None,
            change_kind: Some(DeviceChangeKind::Physical),
            change_source: Some("physical".into()),
        };

        let mut event = dsc_event("hall_switch", "on", json!(false), json!(true));
        if let Event::DeviceStateChanged { change, .. } = &mut event {
            *change = DeviceChange::physical(Some("physical".into()));
        }

        assert!(matches!(
            trigger_check(&trigger, &event),
            TriggerResult::Matched
        ));
    }

    #[test]
    fn device_state_trigger_rejects_wrong_change_provenance() {
        let trigger = Trigger::DeviceStateChanged {
            device_id: "hall_switch".into(),
            device_ids: vec![],
            attribute: Some("on".into()),
            to: Some(json!(true)),
            from: None,
            not_from: None,
            not_to: None,
            for_duration_secs: None,
            change_kind: Some(DeviceChangeKind::Homecore),
            change_source: Some("rule".into()),
        };

        let mut event = dsc_event("hall_switch", "on", json!(false), json!(true));
        if let Event::DeviceStateChanged { change, .. } = &mut event {
            *change = DeviceChange::physical(Some("physical".into()));
        }

        assert!(matches!(
            trigger_check(&trigger, &event),
            TriggerResult::NoMatch(_)
        ));
    }

    #[test]
    fn numeric_threshold_crosses_above() {
        let trigger = Trigger::NumericThreshold {
            device_id: "temperature_sensor".into(),
            attribute: "temperature".into(),
            op: ThresholdOp::CrossesAbove,
            value: 80.0,
            for_duration_secs: None,
        };
        // Crossing upward: 75 → 82
        let ev = dsc_event(
            "temperature_sensor",
            "temperature",
            json!(75.0),
            json!(82.0),
        );
        assert!(matches!(
            trigger_check(&trigger, &ev),
            TriggerResult::Matched
        ));
        // Already above, no crossing: 81 → 85
        let ev2 = dsc_event(
            "temperature_sensor",
            "temperature",
            json!(81.0),
            json!(85.0),
        );
        assert!(matches!(
            trigger_check(&trigger, &ev2),
            TriggerResult::NoMatch(_)
        ));
        // Crossing downward: not a CrossesAbove
        let ev3 = dsc_event(
            "temperature_sensor",
            "temperature",
            json!(85.0),
            json!(75.0),
        );
        assert!(matches!(
            trigger_check(&trigger, &ev3),
            TriggerResult::NoMatch(_)
        ));
    }

    #[test]
    fn button_event_trigger_any_button() {
        let trigger = Trigger::ButtonEvent {
            device_id: "pico_remote".into(),
            button_number: None,
            event: ButtonEventType::Pushed,
        };
        let ev = dsc_event("pico_remote", "pushed", json!(0), json!(1));
        assert!(matches!(
            trigger_check(&trigger, &ev),
            TriggerResult::Matched
        ));
    }

    #[test]
    fn button_event_trigger_specific_button() {
        let trigger = Trigger::ButtonEvent {
            device_id: "pico_remote".into(),
            button_number: Some(2),
            event: ButtonEventType::Pushed,
        };
        // Button 2 pressed
        let ev = dsc_event("pico_remote", "pushed", json!(0), json!(2));
        assert!(matches!(
            trigger_check(&trigger, &ev),
            TriggerResult::Matched
        ));
        // Button 1 pressed (wrong number)
        let ev2 = dsc_event("pico_remote", "pushed", json!(0), json!(1));
        assert!(matches!(
            trigger_check(&trigger, &ev2),
            TriggerResult::NoMatch(_)
        ));
    }

    fn pending_firing(actions: usize) -> RuleFiring {
        RuleFiring {
            timestamp: Utc::now(),
            trigger_type: "ManualRun".into(),
            trigger_context: Default::default(),
            outcome: FireOutcome::Fired,
            conditions: vec![],
            actions: (0..actions)
                .map(|i| ActionTrace {
                    index: i,
                    action_type: "SetDeviceState".into(),
                    description: format!("step {i}"),
                    outcome: crate::executor::ActionOutcome::Ok,
                    duration_ms: 1,
                    confirmation: Some(StepConfirmation::Pending),
                })
                .collect(),
            eval_ms: 0,
        }
    }

    /// A run stored `pending` because core stopped within the window is read
    /// back as unknown: nothing will settle it now.
    #[test]
    fn a_run_left_pending_by_a_stop_is_read_back_as_unknown() {
        let mut firing = pending_firing(2);
        firing.actions[1].confirmation = Some(StepConfirmation::Confirmed);
        forget_unsettled(&mut firing);
        assert_eq!(firing.actions[0].confirmation, None);
        assert_eq!(
            firing.actions[1].confirmation,
            Some(StepConfirmation::Confirmed)
        );
        let v = serde_json::to_value(&firing.actions[0]).unwrap();
        assert!(v.get("confirmation").is_none());
    }

    /// A run's trace says "pending" while its commands settle, then is
    /// patched — in memory and in the stored history — with a warning for a
    /// command nothing answered and an error for one its plugin said failed.
    #[tokio::test]
    async fn a_run_s_trace_is_patched_once_its_commands_settle() {
        use crate::command_confirm::{CommandConfirm, RunConfirm, Sent, Tracked};
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let plugins = Arc::new(std::sync::RwLock::new(
            crate::alerts::PluginAlerts::default(),
        ));
        let commands = CommandConfirm::with_window(plugins, std::time::Duration::from_millis(200));
        let run = RunConfirm::default();
        let off = HashMap::from([("on".to_string(), json!(false))]);
        for (pos, device) in [(0, "hue_1"), (1, "hue_2"), (2, "hue_3")] {
            let rx = commands
                .track(
                    Sent {
                        device_id: device.into(),
                        device_name: Some(format!("Lamp {pos}")),
                        plugin_id: "plugin.hue".into(),
                        command: json!({"on": true}),
                        source: "rule".into(),
                        source_id: None,
                        correlation_id: None,
                        command_id: None,
                    },
                    Some(&off),
                )
                .unwrap();
            run.sent(Tracked {
                device_id: device.into(),
                device_name: Some(format!("Lamp {pos}")),
                rx,
            });
            run.end_step(pos);
        }
        let rule_id = Uuid::new_v4();
        let firing = pending_firing(3);
        let history: FireHistoryHandle = Arc::new(DashMap::new());
        history
            .entry(rule_id)
            .or_default()
            .push_back(firing.clone());

        commands.state_seen("hue_1", &json!({"on": true}));
        commands.result("hue_3", false, None, Some("bridge unreachable".into()));
        let settling = tokio::spawn(RuleEngine::settle_firing(
            Arc::clone(&history),
            state.clone(),
            rule_id,
            firing,
            run.take(),
        ));
        // Stored at once, still pending, so a shutdown now keeps the run.
        let mut early = Vec::new();
        for _ in 0..50 {
            early = state
                .load_recent_rule_firings(10)
                .await
                .unwrap()
                .remove(&rule_id.to_string())
                .unwrap_or_default();
            if !early.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let early: RuleFiring = serde_json::from_str(&early[0]).unwrap();
        assert_eq!(
            early.actions[1].confirmation,
            Some(StepConfirmation::Pending)
        );
        settling.await.unwrap();

        let held = history.get(&rule_id).unwrap()[0].clone();
        assert_eq!(
            held.actions[0].confirmation,
            Some(StepConfirmation::Confirmed)
        );
        assert!(matches!(
            held.actions[0].outcome,
            crate::executor::ActionOutcome::Ok
        ));
        assert_eq!(
            held.actions[1].confirmation,
            Some(StepConfirmation::Unconfirmed)
        );
        match &held.actions[1].outcome {
            crate::executor::ActionOutcome::Warning { message } => {
                assert_eq!(message, "Lamp 1 didn't report back within 0.2 s")
            }
            other => panic!("expected a warning, got {other:?}"),
        }
        assert_eq!(held.actions[2].confirmation, Some(StepConfirmation::Failed));
        match &held.actions[2].outcome {
            crate::executor::ActionOutcome::Error { message } => {
                assert_eq!(message, "Lamp 2: bridge unreachable")
            }
            other => panic!("expected an error, got {other:?}"),
        }

        // And it is stored that way.
        let mut stored = Vec::new();
        for _ in 0..50 {
            stored = state
                .load_recent_rule_firings(10)
                .await
                .unwrap()
                .remove(&rule_id.to_string())
                .unwrap_or_default();
            if !stored.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Updated in place, not stored twice.
        assert_eq!(stored.len(), 1);
        let stored: RuleFiring = serde_json::from_str(&stored[0]).unwrap();
        let v = serde_json::to_value(&stored.actions[1]).unwrap();
        assert_eq!(v["confirmation"], "unconfirmed");
        assert_eq!(v["outcome"]["status"], "warning");
    }

    #[test]
    fn a_warning_already_there_is_kept_when_a_command_goes_unanswered() {
        let mut t = pending_firing(1).actions.remove(0);
        t.outcome = crate::executor::ActionOutcome::Warning {
            message: "sent, but Hue can't act on it".into(),
        };
        t.settle(&crate::command_confirm::StepSettled {
            confirmation: StepConfirmation::Unconfirmed,
            unconfirmed: vec!["Lamp didn't report back within 5 s".into()],
            failed: vec![],
        });
        match t.outcome {
            crate::executor::ActionOutcome::Warning { message } => assert_eq!(
                message,
                "sent, but Hue can't act on it; Lamp didn't report back within 5 s"
            ),
            other => panic!("{other:?}"),
        }
    }

    async fn an_engine(rules: &[&str]) -> (RuleEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let rules = rules.iter().map(|r| ron::from_str(r).unwrap()).collect();
        let engine = RuleEngine::new(
            crate::EventBus::new(64),
            crate::EventBus::new(64),
            rules,
            state,
            None,
            None,
        );
        (engine, dir)
    }

    /// How many `for_duration_secs` waits ran out with their state holding
    /// during `within`.
    async fn deferred_fires(
        rx: &mut tokio::sync::broadcast::Receiver<Event>,
        within: Duration,
    ) -> usize {
        let mut n = 0;
        let until = tokio::time::Instant::now() + within;
        while let Ok(Ok(e)) = tokio::time::timeout_at(until, rx.recv()).await {
            if matches!(&e, Event::Custom { event_type, .. } if event_type == "deferred_rule_fire")
            {
                n += 1;
            }
        }
        n
    }

    /// "Open for 1 second" means open the whole second. A door that opened,
    /// closed and opened again fired twice: once when the first wait ran out
    /// (the door had been open again for less than the second), then again.
    #[tokio::test]
    async fn a_duration_is_held_all_along_and_fires_once() {
        let (engine, _dir) = an_engine(&[r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c50", name: "door", enabled: true, priority: 0,
            trigger: DeviceStateChanged(device_id: "door", attribute: Some("open"), to: Some(true), for_duration_secs: Some(1)),
            actions: [])"#])
        .await;
        let mut rx = engine.pub_bus.subscribe();
        engine
            .handle_event(&dsc_event("door", "open", json!(false), json!(true)))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        engine
            .handle_event(&dsc_event("door", "open", json!(true), json!(false)))
            .await
            .unwrap();
        engine
            .handle_event(&dsc_event("door", "open", json!(false), json!(true)))
            .await
            .unwrap();
        // The first wait ends at 1 s; the door has been open only 0.7 s.
        assert_eq!(deferred_fires(&mut rx, Duration::from_millis(900)).await, 0);
        assert_eq!(deferred_fires(&mut rx, Duration::from_millis(800)).await, 1);
    }

    /// 20 and 20.0 are the same number to whoever wrote the rule.
    #[test]
    fn numbers_are_equal_by_value() {
        assert!(compare(&json!(20.0), &CompareOp::Eq, &json!(20)));
        assert!(!compare(&json!(20.0), &CompareOp::Ne, &json!(20)));
        assert!(compare(&json!(20.5), &CompareOp::Ne, &json!(20)));
        assert!(!compare(&json!("20"), &CompareOp::Eq, &json!(20)));
        let trigger: Trigger = serde_json::from_value(json!({ "DeviceStateChanged": {
            "device_id": "stat", "attribute": "setpoint", "to": 20
        }}))
        .unwrap();
        let to_20 = dsc_event("stat", "setpoint", json!(19.5), json!(20.0));
        assert!(matches!(
            trigger_check(&trigger, &to_20),
            TriggerResult::Matched
        ));
        let same = dsc_event("stat", "setpoint", json!(20), json!(20.0));
        assert!(!matches!(
            trigger_check(&trigger, &same),
            TriggerResult::Matched
        ));
    }

    /// A run started by "open for 1 second" knows which door and its value.
    #[tokio::test]
    async fn a_held_trigger_runs_with_what_started_it() {
        let id = "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c64";
        let (engine, _dir) = an_engine(&[&format!(r#"Rule(id: "{id}", name: "door", enabled: true, priority: 0,
            trigger: DeviceStateChanged(device_id: "door", attribute: Some("open"), to: Some(true), for_duration_secs: Some(1)),
            actions: [])"#)])
        .await;
        let mut rx = engine.pub_bus.subscribe();
        engine
            .device_cache
            .insert("door".into(), HashMap::from([("open".into(), json!(true))]));
        engine
            .handle_event(&dsc_event("door", "open", json!(false), json!(true)))
            .await
            .unwrap();
        let fire = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let e = rx.recv().await.unwrap();
                if matches!(&e, Event::Custom { event_type, .. } if event_type == "deferred_rule_fire") {
                    break e;
                }
            }
        })
        .await
        .expect("the wait ended");
        engine.handle_event(&fire).await.unwrap();
        let rule_id: Uuid = id.parse().unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while engine.fire_history.get(&rule_id).is_none() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let last = engine
            .fire_history
            .get(&rule_id)
            .unwrap()
            .back()
            .cloned()
            .unwrap();
        assert_eq!(last.trigger_context.device_id.as_deref(), Some("door"));
        assert_eq!(last.trigger_context.value, Some(json!(true)));
    }

    /// "Above 30 for 1 second": every report while above started a wait of
    /// its own, so a sensor reporting three times fired the rule three times.
    #[tokio::test]
    async fn reports_while_a_duration_runs_do_not_start_more() {
        let (engine, _dir) = an_engine(&[r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c51", name: "hot", enabled: true, priority: 0,
            trigger: NumericThreshold(device_id: "temp", attribute: "c", op: Above, value: 30.0, for_duration_secs: Some(1)),
            actions: [])"#])
        .await;
        let mut rx = engine.pub_bus.subscribe();
        for (prev, curr) in [(29.0, 31.0), (31.0, 32.0), (32.0, 33.0)] {
            engine
                .handle_event(&dsc_event("temp", "c", json!(prev), json!(curr)))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            deferred_fires(&mut rx, Duration::from_millis(1700)).await,
            1
        );
    }

    /// Switching a rule off stops its runs in flight: "off in 10 minutes"
    /// went on to turn the light off after the rule was switched off.
    #[tokio::test]
    async fn switching_a_rule_off_stops_its_runs() {
        let text = |enabled: bool| {
            format!(
                r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c52", name: "later", enabled: {enabled}, priority: 0,
                trigger: ManualTrigger, run_mode: Parallel,
                actions: [
                    RuleAction(enabled: true, action: Delay(duration_secs: 600)),
                    RuleAction(enabled: true, action: Delay(duration_secs: 600, cancelable: true)),
                    RuleAction(enabled: true, action: SetHubVariable(name: "ran", value: true)),
                ])"#
            )
        };
        let (engine, _dir) = an_engine(&[&text(true)]).await;
        let rule: Rule = ron::from_str(&text(true)).unwrap();
        for _ in 0..2 {
            engine
                .fire_rule(&rule, TriggerContext::default())
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(engine.in_flight.load(Ordering::SeqCst), 2);

        let off: Rule = ron::from_str(&text(false)).unwrap();
        (engine.purge_callback())(&[off]);
        let until = Instant::now() + Duration::from_secs(3);
        while engine.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            engine.in_flight.load(Ordering::SeqCst),
            0,
            "the runs are still waiting"
        );
        assert!(
            engine.hub_vars.get("ran").is_none(),
            "a stopped run went on"
        );
    }

    /// A Restart rule's second trigger whose condition fails starts nothing,
    /// so it must stop nothing: the first run's "off in 10 minutes" was cut
    /// and never came.
    #[tokio::test]
    async fn a_restart_that_does_not_run_leaves_the_run_in_flight() {
        let text = r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c61", name: "hold", enabled: true, priority: 0,
            trigger: ManualTrigger, run_mode: Restart,
            conditions: [PrivateBooleanIs(name: "busy", value: false)],
            actions: [
                RuleAction(enabled: true, action: SetPrivateBoolean(name: "busy", value: true)),
                RuleAction(enabled: true, action: Delay(duration_secs: 600, cancelable: true)),
                RuleAction(enabled: true, action: SetHubVariable(name: "ran", value: true)),
            ])"#;
        let (engine, _dir) = an_engine(&[text]).await;
        let rule: Rule = ron::from_str(text).unwrap();
        engine
            .fire_rule(&rule, TriggerContext::default())
            .await
            .unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while engine
            .priv_bools
            .get(&(rule.id, "busy".to_string()))
            .is_none()
            && Instant::now() < until
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Again: the condition now fails.
        engine
            .fire_rule(&rule, TriggerContext::default())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let last = engine.fire_history.get(&rule.id).unwrap().back().cloned();
        assert!(matches!(
            last.unwrap().outcome,
            FireOutcome::ConditionFailed { .. }
        ));
        assert_eq!(
            engine.in_flight.load(Ordering::SeqCst),
            1,
            "the run in flight was stopped by a firing that did not run"
        );
        assert!(engine.hub_vars.get("ran").is_none(), "its delay was cut");
    }

    /// One rule's broken script is that rule's failure: the other rules the
    /// event matched still run, and the broken one says so in its history.
    #[tokio::test]
    async fn a_rule_that_cannot_be_checked_does_not_stop_the_others() {
        let broken = r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c62", name: "broken", enabled: true, priority: 10,
            trigger: DeviceStateChanged(device_id: "t.lamp"),
            conditions: [ScriptExpression(script: "this is not a script (")],
            actions: [RuleAction(enabled: true, action: SetHubVariable(name: "broken_ran", value: true))])"#;
        let fine = r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c63", name: "fine", enabled: true, priority: 0,
            trigger: DeviceStateChanged(device_id: "t.lamp"),
            actions: [RuleAction(enabled: true, action: SetHubVariable(name: "fine_ran", value: true))])"#;
        let (engine, _dir) = an_engine(&[broken, fine]).await;
        engine
            .handle_event(&dsc_event("t.lamp", "on", json!(false), json!(true)))
            .await
            .expect("one rule's failure is not the event's");
        let until = Instant::now() + Duration::from_secs(3);
        while engine.hub_vars.get("fine_ran").is_none() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            engine.hub_vars.get("fine_ran").is_some(),
            "the other rule never ran"
        );
        assert!(engine.hub_vars.get("broken_ran").is_none());
        let id: Uuid = "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c62".parse().unwrap();
        let last = engine
            .fire_history
            .get(&id)
            .unwrap()
            .back()
            .cloned()
            .unwrap();
        assert!(
            matches!(&last.outcome, FireOutcome::Skipped { reason } if reason.contains("could not be checked")),
            "the broken rule's history does not say why: {:?}",
            last.outcome
        );
    }

    /// Switching a rule off stops the steps it called from another rule too.
    #[tokio::test]
    async fn switching_a_rule_off_stops_the_steps_it_called() {
        let called = r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c71", name: "called", enabled: true, priority: 0,
            trigger: ManualTrigger,
            actions: [
                RuleAction(enabled: true, action: Delay(duration_secs: 600)),
                RuleAction(enabled: true, action: SetHubVariable(name: "called_ran", value: true)),
            ])"#;
        let caller = |enabled: bool| {
            format!(
                r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c72", name: "caller", enabled: {enabled}, priority: 0,
                trigger: ManualTrigger,
                actions: [RuleAction(enabled: true, action: RunRuleActions(rule_id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c71"))])"#
            )
        };
        let (engine, _dir) = an_engine(&[called, &caller(true)]).await;
        let rule: Rule = ron::from_str(&caller(true)).unwrap();
        engine
            .fire_rule(&rule, TriggerContext::default())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(engine.in_flight.load(Ordering::SeqCst), 1);

        let off: Rule = ron::from_str(&caller(false)).unwrap();
        (engine.purge_callback())(&[off]);
        let until = Instant::now() + Duration::from_secs(3);
        while engine.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            engine.in_flight.load(Ordering::SeqCst),
            0,
            "the called steps are still waiting"
        );
        assert!(engine.hub_vars.get("called_ran").is_none());
    }

    /// A run that panicked never gave back its place in the counts: shutdown
    /// waited its full timeout and a Single rule read "already in-flight"
    /// for good. Nor was the run recorded.
    #[tokio::test]
    async fn a_run_that_panics_lets_the_rule_go() {
        let text = r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c5f", name: "boom", enabled: true, priority: 0,
            trigger: ManualTrigger, run_mode: Single,
            actions: [RuleAction(enabled: true, action: SetHubVariable(name: "ran", value: true))])"#;
        let (engine, _dir) = an_engine(&[text]).await;
        let rule: Rule = ron::from_str(text).unwrap();
        test_panic_runs().lock().unwrap().insert(rule.id);

        engine
            .fire_rule(&rule, TriggerContext::default())
            .await
            .unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while engine.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        test_panic_runs().lock().unwrap().remove(&rule.id);
        assert_eq!(
            engine.in_flight.load(Ordering::SeqCst),
            0,
            "the panicked run still counts as in flight"
        );
        let last = engine
            .fire_history
            .get(&rule.id)
            .unwrap()
            .back()
            .cloned()
            .unwrap();
        assert!(matches!(last.outcome, FireOutcome::Fired));
        assert!(
            matches!(
                last.actions.last().map(|t| &t.outcome),
                Some(ActionOutcome::Error { .. })
            ),
            "the panicked run is not recorded as an error"
        );

        // A Single rule runs again rather than being skipped as in flight.
        engine
            .fire_rule(&rule, TriggerContext::default())
            .await
            .unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while engine.hub_vars.get("ran").is_none() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(engine.hub_vars.get("ran").is_some(), "the rule was skipped");
    }

    /// A rule made after startup read its declared `variables` as unset: only
    /// the rules there at startup were seeded.
    #[tokio::test]
    async fn a_rule_added_later_starts_with_its_variables() {
        let (engine, _dir) = an_engine(&[]).await;
        let rule: Rule = ron::from_str(
            r#"Rule(id: "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c53", name: "count", enabled: true, priority: 0,
            trigger: ManualTrigger, variables: {"visits": 5}, actions: [])"#,
        )
        .unwrap();
        let key = (rule.id, "visits".to_string());
        let purge = engine.purge_callback();
        purge(std::slice::from_ref(&rule));
        assert_eq!(
            engine.rule_vars.get(&key).map(|v| v.clone()),
            Some(json!(5))
        );
        // A value the rule set is kept across reloads.
        engine.rule_vars.insert(key.clone(), json!(9));
        purge(std::slice::from_ref(&rule));
        assert_eq!(
            engine.rule_vars.get(&key).map(|v| v.clone()),
            Some(json!(9))
        );
    }

    /// The engine files its rules for dispatch; an edit to the list must be
    /// what the very next event sees, whoever made it.
    #[tokio::test]
    async fn an_edit_to_the_rules_is_seen_by_the_next_event() {
        let rule = |id: &str, device: &str, event: &str| -> Rule {
            ron::from_str(&format!(
                r#"Rule(id: "{id}", name: "{event}", enabled: true, priority: 0,
                trigger: DeviceStateChanged(device_id: "{device}", attribute: Some("open")),
                actions: [RuleAction(enabled: true, action: FireEvent(event_type: "{event}", payload: {{}}))])"#
            ))
            .unwrap()
        };
        let a = "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c60";
        let (engine, _dir) = an_engine(&[]).await;
        let mut rx = engine.pub_bus.subscribe();
        let fired = |rx: &mut tokio::sync::broadcast::Receiver<Event>| {
            let mut names = Vec::new();
            while let Ok(e) = rx.try_recv() {
                if let Event::Custom { event_type, .. } = e {
                    if event_type.starts_with("ev_") {
                        names.push(event_type);
                    }
                }
            }
            names
        };
        let open = |n: i64| dsc_event("door", "open", json!(n), json!(n + 1));
        let settle = || tokio::time::sleep(Duration::from_millis(100));

        engine.handle_event(&open(0)).await.unwrap();
        settle().await;
        assert!(fired(&mut rx).is_empty());

        engine.rules.write().await.push(rule(a, "door", "ev_first"));
        engine.handle_event(&open(1)).await.unwrap();
        settle().await;
        assert_eq!(fired(&mut rx), ["ev_first"]);

        // Moved to another device: the door no longer starts it.
        *engine.rules.write().await = vec![rule(a, "window", "ev_first")];
        engine.handle_event(&open(2)).await.unwrap();
        settle().await;
        assert!(fired(&mut rx).is_empty());

        // Switched off where it stands.
        engine.rules.write().await[0] = rule(a, "door", "ev_second");
        engine.rules.write().await[0].enabled = false;
        engine.handle_event(&open(3)).await.unwrap();
        settle().await;
        assert!(fired(&mut rx).is_empty());

        engine.rules.write().await[0].enabled = true;
        engine.handle_event(&open(4)).await.unwrap();
        settle().await;
        assert_eq!(fired(&mut rx), ["ev_second"]);
    }

    /// How dispatch scales with the house: `cargo test -p hc-core --release
    /// --lib -- --ignored --nocapture automation_scaling`. For each size it
    /// reports the time to take in a report no rule wants, and the time from
    /// a report to its rule's action (a `FireEvent`) arriving on the bus.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn automation_scaling() {
        for (devices, rules, script) in [
            (230, 10, false),
            (1000, 500, false),
            (2000, 2000, false),
            (5000, 5000, false),
            (2000, 2000, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let state = StateStore::open(
                dir.path().join("state.redb").to_str().unwrap(),
                dir.path().join("history.db").to_str().unwrap(),
            )
            .await
            .unwrap();
            let rule_list: Vec<Rule> = (0..rules)
                .map(|i| {
                    let other = (i + 1) % devices;
                    let cond = if script {
                        format!(r#"ScriptExpression(script: "device_state(\"dev{other}\").on == true")"#)
                    } else {
                        format!(r#"DeviceState(device_id: "dev{other}", attribute: "on", op: Eq, value: true)"#)
                    };
                    ron::from_str(&format!(
                        r#"Rule(id: "{}", name: "r{i}", enabled: true, priority: 0,
                        trigger: DeviceStateChanged(device_id: "dev{i}", attribute: Some("motion"), to: Some(true)),
                        conditions: [{cond}],
                        actions: [RuleAction(enabled: true, action: FireEvent(event_type: "done{i}", payload: {{}}))])"#,
                        Uuid::new_v4()
                    ))
                    .unwrap()
                })
                .collect();
            let engine = RuleEngine::new(
                crate::EventBus::new(8192),
                crate::EventBus::new(8192),
                rule_list,
                state,
                None,
                None,
            );
            let full = |motion: bool, temp: f64| -> HashMap<String, JsonValue> {
                let mut m: HashMap<String, JsonValue> = (0..10)
                    .map(|k| (format!("attr_{k}"), json!(format!("value number {k}"))))
                    .collect();
                m.insert("on".into(), json!(true));
                m.insert("motion".into(), json!(motion));
                m.insert("temp".into(), json!(temp));
                m
            };
            let report =
                |id: String,
                 previous: HashMap<String, JsonValue>,
                 current: HashMap<String, JsonValue>| Event::DeviceStateChanged {
                    timestamp: Utc::now(),
                    device_id: id,
                    device_name: None,
                    previous,
                    current,
                    changed: vec![],
                    change: DeviceChange::unknown(),
                };
            for d in 0..devices {
                engine
                    .handle_event(&report(
                        format!("dev{d}"),
                        HashMap::new(),
                        full(false, 20.0),
                    ))
                    .await
                    .unwrap();
            }

            // Reports no rule wants: a temperature change.
            let n = 5000;
            let t = Instant::now();
            for k in 0..n {
                let d = k % devices;
                engine
                    .handle_event(&report(
                        format!("dev{d}"),
                        full(false, 20.0 + k as f64),
                        full(false, 21.0 + k as f64),
                    ))
                    .await
                    .unwrap();
            }
            let unwanted_us = t.elapsed().as_secs_f64() * 1e6 / n as f64;

            // Reports that start a rule: time to its action.
            let mut rx = engine.pub_bus.subscribe();
            let mut lat = Vec::new();
            let mut disp = Vec::new();
            for k in 0..200 {
                let d = (k * 7) % rules;
                let want = format!("done{d}");
                let t = Instant::now();
                engine
                    .handle_event(&report(
                        format!("dev{d}"),
                        full(false, 20.0),
                        full(true, 20.0),
                    ))
                    .await
                    .unwrap();
                disp.push(t.elapsed().as_secs_f64() * 1e6);
                loop {
                    match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                        Ok(Ok(Event::Custom { event_type, .. })) if event_type == want => break,
                        Ok(_) => continue,
                        Err(_) => panic!("no action for {want}"),
                    }
                }
                lat.push(t.elapsed().as_secs_f64() * 1e6);
                engine
                    .handle_event(&report(
                        format!("dev{d}"),
                        full(true, 20.0),
                        full(false, 20.0),
                    ))
                    .await
                    .unwrap();
            }
            lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
            disp.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "devices {devices:5} rules {rules:5} script {script:5}: unwanted report {unwanted_us:8.1} us; report -> action p50 {:8.1} us p99 {:8.1} us; dispatch p50 {:8.1} us",
                lat[lat.len() / 2],
                lat[lat.len() * 99 / 100],
                disp[disp.len() / 2]
            );
        }
    }

    /// A removed device stayed in what rules read: a check on a mode
    /// deleted while on went on passing, and a script's `device_state`
    /// saw it, until core restarted.
    #[tokio::test]
    async fn a_removed_device_is_gone_from_what_rules_read() {
        let (engine, _dir) = an_engine(&[]).await;
        engine
            .handle_event(&dsc_event(
                "core.mode_guest",
                "on",
                json!(false),
                json!(true),
            ))
            .await
            .unwrap();
        assert!(engine.device_cache.get("core.mode_guest").is_some());
        engine
            .handle_event(&Event::DeviceRemoved {
                timestamp: Utc::now(),
                device_id: "core.mode_guest".into(),
                removed: None,
            })
            .await
            .unwrap();
        assert!(engine.device_cache.get("core.mode_guest").is_none());
        assert!(!engine.snapshot_from_cache().contains_key("core.mode_guest"));
        assert!(engine.attr_changed_at.get("core.mode_guest").is_none());
    }

    /// When the engine fell behind and events were skipped, a device whose
    /// change was among them kept its old state in what conditions read
    /// until it next reported. The states are read from the store again.
    #[tokio::test]
    async fn after_skipped_events_conditions_go_by_the_stored_device_states() {
        let (engine, _dir) = an_engine(&[]).await;
        let mut door = hc_types::device::DeviceState::new("test.door", "Door", "plugin.test");
        door.attributes.insert("open".into(), json!(true));
        engine.state.upsert_device(&door).await.unwrap();
        let gone = hc_types::device::DeviceState::new("test.gone", "Gone", "plugin.test");
        engine.state.upsert_device(&gone).await.unwrap();
        engine.load_device_cache().await.unwrap();
        let open = |engine: &RuleEngine| {
            engine
                .device_cache
                .get("test.door")
                .and_then(|a| a.get("open").cloned())
        };
        assert_eq!(open(&engine), Some(json!(true)));

        // The door closes and a device is removed; the engine misses both.
        door.attributes.insert("open".into(), json!(false));
        engine.state.upsert_device(&door).await.unwrap();
        engine.state.delete_device("test.gone").await.unwrap();
        assert_eq!(open(&engine), Some(json!(true)));

        // More events than the bus holds before the engine reads any.
        let bus = engine.pub_bus.clone();
        let task = tokio::spawn(engine.clone().run(tokio::sync::watch::channel(false).1));
        tokio::time::sleep(Duration::from_millis(100)).await;
        for i in 0..200 {
            let _ = bus.publish(Event::Custom {
                timestamp: Utc::now(),
                event_type: "noise".into(),
                payload: json!({ "n": i }),
            });
        }
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        while open(&engine) != Some(json!(false)) && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(open(&engine), Some(json!(false)));
        assert!(engine.device_cache.get("test.gone").is_none());
        task.abort();
    }

    /// A helper made while core ran was "not found" by every condition on it
    /// until its first change: creating it raised `DeviceAdded`, which the
    /// engine ignored.
    #[tokio::test]
    async fn a_device_added_is_in_what_rules_read_at_once() {
        let (engine, _dir) = an_engine(&[]).await;
        let mut dev = hc_types::device::DeviceState::new(
            "core.switch_tv_lights_override",
            "TV lights override",
            "core.glue",
        );
        dev.attributes.insert("on".into(), json!(false));
        engine
            .handle_event(&Event::DeviceAdded {
                timestamp: Utc::now(),
                device: Box::new(dev.clone()),
            })
            .await
            .unwrap();
        let on = engine
            .device_cache
            .get("core.switch_tv_lights_override")
            .and_then(|a| a.get("on").cloned());
        assert_eq!(on, Some(json!(false)));
        assert!(engine
            .attr_changed_at
            .get("core.switch_tv_lights_override")
            .is_some());

        // A state report that arrived first is newer: the add does not undo it.
        engine
            .handle_event(&dsc_event(
                "core.switch_kept",
                "on",
                json!(false),
                json!(true),
            ))
            .await
            .unwrap();
        let mut late = dev;
        late.device_id = "core.switch_kept".into();
        engine
            .handle_event(&Event::DeviceAdded {
                timestamp: Utc::now(),
                device: Box::new(late),
            })
            .await
            .unwrap();
        let on = engine
            .device_cache
            .get("core.switch_kept")
            .and_then(|a| a.get("on").cloned());
        assert_eq!(on, Some(json!(true)));
    }
}
