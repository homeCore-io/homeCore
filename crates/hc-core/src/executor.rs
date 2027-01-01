//! Action executor — runs rule actions sequentially or concurrently.
//!
//! # ExecutorContext
//!
//! All shared state (publish handle, delay registry, pause state, variables,
//! trigger context, etc.) is bundled into `Arc<ExecutorContext>`.  This avoids
//! a growing parameter list as new features are added and lets parallel
//! branches share the same state safely.
//!
//! # Cancellable Delays
//!
//! When `Delay { cancelable: true, cancel_key }` fires, an `Arc<Notify>` is
//! registered in `ctx.delay_registry` under `"{rule_id}/{key}#{uuid}"` (one entry per waiting delay).  A subsequent
//! `CancelDelays` or `CancelRuleTimers` action notifies the handle so the
//! `tokio::select!` inside the delay wakes early.  The entry is removed
//! regardless of how the delay exits.
//!
//! # ExitRule propagation
//!
//! `Action::ExitRule` sets `ctx.exit_flag`.  Every iteration of
//! `execute_actions_inner` checks the flag before dispatching the next action.
//! This propagates through all nested loops and recursive calls.

use crate::live_devices::LiveDevices;
use anyhow::{anyhow, Result};
use chrono::Utc;
use dashmap::DashMap;
use hc_mqtt_client::PublishHandle;
use hc_notify::NotificationService;
use hc_scripting::{DeviceSnapshot, EffectsBuf, ScriptRuntime, ScriptSideEffect};
use hc_state::StateStore;
use hc_types::device::{with_command_change_metadata, DeviceChange};
use hc_types::event::Event;
use hc_types::rule::{
    Action, Condition, IfCheck, LogLevel, RuleAction, TriggerContext, VariableOp,
};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Action trace types
// ---------------------------------------------------------------------------

/// Outcome of a single action execution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum ActionOutcome {
    Ok,
    /// Done, but what it sent may not arrive: it went to a device whose
    /// plugin is failing. `message` says which and why.
    Warning {
        message: String,
    },
    Error {
        message: String,
    },
    /// Action was present but disabled via `enabled = false`.
    Skipped,
}

/// Trace record for one top-level action within a rule firing.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ActionTrace {
    /// Zero-based index in the top-level action list.
    pub index: usize,
    /// Action variant name (e.g. "SetDeviceState", "Delay").
    pub action_type: String,
    /// Human-readable description of what the action targeted or contained.
    pub description: String,
    pub outcome: ActionOutcome,
    /// Elapsed milliseconds for this action (including any nested work).
    pub duration_ms: u64,
    /// How the commands this step sent settled (see
    /// [`crate::command_confirm`]): `pending` until they have, for up to
    /// 30 s after the run (5 s unless their plugin is busy). Absent when it sent no tracked command. Added in core
    /// 0.1.133.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<crate::command_confirm::StepConfirmation>,
}

impl ActionTrace {
    /// Put how this step's commands settled into its outcome: a failure is
    /// an error carrying the plugin's words, a command with no response a
    /// warning saying "<device> didn't report back within N s". What the
    /// step already said is kept, first.
    pub fn settle(&mut self, s: &crate::command_confirm::StepSettled) {
        self.confirmation = Some(s.confirmation);
        let mut added = s.failed.clone();
        added.extend(s.unconfirmed.iter().cloned());
        if added.is_empty() {
            return;
        }
        let added = added.join("; ");
        let (before, error) = match &self.outcome {
            ActionOutcome::Ok => (None, false),
            ActionOutcome::Warning { message } => (Some(message.clone()), false),
            ActionOutcome::Error { message } => (Some(message.clone()), true),
            ActionOutcome::Skipped => return,
        };
        let message = match before {
            Some(b) => format!("{b}; {added}"),
            None => added,
        };
        self.outcome = if error || !s.failed.is_empty() {
            ActionOutcome::Error { message }
        } else {
            ActionOutcome::Warning { message }
        };
    }
}

use crate::EventBus;

/// Boxed future alias used for mutually-recursive async functions.
/// `run_single_action` and `execute_actions_inner` call each other, so their
/// return types must be concrete (boxed) rather than opaque `impl Future` to
/// allow the compiler to verify `Send` bounds without infinite type expansion.
type BoxFut = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>>;

async fn device_log_name(state: Option<&StateStore>, device_id: &str) -> String {
    let Some(store) = state else {
        return device_id.to_string();
    };

    match store.get_device_shared(device_id) {
        Some(device) => device
            .canonical_name
            .clone()
            .or_else(|| (!device.name.is_empty()).then(|| device.name.clone()))
            .unwrap_or_else(|| device_id.to_string()),
        None => device_id.to_string(),
    }
}

fn rule_change(ctx: &ExecutorContext, source: &str) -> DeviceChange {
    DeviceChange::homecore(source.to_string())
        .with_actor(Some(ctx.rule_id.to_string()), Some(ctx.rule_name.clone()))
        .with_correlation_id(ctx.correlation_id.clone())
}

/// The alert an alert step acts on: the one it names, else the one a
/// `ForEachAlert` is on, else the one that started the rule — as it is now
/// if still active, else as it was.
fn the_alert(ctx: &ExecutorContext, id: Option<&str>) -> Option<hc_types::alert::Alert> {
    let live = |id: &str| ctx.alerts.as_ref().and_then(|a| a.get(id));
    if let Some(id) = id {
        return live(id);
    }
    if let Some(a) = ctx.current_alert.lock().unwrap().clone() {
        return live(&a.id).or(Some(a));
    }
    let started: hc_types::alert::Alert = ctx
        .trigger_ctx
        .extra
        .as_ref()
        .and_then(|e| e.get("alert"))
        .and_then(|a| serde_json::from_value(a.clone()).ok())?;
    live(&started.id).or(Some(started))
}

/// Save an ignore an alert step made, and have the alerts worked out again.
async fn save_ignore(ctx: &ExecutorContext, ignore: hc_types::alert::AlertIgnore) -> Result<()> {
    let Some(store) = &ctx.state else {
        warn!(rule = %ctx.rule_name, "Rule '{}' could not save its alert ignore: homeCore has no state store in this context, so nothing was saved and the alerts stay as they were", ctx.rule_name);
        return Ok(());
    };
    store.upsert_alert_ignore(ignore).await?;
    if let Some(a) = &ctx.alerts {
        a.rules_changed();
    }
    Ok(())
}

/// `{alert.message}` and the rest, filled in from the alert the rule is
/// acting on. Text with none is returned as it came; with no alert, the
/// placeholders are left as written.
async fn fill_alert(text: &str, ctx: &ExecutorContext) -> String {
    if !text.contains("{alert.") {
        return text.to_string();
    }
    let Some(a) = the_alert(ctx, None) else {
        return text.to_string();
    };
    // The name a person knows it by — not the log's canonical slug.
    let device = match &ctx.state {
        Some(store) => match store.get_device(&a.device_id).await {
            Ok(Some(d)) => d.effective_name().to_string(),
            _ => a.device_id.clone(),
        },
        None => a.device_id.clone(),
    };
    let sev = serde_json::to_value(a.severity)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    let local = a.raised_at.with_timezone(&hc_time::configured_tz());
    [
        ("{alert.message}", a.message.clone()),
        ("{alert.reason}", a.reason.clone()),
        ("{alert.device}", device),
        ("{alert.device_id}", a.device_id.clone()),
        (
            "{alert.kind}",
            a.topic.clone().unwrap_or_else(|| a.kind.as_str().into()),
        ),
        ("{alert.key}", a.key.clone().unwrap_or_default()),
        ("{alert.severity}", sev),
        ("{alert.raised_at}", local.format("%H:%M").to_string()),
        ("{alert.id}", a.id.clone()),
    ]
    .iter()
    .fold(text.to_string(), |t, (k, v)| t.replace(k, v))
}

/// How long a Notify step waits for a fresh picture before sending the newest it has.
const FRESH_PICTURE_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

/// A device's newest picture, asked for fresh: `take_snapshot`, then its
/// `snapshot` attribute naming a new file, fetched from its plugin. The
/// newest it already had if a fresh one doesn't come in time; `None` (the
/// words go alone) if it has none or it can't be fetched.
async fn fresh_picture(ctx: &ExecutorContext, device_id: &str) -> Option<hc_notify::Picture> {
    let files = ctx.plugin_files.get()?.clone();
    let snapshot = |ctx: &ExecutorContext| {
        ctx.device_cache.get(device_id).and_then(|a| {
            a.get("snapshot")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
    };
    let before = snapshot(ctx);
    if let Err(e) = publish_device_command(
        ctx,
        device_id,
        serde_json::json!({ "action": "take_snapshot" }),
        rule_change(ctx, "rule"),
    )
    .await
    {
        warn!(device_id, error = %e, "Notify step could not ask {device_id} for a fresh picture ({e}); homeCore waits briefly and sends its newest picture, or the words alone if it has none");
    }
    let started = std::time::Instant::now();
    let mut path = before.clone();
    while started.elapsed() < FRESH_PICTURE_WAIT {
        let now = snapshot(ctx);
        if now.is_some() && now != before {
            path = now;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let path = path?;
    let mime = crate::pictures::mime_of(&path)?;
    match files.fetch(device_id, &path).await {
        Ok(bytes) => Some(hc_notify::Picture {
            bytes,
            mime: mime.to_string(),
            name: path.rsplit('/').next().unwrap_or("picture").to_string(),
        }),
        Err(e) => {
            warn!(device_id, error = %e, "Notify step could not fetch picture {path} from the plugin of {device_id} ({e}); the notification is sent without a picture");
            None
        }
    }
}

async fn publish_device_command(
    ctx: &ExecutorContext,
    device_id: &str,
    payload: JsonValue,
    change: DeviceChange,
) -> Result<()> {
    // A broker that is away fails the step now, before the command is held
    // for confirmation: not sent whenever the broker comes back.
    // Boxed, as `publish_command` is: this runs inside the recursive step
    // future, where every byte counts against a deep rule chain's stack.
    if let Some(ph) = &ctx.publish {
        // A device being deleted takes no command (one atomic load when no
        // delete is under way): the step fails with that as its reason,
        // before the command is held for a confirmation that cannot come.
        if ph.leaving(device_id) {
            return Err(hc_mqtt_client::DeviceLeaving(device_id.to_string()).into());
        }
        Box::pin(ph.wait_connected()).await?;
    }
    // Stamped first: the held command keeps the id the plugin answers with.
    let stamped = with_command_change_metadata(payload.clone(), &change);
    // Held for confirmation before it goes, so a quick echo isn't missed —
    // the command as the step wrote it, against the device's state now.
    if let Some(commands) = ctx.alerts.as_ref().map(|a| a.commands()) {
        let device = match &ctx.state {
            Some(store) => store.get_device(device_id).await.ok().flatten(),
            None => None,
        };
        if let Some(device) = device {
            let device_name = Some(device.effective_name().to_string());
            let sent = crate::command_confirm::Sent {
                device_id: device_id.to_string(),
                device_name: device_name.clone(),
                plugin_id: device.plugin_id.clone(),
                command: payload.clone(),
                source: change.source.clone().unwrap_or_else(|| "rule".into()),
                source_id: change
                    .actor_id
                    .clone()
                    .or_else(|| Some(ctx.rule_id.to_string())),
                correlation_id: change
                    .correlation_id
                    .clone()
                    .or_else(|| ctx.correlation_id.clone()),
                command_id: hc_types::device::command_id(&stamped).map(str::to_string),
            };
            if let Some(rx) = commands.track(sent, Some(&device.attributes)) {
                ctx.confirm.sent(crate::command_confirm::Tracked {
                    device_id: device_id.to_string(),
                    device_name,
                    rx,
                });
            }
        }
    }
    let payload = stamped;
    match &ctx.publish {
        Some(ph) => {
            ph.publish_command(device_id, serde_json::to_vec(&payload)?)
                .await?
        }
        None => warn!(
            device_id,
            "Rule '{}' command to {device_id} was dropped: homeCore has no MQTT publish connection in this context, so the device was not told",
            ctx.rule_name
        ),
    }
    if let Some(why) = unwell_plugin(ctx, device_id).await {
        warn!(device_id, why = %why, "Rule '{}' command to {device_id} was {why}; the device may not change until its plugin recovers", ctx.rule_name);
        warn_step(ctx, why);
    }

    // Emit DeviceCommandSent event for troubleshooting visibility.
    if let Some(ref bus) = ctx.event_bus {
        let _ = bus.publish(Event::DeviceCommandSent {
            timestamp: chrono::Utc::now(),
            device_id: device_id.to_string(),
            device_name: None,
            command: payload,
            source: "rule".to_string(),
            source_id: Some(ctx.rule_id.to_string()),
            correlation_id: ctx.correlation_id.clone(),
        });
    }

    Ok(())
}

/// Mark the step running now with a warning (once per message): it ran,
/// but not as asked.
fn warn_step(ctx: &ExecutorContext, why: String) {
    let mut w = ctx.warnings.lock().unwrap();
    if !w.contains(&why) {
        w.push(why);
    }
}

/// The commands a scene's entry for one device stands for: each item of
/// `{"actions": [...]}`, in order, else the entry itself.
pub fn scene_commands(desired: &JsonValue) -> Vec<&JsonValue> {
    desired
        .get("actions")
        .and_then(JsonValue::as_array)
        .map(|arr| arr.iter().collect())
        .unwrap_or_else(|| vec![desired])
}

/// Why a command to `device_id` may not arrive: its plugin is failing (see
/// [`crate::plugin_health`]). `None` when it is well, or can't be told.
async fn unwell_plugin(ctx: &ExecutorContext, device_id: &str) -> Option<String> {
    let alerts = ctx.alerts.as_ref()?;
    let device = ctx.state.as_ref()?.get_device(device_id).await.ok()??;
    let health = alerts.plugin_health(&device.plugin_id);
    let problem = health.failing()?;
    Some(format!(
        "sent, but {} can't act on it: {}",
        crate::alerts::plugin_name(&device.plugin_id),
        problem.message
    ))
}

/// Shared HTTP client — initialised once, reused for every `CallService` action.
static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(concat!("homeCore/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("Failed to build shared HTTP client")
    })
}

/// Maximum recursive depth for `RunRuleActions` calls.
const MAX_CALL_DEPTH: u32 = 10;

// ---------------------------------------------------------------------------
// ExecutorContext
// ---------------------------------------------------------------------------

/// Per-rule device state capture store. Key `(rule_id, capture_key)` →
/// snapshot of device attributes. Aliased to keep struct fields under
/// clippy's `type_complexity` threshold.
pub type CaptureStore = Arc<DashMap<(Uuid, String), HashMap<String, HashMap<String, JsonValue>>>>;

/// Decides any check, as the rule engine does for a rule's own conditions.
pub type Judge = Arc<
    dyn Fn(
            Condition,
            DeviceSnapshot,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send>>
        + Send
        + Sync,
>;

/// Shared state threaded through every action handler in a single rule firing.
///
/// Create one per rule firing, wrap in `Arc`, then pass to `execute_actions`.
/// All fields are either immutable or wrapped in concurrent containers so
/// `Parallel` branches sharing the same context are safe.
pub struct ExecutorContext {
    pub publish: Option<PublishHandle>,
    pub notify: Option<Arc<NotificationService>>,
    /// Where a Notify step's picture is fetched from (`crate::pictures`).
    pub plugin_files: crate::pictures::PluginFilesSlot,
    pub event_bus: Option<EventBus>,
    /// Live device attribute cache — used by `WaitForExpression` for fresh reads
    /// and by `RunRuleActions` to build a current snapshot for the called rule.
    pub device_cache: Arc<LiveDevices>,
    /// Registry of active cancellable delays.
    /// Key format: `"{rule_id}/{cancel_key}#{uuid}"`, or `"{rule_id}/auto_{uuid}"`.
    pub delay_registry: Arc<DashMap<String, Arc<tokio::sync::Notify>>>,
    /// Pause state per rule (`true` = paused).
    pub pause_state: Arc<DashMap<Uuid, bool>>,
    /// Rule-local variable store.  Key: `(rule_id, variable_name)`.
    pub rule_vars: Arc<DashMap<(Uuid, String), JsonValue>>,
    /// Private boolean store.  Key: `(rule_id, boolean_name)`.
    pub priv_bools: Arc<DashMap<(Uuid, String), bool>>,
    /// Live rule set — used by `RunRuleActions` to locate target rules.
    pub rules_handle: Arc<crate::RuleSet>,
    /// Context extracted from the triggering event.
    pub trigger_ctx: TriggerContext,
    /// ID of the rule currently executing.
    pub rule_id: Uuid,
    pub rule_name: String,
    /// When `true`, each action is logged at `info` level.
    pub log_actions: bool,
    /// Set to `true` by `Action::ExitRule` to stop further action execution.
    pub exit_flag: Arc<AtomicBool>,
    /// Per-rule device state capture store.  Key: `(rule_id, capture_key)`.
    /// Shared across all firings of the same rule so that Capture in one
    /// firing can be Restored in a later firing.
    pub capture_store: CaptureStore,
    /// Cross-rule hub variable store.
    pub hub_vars: Arc<DashMap<String, JsonValue>>,
    /// State store — used by `ActivateScenePerMode` to look up scene contents.
    pub state: Option<StateStore>,
    /// When `Some`, each top-level action appends an `ActionTrace` after it
    /// completes.  `None` disables tracing (e.g. for `RunRuleActions` calls).
    pub trace: Option<Arc<Mutex<Vec<ActionTrace>>>>,
    /// Per-firing correlation ID threaded through device commands and events.
    pub correlation_id: Option<String>,
    /// The engine's judge, so an if/otherwise can ask anything a rule's own
    /// conditions can. `None` (tests) asks only devices, modes and the clock.
    pub judge: Option<Judge>,
    /// The active alerts, for the alert steps.
    pub alerts: Option<crate::alerts::AlertsHandle>,
    /// The alert a `ForEachAlert` is on, while it runs its steps. An alert
    /// step that names no alert acts on this one, else on the alert that
    /// started the rule.
    pub current_alert: Arc<Mutex<Option<hc_types::alert::Alert>>>,
    /// What the step running now sent that may not arrive: a command to a
    /// device whose plugin is failing. Taken when the step's trace is written.
    pub warnings: Arc<Mutex<Vec<String>>>,
    /// The commands this run sent, to settle after it: see
    /// [`crate::command_confirm`]. Shared with called rules, like `warnings`.
    pub confirm: crate::command_confirm::RunConfirm,
}

impl ExecutorContext {
    /// Minimal context for unit tests.
    #[cfg(test)]
    pub fn for_test() -> Arc<Self> {
        Arc::new(Self {
            publish: None,
            notify: None,
            plugin_files: Default::default(),
            event_bus: None,
            device_cache: Arc::new(LiveDevices::new()),
            delay_registry: Arc::new(DashMap::new()),
            pause_state: Arc::new(DashMap::new()),
            rule_vars: Arc::new(DashMap::new()),
            priv_bools: Arc::new(DashMap::new()),
            capture_store: Arc::new(DashMap::new()),
            hub_vars: Arc::new(DashMap::new()),
            state: None,
            rules_handle: Arc::new(crate::RuleSet::new(vec![])),
            trigger_ctx: TriggerContext::default(),
            rule_id: Uuid::nil(),
            rule_name: "test".into(),
            log_actions: false,
            exit_flag: Arc::new(AtomicBool::new(false)),
            trace: None,
            correlation_id: None,
            judge: None,
            alerts: None,
            current_alert: Default::default(),
            warnings: Default::default(),
            confirm: Default::default(),
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Promote an f64 to the most compact JSON number type.
fn to_json_number(f: f64) -> JsonValue {
    if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        JsonValue::Number((f as i64).into())
    } else {
        serde_json::Number::from_f64(f)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null)
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Execute a list of rule actions against the provided context and device snapshot.
///
/// `snapshot` is the devices as they were when the rule fired, read by Rhai
/// scripts and if/otherwise questions. Steps that follow one another without
/// waiting all read the same view. After a step that waits (a delay, a wait
/// for an event, an expression or an alert, or steps holding one) the view
/// is taken again from `ctx.device_cache`, the devices as they are now: what
/// a rule asks after waiting, it asks about the house after the wait.
/// `WaitForExpression`, `RunRuleActions` and the repeat loops read
/// `ctx.device_cache` themselves.
///
/// Actions with `enabled = false` are skipped and recorded as `Skipped` in the
/// action trace.
pub async fn execute_actions(
    actions: Vec<RuleAction>,
    ctx: Arc<ExecutorContext>,
    snapshot: DeviceSnapshot,
) -> Result<()> {
    execute_actions_at(actions, ctx, snapshot, 0).await
}

/// [`execute_actions`] at a `RunRuleActions` depth, so rules that run each
/// other stop at [`MAX_CALL_DEPTH`] instead of recursing without end.
/// Aborts a spawned task when dropped, so a task standing in for an inline
/// call is cancelled with its caller.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Whether the step waits, or holds steps that may: after it, time has
/// passed and the devices are read again.
fn may_wait(action: &Action) -> bool {
    let any = |actions: &[Action]| actions.iter().any(may_wait);
    match action {
        Action::Delay { .. }
        | Action::DelayPerMode { .. }
        | Action::WaitForEvent { .. }
        | Action::WaitForExpression { .. }
        | Action::WaitAlertCleared { .. }
        // Another rule's steps: not known here.
        | Action::RunRuleActions { .. } => true,
        Action::RepeatUntil {
            actions,
            interval_ms,
            ..
        }
        | Action::RepeatWhile {
            actions,
            interval_ms,
            ..
        }
        | Action::RepeatCount {
            actions,
            interval_ms,
            ..
        } => interval_ms.is_some_and(|ms| ms > 0) || any(actions),
        Action::Parallel { actions } | Action::ForEachAlert { actions, .. } => any(actions),
        Action::Conditional {
            then_actions,
            else_if,
            else_actions,
            ..
        } => any(then_actions) || any(else_actions) || else_if.iter().any(|b| any(&b.actions)),
        _ => false,
    }
}

async fn execute_actions_at(
    actions: Vec<RuleAction>,
    ctx: Arc<ExecutorContext>,
    mut snapshot: DeviceSnapshot,
    call_depth: u32,
) -> Result<()> {
    let total = actions.len();
    for (idx, ra) in actions.into_iter().enumerate() {
        if ctx.exit_flag.load(Ordering::SeqCst) {
            debug!(rule = %ctx.rule_name, "execute_actions: ExitRule — stopping");
            break;
        }
        if !ra.enabled {
            if let Some(ref trace_buf) = ctx.trace {
                let action_type = action_type_name(&ra.action).to_string();
                let description = action_description(Arc::clone(&ctx), &ra.action).await;
                trace_buf.lock().unwrap().push(ActionTrace {
                    index: idx,
                    action_type,
                    description,
                    outcome: ActionOutcome::Skipped,
                    duration_ms: 0,
                    confirmation: None,
                });
            }
            if ctx.log_actions {
                info!(
                    rule  = %ctx.rule_name,
                    label = %format!("action[{}/{}]", idx + 1, total),
                    "Rule '{}' skipped action {} of {} because that step is disabled",
                    ctx.rule_name, idx + 1, total
                );
            }
            continue;
        }
        let waited = may_wait(&ra.action);
        execute_one(
            ra.action,
            idx,
            total,
            Arc::clone(&ctx),
            snapshot.clone(),
            call_depth,
        )
        .await?;
        // The steps after a wait used to read the devices as they were when
        // the rule fired: "wait 10 minutes, then if the door is still open"
        // asked about the door of ten minutes before, and always said yes.
        if waited {
            snapshot = ctx.device_cache.snapshot();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal execution engine
// ---------------------------------------------------------------------------

/// What a `track_event_value` step sends: the value that started the rule,
/// put where the step says. A step of one setting (`{"on": true}`) sends that
/// setting with the event's value (`{"on": false}`), so one device can follow
/// another even under another name. Otherwise the reading under its own name;
/// a whole object (a webhook's body) as it came. No value: the step as written.
fn mirrored(state: &JsonValue, trigger: &TriggerContext) -> JsonValue {
    let Some(value) = trigger.value.clone() else {
        return state.clone();
    };
    if value.is_object() {
        return value;
    }
    match state.as_object() {
        Some(m) if m.len() == 1 => {
            let key = m.keys().next().cloned().unwrap_or_default();
            serde_json::json!({ key: value })
        }
        _ => match &trigger.attribute {
            Some(a) => serde_json::json!({ a.clone(): value }),
            None => state.clone(),
        },
    }
}

/// Whether an if/otherwise's question is answered yes, against the devices
/// as they were when the rule fired, or after the rule's last wait.
async fn if_passes(
    check: &IfCheck,
    snapshot: &DeviceSnapshot,
    judge: Option<&Judge>,
) -> Result<bool> {
    match check {
        IfCheck::Script(script) => {
            let snap = snapshot.clone();
            let script = script.clone();
            tokio::task::spawn_blocking(move || {
                ScriptRuntime::new_with_devices(snap).eval_condition(&script)
            })
            .await?
        }
        IfCheck::Check(cond) => match judge {
            Some(judge) => judge((**cond).clone(), snapshot.clone()).await,
            None => check_passes(cond, snapshot),
        },
    }
}

/// A structured check inside if/otherwise (E3). The kinds that need only the
/// devices and the clock; the rest belong in a rule's own conditions.
fn check_passes(cond: &Condition, snapshot: &DeviceSnapshot) -> Result<bool> {
    Ok(match cond {
        Condition::DeviceState {
            device_id,
            attribute,
            op,
            value,
        } => snapshot
            .get(device_id)
            .and_then(|attrs| attrs.get(attribute))
            .is_some_and(|actual| crate::engine::compare(actual, op, value)),
        Condition::ModeIs { mode_id, on } => {
            let actual = snapshot
                .get(mode_id)
                .and_then(|attrs| attrs.get("on"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            actual == *on
        }
        Condition::TimeWindow { start, end } => {
            let now = hc_time::now_local().time();
            if start <= end {
                now >= *start && now <= *end
            } else {
                now >= *start || now <= *end
            }
        }
        Condition::ScriptExpression { script } => {
            ScriptRuntime::new_with_devices(snapshot.clone()).eval_condition(script)?
        }
        Condition::And { conditions } => {
            for c in conditions {
                if !check_passes(c, snapshot)? {
                    return Ok(false);
                }
            }
            true
        }
        Condition::Or { conditions } => {
            for c in conditions {
                if check_passes(c, snapshot)? {
                    return Ok(true);
                }
            }
            false
        }
        Condition::Xor { conditions } => {
            let mut yes = 0;
            for c in conditions {
                if check_passes(c, snapshot)? {
                    yes += 1;
                }
            }
            yes == 1
        }
        Condition::Not { condition } => !check_passes(condition, snapshot)?,
        other => {
            return Err(anyhow!(
                "an if/otherwise can't ask {} — use a rule condition for that",
                serde_json::to_value(other)
                    .ok()
                    .and_then(|v| v.as_object().and_then(|o| o.keys().next().cloned()))
                    .unwrap_or_else(|| "this".into())
            ))
        }
    })
}

fn execute_actions_inner(
    actions: Vec<Action>,
    ctx: Arc<ExecutorContext>,
    mut snapshot: DeviceSnapshot,
    call_depth: u32,
) -> BoxFut {
    Box::pin(async move {
        let total = actions.len();
        for (idx, action) in actions.into_iter().enumerate() {
            if ctx.exit_flag.load(Ordering::SeqCst) {
                debug!(rule = %ctx.rule_name, "execute_actions: ExitRule — stopping");
                break;
            }
            let waited = may_wait(&action);
            execute_one(
                action,
                idx,
                total,
                Arc::clone(&ctx),
                snapshot.clone(),
                call_depth,
            )
            .await?;
            // As in `execute_actions_at`: after a wait, the devices as
            // they are now.
            if waited {
                snapshot = ctx.device_cache.snapshot();
            }
        }
        Ok(())
    })
}

async fn execute_one(
    action: Action,
    idx: usize,
    total: usize,
    ctx: Arc<ExecutorContext>,
    snapshot: DeviceSnapshot,
    call_depth: u32,
) -> Result<()> {
    let label = format!("action[{}/{}]", idx + 1, total);
    let action_type = action_type_name(&action).to_string();
    let description = action_description(Arc::clone(&ctx), &action).await;
    let is_comment = matches!(action, Action::Comment { .. });
    let trace_start = Instant::now();

    if ctx.log_actions && !is_comment {
        info!(rule = %ctx.rule_name, label, action = %action_type, "Rule '{}' running {label}: {action_type} ({description})", ctx.rule_name);
    }

    // Run action in an inner async block so `?` propagates to `result` rather
    // than returning early from `execute_one` before we can record the trace.
    let result: Result<()> = async {
        match action {
            Action::Parallel { actions } => {
                let count = actions.len();
                debug!(
                    label,
                    parallel_count = count,
                    "action: Parallel — spawning {} concurrent actions",
                    count
                );
                let handles: Vec<_> = actions
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let c = Arc::clone(&ctx);
                        let snap = snapshot.clone();
                        debug!(
                            "action: Parallel[{}/{}] — {}",
                            i + 1,
                            count,
                            action_type_name(&a)
                        );
                        tokio::spawn(run_single_action(a, c, snap, call_depth))
                    })
                    .collect();
                for h in handles {
                    h.await??;
                }
                debug!(label, "action: Parallel — all done");
            }
            other => run_single_action(other, Arc::clone(&ctx), snapshot, call_depth).await?,
        }
        Ok(())
    }
    .await;

    // Record trace for top-level actions (call_depth 0, excluding RunRuleActions
    // sub-calls which set call_depth > 0 and pass a ctx with trace = None).
    if let Some(ref trace_buf) = ctx.trace {
        let warned = std::mem::take(&mut *ctx.warnings.lock().unwrap());
        let outcome = match &result {
            Ok(()) if !warned.is_empty() => ActionOutcome::Warning {
                message: warned.join("; "),
            },
            Ok(()) => ActionOutcome::Ok,
            Err(e) => ActionOutcome::Error {
                message: e.to_string(),
            },
        };

        // Emit ActionFailed event for errors so the activity stream shows them.
        if let ActionOutcome::Error { ref message } = outcome {
            if let Some(ref bus) = ctx.event_bus {
                let _ = bus.publish(Event::ActionFailed {
                    timestamp: chrono::Utc::now(),
                    rule_id: ctx.rule_id.to_string(),
                    rule_name: ctx.rule_name.clone(),
                    action_index: idx,
                    action_type: action_type.clone(),
                    error: message.clone(),
                    correlation_id: ctx.correlation_id.clone(),
                });
            }
        }

        let mut buf = trace_buf.lock().unwrap();
        // The commands this step sent settle against its place in the trace.
        ctx.confirm.end_step(buf.len());
        buf.push(ActionTrace {
            index: idx,
            action_type,
            description,
            outcome,
            duration_ms: trace_start.elapsed().as_millis() as u64,
            confirmation: None,
        });
    }

    result
}

/// Play a rotation's choice for now (or, `skip`, only move it on).
async fn run_rotation(
    ctx: &Arc<ExecutorContext>,
    rotation_id: Uuid,
    device: Option<&str>,
    skip: bool,
) -> Result<()> {
    let Some(store) = ctx.state.as_ref() else {
        warn!(rule = %ctx.rule_name, rotation = %rotation_id, "Rule '{}' skipped rotation {rotation_id}: homeCore has no state store in this context to read it from", ctx.rule_name);
        return Ok(());
    };
    match crate::rotations::choose(store, rotation_id, device, skip).await? {
        crate::rotations::Outcome::NoRotation => {
            warn!(rule = %ctx.rule_name, rotation = %rotation_id, "Rule '{}' names rotation {rotation_id}, which does not exist (deleted?); nothing played. Pick another rotation in the rule", ctx.rule_name);
        }
        crate::rotations::Outcome::NothingOffered { rotation, .. } => {
            warn!(
                rule = %ctx.rule_name, rotation = %rotation.name,
                "Rule '{}': rotation '{}' played nothing because its device no longer offers any of its choices; edit the rotation's choices",
                ctx.rule_name, rotation.name
            );
        }
        crate::rotations::Outcome::BadDevice { rotation, why } => {
            warn!(rule = %ctx.rule_name, rotation = %rotation.name, "Rule '{}': rotation '{}' was not played because {why}; nothing was sent", ctx.rule_name, rotation.name);
        }
        crate::rotations::Outcome::NothingForNow { rotation } => {
            info!(
                rule = %ctx.rule_name, rotation = %rotation.name,
                "Rule '{}': rotation '{}' played nothing because none of its choices is set for this time",
                ctx.rule_name, rotation.name
            );
        }
        crate::rotations::Outcome::Chosen(c) => {
            if !c.missing.is_empty() {
                warn!(
                    rule = %ctx.rule_name, rotation = %c.rotation.name, missing = c.missing.len(),
                    "Rule '{}': rotation '{}' skipped {} choice(s) its device {} no longer offers and chose '{}' instead; remove them from the rotation",
                    ctx.rule_name, c.rotation.name, c.missing.len(), c.device_id, c.name
                );
            }
            if skip {
                info!(rule = %ctx.rule_name, rotation = %c.rotation.name, next = %c.name, "Rule '{}' moved rotation '{}' on to '{}' without playing it", ctx.rule_name, c.rotation.name, c.name);
            } else {
                info!(
                    rule = %ctx.rule_name, rotation = %c.rotation.name, choice = %c.name, device = %c.device_id,
                    "Rule '{}' playing '{}' from rotation '{}' on {}",
                    ctx.rule_name, c.name, c.rotation.name, c.device_id
                );
                let sent = publish_device_command(
                    ctx,
                    &c.device_id,
                    c.command.clone(),
                    rule_change(ctx, "rule"),
                )
                .await;
                if let Err(e) = sent {
                    // It didn't play: the rotation stays where it was.
                    if let Err(u) = crate::rotations::undo(store, &c).await {
                        warn!(rule = %ctx.rule_name, rotation = %c.rotation.name, "Rule '{}': the command for '{}' failed ({e}) and rotation '{}' could not be moved back ({u}); it has already moved past '{}'", ctx.rule_name, c.name, c.rotation.name, c.name);
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// `RoomOn` / `RoomOff`: the room's lights through [`crate::room_lights`],
/// each command sent as this rule's.
async fn run_room_lights(ctx: &Arc<ExecutorContext>, name: &str, on: bool) -> Result<()> {
    let step = if on { "RoomOn" } else { "RoomOff" };
    let Some(store) = ctx.state.as_ref() else {
        warn!(rule = %ctx.rule_name, room = name, "Rule '{}' skipped {step} for room '{name}': homeCore has no state store in this context to find the room", ctx.rule_name);
        return Ok(());
    };
    let Some(room) = crate::rooms::find(store, name).await? else {
        warn!(rule = %ctx.rule_name, room = name, "Rule '{}' skipped {step}: there is no room named '{name}' (renamed or deleted?); fix the room in the rule", ctx.rule_name);
        return Ok(());
    };
    let origin = crate::room_lights::Origin {
        source: "rule".into(),
        correlation_id: ctx.correlation_id.clone(),
    };
    let outcome = crate::room_lights::switch(
        store,
        ctx.event_bus.as_ref(),
        &room,
        on,
        origin,
        |device_id, command| {
            let ctx = Arc::clone(ctx);
            async move {
                let change = rule_change(&ctx, "rule");
                publish_device_command(&ctx, &device_id, command, change).await
            }
        },
    )
    .await?;
    debug!(
        rule = %ctx.rule_name,
        room = %room.name,
        lights = outcome.lights.len(),
        scenes = outcome.scenes.len(),
        snapshot_saved = outcome.snapshot_saved,
        snapshot_used = outcome.snapshot_used,
        "action: {step}"
    );
    Ok(())
}

fn run_single_action(
    action: Action,
    ctx: Arc<ExecutorContext>,
    snapshot: DeviceSnapshot,
    call_depth: u32,
) -> BoxFut {
    Box::pin(async move {
        match action {
            // ── Parallel (nested inside another action body) ─────────────────────
            Action::Parallel { actions } => {
                let count = actions.len();
                debug!(parallel_count = count, "action: Parallel (nested)");
                let handles: Vec<_> = actions
                    .into_iter()
                    .map(|a| {
                        let c = Arc::clone(&ctx);
                        let snap = snapshot.clone();
                        tokio::spawn(run_single_action(a, c, snap, call_depth))
                    })
                    .collect();
                for h in handles {
                    h.await??;
                }
            }

            // ── Delay ─────────────────────────────────────────────────────────────
            Action::Delay {
                duration_secs,
                cancelable,
                cancel_key,
            } => {
                debug!(duration_secs, cancelable, "action: Delay");
                if cancelable {
                    // Each delay has its own entry, even two runs of a rule
                    // waiting under one cancel_key: under a shared entry the
                    // second replaced the first, so a cancel stopped only the
                    // second, and the first's removal took the second's away.
                    let key = match cancel_key {
                        Some(k) => format!("{}/{k}#{}", ctx.rule_id, Uuid::new_v4()),
                        None => format!("{}/auto_{}", ctx.rule_id, Uuid::new_v4()),
                    };
                    let notify_handle = Arc::new(tokio::sync::Notify::new());
                    ctx.delay_registry
                        .insert(key.clone(), Arc::clone(&notify_handle));
                    // A run told to stop (its rule switched off, restarted
                    // or exited) stops waiting too, cancellable or not.
                    // Boxed: this match is one stack frame per RunRuleActions
                    // level, and the waits inline overflowed the stack.
                    let sleep = Box::pin(until_exit(
                        &ctx.exit_flag,
                        tokio::time::sleep(Duration::from_secs(duration_secs)),
                    ));
                    tokio::select! {
                        _ = sleep => {}
                        _ = notify_handle.notified() => {
                            debug!(key, "action: Delay — cancelled early");
                        }
                    }
                    ctx.delay_registry.remove(&key);
                } else {
                    Box::pin(until_exit(
                        &ctx.exit_flag,
                        tokio::time::sleep(Duration::from_secs(duration_secs)),
                    ))
                    .await;
                }
                debug!(duration_secs, "action: Delay — done");
            }

            // ── RepeatUntil (post-condition loop) ─────────────────────────────────
            Action::RepeatUntil {
                condition,
                actions,
                max_iterations,
                interval_ms,
            } => {
                let limit = max_iterations.unwrap_or(100);
                let delay = interval_ms.unwrap_or(0);
                let snippet = crate::text::head(&condition, 60);
                debug!(condition = %snippet, limit, delay_ms = delay, "action: RepeatUntil — starting");
                // The body runs first, then the check, against device states
                // as they are now: the loop is usually waiting for its own
                // actions (or the world) to change something.
                for i in 0..limit {
                    if ctx.exit_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    execute_actions_inner(
                        actions.clone(),
                        Arc::clone(&ctx),
                        ctx.device_cache.snapshot(),
                        call_depth,
                    )
                    .await?;
                    let cond_script = condition.clone();
                    let snap = ctx.device_cache.snapshot();
                    let done = tokio::task::spawn_blocking(move || {
                        ScriptRuntime::new_with_devices(snap).eval_condition(&cond_script)
                    })
                    .await??;
                    debug!(
                        iteration = i + 1,
                        done, "action: RepeatUntil — condition check"
                    );
                    if done {
                        debug!(
                            iterations = i + 1,
                            "action: RepeatUntil — condition met, exiting loop"
                        );
                        break;
                    }
                    if i == limit - 1 {
                        warn!(rule = %ctx.rule_name, max = limit, "Rule '{}': RepeatUntil ran {limit} times and its condition never became true; the loop stopped and the rule carries on with the next step. Raise max_iterations or check the condition", ctx.rule_name);
                        break;
                    }
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
            }

            // ── RepeatWhile (pre-condition loop) ──────────────────────────────────
            Action::RepeatWhile {
                condition,
                actions,
                max_iterations,
                interval_ms,
            } => {
                let limit = max_iterations.unwrap_or(100);
                let delay = interval_ms.unwrap_or(0);
                let snippet = crate::text::head(&condition, 60);
                debug!(condition = %snippet, limit, "action: RepeatWhile — starting");
                let mut i = 0u32;
                loop {
                    if ctx.exit_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    if i >= limit {
                        warn!(rule = %ctx.rule_name, max = limit, "Rule '{}': RepeatWhile ran {limit} times with its condition still true; the loop stopped and the rule carries on with the next step. Raise max_iterations or check the condition", ctx.rule_name);
                        break;
                    }
                    // Device states as they are now, not when the rule fired.
                    let snap = ctx.device_cache.snapshot();
                    let cond = condition.clone();
                    let passes = tokio::task::spawn_blocking({
                        let snap = snap.clone();
                        move || ScriptRuntime::new_with_devices(snap).eval_condition(&cond)
                    })
                    .await??;
                    if !passes {
                        debug!(
                            iterations = i,
                            "action: RepeatWhile — condition false, exiting loop"
                        );
                        break;
                    }
                    execute_actions_inner(actions.clone(), Arc::clone(&ctx), snap, call_depth)
                        .await?;
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    i += 1;
                }
            }

            // ── RepeatCount (counted loop) ────────────────────────────────────────
            Action::RepeatCount {
                count,
                actions,
                interval_ms,
            } => {
                let delay = interval_ms.unwrap_or(0);
                debug!(count, "action: RepeatCount — starting");
                for i in 0..count {
                    if ctx.exit_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    execute_actions_inner(
                        actions.clone(),
                        Arc::clone(&ctx),
                        snapshot.clone(),
                        call_depth,
                    )
                    .await?;
                    if delay > 0 && i < count - 1 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
            }

            // ── SetDeviceState ─────────────────────────────────────────────────────
            Action::SetDeviceState {
                device_id,
                state,
                track_event_value,
            } => {
                let device = device_log_name(ctx.state.as_ref(), &device_id).await;
                let actual_state = if track_event_value {
                    mirrored(&state, &ctx.trigger_ctx)
                } else {
                    state
                };
                debug!(device = %device, payload = %actual_state, track_event_value, "action: SetDeviceState");
                publish_device_command(&ctx, &device_id, actual_state, rule_change(&ctx, "rule"))
                    .await?;
                debug!(device = %device, "action: SetDeviceState — published");
            }

            // ── PublishMqtt ────────────────────────────────────────────────────────
            Action::PublishMqtt {
                topic,
                payload,
                retain,
            } => {
                debug!(
                    topic,
                    retain,
                    payload_len = payload.len(),
                    "action: PublishMqtt"
                );
                // A device command is for now. Retained, the broker sent it
                // again to the plugin at every reconnect and every start, and
                // the device did it again each time (a door that toggled).
                let retain = if retain
                    && hc_types::device_id::parse_device_topic(&topic)
                        .is_some_and(|t| t.kind == "cmd")
                {
                    warn!(
                        rule = %ctx.rule_name,
                        topic,
                        "Rule '{}' asked to publish a retained message to the device command topic {topic}; it is sent without retain, because a retained command is run again every time the device's plugin reconnects. Turn retain off in this step",
                        ctx.rule_name
                    );
                    false
                } else {
                    retain
                };
                match &ctx.publish {
                    Some(ph) => {
                        if retain {
                            ph.publish_retained(&topic, payload.into_bytes()).await?;
                        } else {
                            ph.publish(&topic, payload.into_bytes()).await?;
                        }
                        debug!(topic, retain, "action: PublishMqtt — published");
                    }
                    None => warn!(
                        rule = %ctx.rule_name, topic,
                        "Rule '{}' did not publish to MQTT topic {topic}: homeCore has no MQTT publish connection in this context; the message was dropped",
                        ctx.rule_name
                    ),
                }
            }

            // ── FireEvent ──────────────────────────────────────────────────────────
            Action::FireEvent {
                event_type,
                payload,
            } => {
                debug!(event_type, "action: FireEvent");
                if let Some(ref ph) = ctx.publish {
                    let topic = format!("homecore/events/{event_type}");
                    ph.publish_json(&topic, &payload, false).await?;
                    debug!(event_type, "action: FireEvent — published to MQTT");
                }
                if let Some(ref bus) = ctx.event_bus {
                    let ev = Event::Custom {
                        timestamp: chrono::Utc::now(),
                        event_type: event_type.clone(),
                        payload: payload.clone(),
                    };
                    let _ = bus.publish(ev);
                    debug!(event_type, "action: FireEvent — emitted to internal bus");
                }
            }

            // ── CallService ────────────────────────────────────────────────────────
            Action::CallService {
                url,
                method,
                body,
                timeout_ms,
                retries,
                response_event,
            } => {
                let method_upper = method.to_uppercase();
                let timeout = Duration::from_millis(timeout_ms.unwrap_or(10_000));
                let max_attempts = retries.unwrap_or(0) + 1;
                let client = http_client();
                debug!(url, method = %method_upper, retries = retries.unwrap_or(0), timeout_ms = timeout_ms.unwrap_or(10_000), "action: CallService");
                let mut last_err: anyhow::Error = anyhow!("no attempts made");
                let shown = crate::calendar_store::url_host(&url);
                let call_start = Instant::now();
                'retry: for attempt in 0..max_attempts {
                    if attempt > 0 {
                        let backoff_ms = 500u64 * (1u64 << (attempt - 1).min(3));
                        info!(rule = %ctx.rule_name, host = %shown, attempt, backoff_ms, "Rule '{}' retrying {method_upper} {shown} (attempt {} of {max_attempts}) after {backoff_ms} ms, because the last try failed", ctx.rule_name, attempt + 1);
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    }
                    let req = match method_upper.as_str() {
                        "GET" => client.get(&url),
                        "POST" => client.post(&url).json(&body),
                        "PUT" => client.put(&url).json(&body),
                        "PATCH" => client.patch(&url).json(&body),
                        "DELETE" => client.delete(&url),
                        other => return Err(anyhow!("Unsupported HTTP method: {other}")),
                    };
                    match req.timeout(timeout).send().await {
                        Err(e) => {
                            let e = e.without_url();
                            warn!(rule = %ctx.rule_name, host = %shown, attempt, error = %e, "Rule '{}': {method_upper} {shown} failed on attempt {} of {max_attempts} ({e}); homeCore retries while attempts remain, then fails the step", ctx.rule_name, attempt + 1);
                            last_err = e.into();
                        }
                        Ok(resp) => {
                            let status = resp.status();
                            if status.is_server_error() {
                                warn!(rule = %ctx.rule_name, host = %shown, %status, attempt, "Rule '{}': {method_upper} {shown} answered {status} (server error) on attempt {} of {max_attempts}; homeCore retries while attempts remain, then fails the step", ctx.rule_name, attempt + 1);
                                last_err = anyhow!("HTTP {status}");
                                continue 'retry;
                            }
                            if !status.is_success() {
                                warn!(rule = %ctx.rule_name, host = %shown, %status, "Rule '{}': {method_upper} {shown} answered {status}; a client error is not retried, so the step fails. Check the URL, method and body", ctx.rule_name);
                                return Err(anyhow!("HTTP {status}"));
                            }
                            let elapsed_ms = call_start.elapsed().as_millis();
                            info!(rule = %ctx.rule_name, host = %shown, %status, elapsed_ms, "Rule '{}': {method_upper} {shown} answered {status} in {elapsed_ms} ms", ctx.rule_name);
                            if let Some(ref event_type) = response_event {
                                if let Some(ref ph) = ctx.publish {
                                    let resp_body: JsonValue =
                                        resp.json().await.unwrap_or(JsonValue::Null);
                                    let topic = format!("homecore/events/{event_type}");
                                    ph.publish_json(&topic, &resp_body, false).await?;
                                    debug!(
                                        event_type,
                                        "action: CallService — response published as event"
                                    );
                                }
                            }
                            return Ok(());
                        }
                    }
                }
                return Err(last_err);
            }

            // ── RunScript ─────────────────────────────────────────────────────────
            Action::RunScript { script } => {
                let snippet = crate::text::head(&script, 80);
                debug!(script = %snippet, "action: RunScript — starting");
                let buf: EffectsBuf = Arc::new(Mutex::new(Vec::new()));
                let buf_clone = Arc::clone(&buf);
                let snap = snapshot.clone();
                let script_clone = script.clone();
                let trigger_ctx = ctx.trigger_ctx.clone();
                let vars_snapshot: HashMap<String, JsonValue> = ctx
                    .rule_vars
                    .iter()
                    .filter(|e| e.key().0 == ctx.rule_id)
                    .map(|e| (e.key().1.clone(), e.value().clone()))
                    .collect();
                let hub_snap: HashMap<String, JsonValue> = ctx
                    .hub_vars
                    .iter()
                    .map(|e| (e.key().clone(), e.value().clone()))
                    .collect();
                tokio::task::spawn_blocking(move || {
                    ScriptRuntime::new_with_devices(snap)
                        .with_side_effects(buf_clone)
                        .with_trigger_context(&trigger_ctx)
                        .with_rule_vars(vars_snapshot)
                        .with_hub_vars(hub_snap)
                        .run_action(&script_clone)
                        .map(|_| ())
                })
                .await??;
                let effects = std::mem::take(&mut *buf.lock().unwrap());
                if !effects.is_empty() {
                    debug!(script = %snippet, count = effects.len(), "action: RunScript — executing side effects");
                }
                for effect in effects {
                    // A script's device command goes the way a step's does:
                    // held for confirmation, and refused at once when the
                    // broker is away. Sent straight to the broker, a command
                    // the device never took was nobody's news.
                    let effect = match effect {
                        ScriptSideEffect::SetDeviceState { device_id, state } => {
                            debug!(device = %device_id, payload = %state, "RunScript: set_device_state");
                            let change = DeviceChange::homecore("script")
                                .with_correlation_id(ctx.correlation_id.clone());
                            publish_device_command(&ctx, &device_id, state, change).await?;
                            continue;
                        }
                        other => other,
                    };
                    execute_script_effect(
                        effect,
                        ctx.publish.clone(),
                        ctx.notify.clone(),
                        ctx.state.clone(),
                        ctx.correlation_id.clone(),
                    )
                    .await?;
                }
                debug!(script = %snippet, "action: RunScript — completed");
            }

            // ── Conditional (IF / ELSE-IF / ELSE) ─────────────────────────────────
            Action::Conditional {
                condition,
                then_actions,
                else_if,
                else_actions,
            } => {
                let said = condition.describe();
                let snippet = said.chars().take(80).collect::<String>();
                debug!(condition = %snippet, else_if_branches = else_if.len(), "action: Conditional — evaluating");
                let passed = if_passes(&condition, &snapshot, ctx.judge.as_ref()).await?;

                if passed {
                    debug!(branch = "then", "action: Conditional — selected");
                    execute_actions_inner(then_actions, Arc::clone(&ctx), snapshot, call_depth)
                        .await?;
                } else {
                    let mut matched_else_if = false;
                    for branch in else_if {
                        if ctx.exit_flag.load(Ordering::SeqCst) {
                            break;
                        }
                        let branch_passed =
                            if_passes(&branch.condition, &snapshot, ctx.judge.as_ref()).await?;
                        if branch_passed {
                            debug!(branch = "else_if", "action: Conditional — selected");
                            execute_actions_inner(
                                branch.actions,
                                Arc::clone(&ctx),
                                snapshot.clone(),
                                call_depth,
                            )
                            .await?;
                            matched_else_if = true;
                            break;
                        }
                    }
                    if !matched_else_if {
                        debug!(branch = "else", "action: Conditional — selected");
                        execute_actions_inner(else_actions, Arc::clone(&ctx), snapshot, call_depth)
                            .await?;
                    }
                }
            }

            // ── Notify ─────────────────────────────────────────────────────────────
            Action::Notify {
                channel,
                message,
                title,
                picture_from,
            } => {
                let message = fill_alert(&message, &ctx).await;
                let title = match title {
                    Some(t) => Some(fill_alert(&t, &ctx).await),
                    None => None,
                };
                let title_str = title.as_deref().unwrap_or("homeCore Alert");
                debug!(channel, title = title_str, message = %message, "action: Notify");
                let picture = match &picture_from {
                    Some(device) => fresh_picture(&ctx, device).await,
                    None => None,
                };
                match &ctx.notify {
                    Some(svc) => {
                        if let Err(e) = svc
                            .notify_with(&channel, title_str, &message, picture.as_ref())
                            .await
                        {
                            warn!(rule = %ctx.rule_name, channel, error = %e, "Rule '{}' could not send notification '{title_str}' on channel {channel} ({e}); not retried, the rule carries on. Check the channel's settings", ctx.rule_name);
                        } else {
                            info!(rule = %ctx.rule_name, channel, "Rule '{}' sent notification '{title_str}' on channel {channel}", ctx.rule_name);
                        }
                    }
                    None => warn!(
                        rule = %ctx.rule_name, channel,
                        "Rule '{}' did not send notification '{title_str}' on channel {channel}: homeCore has no notification service set up in this context; the message was dropped",
                        ctx.rule_name
                    ),
                }
            }

            // ── StopRuleChain ──────────────────────────────────────────────────────
            Action::StopRuleChain => {
                // Consumed by the engine layer before the task spawns.
                debug!("action: StopRuleChain (no-op in executor)");
            }

            // ── ExitRule ───────────────────────────────────────────────────────────
            Action::ExitRule => {
                info!(rule = %ctx.rule_name, "Rule '{}' reached an ExitRule step; its remaining steps will not run", ctx.rule_name);
                ctx.exit_flag.store(true, Ordering::SeqCst);
            }

            // ── Comment ───────────────────────────────────────────────────────────
            Action::Comment { text } => {
                if ctx.log_actions {
                    info!(rule = %ctx.rule_name, comment = %text, "Rule '{}' comment: {text}", ctx.rule_name);
                } else {
                    debug!(rule = %ctx.rule_name, comment = %text, "action: Comment");
                }
            }

            // ── LogMessage ─────────────────────────────────────────────────────────
            Action::LogMessage { message, level } => {
                let message = fill_alert(&message, &ctx).await;
                let rule = ctx.rule_name.as_str();
                match level.unwrap_or(LogLevel::Info) {
                    LogLevel::Trace => trace!(%rule, "{message}"),
                    LogLevel::Debug => debug!(%rule, "{message}"),
                    LogLevel::Info => info!(%rule, "Rule '{rule}' log step: {message}"),
                    LogLevel::Warn => warn!(%rule, "Rule '{rule}' log step: {message}"),
                    LogLevel::Error => error!(%rule, "Rule '{rule}' log step: {message}"),
                }
            }

            // ── SetPrivateBoolean ──────────────────────────────────────────────────
            Action::SetPrivateBoolean { name, value } => {
                debug!(rule = %ctx.rule_name, name, value, "action: SetPrivateBoolean");
                ctx.priv_bools.insert((ctx.rule_id, name), value);
            }

            // ── SetVariable ───────────────────────────────────────────────────────
            Action::SetVariable { name, value, op } => {
                let key = (ctx.rule_id, name.clone());
                let op = op.unwrap_or(VariableOp::Set);
                let new_val = match op {
                    VariableOp::Set => value,
                    VariableOp::Toggle => {
                        let current = ctx
                            .rule_vars
                            .get(&key)
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        JsonValue::Bool(!current)
                    }
                    VariableOp::Add => {
                        let current = ctx
                            .rule_vars
                            .get(&key)
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        to_json_number(current + value.as_f64().unwrap_or(0.0))
                    }
                    VariableOp::Subtract => {
                        let current = ctx
                            .rule_vars
                            .get(&key)
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        to_json_number(current - value.as_f64().unwrap_or(0.0))
                    }
                    VariableOp::Multiply => {
                        let current = ctx
                            .rule_vars
                            .get(&key)
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        to_json_number(current * value.as_f64().unwrap_or(1.0))
                    }
                    VariableOp::Divide => {
                        let current = ctx
                            .rule_vars
                            .get(&key)
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let divisor = value.as_f64().unwrap_or(1.0);
                        if divisor == 0.0 {
                            warn!(rule = %ctx.rule_name, variable = name, "Rule '{}' tried to divide variable '{name}' by zero; the variable is set to null", ctx.rule_name);
                            JsonValue::Null
                        } else {
                            to_json_number(current / divisor)
                        }
                    }
                };
                debug!(rule = %ctx.rule_name, variable = name, op = ?op, value = %new_val, "action: SetVariable");
                ctx.rule_vars.insert(key, new_val);
            }

            // ── PauseRule ──────────────────────────────────────────────────────────
            Action::PauseRule { rule_id } => {
                info!(rule = %ctx.rule_name, target = %rule_id, "Rule '{}' paused rule {rule_id}; it will not fire until resumed", ctx.rule_name);
                ctx.pause_state.insert(rule_id, true);
            }

            // ── ResumeRule ─────────────────────────────────────────────────────────
            Action::ResumeRule { rule_id } => {
                info!(rule = %ctx.rule_name, target = %rule_id, "Rule '{}' resumed rule {rule_id}", ctx.rule_name);
                ctx.pause_state.remove(&rule_id);
            }

            // ── CancelDelays ───────────────────────────────────────────────────────
            Action::CancelDelays { key } => match key {
                Some(k) => {
                    let prefix = format!("{}/{k}#", ctx.rule_id);
                    debug!(rule = %ctx.rule_name, key = %k, "action: CancelDelays — specific key");
                    let keys: Vec<String> = ctx
                        .delay_registry
                        .iter()
                        .filter(|e| e.key().starts_with(&prefix))
                        .map(|e| e.key().clone())
                        .collect();
                    for k in keys {
                        if let Some((_, n)) = ctx.delay_registry.remove(&k) {
                            n.notify_one();
                        }
                    }
                }
                None => {
                    let prefix = format!("{}/", ctx.rule_id);
                    debug!(rule = %ctx.rule_name, "action: CancelDelays — all delays for current rule");
                    let keys: Vec<String> = ctx
                        .delay_registry
                        .iter()
                        .filter(|e| e.key().starts_with(&prefix))
                        .map(|e| e.key().clone())
                        .collect();
                    for k in keys {
                        if let Some((_, n)) = ctx.delay_registry.remove(&k) {
                            n.notify_one();
                        }
                    }
                }
            },

            // ── CancelRuleTimers ───────────────────────────────────────────────────
            Action::CancelRuleTimers { rule_id } => {
                let target = rule_id.unwrap_or(ctx.rule_id);
                let prefix = format!("{target}/");
                debug!(rule = %ctx.rule_name, target = %target, "action: CancelRuleTimers");
                let keys: Vec<String> = ctx
                    .delay_registry
                    .iter()
                    .filter(|e| e.key().starts_with(&prefix))
                    .map(|e| e.key().clone())
                    .collect();
                for k in keys {
                    if let Some((_, n)) = ctx.delay_registry.remove(&k) {
                        n.notify_one();
                    }
                }
            }

            // ── RunRuleActions ─────────────────────────────────────────────────────
            Action::RunRuleActions { rule_id } => {
                if call_depth >= MAX_CALL_DEPTH {
                    warn!(
                        rule = %ctx.rule_name, target = %rule_id, depth = call_depth,
                        "Rule '{}' did not run the actions of rule {rule_id}: rules calling rules are already {call_depth} deep (the limit is {MAX_CALL_DEPTH}), likely a loop of rules calling each other; the step is skipped",
                        ctx.rule_name
                    );
                    return Ok(());
                }
                info!(rule = %ctx.rule_name, target = %rule_id, depth = call_depth, "Rule '{}' running the actions of rule {rule_id} (call depth {call_depth})", ctx.rule_name);
                let rules = ctx.rules_handle.read().await;
                let target = rules
                    .iter()
                    .find(|r| r.id == rule_id)
                    .map(|r| (r.actions.clone(), r.name.clone(), r.log_actions));
                drop(rules);

                match target {
                    None => {
                        warn!(rule = %ctx.rule_name, target = %rule_id, "Rule '{}' could not run the actions of rule {rule_id}: no such rule (deleted?); the step is skipped", ctx.rule_name)
                    }
                    Some((target_actions, target_name, target_log)) => {
                        let sub_ctx = Arc::new(ExecutorContext {
                            publish: ctx.publish.clone(),
                            notify: ctx.notify.clone(),
                            plugin_files: Arc::clone(&ctx.plugin_files),
                            event_bus: ctx.event_bus.clone(),
                            device_cache: Arc::clone(&ctx.device_cache),
                            delay_registry: Arc::clone(&ctx.delay_registry),
                            pause_state: Arc::clone(&ctx.pause_state),
                            rule_vars: Arc::clone(&ctx.rule_vars),
                            priv_bools: Arc::clone(&ctx.priv_bools),
                            capture_store: Arc::clone(&ctx.capture_store),
                            hub_vars: Arc::clone(&ctx.hub_vars),
                            state: ctx.state.clone(),
                            rules_handle: Arc::clone(&ctx.rules_handle),
                            trigger_ctx: ctx.trigger_ctx.clone(),
                            rule_id,
                            rule_name: target_name,
                            log_actions: target_log,
                            exit_flag: Arc::new(AtomicBool::new(false)),
                            trace: None, // sub-calls not traced in parent history
                            correlation_id: ctx.correlation_id.clone(),
                            // The calling rule's judge: the called rule's
                            // private booleans are read as the caller's.
                            judge: ctx.judge.clone(),
                            alerts: ctx.alerts.clone(),
                            current_alert: Default::default(),
                            warnings: ctx.warnings.clone(),
                            confirm: ctx.confirm.clone(),
                        });
                        let sub_snapshot = ctx.device_cache.snapshot();
                        let sub_exit = Arc::clone(&sub_ctx.exit_flag);
                        // Use execute_actions so per-action enabled flags are respected.
                        //
                        // On a task of its own, awaited here: each level of rules
                        // calling rules then starts on a fresh stack. Polled
                        // inline, every level stacked another frame of this
                        // function's big match, and ten levels overflowed a 2 MiB
                        // stack in debug builds. Aborted if this run is dropped,
                        // as an inline call would be.
                        let mut nested = AbortOnDrop(tokio::spawn(execute_actions_at(
                            target_actions,
                            sub_ctx,
                            sub_snapshot,
                            call_depth + 1,
                        )));
                        // The called steps have a stop of their own (their
                        // ExitRule ends them, not the caller), so the
                        // caller's stop is handed down: switched off,
                        // restarted or deleted, the calling rule's run
                        // stopped while the steps it had called went on to
                        // turn the light off ten minutes later.
                        let joined = loop {
                            tokio::select! {
                                joined = &mut nested.0 => break joined,
                                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                                    if ctx.exit_flag.load(Ordering::SeqCst) {
                                        sub_exit.store(true, Ordering::SeqCst);
                                    }
                                }
                            }
                        };
                        match joined {
                            Ok(result) => result?,
                            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                            Err(e) => {
                                return Err(anyhow!("the called rule's run was stopped: {e}"))
                            }
                        }
                    }
                }
            }

            // ── WaitForEvent ───────────────────────────────────────────────────────
            Action::WaitForEvent {
                event_type: et,
                device_id,
                attribute,
                timeout_ms,
            } => {
                let device = match device_id.as_deref() {
                    Some(id) => Some(device_log_name(ctx.state.as_ref(), id).await),
                    None => None,
                };
                let Some(bus) = ctx.event_bus.clone() else {
                    warn!(rule = %ctx.rule_name, "Rule '{}' skipped its WaitForEvent step: homeCore has no event bus in this context to wait on; the rule carries on at once", ctx.rule_name);
                    return Ok(());
                };
                debug!(
                    rule = %ctx.rule_name, event_type = ?et, device = ?device,
                    timeout_ms = ?timeout_ms, "action: WaitForEvent — waiting"
                );
                let mut rx = bus.subscribe();
                let wait_fut = async {
                    loop {
                        let event = match rx.recv().await {
                            Ok(event) => event,
                            // Skipped events ended the wait as if the event
                            // had come: the rule carried on early. The one
                            // waited for may be among the skipped, which
                            // can't be known, so the wait goes on to the
                            // next one or its timeout.
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                warn!(rule = %ctx.rule_name, skipped = n, "Rule '{}' is waiting for an event and homeCore skipped {n} events it was too busy to read; if the awaited one was among them, the rule waits for the next or for its timeout", ctx.rule_name);
                                continue;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        };
                        let matched = match &event {
                            Event::Custom { event_type, .. } => {
                                et.as_deref() == Some(event_type.as_str())
                            }
                            Event::DeviceStateChanged {
                                device_id: eid,
                                changed,
                                ..
                            } => {
                                (device_id.as_deref() == Some(eid.as_str()))
                                    && attribute
                                        .as_ref()
                                        // `current` is the whole state, which nearly always has the
                                        // attribute: waiting for `contact` resumed on a battery report.
                                        .is_none_or(|a| changed.iter().any(|c| c == a))
                            }
                            _ => false,
                        };
                        if matched {
                            debug!(rule = %ctx.rule_name, "action: WaitForEvent — matched, resuming");
                            break;
                        }
                    }
                };
                let wait_fut = until_exit(&ctx.exit_flag, wait_fut);
                match timeout_ms {
                    Some(ms) => {
                        let _ = tokio::time::timeout(Duration::from_millis(ms), wait_fut).await;
                    }
                    None => wait_fut.await,
                }
            }

            // ── Alerts ───────────────────────────────────────────────────────────
            Action::ForEachAlert { filter, actions } => {
                // Oldest first: the one waiting longest is done first.
                let mut alerts: Vec<_> = ctx
                    .alerts
                    .as_ref()
                    .map(|a| a.list())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| filter.matches(a))
                    .collect();
                alerts.sort_by_key(|a| a.raised_at);
                debug!(rule = %ctx.rule_name, count = alerts.len(), "action: ForEachAlert");
                let before = ctx.current_alert.lock().unwrap().clone();
                // A turn that waited leaves the next one the devices as
                // they are now, not as they were when the rule fired.
                let turns_wait = actions.iter().any(may_wait);
                for (turn, alert) in alerts.into_iter().enumerate() {
                    if ctx.exit_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    *ctx.current_alert.lock().unwrap() = Some(alert);
                    let view = if turns_wait && turn > 0 {
                        ctx.device_cache.snapshot()
                    } else {
                        snapshot.clone()
                    };
                    let run =
                        execute_actions_inner(actions.clone(), Arc::clone(&ctx), view, call_depth)
                            .await;
                    if run.is_err() {
                        *ctx.current_alert.lock().unwrap() = before;
                        return run;
                    }
                }
                *ctx.current_alert.lock().unwrap() = before;
            }

            Action::PressAlert { alert_id } => {
                let Some(alert) = the_alert(&ctx, alert_id.as_deref()) else {
                    warn!(rule = %ctx.rule_name, alert = ?alert_id, "Rule '{}' did not press an alert button: the alert ({}) is not active any more, or the rule was not started by one; nothing was sent", ctx.rule_name, alert_id.as_deref().unwrap_or("the one that started the rule"));
                    return Ok(());
                };
                let Some(action) = alert.action.clone() else {
                    warn!(rule = %ctx.rule_name, alert = %alert.id, "Rule '{}' did not press a button on alert {} ('{}'): that alert has no button; nothing was sent", ctx.rule_name, alert.id, alert.message);
                    return Ok(());
                };
                let mut body = match action.params {
                    JsonValue::Object(m) => JsonValue::Object(m),
                    _ => serde_json::json!({}),
                };
                body["action"] = JsonValue::String(action.id.clone());
                match action.target {
                    hc_types::alert::AlertActionTarget::Device => {
                        info!(rule = %ctx.rule_name, alert = %alert.id, button = %action.label, "Rule '{}' pressed '{}' on alert {}, sending the command to {}", ctx.rule_name, action.label, alert.id, alert.device_id);
                        publish_device_command(
                            &ctx,
                            &alert.device_id,
                            body,
                            rule_change(&ctx, "rule"),
                        )
                        .await?;
                    }
                    hc_types::alert::AlertActionTarget::Plugin => {
                        let Some(plugin_id) = alert.plugin_id.clone() else {
                            warn!(rule = %ctx.rule_name, alert = %alert.id, "Rule '{}' did not press '{}' on alert {}: the button is for a plugin but the alert names none; nothing was sent", ctx.rule_name, action.label, alert.id);
                            return Ok(());
                        };
                        let Some(ph) = &ctx.publish else {
                            warn!(rule = %ctx.rule_name, alert = %alert.id, "Rule '{}' did not press '{}' on alert {} for plugin {plugin_id}: homeCore has no MQTT publish connection in this context; nothing was sent", ctx.rule_name, action.label, alert.id);
                            return Ok(());
                        };
                        // The management protocol, as the API's plugin command
                        // sends it — without waiting for the reply: the alert
                        // clearing is the answer an automation waits for.
                        body["request_id"] = JsonValue::String(Uuid::new_v4().to_string());
                        info!(rule = %ctx.rule_name, alert = %alert.id, plugin = %plugin_id, button = %action.label, "Rule '{}' pressed '{}' on alert {}, sending the command to plugin {plugin_id}", ctx.rule_name, action.label, alert.id);
                        ph.publish(
                            &format!("homecore/plugins/{plugin_id}/manage/cmd"),
                            serde_json::to_vec(&body)?,
                        )
                        .await?;
                    }
                }
            }

            Action::WaitAlertCleared {
                alert_id,
                timeout_secs,
                otherwise,
            } => {
                let Some(alert) = the_alert(&ctx, alert_id.as_deref()) else {
                    debug!(rule = %ctx.rule_name, "action: WaitAlertCleared — nothing to wait for");
                    return Ok(());
                };
                let still = |id: &str| ctx.alerts.as_ref().is_some_and(|a| a.get(id).is_some());
                let cleared = match ctx.event_bus.clone() {
                    None => !still(&alert.id),
                    Some(bus) => {
                        let mut rx = bus.subscribe();
                        // Subscribed first, then looked: no clearing can slip
                        // between the two.
                        if !still(&alert.id) {
                            true
                        } else {
                            let id = alert.id.clone();
                            let wait = async {
                                loop {
                                    match rx.recv().await {
                                        Ok(Event::AlertCleared { alert_id, .. })
                                            if alert_id == id =>
                                        {
                                            return
                                        }
                                        Ok(_) => {}
                                        // Skipped events ended the wait as
                                        // "cleared", so the otherwise steps
                                        // (the escalation) never ran for an
                                        // alert still standing. The alert
                                        // itself says whether it cleared.
                                        Err(tokio::sync::broadcast::error::RecvError::Lagged(
                                            _,
                                        )) => {
                                            if !still(&id) {
                                                return;
                                            }
                                        }
                                        // No more events will come: the
                                        // timeout decides.
                                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                            std::future::pending::<()>().await
                                        }
                                    }
                                }
                            };
                            // A rule switched off stops waiting at once, as
                            // its other waits do, rather than at the timeout.
                            let wait = until_exit(&ctx.exit_flag, wait);
                            tokio::time::timeout(Duration::from_secs(timeout_secs), wait)
                                .await
                                .is_ok()
                        }
                    }
                };
                if ctx.exit_flag.load(Ordering::SeqCst) {
                    return Ok(());
                }
                debug!(rule = %ctx.rule_name, alert = %alert.id, cleared, "action: WaitAlertCleared");
                if !cleared && !otherwise.is_empty() {
                    execute_actions_inner(otherwise, Arc::clone(&ctx), snapshot, call_depth)
                        .await?;
                }
            }

            Action::AcknowledgeAlert { alert_id } => {
                let Some(alert) = the_alert(&ctx, alert_id.as_deref()) else {
                    return Ok(());
                };
                let by = format!("automation “{}”", ctx.rule_name);
                if let Some(seen) = ctx
                    .alerts
                    .as_ref()
                    .and_then(|a| a.acknowledge(&alert.id, &by))
                {
                    if let Some(bus) = &ctx.event_bus {
                        let now = chrono::Utc::now();
                        let _ = bus.publish(Event::AlertRaised {
                            timestamp: now,
                            alert: seen.clone(),
                            update: true,
                        });
                        let _ = bus.publish(Event::AlertAcknowledged {
                            timestamp: now,
                            alert: seen,
                        });
                    }
                }
            }

            Action::SkipAlert { alert_id } => {
                let Some(alert) = the_alert(&ctx, alert_id.as_deref()) else {
                    return Ok(());
                };
                if alert.key.is_none() || alert.plugin_id.is_none() {
                    warn!(rule = %ctx.rule_name, alert = %alert.id,
                        "Rule '{}' did not skip alert {}: only a plugin's alert about one thing (such as a version) can be skipped; the alert stays", ctx.rule_name, alert.id);
                    return Ok(());
                }
                let ignore = hc_types::alert::AlertIgnore {
                    id: Uuid::new_v4().to_string(),
                    kind: Some(alert.kind),
                    device_id: Some(alert.device_id.clone()),
                    rule_id: None,
                    plugin_id: alert.plugin_id.clone(),
                    topic: alert.topic.clone(),
                    key: alert.key.clone(),
                    until: None,
                    note: Some(format!("skipped by automation “{}”", ctx.rule_name)),
                    by: Some(ctx.rule_name.clone()),
                    created_at: chrono::Utc::now(),
                };
                save_ignore(&ctx, ignore).await?;
            }

            Action::IgnoreAlerts {
                filter,
                minutes,
                note,
            } => {
                if filter.min_severity.is_some() {
                    warn!(rule = %ctx.rule_name,
                        "Rule '{}': its IgnoreAlerts step sets a minimum severity, which homeCore cannot ignore by; the rest of the filter is saved without it", ctx.rule_name);
                }
                let until =
                    minutes.map(|m| chrono::Utc::now() + chrono::Duration::minutes(i64::from(m)));
                let devices: Vec<Option<String>> = if filter.device_ids.is_empty() {
                    vec![None]
                } else {
                    filter.device_ids.iter().cloned().map(Some).collect()
                };
                for device_id in devices {
                    let ignore = hc_types::alert::AlertIgnore {
                        id: Uuid::new_v4().to_string(),
                        kind: filter.kind,
                        device_id,
                        rule_id: filter.rule_id.clone(),
                        plugin_id: filter.plugin_id.clone(),
                        topic: filter.topic.clone(),
                        key: filter.key.clone(),
                        until,
                        note: note
                            .clone()
                            .or_else(|| Some(format!("by automation “{}”", ctx.rule_name))),
                        by: Some(ctx.rule_name.clone()),
                        created_at: chrono::Utc::now(),
                    };
                    if let Err(msg) = ignore.validate() {
                        warn!(rule = %ctx.rule_name, error = %msg, "Rule '{}': its IgnoreAlerts filter is not valid ({msg}); no ignore was saved and the rest of the step is skipped. Fix the filter in the rule", ctx.rule_name);
                        return Ok(());
                    }
                    save_ignore(&ctx, ignore).await?;
                }
            }

            Action::RoomOn { room } => run_room_lights(&ctx, &room, true).await?,
            Action::RoomOff { room } => run_room_lights(&ctx, &room, false).await?,

            Action::PlayFromRotation {
                rotation_id,
                device_id,
            } => run_rotation(&ctx, rotation_id, device_id.as_deref(), false).await?,
            Action::AdvanceRotation { rotation_id } => {
                run_rotation(&ctx, rotation_id, None, true).await?
            }

            // ── PingHost ──────────────────────────────────────────────────────────
            Action::PingHost {
                host,
                count,
                timeout_ms: ping_timeout_ms,
                then_actions,
                else_actions,
                response_event,
            } => {
                let n = count.unwrap_or(1);
                let wait_ms = ping_timeout_ms.unwrap_or(3000);
                // Convert ms → whole seconds, minimum 1 s, for the -W flag.
                let timeout_secs = wait_ms.div_ceil(1000).max(1);

                debug!(rule = %ctx.rule_name, host, n, timeout_secs, "action: PingHost — running");

                let output = tokio::process::Command::new("ping")
                    .args(["-c", &n.to_string(), "-W", &timeout_secs.to_string(), &host])
                    .output()
                    .await;

                let (reachable, rtt_ms) = match output {
                    Err(e) => {
                        warn!(rule = %ctx.rule_name, host, error = %e, "Rule '{}' could not run ping for {host} ({e}); the host is counted as unreachable. Check that ping is installed where homeCore runs", ctx.rule_name);
                        (false, None)
                    }
                    Ok(out) => {
                        let success = out.status.success();
                        // Try to parse avg RTT from the summary line:
                        // "rtt min/avg/max/mdev = 0.234/0.567/0.890/0.123 ms"
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        let avg_rtt = stdout
                            .lines()
                            .find(|l| l.contains("rtt min/avg/max"))
                            .and_then(|l| l.split('=').nth(1))
                            .and_then(|vals| vals.trim().split('/').nth(1))
                            .and_then(|avg| avg.trim().parse::<f64>().ok());
                        debug!(
                            rule     = %ctx.rule_name,
                            host,
                            reachable = success,
                            rtt_ms   = ?avg_rtt,
                            "action: PingHost — result"
                        );
                        (success, avg_rtt)
                    }
                };

                // Fire optional response_event so other rules can react.
                if let Some(ref ev_type) = response_event {
                    let mut payload = serde_json::json!({ "host": host, "reachable": reachable });
                    if let Some(rtt) = rtt_ms {
                        payload["rtt_ms"] = serde_json::json!(rtt);
                    }
                    let event = hc_types::event::Event::Custom {
                        timestamp: Utc::now(),
                        event_type: ev_type.clone(),
                        payload,
                    };
                    if let Some(ref bus) = ctx.event_bus {
                        let _ = bus.publish(event.clone());
                    }
                    if let Some(ref ph) = ctx.publish {
                        let topic = format!("homecore/events/{ev_type}");
                        let _ = ph
                            .publish(&topic, serde_json::to_vec(&event).unwrap_or_default())
                            .await;
                    }
                }

                // Run then/else branch.
                let branch = if reachable {
                    then_actions
                } else {
                    else_actions
                };
                if !branch.is_empty() {
                    execute_actions_inner(branch, Arc::clone(&ctx), snapshot, call_depth).await?;
                }
            }

            // ── SetDeviceStatePerMode ─────────────────────────────────────────────
            Action::SetDeviceStatePerMode {
                device_id,
                modes,
                default_state,
            } => {
                let device = device_log_name(ctx.state.as_ref(), &device_id).await;
                debug!(rule = %ctx.rule_name, device = %device, "action: SetDeviceStatePerMode");
                // Check mode entries in order; apply the first one whose mode is active.
                let state_to_apply = modes
                    .iter()
                    .find_map(|entry| {
                        let mode_attrs = ctx.device_cache.get(&entry.mode)?;
                        let is_on = mode_attrs
                            .get("on")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if is_on {
                            Some(entry.state.clone())
                        } else {
                            None
                        }
                    })
                    .or(default_state);

                match state_to_apply {
                    None => {
                        debug!(rule = %ctx.rule_name, device = %device, "action: SetDeviceStatePerMode — no mode matched and no default, skipping");
                    }
                    Some(state) => {
                        info!(rule = %ctx.rule_name, device = %device, state = %state, "Rule '{}' setting {device} to {state} for the current mode", ctx.rule_name);
                        publish_device_command(&ctx, &device_id, state, rule_change(&ctx, "rule"))
                            .await?;
                    }
                }
            }

            // ── DelayPerMode ──────────────────────────────────────────────────────
            Action::DelayPerMode {
                modes,
                default_secs,
            } => {
                let secs = modes
                    .iter()
                    .find_map(|entry| {
                        let attrs = ctx.device_cache.get(entry.mode.as_str())?;
                        let on = attrs.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                        if on {
                            Some(entry.duration_secs)
                        } else {
                            None
                        }
                    })
                    .or(default_secs);

                match secs {
                    None => {
                        debug!(rule = %ctx.rule_name, "action: DelayPerMode — no mode matched and no default, skipping")
                    }
                    Some(0) => {
                        debug!(rule = %ctx.rule_name, "action: DelayPerMode — duration 0, skipping")
                    }
                    Some(d) => {
                        debug!(rule = %ctx.rule_name, duration_secs = d, "action: DelayPerMode — delaying");
                        tokio::time::sleep(Duration::from_secs(d)).await;
                    }
                }
            }

            // ── SetHubVariable ────────────────────────────────────────────────────
            Action::SetHubVariable { name, value, op } => {
                let prev = ctx.hub_vars.get(name.as_str()).map(|v| v.clone());
                let new_val = match op.as_ref().unwrap_or(&VariableOp::Set) {
                    VariableOp::Set => value.clone(),
                    VariableOp::Toggle => {
                        let current_bool = prev.as_ref().and_then(|v| v.as_bool()).unwrap_or(false);
                        JsonValue::Bool(!current_bool)
                    }
                    VariableOp::Add => {
                        let a = prev.as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let b = value.as_f64().unwrap_or(0.0);
                        to_json_number(a + b)
                    }
                    VariableOp::Subtract => {
                        let a = prev.as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let b = value.as_f64().unwrap_or(0.0);
                        to_json_number(a - b)
                    }
                    VariableOp::Multiply => {
                        let a = prev.as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let b = value.as_f64().unwrap_or(1.0);
                        to_json_number(a * b)
                    }
                    VariableOp::Divide => {
                        let a = prev.as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let b = value.as_f64().unwrap_or(1.0);
                        if b == 0.0 {
                            warn!(rule = %ctx.rule_name, variable = name, "Rule '{}' tried to divide hub variable '{name}' by zero; the variable is set to null", ctx.rule_name);
                            JsonValue::Null
                        } else {
                            to_json_number(a / b)
                        }
                    }
                };
                debug!(rule = %ctx.rule_name, variable = name, value = %new_val, "action: SetHubVariable");
                ctx.hub_vars.insert(name.clone(), new_val.clone());
                // Fire hub_variable_changed event so HubVariableChanged triggers can react.
                let payload = serde_json::json!({
                    "name": name,
                    "value": new_val,
                    "prev_value": prev.unwrap_or(JsonValue::Null),
                });
                let event = hc_types::event::Event::Custom {
                    timestamp: Utc::now(),
                    event_type: "hub_variable_changed".into(),
                    payload,
                };
                if let Some(ref bus) = ctx.event_bus {
                    let _ = bus.publish(event.clone());
                }
                if let Some(ref ph) = ctx.publish {
                    let topic = "homecore/events/hub_variable_changed";
                    let _ = ph
                        .publish(topic, serde_json::to_vec(&event).unwrap_or_default())
                        .await;
                }
            }

            // ── SetMode ───────────────────────────────────────────────────────────
            Action::SetMode { mode_id, command } => {
                use hc_types::rule::ModeCommand;
                let payload = match command {
                    ModeCommand::On => serde_json::json!({ "action": "on" }),
                    ModeCommand::Off => serde_json::json!({ "action": "off" }),
                    ModeCommand::Toggle => serde_json::json!({ "action": "toggle" }),
                };
                info!(rule = %ctx.rule_name, mode_id, command = ?command, "Rule '{}' sending {:?} to mode {mode_id}", ctx.rule_name, command);
                publish_device_command(&ctx, &mode_id, payload, rule_change(&ctx, "rule")).await?;
            }

            // ── ActivateScenePerMode ──────────────────────────────────────────────
            Action::ActivateScenePerMode {
                modes,
                default_scene_id,
            } => {
                let scene_id = modes
                    .iter()
                    .find_map(|entry| {
                        let attrs = ctx.device_cache.get(entry.mode.as_str())?;
                        let on = attrs.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                        if on {
                            Some(entry.scene_id)
                        } else {
                            None
                        }
                    })
                    .or(default_scene_id);

                let Some(sid) = scene_id else {
                    debug!(rule = %ctx.rule_name, "action: ActivateScenePerMode — no mode matched and no default, skipping");
                    return Ok(());
                };

                let Some(ref state_store) = ctx.state else {
                    warn!(rule = %ctx.rule_name, scene_id = %sid, "Rule '{}' did not activate scene {sid}: homeCore has no state store in this context to read it from", ctx.rule_name);
                    return Ok(());
                };

                // A scene that is gone or unreadable is a warning on the
                // step, not a quiet "ok" in the run's history: the log line
                // alone left the operator thinking the scene had played.
                match state_store.get_scene(sid).await {
                    Ok(None) => {
                        warn!(rule = %ctx.rule_name, scene_id = %sid, "Rule '{}' did not activate scene {sid}: no such scene (deleted?); nothing was sent. Pick another scene in the rule", ctx.rule_name);
                        warn_step(&ctx, format!("scene {sid} not found — nothing activated"));
                    }
                    Err(e) => {
                        warn!(rule = %ctx.rule_name, scene_id = %sid, error = %e, "Rule '{}' did not activate scene {sid}: reading it from the state store failed ({e}); nothing was sent", ctx.rule_name);
                        warn_step(&ctx, format!("scene {sid} could not be read: {e}"));
                    }
                    Ok(Some(scene)) => {
                        info!(rule = %ctx.rule_name, scene_id = %sid, scene_name = %scene.name, "Rule '{}' activating scene '{}' for the current mode", ctx.rule_name, scene.name);
                        let scene_change = DeviceChange::homecore("scene")
                            .with_actor(Some(sid.to_string()), Some(scene.name.clone()))
                            .with_correlation_id(ctx.correlation_id.clone());
                        for (device_id, desired) in &scene.states {
                            // `{"actions": [...]}` is a list of commands, sent
                            // (and held) one by one in order, as the API does.
                            for item in scene_commands(desired) {
                                publish_device_command(
                                    &ctx,
                                    device_id,
                                    item.clone(),
                                    scene_change.clone(),
                                )
                                .await?;
                            }
                        }
                        if let Some(ref bus) = ctx.event_bus {
                            let ev = hc_types::event::Event::SceneActivated {
                                timestamp: Utc::now(),
                                scene_id: sid.to_string(),
                                scene_name: scene.name.clone(),
                            };
                            let _ = bus.publish(ev);
                        }
                    }
                }
            }

            // ── CaptureDeviceState ────────────────────────────────────────────────
            Action::CaptureDeviceState { key, device_ids } => {
                let mut snapshot: HashMap<String, HashMap<String, JsonValue>> = HashMap::new();
                for device_id in &device_ids {
                    if let Some(attrs) = ctx.device_cache.get(device_id.as_str()) {
                        snapshot.insert(device_id.clone(), attrs.clone());
                    } else {
                        let device = device_log_name(ctx.state.as_ref(), device_id).await;
                        debug!(rule = %ctx.rule_name, key, device = %device, "action: CaptureDeviceState — device not in cache, skipping");
                    }
                }
                let captured_count = snapshot.len();
                debug!(rule = %ctx.rule_name, key, captured_count, "action: CaptureDeviceState — saved");
                ctx.capture_store.insert((ctx.rule_id, key), snapshot);
            }

            // ── RestoreDeviceState ────────────────────────────────────────────────
            Action::RestoreDeviceState { key } => {
                let snapshot = ctx
                    .capture_store
                    .get(&(ctx.rule_id, key.clone()))
                    .map(|e| e.clone());
                match snapshot {
                    None => {
                        warn!(rule = %ctx.rule_name, key, "Rule '{}' could not restore device state '{key}': nothing was captured under that key in this rule; nothing was sent", ctx.rule_name);
                    }
                    Some(snapshot) => {
                        let device_count = snapshot.len();
                        debug!(rule = %ctx.rule_name, key, device_count, "action: RestoreDeviceState — restoring");
                        for (device_id, attrs) in snapshot {
                            let device = device_log_name(ctx.state.as_ref(), &device_id).await;
                            let state = JsonValue::Object(attrs.into_iter().collect());
                            if ctx.publish.is_none() {
                                warn!(rule = %ctx.rule_name, device = %device, "Rule '{}' stopped restoring '{key}' at {device}: homeCore has no MQTT publish connection in this context; no devices were restored from here on", ctx.rule_name);
                                break;
                            }
                            publish_device_command(
                                &ctx,
                                &device_id,
                                state,
                                rule_change(&ctx, "rule"),
                            )
                            .await?;
                        }
                    }
                }
            }

            // ── FadeDevice ────────────────────────────────────────────────────────
            Action::FadeDevice {
                device_id,
                target,
                duration_secs,
                steps,
            } => {
                let device = device_log_name(ctx.state.as_ref(), &device_id).await;
                let n_steps = steps
                    .map(|s| (s as u64).clamp(2, 100))
                    .unwrap_or_else(|| duration_secs.clamp(2, 100));
                let interval_ms = (duration_secs * 1000).saturating_div(n_steps);

                // Read current numeric values from the live device cache.
                let current_nums: HashMap<String, f64> = ctx
                    .device_cache
                    .get(device_id.as_str())
                    .map(|attrs| {
                        attrs
                            .iter()
                            .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                            .collect()
                    })
                    .unwrap_or_default();

                // Separate numeric target fields (interpolated) from non-numeric (pass-through).
                let target_nums: HashMap<String, f64> = target
                    .as_object()
                    .map(|obj| {
                        obj.iter()
                            .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                            .collect()
                    })
                    .unwrap_or_default();

                debug!(rule = %ctx.rule_name, device = %device, n_steps, interval_ms, "action: FadeDevice — starting");

                for step in 1..=n_steps {
                    tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                    // Restarted or exited: a second run's fade would fight
                    // this one over the light.
                    if ctx.exit_flag.load(Ordering::SeqCst) {
                        break;
                    }

                    let t = step as f64 / n_steps as f64;
                    let mut state_obj = serde_json::Map::new();

                    // Non-numeric pass-through fields on every step.
                    if let Some(obj) = target.as_object() {
                        for (k, v) in obj {
                            if !target_nums.contains_key(k) {
                                state_obj.insert(k.clone(), v.clone());
                            }
                        }
                    }

                    // Interpolated numeric fields.
                    for (attr, &target_val) in &target_nums {
                        let start_val = current_nums.get(attr).copied().unwrap_or(target_val);
                        let interp = start_val + (target_val - start_val) * t;
                        state_obj.insert(attr.clone(), to_json_number(interp));
                    }

                    let state = JsonValue::Object(state_obj);
                    if ctx.publish.is_none() {
                        warn!(rule = %ctx.rule_name, device = %device, "Rule '{}' stopped fading {device}: homeCore has no MQTT publish connection in this context; the fade ends here", ctx.rule_name);
                        break;
                    }
                    publish_device_command(&ctx, &device_id, state, rule_change(&ctx, "rule"))
                        .await?;
                }
                debug!(rule = %ctx.rule_name, device = %device, "action: FadeDevice — complete");
            }

            // ── WaitForExpression ─────────────────────────────────────────────────
            Action::WaitForExpression {
                expression,
                poll_interval_ms,
                timeout_ms,
                hold_duration_ms,
            } => {
                let poll_ms = poll_interval_ms.unwrap_or(500);
                debug!(
                    rule = %ctx.rule_name, poll_ms, timeout_ms = ?timeout_ms,
                    hold_ms = ?hold_duration_ms, "action: WaitForExpression — waiting"
                );
                let device_cache = Arc::clone(&ctx.device_cache);
                let rule_name = ctx.rule_name.clone();
                let wait_fut = async move {
                    let mut hold_start: Option<Instant> = None;
                    // The last failure said, so each is said once. Read as
                    // "not yet" without a word, an expression with a typo
                    // waited for ever and nothing anywhere said why.
                    let mut said: Option<String> = None;
                    loop {
                        let snap = device_cache.snapshot();
                        let expr = expression.clone();
                        let checked = tokio::task::spawn_blocking(move || {
                            ScriptRuntime::new_with_devices(snap).eval_condition(&expr)
                        })
                        .await
                        .map_err(|e| format!("the check stopped: {e}"))
                        .and_then(|r| r.map_err(|e| format!("{e:#}")));
                        let result = match checked {
                            Ok(passed) => passed,
                            Err(why) => {
                                if said.as_deref() != Some(why.as_str()) {
                                    warn!(
                                        rule = %rule_name, expression = %crate::text::head(&expression, 120), error = %why,
                                        "Rule '{rule_name}' is waiting for an expression that can't be worked out: {why}. It counts as not yet true and is checked again every {poll_ms} ms{}; fix the expression if this is a mistake in it",
                                        if timeout_ms.is_some() { " until the step's timeout" } else { ", with no timeout, so the run waits until it is stopped" }
                                    );
                                    said = Some(why);
                                }
                                false
                            }
                        };

                        if result {
                            match hold_duration_ms {
                                None => break,
                                Some(hold_ms) => {
                                    let start = hold_start.get_or_insert_with(Instant::now);
                                    if start.elapsed().as_millis() as u64 >= hold_ms {
                                        break;
                                    }
                                }
                            }
                        } else {
                            hold_start = None;
                        }
                        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
                    }
                };
                let wait_fut = until_exit(&ctx.exit_flag, wait_fut);
                match timeout_ms {
                    Some(ms) => {
                        let _ = tokio::time::timeout(Duration::from_millis(ms), wait_fut).await;
                    }
                    None => wait_fut.await,
                }
                debug!(rule = %ctx.rule_name, "action: WaitForExpression — done");
            }
        }
        Ok(())
    }) // end Box::pin(async move { match action { ... } })
}

// ---------------------------------------------------------------------------
// Script side-effect executor
// ---------------------------------------------------------------------------

async fn execute_script_effect(
    effect: ScriptSideEffect,
    publish: Option<PublishHandle>,
    notify: Option<Arc<NotificationService>>,
    state_store: Option<StateStore>,
    correlation_id: Option<String>,
) -> Result<()> {
    match effect {
        ScriptSideEffect::SetDeviceState { device_id, state } => {
            let device = device_log_name(state_store.as_ref(), &device_id).await;
            debug!(device = %device, payload = %state, "RunScript: set_device_state");
            let change = DeviceChange::homecore("script").with_correlation_id(correlation_id);
            let payload = with_command_change_metadata(state, &change);
            match publish {
                Some(ph) => {
                    ph.publish_command(&device_id, serde_json::to_vec(&payload)?)
                        .await?
                }
                None => warn!(
                    %device_id,
                    "Script command to {device} was dropped: homeCore has no MQTT publish connection in this context, so the device was not told"
                ),
            }
        }

        ScriptSideEffect::Notify {
            channel,
            title,
            message,
        } => {
            debug!(channel, title, message, "RunScript: notify");
            match notify {
                Some(svc) => {
                    if let Err(e) = svc.notify(&channel, &title, &message).await {
                        warn!(channel, error = %e, "Script could not send notification '{title}' on channel {channel} ({e}); not retried, the script's other effects still apply");
                    }
                }
                None => warn!(
                    channel,
                    "Script did not send notification '{title}' on channel {channel}: homeCore has no notification service set up in this context; the message was dropped"
                ),
            }
        }

        ScriptSideEffect::PublishMqtt { topic, payload } => {
            debug!(topic, "RunScript: publish_mqtt");
            match publish {
                Some(ph) => ph.publish(&topic, payload.into_bytes()).await?,
                None => warn!(
                    topic,
                    "Script did not publish to MQTT topic {topic}: homeCore has no MQTT publish connection in this context; the message was dropped"
                ),
            }
        }

        ScriptSideEffect::CallService { method, url, body } => {
            let client = http_client();
            debug!(method, url, "RunScript: call_service");
            let req = match method.to_uppercase().as_str() {
                "GET" => client.get(&url),
                "POST" => {
                    let body_json: JsonValue =
                        serde_json::from_str(&body).unwrap_or(JsonValue::Null);
                    client.post(&url).json(&body_json)
                }
                other => return Err(anyhow!("RunScript: unsupported HTTP method '{other}'")),
            };
            let shown = crate::calendar_store::url_host(&url);
            match req.timeout(Duration::from_secs(10)).send().await {
                Ok(resp) if resp.status().is_success() => {
                    info!(method, host = %shown, status = %resp.status(), "Script call {method} {shown} answered {}", resp.status())
                }
                Ok(resp) => {
                    warn!(method, host = %shown, status = %resp.status(), "Script call {method} {shown} answered {}; not retried, the script's other effects still apply. Check the URL and body", resp.status())
                }
                Err(e) => {
                    let e = e.without_url();
                    warn!(method, host = %shown, error = %e, "Script call {method} {shown} failed ({e}); not retried, the script's other effects still apply")
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Human-readable summary of an action's target / content for trace output.
/// `wait`, or until the run is told to stop (Restart mode, ExitRule). A
/// wait with no timeout otherwise kept a restarted run alive for good, and
/// resumed it later to act on a world that had moved on.
async fn until_exit(exit: &AtomicBool, wait: impl std::future::Future<Output = ()>) {
    let stopped = async {
        while !exit.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    tokio::select! {
        _ = wait => {}
        _ = stopped => {}
    }
}

async fn action_description(ctx: Arc<ExecutorContext>, action: &Action) -> String {
    match action {
        Action::SetDeviceState {
            device_id,
            state,
            track_event_value,
        } => {
            let device = device_log_name(ctx.state.as_ref(), device_id).await;
            if *track_event_value {
                format!("{} ← (trigger value)", device)
            } else {
                format!("{} ← {}", device, state)
            }
        }
        Action::PublishMqtt { topic, .. } => format!("topic: {}", topic),
        Action::CallService { url, method, .. } => format!("{} {}", method, url),
        Action::FireEvent { event_type, .. } => format!("event: {}", event_type),
        Action::RunScript { script } => {
            let s = crate::text::head(script, 60);
            s.to_string()
        }
        Action::Notify {
            channel, message, ..
        } => {
            let m = crate::text::head(message, 60);
            format!("[{}] {}", channel, m)
        }
        Action::Delay {
            duration_secs,
            cancelable,
            cancel_key,
        } => {
            if *cancelable {
                format!(
                    "{}s (cancelable: {})",
                    duration_secs,
                    cancel_key.as_deref().unwrap_or("auto")
                )
            } else {
                format!("{}s", duration_secs)
            }
        }
        Action::Parallel { actions } => format!("{} actions", actions.len()),
        Action::RepeatUntil { max_iterations, .. } => match max_iterations {
            Some(n) => format!("max {} iterations", n),
            None => "no limit".into(),
        },
        Action::RepeatWhile { max_iterations, .. } => match max_iterations {
            Some(n) => format!("max {} iterations", n),
            None => "no limit".into(),
        },
        Action::RepeatCount { count, .. } => format!("{} times", count),
        Action::Conditional { condition, .. } => {
            format!(
                "if {}",
                condition.describe().chars().take(60).collect::<String>()
            )
        }
        Action::Comment { text } => text.clone(),
        Action::LogMessage { message, level } => match level {
            Some(l) => format!("[{:?}] {}", l, message),
            None => message.clone(),
        },
        Action::SetPrivateBoolean { name, value } => format!("{} = {}", name, value),
        Action::SetVariable { name, value, op } => match op {
            Some(VariableOp::Set) | None => format!("{} = {}", name, value),
            Some(o) => format!("{} {:?}= {}", name, o, value),
        },
        Action::PauseRule { rule_id } => rule_id.to_string(),
        Action::ResumeRule { rule_id } => rule_id.to_string(),
        Action::CancelDelays { key } => key.as_deref().unwrap_or("all").into(),
        Action::CancelRuleTimers { rule_id } => rule_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "self".into()),
        Action::RunRuleActions { rule_id } => rule_id.to_string(),
        Action::WaitForEvent {
            event_type,
            device_id,
            timeout_ms,
            ..
        } => {
            let what = if let Some(event_type) = event_type.as_deref() {
                event_type.to_string()
            } else if let Some(device_id) = device_id.as_deref() {
                device_log_name(ctx.state.as_ref(), device_id).await
            } else {
                "any".to_string()
            };
            match timeout_ms {
                Some(t) => format!("{} (timeout: {}ms)", what, t),
                None => what,
            }
        }
        Action::WaitForExpression {
            expression,
            timeout_ms,
            ..
        } => {
            let e = crate::text::head(expression, 60);
            match timeout_ms {
                Some(t) => format!("{} (timeout: {}ms)", e, t),
                None => e.into(),
            }
        }
        Action::StopRuleChain | Action::ExitRule => String::new(),
        Action::PingHost {
            host,
            count,
            timeout_ms,
            ..
        } => {
            let n = count.unwrap_or(1);
            let tms = timeout_ms.unwrap_or(3000);
            format!("{host} ({n}× / {tms}ms)")
        }
        Action::SetDeviceStatePerMode {
            device_id,
            modes,
            default_state,
        } => {
            let device = device_log_name(ctx.state.as_ref(), device_id).await;
            let mode_names: Vec<&str> = modes.iter().map(|e| e.mode.as_str()).collect();
            match default_state {
                Some(_) => format!("{} (modes: [{}] + default)", device, mode_names.join(", ")),
                None => format!("{} (modes: [{}])", device, mode_names.join(", ")),
            }
        }
        Action::CaptureDeviceState { key, device_ids } => {
            let mut devices = Vec::with_capacity(device_ids.len());
            for device_id in device_ids {
                devices.push(device_log_name(ctx.state.as_ref(), device_id).await);
            }
            format!("key={} devices=[{}]", key, devices.join(", "))
        }
        Action::RestoreDeviceState { key } => format!("key={}", key),
        Action::FadeDevice {
            device_id,
            duration_secs,
            steps,
            ..
        } => {
            let device = device_log_name(ctx.state.as_ref(), device_id).await;
            let n = steps
                .map(|s| s.to_string())
                .unwrap_or_else(|| duration_secs.to_string());
            format!("{} over {}s ({} steps)", device, duration_secs, n)
        }
        Action::DelayPerMode {
            modes,
            default_secs,
        } => {
            let mode_names: Vec<&str> = modes.iter().map(|e| e.mode.as_str()).collect();
            match default_secs {
                Some(d) => format!("modes: [{}] default: {}s", mode_names.join(", "), d),
                None => format!("modes: [{}]", mode_names.join(", ")),
            }
        }
        Action::SetHubVariable { name, value, op } => match op {
            Some(VariableOp::Set) | None => format!("hub.{} = {}", name, value),
            Some(o) => format!("hub.{} {:?}= {}", name, o, value),
        },
        Action::ActivateScenePerMode {
            modes,
            default_scene_id,
        } => {
            let mode_names: Vec<&str> = modes.iter().map(|e| e.mode.as_str()).collect();
            match default_scene_id {
                Some(id) => format!("modes: [{}] default: {}", mode_names.join(", "), id),
                None => format!("modes: [{}]", mode_names.join(", ")),
            }
        }
        Action::SetMode { mode_id, command } => format!("{} {:?}", mode_id, command),
        Action::ForEachAlert { actions, .. } => {
            format!("for each alert like that: {} steps", actions.len())
        }
        Action::PressAlert { alert_id } => {
            format!("press {}", alert_id.as_deref().unwrap_or("the alert"))
        }
        Action::WaitAlertCleared {
            alert_id,
            timeout_secs,
            ..
        } => format!(
            "until {} clears, at most {timeout_secs}s",
            alert_id.as_deref().unwrap_or("the alert")
        ),
        Action::AcknowledgeAlert { alert_id } => {
            format!("mark {} seen", alert_id.as_deref().unwrap_or("the alert"))
        }
        Action::SkipAlert { alert_id } => {
            format!("skip {}", alert_id.as_deref().unwrap_or("the alert"))
        }
        Action::IgnoreAlerts { minutes, .. } => match minutes {
            Some(m) => format!("ignore alerts like that for {m} min"),
            None => "ignore alerts like that".into(),
        },
        Action::RoomOn { room } => format!("turn on the lights in {room}"),
        Action::RoomOff { room } => format!("turn off the lights in {room}"),
        Action::PlayFromRotation {
            rotation_id,
            device_id,
        } => {
            let name = rotation_name(&ctx, *rotation_id).await;
            match device_id {
                Some(d) => format!(
                    "play the next from {name} on {}",
                    device_log_name(ctx.state.as_ref(), d).await
                ),
                None => format!("play the next from {name}"),
            }
        }
        Action::AdvanceRotation { rotation_id } => {
            format!("move {} on", rotation_name(&ctx, *rotation_id).await)
        }
    }
}

/// A rotation's name for a trace, or its id when it is gone.
async fn rotation_name(ctx: &ExecutorContext, id: Uuid) -> String {
    match &ctx.state {
        Some(store) => match store.get_rotation(id).await {
            Ok(Some(r)) => r.name,
            _ => id.to_string(),
        },
        None => id.to_string(),
    }
}

fn action_type_name(action: &Action) -> &'static str {
    match action {
        Action::SetDeviceState { .. } => "SetDeviceState",
        Action::PublishMqtt { .. } => "PublishMqtt",
        Action::CallService { .. } => "CallService",
        Action::FireEvent { .. } => "FireEvent",
        Action::RunScript { .. } => "RunScript",
        Action::Notify { .. } => "Notify",
        Action::Delay { .. } => "Delay",
        Action::Parallel { .. } => "Parallel",
        Action::RepeatUntil { .. } => "RepeatUntil",
        Action::RepeatWhile { .. } => "RepeatWhile",
        Action::RepeatCount { .. } => "RepeatCount",
        Action::Conditional { .. } => "Conditional",
        Action::StopRuleChain => "StopRuleChain",
        Action::ExitRule => "ExitRule",
        Action::Comment { .. } => "Comment",
        Action::LogMessage { .. } => "LogMessage",
        Action::SetPrivateBoolean { .. } => "SetPrivateBoolean",
        Action::SetVariable { .. } => "SetVariable",
        Action::PauseRule { .. } => "PauseRule",
        Action::ResumeRule { .. } => "ResumeRule",
        Action::CancelDelays { .. } => "CancelDelays",
        Action::CancelRuleTimers { .. } => "CancelRuleTimers",
        Action::RunRuleActions { .. } => "RunRuleActions",
        Action::WaitForEvent { .. } => "WaitForEvent",
        Action::WaitForExpression { .. } => "WaitForExpression",
        Action::SetDeviceStatePerMode { .. } => "SetDeviceStatePerMode",
        Action::PingHost { .. } => "PingHost",
        Action::CaptureDeviceState { .. } => "CaptureDeviceState",
        Action::RestoreDeviceState { .. } => "RestoreDeviceState",
        Action::FadeDevice { .. } => "FadeDevice",
        Action::DelayPerMode { .. } => "DelayPerMode",
        Action::SetHubVariable { .. } => "SetHubVariable",
        Action::ActivateScenePerMode { .. } => "ActivateScenePerMode",
        Action::SetMode { .. } => "SetMode",
        Action::ForEachAlert { .. } => "ForEachAlert",
        Action::PressAlert { .. } => "PressAlert",
        Action::WaitAlertCleared { .. } => "WaitAlertCleared",
        Action::AcknowledgeAlert { .. } => "AcknowledgeAlert",
        Action::SkipAlert { .. } => "SkipAlert",
        Action::IgnoreAlerts { .. } => "IgnoreAlerts",
        Action::RoomOn { .. } => "RoomOn",
        Action::RoomOff { .. } => "RoomOff",
        Action::PlayFromRotation { .. } => "PlayFromRotation",
        Action::AdvanceRotation { .. } => "AdvanceRotation",
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod alert_step_tests {
    use super::*;
    use hc_types::alert::{Alert, AlertAction, AlertActionTarget, AlertFilter, AlertKind};
    use hc_types::event::AlertSeverity;

    fn update(id: &str, device: &str) -> Alert {
        Alert {
            id: id.into(),
            kind: AlertKind::Plugin,
            device_id: device.into(),
            rule_id: None,
            message: format!("{device}: firmware 17.0.0 is out"),
            reason: "Firmware 17.0.0 is out".into(),
            severity: AlertSeverity::Info,
            raised_at: chrono::Utc::now(),
            acknowledged: None,
            plugin_id: Some("plugin.wled".into()),
            topic: Some("firmware_update".into()),
            key: Some("17.0.0".into()),
            action: Some(AlertAction {
                label: "Update…".into(),
                id: "install_firmware".into(),
                target: AlertActionTarget::Device,
                params: serde_json::json!({ "version": "17.0.0" }),
                confirm: true,
            }),
            device_plugin_id: Some("plugin.wled".into()),
            quiet: false,
        }
    }

    fn ctx_with(
        alerts: Vec<Alert>,
        started_by: Option<&Alert>,
    ) -> (Arc<ExecutorContext>, EventBus) {
        let handle = crate::alerts::AlertsHandle::new();
        handle.set_active_for_test(alerts);
        let bus = EventBus::new(64);
        let mut ctx = Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap();
        ctx.alerts = Some(handle);
        ctx.event_bus = Some(bus.clone());
        ctx.rule_name = "Install WLED updates at night".into();
        if let Some(a) = started_by {
            ctx.trigger_ctx.extra = Some(serde_json::json!({ "alert": a }));
        }
        (Arc::new(ctx), bus)
    }

    fn commands(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<(String, JsonValue)> {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let Event::DeviceCommandSent {
                device_id, command, ..
            } = e
            {
                out.push((device_id, command));
            }
        }
        out
    }

    #[tokio::test]
    async fn for_each_alert_presses_each_alert_s_own_button() {
        let (ctx, bus) = ctx_with(vec![update("a", "wled_1"), update("b", "wled_2")], None);
        let mut rx = bus.subscribe();
        let step = Action::ForEachAlert {
            filter: AlertFilter {
                topic: Some("firmware_update".into()),
                ..Default::default()
            },
            actions: vec![Action::PressAlert { alert_id: None }],
        };
        execute_actions_inner(vec![step], Arc::clone(&ctx), DeviceSnapshot::new(), 0)
            .await
            .unwrap();
        let sent = commands(&mut rx);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, "wled_1");
        assert_eq!(sent[1].0, "wled_2");
        assert_eq!(sent[0].1["action"], "install_firmware");
        assert_eq!(sent[0].1["version"], "17.0.0");
        // Afterwards, "the alert" is no longer the loop's.
        assert!(ctx.current_alert.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn an_alert_step_acts_on_the_alert_that_started_the_rule() {
        let a = update("a", "wled_1");
        let (ctx, bus) = ctx_with(vec![a.clone()], Some(&a));
        let mut rx = bus.subscribe();
        execute_actions_inner(
            vec![Action::PressAlert { alert_id: None }],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        )
        .await
        .unwrap();
        assert_eq!(commands(&mut rx).len(), 1);
        let text = fill_alert(
            "{alert.device_id} didn't come back on {alert.key} ({alert.severity})",
            &ctx,
        )
        .await;
        assert_eq!(text, "wled_1 didn't come back on 17.0.0 (info)");
        assert_eq!(fill_alert("no placeholders", &ctx).await, "no placeholders");
    }

    #[tokio::test]
    async fn waiting_for_an_alert_to_clear_runs_otherwise_when_it_doesn_t() {
        let a = update("a", "wled_1");
        let (ctx, _bus) = ctx_with(vec![a.clone()], Some(&a));
        let step = Action::WaitAlertCleared {
            alert_id: None,
            timeout_secs: 0,
            otherwise: vec![Action::ExitRule],
        };
        execute_actions_inner(vec![step], Arc::clone(&ctx), DeviceSnapshot::new(), 0)
            .await
            .unwrap();
        assert!(
            ctx.exit_flag.load(Ordering::SeqCst),
            "it didn't clear: otherwise ran"
        );

        // Already cleared: nothing to wait for, and otherwise doesn't run.
        let (ctx, _bus) = ctx_with(vec![], Some(&a));
        let step = Action::WaitAlertCleared {
            alert_id: None,
            timeout_secs: 5,
            otherwise: vec![Action::ExitRule],
        };
        execute_actions_inner(vec![step], Arc::clone(&ctx), DeviceSnapshot::new(), 0)
            .await
            .unwrap();
        assert!(!ctx.exit_flag.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn waiting_ends_when_the_alert_clears() {
        let a = update("a", "wled_1");
        let (ctx, bus) = ctx_with(vec![a.clone()], Some(&a));
        let step = Action::WaitAlertCleared {
            alert_id: None,
            timeout_secs: 30,
            otherwise: vec![Action::ExitRule],
        };
        let run = tokio::spawn(execute_actions_inner(
            vec![step],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        bus.publish(Event::AlertCleared {
            timestamp: chrono::Utc::now(),
            alert_id: "a".into(),
            device_id: "wled_1".into(),
            alert: None,
            reason: None,
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!ctx.exit_flag.load(Ordering::SeqCst));
    }

    /// When homeCore skipped events it was too busy to read, the wait ended
    /// as if the alert had cleared: the otherwise steps, the escalation,
    /// never ran for an alert that was still standing.
    #[tokio::test]
    async fn skipped_events_do_not_end_a_wait_for_an_alert_as_cleared() {
        let a = update("a", "wled_1");
        let (ctx, bus) = ctx_with(vec![a.clone()], Some(&a));
        let step = Action::WaitAlertCleared {
            alert_id: None,
            timeout_secs: 1,
            otherwise: vec![Action::ExitRule],
        };
        let run = tokio::spawn(execute_actions_inner(
            vec![step],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        // More than the bus holds, before the wait reads any.
        for n in 0..200 {
            bus.publish(Event::Custom {
                timestamp: chrono::Utc::now(),
                event_type: "noise".into(),
                payload: serde_json::json!({ "n": n }),
            })
            .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            ctx.exit_flag.load(Ordering::SeqCst),
            "still standing at the timeout: otherwise ran"
        );
    }

    /// Switched off (its device removed, say) while waiting: the run ends at
    /// once instead of at the timeout, and `otherwise` doesn't run.
    #[tokio::test]
    async fn a_stopped_run_stops_waiting_for_an_alert() {
        let a = update("a", "wled_1");
        let (ctx, bus) = ctx_with(vec![a.clone()], Some(&a));
        let mut rx = bus.subscribe();
        let step = Action::WaitAlertCleared {
            alert_id: None,
            timeout_secs: 3600,
            otherwise: vec![Action::PressAlert { alert_id: None }],
        };
        let run = tokio::spawn(execute_actions_inner(
            vec![step],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctx.exit_flag.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("stopped waiting")
            .unwrap()
            .unwrap();
        assert!(commands(&mut rx).is_empty(), "otherwise ran");
    }

    #[tokio::test]
    async fn acknowledging_marks_it_seen_and_says_so() {
        let a = update("a", "wled_1");
        let (ctx, bus) = ctx_with(vec![a.clone()], Some(&a));
        let mut rx = bus.subscribe();
        execute_actions_inner(
            vec![Action::AcknowledgeAlert { alert_id: None }],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        )
        .await
        .unwrap();
        let seen = ctx.alerts.as_ref().unwrap().get("a").unwrap();
        assert_eq!(
            seen.acknowledged.unwrap().by,
            "automation “Install WLED updates at night”"
        );
        let mut acked = false;
        while let Ok(e) = rx.try_recv() {
            acked |= matches!(e, Event::AlertAcknowledged { .. });
        }
        assert!(acked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn empty_snapshot() -> DeviceSnapshot {
        DeviceSnapshot::new()
    }

    fn check(json: serde_json::Value) -> IfCheck {
        serde_json::from_value(json).expect("an if/otherwise question")
    }

    #[tokio::test]
    async fn an_if_asks_checks_as_well_as_scripts() {
        let snap = DeviceSnapshot::from(HashMap::from([
            (
                "door".to_string(),
                serde_json::json!({ "open": true, "battery": 40 }),
            ),
            ("mode_night".to_string(), serde_json::json!({ "on": false })),
        ]));
        let yes = |j| {
            let s = snap.clone();
            async move { if_passes(&check(j), &s, None).await.unwrap() }
        };
        assert!(yes(serde_json::json!({ "DeviceState": { "device_id": "door", "attribute": "open", "op": "Eq", "value": true } })).await);
        assert!(!yes(serde_json::json!({ "DeviceState": { "device_id": "door", "attribute": "battery", "op": "Lt", "value": 20 } })).await);
        assert!(
            yes(serde_json::json!({ "ModeIs": { "mode_id": "mode_night", "on": false } })).await
        );
        assert!(yes(serde_json::json!({ "Or": { "conditions": [
            { "ModeIs": { "mode_id": "mode_night", "on": true } },
            { "Not": { "condition": { "DeviceState": { "device_id": "nowhere", "attribute": "on", "op": "Eq", "value": true } } } }
        ] } })).await);
        assert!(
            yes(serde_json::json!({ "TimeWindow": { "start": "00:00:00", "end": "23:59:59" } }))
                .await
        );
        assert!(
            yes(serde_json::json!(
                "device_state(\"door\")[\"open\"] == true"
            ))
            .await
        );
        let err = if_passes(
            &check(serde_json::json!({ "HubVariable": { "name": "x", "op": "Eq", "value": 1 } })),
            &snap,
            None,
        )
        .await;
        assert!(err.unwrap_err().to_string().contains("HubVariable"));
    }

    #[test]
    fn a_mirror_step_sends_the_reading_where_the_step_says() {
        let mut t = TriggerContext {
            attribute: Some("on".into()),
            value: Some(serde_json::json!(false)),
            ..Default::default()
        };
        // Another name: the lamp's `on` drives the keypad LED's `led`.
        assert_eq!(
            mirrored(&serde_json::json!({ "led": true }), &t),
            serde_json::json!({ "led": false })
        );
        // Nothing to put it in: under the reading's own name.
        assert_eq!(
            mirrored(&serde_json::json!({}), &t),
            serde_json::json!({ "on": false })
        );
        t.value = None;
        assert_eq!(
            mirrored(&serde_json::json!({ "on": true }), &t),
            serde_json::json!({ "on": true })
        );
    }

    #[tokio::test]
    async fn with_the_engines_judge_an_if_can_ask_anything_a_rule_can() {
        let hub = Arc::new(DashMap::<String, JsonValue>::new());
        hub.insert("alarm".into(), serde_json::json!("armed"));
        let h = Arc::clone(&hub);
        let judge: Judge = Arc::new(move |cond, _snap| {
            let h = Arc::clone(&h);
            Box::pin(async move {
                Ok(match cond {
                    Condition::HubVariable { name, value, .. } => {
                        h.get(&name).map(|v| v.clone()) == Some(value)
                    }
                    _ => false,
                })
            })
        });
        let snap = DeviceSnapshot::new();
        let ask = |v: &str| {
            serde_json::from_value::<IfCheck>(serde_json::json!(
                { "HubVariable": { "name": "alarm", "op": "Eq", "value": v } }
            ))
            .unwrap()
        };
        assert!(if_passes(&ask("armed"), &snap, Some(&judge)).await.unwrap());
        assert!(!if_passes(&ask("off"), &snap, Some(&judge)).await.unwrap());
    }

    pub(super) fn ra(action: Action) -> RuleAction {
        RuleAction {
            enabled: true,
            action,
        }
    }

    fn test_delay(secs: u64) -> RuleAction {
        ra(Action::Delay {
            duration_secs: secs,
            cancelable: false,
            cancel_key: None,
        })
    }

    #[tokio::test]
    async fn repeat_until_exits_when_condition_true_immediately() {
        let action = ra(Action::RepeatUntil {
            condition: "true".into(),
            actions: vec![test_delay(0).action],
            max_iterations: Some(10),
            interval_ms: None,
        });
        execute_actions(vec![action], ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn repeat_until_respects_max_iterations() {
        let action = ra(Action::RepeatUntil {
            condition: "false".into(),
            actions: vec![test_delay(0).action],
            max_iterations: Some(3),
            interval_ms: None,
        });
        execute_actions(vec![action], ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
    }

    /// A counter the loop body bumps, so a test can see how many passes ran.
    fn count_pass() -> Action {
        Action::SetHubVariable {
            name: "passes".into(),
            value: serde_json::json!(1),
            op: Some(hc_types::rule::VariableOp::Add),
        }
    }

    fn passes(ctx: &ExecutorContext) -> i64 {
        ctx.hub_vars
            .get("passes")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    }

    /// "Until" runs the body before it asks, so even a condition that is true
    /// from the start gets one pass, and a never-true one gets exactly
    /// `max_iterations`.
    #[tokio::test]
    async fn repeat_until_runs_first_and_then_checks() {
        for (condition, max, expected) in [("true", 10, 1), ("false", 3, 3)] {
            let ctx = ExecutorContext::for_test();
            let action = ra(Action::RepeatUntil {
                condition: condition.into(),
                actions: vec![count_pass()],
                max_iterations: Some(max),
                interval_ms: None,
            });
            execute_actions(vec![action], Arc::clone(&ctx), empty_snapshot())
                .await
                .unwrap();
            assert_eq!(passes(&ctx), expected, "until {condition}");
        }
    }

    /// The loops look at device states as they are now. Before, they read the
    /// snapshot from when the rule fired, so a loop waiting for a door to
    /// close ran to its limit however soon the door closed.
    #[tokio::test]
    async fn repeat_loops_see_device_changes_while_they_run() {
        let open = |v: bool| HashMap::from([("open".to_string(), serde_json::json!(v))]);
        for until in [true, false] {
            let ctx = ExecutorContext::for_test();
            ctx.device_cache.insert("door".into(), open(true));
            let cache = Arc::clone(&ctx.device_cache);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                cache.insert("door".into(), open(false));
            });
            let action = if until {
                Action::RepeatUntil {
                    condition: r#"device_state("door")["open"] == false"#.into(),
                    actions: vec![count_pass()],
                    max_iterations: Some(100),
                    interval_ms: Some(20),
                }
            } else {
                Action::RepeatWhile {
                    condition: r#"device_state("door")["open"] == true"#.into(),
                    actions: vec![count_pass()],
                    max_iterations: Some(100),
                    interval_ms: Some(20),
                }
            };
            execute_actions(vec![ra(action)], Arc::clone(&ctx), empty_snapshot())
                .await
                .unwrap();
            let n = passes(&ctx);
            assert!((1..20).contains(&n), "until={until}: {n} passes");
        }
    }

    /// Steps after a wait read the devices as they were when the rule fired:
    /// "wait, then if the door is still open" asked about the door of before
    /// the wait. Steps with no wait between them still share one view.
    #[tokio::test]
    async fn steps_after_a_wait_read_the_devices_as_they_are_now() {
        let open = |v: bool| HashMap::from([("open".to_string(), serde_json::json!(v))]);
        let if_open = || Action::Conditional {
            condition: IfCheck::Script(r#"device_state("door")["open"] == true"#.into()),
            then_actions: vec![count_pass()],
            else_if: vec![],
            else_actions: vec![],
        };
        let wait = || Action::WaitForExpression {
            expression: "false".into(),
            poll_interval_ms: Some(10),
            timeout_ms: Some(120),
            hold_duration_ms: None,
        };
        // The wait as a step of the rule, and inside an if.
        let held = || Action::Conditional {
            condition: IfCheck::Script("true".into()),
            then_actions: vec![wait()],
            else_if: vec![],
            else_actions: vec![],
        };
        for the_wait in [wait(), held()] {
            let ctx = ExecutorContext::for_test();
            ctx.device_cache.insert("door".into(), open(true));
            let fired = ctx.device_cache.snapshot();
            // The door closes before the rule runs its first step; the
            // steps before the wait still go by the rule's firing.
            ctx.device_cache.insert("door".into(), open(false));
            let steps = vec![ra(if_open()), ra(the_wait), ra(if_open())];
            execute_actions(steps, Arc::clone(&ctx), fired)
                .await
                .unwrap();
            assert_eq!(passes(&ctx), 1, "open at the firing, closed after the wait");
        }
    }

    /// When homeCore skipped events it was too busy to read, a wait for an
    /// event ended as if the event had come, and the rule carried on early.
    #[tokio::test]
    async fn skipped_events_do_not_end_a_wait_for_an_event() {
        let bus = EventBus::new(64);
        let mut ctx = Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap();
        ctx.event_bus = Some(bus.clone());
        let ctx = Arc::new(ctx);
        let steps = vec![
            ra(Action::WaitForEvent {
                event_type: Some("go".into()),
                device_id: None,
                attribute: None,
                timeout_ms: None,
            }),
            ra(count_pass()),
        ];
        let run = tokio::spawn(execute_actions(steps, Arc::clone(&ctx), empty_snapshot()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let send = |event_type: &str| {
            bus.publish(Event::Custom {
                timestamp: chrono::Utc::now(),
                event_type: event_type.into(),
                payload: serde_json::json!({}),
            })
            .unwrap();
        };
        // More than the bus holds, before the wait reads any.
        for _ in 0..200 {
            send("noise");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(passes(&ctx), 0, "the wait goes on");
        send("go");
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(passes(&ctx), 1);
    }

    /// A rule that runs itself stops at the depth limit. The depth used to
    /// start again at 0 inside every RunRuleActions, so this never ended.
    #[tokio::test]
    async fn rules_that_run_each_other_stop_at_the_depth_limit() {
        let id = Uuid::new_v4();
        let rule: hc_types::rule::Rule = ron::from_str(&format!(
            r#"Rule(id: "{id}", name: "loop", enabled: true, priority: 0,
                trigger: ManualTrigger,
                actions: [
                    RuleAction(action: SetHubVariable(name: "passes", value: 1, op: Some(Add))),
                    RuleAction(action: RunRuleActions(rule_id: "{id}")),
                ])"#
        ))
        .unwrap();
        let actions = rule.actions.clone();
        let ctx = Arc::new(ExecutorContext {
            rules_handle: Arc::new(crate::RuleSet::new(vec![rule])),
            ..Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap()
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            execute_actions(actions, Arc::clone(&ctx), empty_snapshot()),
        )
        .await
        .expect("a rule running itself must stop")
        .unwrap();
        // Depth 0 plus MAX_CALL_DEPTH nested runs.
        assert_eq!(passes(&ctx), i64::from(MAX_CALL_DEPTH) + 1);
    }

    #[tokio::test]
    async fn repeat_while_skips_body_when_false() {
        let action = ra(Action::RepeatWhile {
            condition: "false".into(),
            actions: vec![test_delay(0).action],
            max_iterations: Some(5),
            interval_ms: None,
        });
        execute_actions(vec![action], ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn repeat_count_runs_exact_iterations() {
        // Verify it completes without error for count=3
        let action = ra(Action::RepeatCount {
            count: 3,
            actions: vec![test_delay(0).action],
            interval_ms: None,
        });
        execute_actions(vec![action], ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn exit_rule_stops_action_sequence() {
        // ExitRule should prevent the second Comment from executing (no panic / infinite loop).
        let actions = vec![
            ra(Action::ExitRule),
            ra(Action::Comment {
                text: "should not reach here".into(),
            }),
        ];
        execute_actions(actions, ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delay_action_completes() {
        execute_actions(
            vec![test_delay(1)],
            ExecutorContext::for_test(),
            empty_snapshot(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn set_variable_add() {
        let ctx = ExecutorContext::for_test();
        let actions = vec![
            ra(Action::SetVariable {
                name: "x".into(),
                value: serde_json::json!(5_i64),
                op: None,
            }),
            ra(Action::SetVariable {
                name: "x".into(),
                value: serde_json::json!(3_i64),
                op: Some(VariableOp::Add),
            }),
        ];
        execute_actions(actions, Arc::clone(&ctx), empty_snapshot())
            .await
            .unwrap();
        let val = ctx
            .rule_vars
            .get(&(Uuid::nil(), "x".into()))
            .map(|v| v.clone());
        assert_eq!(val, Some(serde_json::json!(8_i64)));
    }

    #[tokio::test]
    async fn set_private_boolean() {
        let ctx = ExecutorContext::for_test();
        let actions = vec![ra(Action::SetPrivateBoolean {
            name: "armed".into(),
            value: true,
        })];
        execute_actions(actions, Arc::clone(&ctx), empty_snapshot())
            .await
            .unwrap();
        let val = ctx
            .priv_bools
            .get(&(Uuid::nil(), "armed".into()))
            .map(|v| *v);
        assert_eq!(val, Some(true));
    }

    #[tokio::test]
    async fn conditional_else_if_branch() {
        let actions = vec![ra(Action::Conditional {
            condition: "false".into(),
            then_actions: vec![],
            else_if: vec![hc_types::rule::ConditionalBranch {
                condition: "true".into(),
                actions: vec![Action::LogMessage {
                    message: "else_if branch".into(),
                    level: None,
                }],
            }],
            else_actions: vec![],
        })];
        execute_actions(actions, ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
    }

    fn call_service_action(url: &str, method: &str) -> RuleAction {
        ra(Action::CallService {
            url: url.to_string(),
            method: method.to_string(),
            body: serde_json::Value::Null,
            timeout_ms: None,
            retries: None,
            response_event: None,
        })
    }

    #[tokio::test]
    async fn call_service_success() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/hook")
            .with_status(200)
            .create_async()
            .await;
        let action = ra(Action::CallService {
            url: format!("{}/hook", server.url()),
            method: "POST".into(),
            body: serde_json::json!({"key": "val"}),
            timeout_ms: None,
            retries: None,
            response_event: None,
        });
        execute_actions(vec![action], ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn call_service_4xx_returns_error() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/gone")
            .with_status(404)
            .create_async()
            .await;
        let result = execute_actions(
            vec![call_service_action(
                &format!("{}/gone", server.url()),
                "GET",
            )],
            ExecutorContext::for_test(),
            empty_snapshot(),
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn call_service_retries_on_5xx_then_succeeds() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("POST", "/retry")
            .with_status(500)
            .create_async()
            .await;
        let _m2 = server
            .mock("POST", "/retry")
            .with_status(200)
            .create_async()
            .await;
        let action = ra(Action::CallService {
            url: format!("{}/retry", server.url()),
            method: "POST".into(),
            body: serde_json::Value::Null,
            timeout_ms: None,
            retries: Some(1),
            response_event: None,
        });
        execute_actions(vec![action], ExecutorContext::for_test(), empty_snapshot())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn call_service_exhausts_retries_returns_error() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("GET", "/fail")
            .with_status(500)
            .create_async()
            .await;
        let _m2 = server
            .mock("GET", "/fail")
            .with_status(500)
            .create_async()
            .await;
        let action = ra(Action::CallService {
            url: format!("{}/fail", server.url()),
            method: "GET".into(),
            body: serde_json::Value::Null,
            timeout_ms: None,
            retries: Some(1),
            response_event: None,
        });
        let result =
            execute_actions(vec![action], ExecutorContext::for_test(), empty_snapshot()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn call_service_unsupported_method_returns_error() {
        let result = execute_actions(
            vec![call_service_action("http://localhost/x", "CONNECT")],
            ExecutorContext::for_test(),
            empty_snapshot(),
        )
        .await;
        assert!(result.is_err());
    }

    /// Two runs of a rule waiting under one cancel_key: a cancel stops both,
    /// and neither run's end takes the other's entry away.
    #[tokio::test]
    async fn delays_sharing_a_cancel_key_are_all_cancelled() {
        let ctx = ExecutorContext::for_test();
        let delay = || {
            ra(Action::Delay {
                duration_secs: 3600,
                cancelable: true,
                cancel_key: Some("off".into()),
            })
        };
        let a = tokio::spawn(execute_actions(
            vec![delay()],
            Arc::clone(&ctx),
            empty_snapshot(),
        ));
        let b = tokio::spawn(execute_actions(
            vec![delay()],
            Arc::clone(&ctx),
            empty_snapshot(),
        ));
        while ctx.delay_registry.len() < 2 {
            tokio::task::yield_now().await;
        }
        execute_actions(
            vec![ra(Action::CancelDelays {
                key: Some("off".into()),
            })],
            Arc::clone(&ctx),
            empty_snapshot(),
        )
        .await
        .unwrap();
        let both = tokio::time::timeout(Duration::from_secs(5), async {
            a.await.unwrap().unwrap();
            b.await.unwrap().unwrap();
        });
        both.await.expect("both delays were cancelled");
        assert!(ctx.delay_registry.is_empty());
    }

    /// A run told to stop (Restart mode, ExitRule) leaves a wait that has no
    /// timeout, rather than staying alive for good.
    #[tokio::test]
    async fn a_wait_ends_when_the_run_is_stopped() {
        let ctx = ExecutorContext::for_test();
        let flag = Arc::clone(&ctx.exit_flag);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            flag.store(true, Ordering::SeqCst);
        });
        let wait = ra(Action::WaitForExpression {
            expression: "false".into(),
            poll_interval_ms: Some(50),
            hold_duration_ms: None,
            timeout_ms: None,
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            execute_actions(vec![wait], ctx, empty_snapshot()),
        )
        .await
        .expect("the wait ended")
        .unwrap();
    }
}

#[cfg(test)]
mod picture_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;

    /// Each notification sent: its words, and its picture said in a line.
    type Sent = Arc<StdMutex<Vec<(String, Option<String>)>>>;

    /// A notification channel that keeps what it was sent.
    struct Kept(Sent);

    #[async_trait::async_trait]
    impl hc_notify::NotifyChannel for Kept {
        async fn send(&self, _title: &str, message: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push((message.to_string(), None));
            Ok(())
        }
        async fn send_picture(
            &self,
            _title: &str,
            message: &str,
            picture: &hc_notify::Picture,
        ) -> anyhow::Result<()> {
            self.0.lock().unwrap().push((
                message.to_string(),
                Some(format!(
                    "{} {} {}",
                    picture.name,
                    picture.mime,
                    picture.bytes.len()
                )),
            ));
            Ok(())
        }
    }

    /// A plugin's files: each path asked for is three bytes, and is remembered.
    struct Files(Arc<StdMutex<Vec<String>>>);

    impl crate::pictures::PluginFiles for Files {
        fn fetch(&self, device_id: &str, path: &str) -> crate::pictures::FetchFuture {
            self.0.lock().unwrap().push(format!("{device_id} {path}"));
            Box::pin(async { Ok(vec![0xff, 0xd8, 0xff]) })
        }
    }

    fn ctx(files: Option<Files>) -> (Arc<ExecutorContext>, Sent) {
        let kept = Arc::new(StdMutex::new(Vec::new()));
        let mut svc = NotificationService::new();
        svc.register("phone", Kept(Arc::clone(&kept)));
        let slot: crate::pictures::PluginFilesSlot = Default::default();
        if let Some(f) = files {
            let _ = slot.set(Arc::new(f));
        }
        let base = Arc::try_unwrap(ExecutorContext::for_test())
            .ok()
            .expect("one owner");
        let ctx = Arc::new(ExecutorContext {
            notify: Some(Arc::new(svc)),
            plugin_files: slot,
            ..base
        });
        ctx.device_cache.insert(
            "cam".into(),
            HashMap::from([("snapshot".to_string(), json!("snap/cam-1.jpg"))]),
        );
        (ctx, kept)
    }

    fn notify(picture_from: Option<&str>) -> Action {
        Action::Notify {
            channel: "phone".into(),
            message: "Someone at the door".into(),
            title: None,
            picture_from: picture_from.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn a_notification_carries_a_fresh_picture_from_the_camera() {
        let fetched = Arc::new(StdMutex::new(Vec::new()));
        let (ctx, kept) = ctx(Some(Files(Arc::clone(&fetched))));
        // The camera takes the new still a moment after it's asked.
        let cache = Arc::clone(&ctx.device_cache);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            cache.insert(
                "cam".into(),
                HashMap::from([("snapshot".to_string(), json!("snap/cam-2.jpg"))]),
            );
        });
        execute_actions_inner(
            vec![notify(Some("cam"))],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        )
        .await
        .unwrap();
        assert_eq!(
            *fetched.lock().unwrap(),
            vec!["cam snap/cam-2.jpg".to_string()]
        );
        assert_eq!(
            *kept.lock().unwrap(),
            vec![(
                "Someone at the door".to_string(),
                Some("cam-2.jpg image/jpeg 3".to_string())
            )]
        );
    }

    #[tokio::test]
    async fn without_a_way_to_fetch_pictures_the_words_still_go() {
        let (ctx, kept) = ctx(None);
        execute_actions_inner(
            vec![notify(Some("cam"))],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        )
        .await
        .unwrap();
        assert_eq!(
            *kept.lock().unwrap(),
            vec![("Someone at the door".to_string(), None)]
        );
    }
}

#[cfg(test)]
mod room_step_tests {
    use super::*;
    use hc_types::device::{Area, DeviceState};

    async fn house() -> (tempfile::TempDir, StateStore, Area) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let (room, _) = crate::rooms::create(&store, None, "Living Room")
            .await
            .unwrap();
        for (id, on) in [("lamp", true), ("ceiling", false)] {
            let mut d = DeviceState::new(id, id, "plugin.test");
            d.device_type = Some("light".into());
            d.area = Some("living_room".into());
            d.attributes.insert("on".into(), serde_json::json!(on));
            store.upsert_device(&d).await.unwrap();
        }
        (dir, store, room)
    }

    fn ctx(store: &StateStore) -> (Arc<ExecutorContext>, EventBus) {
        let bus = EventBus::new(64);
        let mut ctx = Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap();
        ctx.state = Some(store.clone());
        ctx.event_bus = Some(bus.clone());
        ctx.rule_name = "Movie time".into();
        (Arc::new(ctx), bus)
    }

    #[tokio::test]
    async fn room_off_in_a_rule_turns_the_room_s_lights_off_and_saves_them() {
        let (_dir, store, room) = house().await;
        let (ctx, bus) = ctx(&store);
        let mut rx = bus.subscribe();

        execute_actions_inner(
            vec![Action::RoomOff {
                room: "living room".into(),
            }],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        )
        .await
        .unwrap();

        let mut commands = Vec::new();
        let mut announced = false;
        while let Ok(e) = rx.try_recv() {
            match e {
                Event::DeviceCommandSent {
                    device_id,
                    command,
                    source,
                    ..
                } => {
                    assert_eq!(source, "rule");
                    assert_eq!(command["on"], serde_json::json!(false));
                    commands.push(device_id);
                }
                Event::RoomLightsChanged {
                    room_id,
                    on,
                    snapshot_saved,
                    source,
                    ..
                } => {
                    assert_eq!(room_id, room.id);
                    assert!(!on && snapshot_saved);
                    assert_eq!(source, "rule");
                    announced = true;
                }
                _ => {}
            }
        }
        assert_eq!(commands, vec!["ceiling", "lamp"]);
        assert!(announced);
        let saved = store.room_lights_get(room.id).await.unwrap().unwrap();
        assert!(saved.lights.iter().any(|l| l.device_id == "lamp" && l.on));
    }

    #[tokio::test]
    async fn room_on_in_a_rule_finds_the_room_by_id_and_a_missing_room_does_nothing() {
        let (_dir, store, room) = house().await;
        let (ctx, bus) = ctx(&store);
        let mut rx = bus.subscribe();

        execute_actions_inner(
            vec![
                Action::RoomOn {
                    room: "attic".into(),
                },
                Action::RoomOn {
                    room: room.id.to_string(),
                },
            ],
            Arc::clone(&ctx),
            DeviceSnapshot::new(),
            0,
        )
        .await
        .unwrap();

        let mut commands = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let Event::DeviceCommandSent { device_id, .. } = e {
                commands.push(device_id);
            }
        }
        // Nothing saved yet, so every light in the room comes on.
        assert_eq!(commands, vec!["ceiling", "lamp"]);
    }
}

#[cfg(test)]
mod unwell_plugin_tests {
    use super::tests::{empty_snapshot, ra};
    use super::*;
    use hc_types::device::DeviceState;

    /// A rule's step that sends to a device whose plugin keeps being knocked
    /// off the broker says so in its history, rather than "done".
    #[tokio::test]
    async fn a_command_to_a_failing_plugins_device_is_a_warning_not_ok() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        for (id, plugin) in [("lamp", "plugin.hue"), ("keypad", "plugin.lutron")] {
            store
                .upsert_device(&DeviceState::new(id, id, plugin))
                .await
                .unwrap();
        }
        let alerts = crate::alerts::AlertsHandle::new();
        let now = chrono::Utc::now();
        alerts.set_knocked(std::collections::BTreeMap::from([(
            "plugin.hue".to_string(),
            crate::plugin_health::Knocked {
                count: 150,
                first: now - chrono::Duration::minutes(5),
                last: now,
            },
        )]));
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut ctx = Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap();
        ctx.state = Some(store.clone());
        ctx.alerts = Some(alerts);
        ctx.trace = Some(Arc::clone(&trace));

        let set = |id: &str| {
            ra(Action::SetDeviceState {
                device_id: id.into(),
                state: serde_json::json!({"on": true}),
                track_event_value: false,
            })
        };
        execute_actions(
            vec![set("lamp"), set("keypad")],
            Arc::new(ctx),
            empty_snapshot(),
        )
        .await
        .unwrap();

        let trace = trace.lock().unwrap();
        match &trace[0].outcome {
            ActionOutcome::Warning { message } => {
                assert!(
                    message.starts_with("sent, but Hue can't act on it: Keeps being knocked off")
                )
            }
            other => panic!("expected a warning, got {other:?}"),
        }
        assert!(matches!(trace[1].outcome, ActionOutcome::Ok));
    }

    /// Each command a step sends to a plugin's device is held to see it
    /// work, against that step's place in the trace; core's own devices
    /// aren't.
    #[tokio::test]
    async fn a_step_s_commands_are_held_against_its_place_in_the_trace() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        for (id, plugin) in [("lamp", "plugin.hue"), ("timer_tea", "core.glue")] {
            store.upsert_device(&off_device(id, plugin)).await.unwrap();
        }
        let alerts = crate::alerts::AlertsHandle::new();
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut ctx = Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap();
        ctx.state = Some(store.clone());
        ctx.alerts = Some(alerts.clone());
        ctx.trace = Some(Arc::clone(&trace));
        let ctx = Arc::new(ctx);
        let set = |id: &str| {
            ra(Action::SetDeviceState {
                device_id: id.into(),
                state: serde_json::json!({"on": true}),
                track_event_value: false,
            })
        };
        execute_actions(
            vec![set("timer_tea"), set("lamp")],
            Arc::clone(&ctx),
            empty_snapshot(),
        )
        .await
        .unwrap();

        let held = ctx.confirm.take();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].0, 1);
        assert_eq!(held[0].1[0].device_id, "lamp");
        assert_eq!(alerts.commands().pending_count(), 1);
        alerts
            .commands()
            .state_seen("lamp", &serde_json::json!({"on": true}));
        let settled = crate::command_confirm::settle(held).await;
        assert_eq!(
            settled[0].1.confirmation,
            crate::command_confirm::StepConfirmation::Confirmed
        );
    }

    /// A device of `plugin` that reports itself off.
    fn off_device(id: &str, plugin: &str) -> DeviceState {
        let mut d = DeviceState::new(id, id, plugin);
        d.attributes.insert("on".into(), serde_json::json!(false));
        d.attributes
            .insert("brightness_pct".into(), serde_json::json!(10));
        d
    }

    /// A scene step sends a `{"actions": [...]}` entry one command at a
    /// time, in order, as the API does; each is held as the scene's, as its
    /// step wrote it — without the `_hc` metadata it is sent with.
    #[tokio::test]
    async fn a_scene_step_sends_and_holds_each_of_a_device_s_commands() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        store
            .upsert_device(&off_device("lamp", "plugin.hue"))
            .await
            .unwrap();
        let scene = hc_types::rule::Scene {
            id: Uuid::new_v4(),
            name: "Evening".into(),
            states: HashMap::from([(
                "lamp".to_string(),
                serde_json::json!({"actions": [{"on": true}, {"brightness_pct": 40}]}),
            )]),
        };
        store.upsert_scene(&scene).await.unwrap();
        let alerts = crate::alerts::AlertsHandle::new();
        let mut ctx = Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap();
        ctx.state = Some(store.clone());
        ctx.alerts = Some(alerts.clone());
        ctx.correlation_id = Some("run-1".into());
        let ctx = Arc::new(ctx);
        execute_actions(
            vec![ra(Action::ActivateScenePerMode {
                modes: vec![],
                default_scene_id: Some(scene.id),
            })],
            Arc::clone(&ctx),
            empty_snapshot(),
        )
        .await
        .unwrap();

        let commands = alerts.commands();
        assert_eq!(commands.pending_count(), 2);
        // Oldest first: the two failures name the commands in order.
        commands.result("lamp", false, None, Some("one".into()));
        commands.result("lamp", false, None, Some("two".into()));
        let sent: Vec<_> = commands
            .not_confirmed()
            .into_iter()
            .map(|e| match e {
                Event::DeviceCommandUnconfirmed {
                    command,
                    source,
                    source_id,
                    correlation_id,
                    message,
                    ..
                } => (command, source, source_id, correlation_id, message),
                other => panic!("{other:?}"),
            })
            .collect();
        let sid = Some(scene.id.to_string());
        let run = Some("run-1".to_string());
        assert_eq!(
            sent,
            [
                (
                    serde_json::json!({"on": true}),
                    "scene".to_string(),
                    sid.clone(),
                    run.clone(),
                    "one".to_string()
                ),
                (
                    serde_json::json!({"brightness_pct": 40}),
                    "scene".to_string(),
                    sid,
                    run,
                    "two".to_string()
                ),
            ]
        );
    }
}

#[cfg(test)]
mod scene_step_tests {
    use super::*;

    /// A rule whose scene was deleted showed its step as "ok": the only
    /// sign was a log line, so the run looked as if the scene had played.
    #[tokio::test]
    async fn a_missing_scene_is_a_warning_on_its_step() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let mut ctx = Arc::try_unwrap(ExecutorContext::for_test()).ok().unwrap();
        ctx.state = Some(state);
        let trace = Arc::new(std::sync::Mutex::new(Vec::new()));
        ctx.trace = Some(Arc::clone(&trace));
        let gone = Uuid::new_v4();
        execute_actions(
            vec![tests::ra(Action::ActivateScenePerMode {
                modes: vec![],
                default_scene_id: Some(gone),
            })],
            Arc::new(ctx),
            DeviceSnapshot::new(),
        )
        .await
        .unwrap();
        let trace = trace.lock().unwrap();
        match &trace[0].outcome {
            ActionOutcome::Warning { message } => {
                assert!(message.contains("not found"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }
}
