//! Timer helper devices — virtual countdown timers for automation rules.
//!
//! Timers appear as first-class devices in the state store (`plugin_id = "core.glue"`,
//! `device_type = "timer"`).
//! They accept commands on the standard `homecore/devices/core/<local>/cmd` MQTT topic,
//! and emit `DeviceStateChanged` events on the internal bus so the rule engine
//! can trigger on timer state transitions.
//!
//! # Creating a timer
//!
//! `POST /api/v1/glue` with `{"type": "timer", "id": "core.timer_garage_close", "name": "Garage close delay"}`
//! creates the device `core.timer_garage_close`.
//!
//! # Commands  (PATCH /api/v1/devices/core.timer_garage_close/state)
//!
//! ```json
//! { "command": "start",   "duration_secs": 600, "label": "optional", "repeat": false }
//!   (duration_secs and repeat optional: left out, the timer's own — `default_secs`, `repeat`)
//! { "command": "pause" }
//! { "command": "resume" }
//! { "command": "cancel" }
//! { "command": "restart" }
//! { "command": "extend",  "duration_secs": 300 }
//! ```
//!
//! `extend` adds time to a running or paused timer, as "five more minutes"
//! does; the next cycle of a repeating one is its usual length.
//!
//! # States
//!
//! ```text
//! idle --start--> running --elapsed--> finished
//!                    |                   |
//!                  pause             (repeat: start new cycle)
//!                    v
//!                 paused --resume--> running
//!
//!  cancel from any state -> cancelled
//! ```
//!
//! # Rule integration
//!
//! ```toml
//! [[triggers]]
//! type      = "DeviceStateChanged"
//! device_id = "core.timer_garage_close"
//! attribute = "state"
//!
//! [[conditions]]
//! type      = "DeviceState"
//! device_id = "core.timer_garage_close"
//! attribute = "state"
//! op        = "eq"
//! value     = "finished"
//! ```

use chrono::Utc;
use hc_state::StateStore;
use hc_types::device::{extract_change_from_command_payload, DeviceChange};
use hc_types::event::Event;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::core_mqtt::{CmdFailure, CmdOutcome, CoreAnswers};
use crate::EventBus;

pub const TIMER_ID_PREFIX: &str = "timer_";

/// Numbers timer tasks; see [`TimerHandle::seq`].
static TIMER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Command payload
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum TimerCommand {
    Start {
        /// This run's length. Left out, the timer's own (`default_secs`).
        #[serde(default)]
        duration_secs: Option<u64>,
        #[serde(default)]
        label: Option<String>,
        /// Left out, the timer's own setting — a start no longer turns
        /// "start again when it finishes" off.
        #[serde(default)]
        repeat: Option<bool>,
    },
    Pause,
    Resume,
    Cancel,
    /// Reset to full duration and restart immediately.
    Restart,
    /// Add time to what's left.
    Extend {
        duration_secs: u64,
    },
}

// ---------------------------------------------------------------------------
// Per-timer task control
// ---------------------------------------------------------------------------

enum TimerCtrl {
    Cancel,
}

struct TimerHandle {
    /// Which task this is: a task acts only while its handle is the one held.
    seq: u64,
    /// Full configured duration — needed for Restart without re-reading state.
    duration_secs: u64,
    ctrl_tx: mpsc::Sender<TimerCtrl>,
    _join: JoinHandle<()>,
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

pub struct TimerManager {
    bus: EventBus,
    pub_bus: EventBus,
    state: StateStore,
    handles: Arc<RwLock<HashMap<String, TimerHandle>>>,
    answers: CoreAnswers,
}

impl TimerManager {
    pub fn new(bus: EventBus, pub_bus: EventBus, state: StateStore) -> Self {
        Self {
            bus,
            pub_bus,
            state,
            handles: Arc::new(RwLock::new(HashMap::new())),
            answers: CoreAnswers::none(),
        }
    }

    /// Where how each command went is said (its `cmd/result`).
    pub fn with_answers(mut self, answers: CoreAnswers) -> Self {
        self.answers = answers;
        self
    }

    /// Reconstruct running timers from persisted state, then listen for commands.
    /// Call `tokio::spawn(manager.start())`.
    pub async fn start(self) {
        // Subscribed first: a command sent while running timers are put
        // back is carried out after, not lost.
        let mut rx = self.bus.subscribe();
        self.reconstruct_timers().await;
        info!("Timers started: running timers from before the restart are resumed, and timer commands are taken from now on");
        loop {
            match rx.recv().await {
                Ok(Event::MqttMessage { topic, payload, .. }) => {
                    if let Some(device_id) = parse_timer_cmd_topic(&topic) {
                        let command = crate::glue::action_as_command(&payload);
                        let outcome = self.handle_cmd(&device_id, &command).await;
                        self.answers.answer(&device_id, &payload, outcome);
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!("Timers fell behind the event bus by {n} events; any timer commands among them are lost and must be sent again");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    // -----------------------------------------------------------------------
    // Startup reconstruction
    // -----------------------------------------------------------------------

    async fn reconstruct_timers(&self) {
        let devices = match self.state.list_devices().await {
            Ok(d) => d,
            Err(e) => {
                warn!(error = %e, "Could not list devices to resume timers at startup: {e}. Timers that were running stay shown as running but will not finish; start them again");
                return;
            }
        };

        for dev in devices {
            let is_timer = dev.plugin_id == "core.glue"
                && crate::core_ids::is_core_kind(&dev.device_id, TIMER_ID_PREFIX);
            if !is_timer {
                continue;
            }
            let state_str = dev
                .attributes
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("idle");

            match state_str {
                "running" => {
                    let duration_secs = dev
                        .attributes
                        .get("duration_secs")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let started_at = dev
                        .attributes
                        .get("started_at")
                        .and_then(|v| v.as_str())
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&Utc));
                    let remaining_secs = if let Some(started) = started_at {
                        let elapsed = (Utc::now() - started).num_seconds().max(0) as u64;
                        duration_secs.saturating_sub(elapsed)
                    } else {
                        duration_secs
                    };
                    let repeat = dev
                        .attributes
                        .get("repeat")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);

                    if remaining_secs > 0 {
                        info!(
                            device_id = %dev.device_id,
                            remaining_secs,
                            "Timer {} was running before homeCore stopped; resuming it with {remaining_secs} s left",
                            dev.device_id
                        );
                        self.spawn_timer_task(
                            &dev.device_id,
                            remaining_secs,
                            duration_secs,
                            repeat,
                        )
                        .await;
                    } else {
                        info!(
                            device_id = %dev.device_id,
                            "Timer {} ran out while homeCore was stopped; marking it finished now",
                            dev.device_id
                        );
                        if let Err(e) = self
                            .set_state(
                                &dev.device_id,
                                "finished",
                                None,
                                DeviceChange::homecore("timer_manager"),
                            )
                            .await
                        {
                            warn!(device_id = %dev.device_id, error = %e, "Could not mark timer {} finished after it ran out while homeCore was stopped: {e}. It stays shown as running; start or cancel it again", dev.device_id);
                        } else if repeat && duration_secs > 0 {
                            // A repeating timer goes round again, as it does
                            // when it runs out with homeCore up. Left
                            // finished, whatever its rounds drove stopped at
                            // every upgrade until someone started it by hand.
                            info!(
                                device_id = %dev.device_id,
                                "Timer {} repeats; starting its next round of {duration_secs} s",
                                dev.device_id
                            );
                            reset_for_repeat(
                                &dev.device_id,
                                duration_secs,
                                &self.state,
                                &self.pub_bus,
                            )
                            .await;
                            self.spawn_timer_task(
                                &dev.device_id,
                                duration_secs,
                                duration_secs,
                                true,
                            )
                            .await;
                        }
                    }
                }
                "paused" => {
                    debug!(
                        device_id = %dev.device_id,
                        "TimerManager: paused timer — waiting for resume command"
                    );
                }
                _ => {} // idle / finished / cancelled — nothing to do
            }
        }
    }

    // -----------------------------------------------------------------------
    // Command dispatch
    // -----------------------------------------------------------------------

    async fn handle_cmd(&self, device_id: &str, payload: &[u8]) -> CmdOutcome {
        let value: serde_json::Value = match serde_json::from_slice(payload) {
            Ok(c) => c,
            Err(e) => return Err(CmdFailure::bad_payload(format!("not a timer command: {e}"))),
        };
        let change = extract_change_from_command_payload(&value).unwrap_or_default();
        let cmd: TimerCommand = match serde_json::from_value(value) {
            Ok(c) => c,
            Err(e) => return Err(CmdFailure::bad_payload(format!("not a timer command: {e}"))),
        };
        debug!(%device_id, ?cmd, "Timer command received");

        match cmd {
            TimerCommand::Start {
                duration_secs,
                label,
                repeat,
            } => {
                // The timer's own length and repeat, as its helper settings
                // say: `default_secs` (older timers only have `duration_secs`,
                // which was their own until a start overwrote it).
                let attrs = match self.state.get_device(device_id).await {
                    Ok(Some(dev)) => dev.attributes,
                    Ok(None) => {
                        return Err(CmdFailure::not_found(format!("no timer {device_id}")));
                    }
                    Err(e) => {
                        return Err(CmdFailure::internal(format!(
                            "could not read the timer: {e}"
                        )));
                    }
                };
                let num = |k: &str| attrs.get(k).and_then(|v| v.as_u64());
                let own_secs = num("default_secs").or_else(|| num("duration_secs"));
                let Some(duration_secs) = duration_secs.or(own_secs).filter(|s| *s > 0) else {
                    return Err(CmdFailure::bad_payload(
                        "start needs duration_secs: the timer has no length of its own",
                    ));
                };
                let repeat = repeat
                    .or_else(|| attrs.get("repeat").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                self.cancel_task(device_id).await;
                let mut extra: HashMap<&str, serde_json::Value> = HashMap::new();
                extra.insert("duration_secs", serde_json::json!(duration_secs));
                extra.insert("remaining_secs", serde_json::json!(duration_secs));
                extra.insert("repeat", serde_json::json!(repeat));
                if let Some(own) = own_secs {
                    extra.insert("default_secs", serde_json::json!(own));
                }
                if let Some(lbl) = label {
                    extra.insert("label", serde_json::json!(lbl));
                }
                self.set_state(device_id, "running", Some(extra), change.clone())
                    .await?;
                self.spawn_timer_task(device_id, duration_secs, duration_secs, repeat)
                    .await;
            }

            TimerCommand::Pause => {
                let has_task = self.handles.read().await.contains_key(device_id);
                if !has_task {
                    return Err(CmdFailure::invalid_state("the timer isn't running"));
                }
                // Compute remaining before cancelling the task.
                let remaining_secs = self.compute_remaining(device_id).await;
                self.cancel_task(device_id).await;
                let mut extra: HashMap<&str, serde_json::Value> = HashMap::new();
                extra.insert("remaining_secs", serde_json::json!(remaining_secs));
                self.set_state(device_id, "paused", Some(extra), change.clone())
                    .await?;
            }

            TimerCommand::Resume => {
                let dev = match self.state.get_device(device_id).await {
                    Ok(Some(d)) => d,
                    _ => {
                        return Err(CmdFailure::not_found(format!("no timer {device_id}")));
                    }
                };
                let state_str = dev
                    .attributes
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if state_str != "paused" {
                    return Err(CmdFailure::invalid_state(format!(
                        "the timer is {state_str}, not paused"
                    )));
                }
                let remaining_secs = dev
                    .attributes
                    .get("remaining_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let duration_secs = dev
                    .attributes
                    .get("duration_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(remaining_secs);
                let repeat = dev
                    .attributes
                    .get("repeat")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if remaining_secs > 0 {
                    // What's left is worked out from when it started and how
                    // long it runs: started as long ago as it has run, so a
                    // timer resumed and then read (or restarted under) agrees.
                    let ran = duration_secs.saturating_sub(remaining_secs);
                    let started = Utc::now() - chrono::Duration::seconds(ran as i64);
                    let mut extra: HashMap<&str, serde_json::Value> = HashMap::new();
                    extra.insert("started_at", serde_json::json!(started.to_rfc3339()));
                    extra.insert("remaining_secs", serde_json::json!(remaining_secs));
                    self.set_state(device_id, "running", Some(extra), change.clone())
                        .await?;
                    self.spawn_timer_task(device_id, remaining_secs, duration_secs, repeat)
                        .await;
                } else {
                    self.set_state(device_id, "finished", None, change.clone())
                        .await?;
                }
            }

            TimerCommand::Extend {
                duration_secs: more,
            } => {
                let Ok(Some(dev)) = self.state.get_device(device_id).await else {
                    return Err(CmdFailure::not_found(format!("no timer {device_id}")));
                };
                let attr_u64 = |k: &str| dev.attributes.get(k).and_then(|v| v.as_u64());
                let state_str = dev
                    .attributes
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let duration_secs = attr_u64("duration_secs").unwrap_or(0);
                let repeat = dev
                    .attributes
                    .get("repeat")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match state_str {
                    "running" => {
                        let left = self.compute_remaining(device_id).await + more;
                        // The usual length, for a repeating timer's next cycle.
                        let usual = {
                            let handles = self.handles.read().await;
                            handles.get(device_id).map(|h| h.duration_secs)
                        }
                        .unwrap_or(duration_secs);
                        self.cancel_task(device_id).await;
                        let mut extra: HashMap<&str, serde_json::Value> = HashMap::new();
                        // What's left is worked out from when it started and
                        // how long it runs, so the length grows and the start
                        // stays.
                        extra.insert("duration_secs", serde_json::json!(duration_secs + more));
                        extra.insert("remaining_secs", serde_json::json!(left));
                        if let Some(started) = dev.attributes.get("started_at") {
                            extra.insert("started_at", started.clone());
                        }
                        self.set_state(device_id, "running", Some(extra), change.clone())
                            .await?;
                        self.spawn_timer_task(device_id, left, usual, repeat).await;
                    }
                    "paused" => {
                        let left = attr_u64("remaining_secs").unwrap_or(0) + more;
                        let mut extra: HashMap<&str, serde_json::Value> = HashMap::new();
                        extra.insert("duration_secs", serde_json::json!(duration_secs + more));
                        extra.insert("remaining_secs", serde_json::json!(left));
                        self.set_state(device_id, "paused", Some(extra), change.clone())
                            .await?;
                    }
                    other => {
                        return Err(CmdFailure::invalid_state(format!(
                            "the timer is {other}: only a running or paused one is extended"
                        )));
                    }
                }
            }

            TimerCommand::Cancel => {
                self.cancel_task(device_id).await;
                self.set_state(device_id, "cancelled", None, change.clone())
                    .await?;
            }

            TimerCommand::Restart => {
                // Use stored duration — no need to accept it again.
                let duration_secs = {
                    let handles = self.handles.read().await;
                    handles.get(device_id).map(|h| h.duration_secs)
                };
                let duration_secs = if let Some(d) = duration_secs {
                    d
                } else {
                    match self.state.get_device(device_id).await {
                        Ok(Some(dev)) => dev
                            .attributes
                            .get("duration_secs")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        _ => {
                            return Err(CmdFailure::not_found(format!("no timer {device_id}")));
                        }
                    }
                };
                if duration_secs == 0 {
                    return Err(CmdFailure::invalid_state(
                        "the timer has no length to restart with",
                    ));
                }
                let repeat = match self.state.get_device(device_id).await {
                    Ok(Some(dev)) => dev
                        .attributes
                        .get("repeat")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    _ => false,
                };
                self.cancel_task(device_id).await;
                let mut extra: HashMap<&str, serde_json::Value> = HashMap::new();
                // The length this run has: an extended one's longer length
                // stayed behind, so a pause worked out too much time left.
                extra.insert("duration_secs", serde_json::json!(duration_secs));
                extra.insert("remaining_secs", serde_json::json!(duration_secs));
                self.set_state(device_id, "running", Some(extra), change)
                    .await?;
                self.spawn_timer_task(device_id, duration_secs, duration_secs, repeat)
                    .await;
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Timer task
    // -----------------------------------------------------------------------

    async fn spawn_timer_task(
        &self,
        device_id: &str,
        remaining_secs: u64,
        duration_secs: u64,
        repeat: bool,
    ) {
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<TimerCtrl>(4);
        let id = device_id.to_string();
        let bus = self.pub_bus.clone();
        let state = self.state.clone();
        let handles_ref = Arc::clone(&self.handles);

        // Held until the handle is in, so the task (which checks it is
        // still the current one before it fires) never looks too early.
        let mut handles = self.handles.write().await;
        let seq = TIMER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let join = tokio::spawn(async move {
            let mut rem = remaining_secs;
            loop {
                debug!(device_id = %id, remaining_secs = rem, "Timer sleeping");
                let sleep = tokio::time::sleep(tokio::time::Duration::from_secs(rem));
                tokio::select! {
                    _ = sleep => {
                        // A cancel, start or pause may have replaced this
                        // task while it slept: its Cancel then sits unread,
                        // and firing would mark the timer finished over the
                        // new state — and removing "its" handle took the new
                        // task's, so that one could no longer be paused or
                        // cancelled. Only the current task fires.
                        let mut handles = handles_ref.write().await;
                        if handles.get(&id).map(|h| h.seq) != Some(seq) {
                            debug!(device_id = %id, "Timer replaced while it ran out — not firing");
                            break;
                        }
                        info!(device_id = %id, repeat, "Timer {id} ran out and finished{}", if repeat { "; it repeats, so it starts again" } else { "" });
                        // A timer removed while it ran stops here: a repeating
                        // one went round for ever, finishing nothing.
                        let there = fire_timer(&id, &state, &bus).await;
                        if repeat && there {
                            rem = duration_secs;
                            reset_for_repeat(&id, duration_secs, &state, &bus).await;
                            continue;
                        }
                        handles.remove(&id);
                        break;
                    }
                    ctrl = ctrl_rx.recv() => {
                        match ctrl {
                            Some(TimerCtrl::Cancel) | None => break,
                        }
                    }
                }
            }
        });

        let handle = TimerHandle {
            seq,
            duration_secs,
            ctrl_tx,
            _join: join,
        };
        handles.insert(device_id.to_string(), handle);
    }

    async fn cancel_task(&self, device_id: &str) {
        let mut handles = self.handles.write().await;
        if let Some(h) = handles.remove(device_id) {
            let _ = h.ctrl_tx.send(TimerCtrl::Cancel).await;
        }
    }

    // -----------------------------------------------------------------------
    // State helpers
    // -----------------------------------------------------------------------

    /// Estimate remaining_secs by reading started_at from state store.
    async fn compute_remaining(&self, device_id: &str) -> u64 {
        let Ok(Some(dev)) = self.state.get_device(device_id).await else {
            return 0;
        };
        let duration_secs = dev
            .attributes
            .get("duration_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let started_at = dev
            .attributes
            .get("started_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));
        if let Some(started) = started_at {
            let elapsed = (Utc::now() - started).num_seconds().max(0) as u64;
            return duration_secs.saturating_sub(elapsed);
        }
        duration_secs
    }

    /// Apply a state transition, optionally merging extra attributes, then emit
    /// `DeviceStateChanged` on the bus.
    async fn set_state(
        &self,
        device_id: &str,
        new_state: &str,
        extra: Option<HashMap<&str, serde_json::Value>>,
        change: DeviceChange,
    ) -> CmdOutcome {
        let mut dev = match self.state.get_device(device_id).await {
            Ok(Some(d)) => d,
            Ok(None) => return Err(CmdFailure::not_found(format!("no timer {device_id}"))),
            Err(e) => {
                return Err(CmdFailure::internal(format!(
                    "could not read the timer: {e}"
                )))
            }
        };
        let previous = dev.attributes.clone();
        dev.attributes
            .insert("state".into(), serde_json::json!(new_state));
        if new_state == "running" {
            dev.attributes.insert(
                "started_at".into(),
                serde_json::json!(Utc::now().to_rfc3339()),
            );
        }
        if let Some(extra) = extra {
            for (k, v) in extra {
                dev.attributes.insert(k.into(), v);
            }
        }
        dev.last_seen = Utc::now();
        dev.last_change = Some(change.clone());
        if let Err(e) = self.state.write_device_state(&dev).await {
            return Err(CmdFailure::internal(format!(
                "could not save the timer's state: {e}"
            )));
        }
        let device_name = dev.effective_name().to_string();
        let current = dev.attributes;
        let changed: Vec<String> = current
            .keys()
            .filter(|k| previous.get(*k) != current.get(*k))
            .chain(previous.keys().filter(|k| !current.contains_key(*k)))
            .cloned()
            .collect();
        let remaining = current.get("remaining_secs").and_then(|v| v.as_u64());
        // Nothing changed (a cancel on a timer already cancelled): no event.
        if changed.is_empty() {
            return Ok(());
        }

        let _ = self.pub_bus.publish(Event::DeviceStateChanged {
            timestamp: Utc::now(),
            device_id: device_id.to_string(),
            device_name: Some(device_name.clone()),
            previous,
            current,
            changed,
            change,
        });

        // Emit a dedicated timer event for the activity stream.
        let _ = self.pub_bus.publish(Event::TimerStateChanged {
            timestamp: Utc::now(),
            timer_id: device_id.to_string(),
            timer_name: None,
            state: new_state.to_string(),
            remaining_secs: remaining,
        });
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Free functions used inside spawned tasks (no &self available)
// ---------------------------------------------------------------------------

/// Mark the timer finished. False when it is no longer in the store.
async fn fire_timer(device_id: &str, state: &StateStore, bus: &EventBus) -> bool {
    let Ok(Some(mut dev)) = state.get_device(device_id).await else {
        warn!(%device_id, "Timer {device_id} ran out but is no longer in the state store (removed, or the store could not be read); it stops and does not repeat");
        return false;
    };
    let previous = dev.attributes.clone();
    dev.attributes
        .insert("state".into(), serde_json::json!("finished"));
    dev.attributes
        .insert("remaining_secs".into(), serde_json::json!(0_u64));
    dev.last_seen = Utc::now();
    let change = DeviceChange::homecore("timer_manager");
    dev.last_change = Some(change.clone());
    if let Err(e) = state.write_device_state(&dev).await {
        warn!(%device_id, error = %e, "Timer {device_id} finished but that could not be saved: {e}. Rules still hear it finish; after a restart it may show its old state");
    }
    let device_name = dev.effective_name().to_string();
    let current = dev.attributes;
    let changed: Vec<String> = current
        .keys()
        .filter(|k| previous.get(*k) != current.get(*k))
        .chain(previous.keys().filter(|k| !current.contains_key(*k)))
        .cloned()
        .collect();
    let _ = bus.publish(Event::DeviceStateChanged {
        timestamp: Utc::now(),
        device_id: device_id.to_string(),
        device_name: Some(device_name.clone()),
        previous,
        current,
        changed,
        change,
    });
    let _ = bus.publish(Event::TimerStateChanged {
        timestamp: Utc::now(),
        timer_id: device_id.to_string(),
        timer_name: None,
        state: "finished".to_string(),
        remaining_secs: Some(0),
    });
    true
}

async fn reset_for_repeat(device_id: &str, duration_secs: u64, state: &StateStore, bus: &EventBus) {
    let Ok(Some(mut dev)) = state.get_device(device_id).await else {
        warn!(%device_id, "Repeating timer {device_id} is no longer in the state store (removed, or the store could not be read); its next round is not recorded");
        return;
    };
    let previous = dev.attributes.clone();
    dev.attributes
        .insert("state".into(), serde_json::json!("running"));
    dev.attributes.insert(
        "started_at".into(),
        serde_json::json!(Utc::now().to_rfc3339()),
    );
    dev.attributes
        .insert("remaining_secs".into(), serde_json::json!(duration_secs));
    // A cycle someone extended is over: the next is the usual length.
    dev.attributes
        .insert("duration_secs".into(), serde_json::json!(duration_secs));
    dev.last_seen = Utc::now();
    let change = DeviceChange::homecore("timer_manager");
    dev.last_change = Some(change.clone());
    if let Err(e) = state.write_device_state(&dev).await {
        warn!(%device_id, error = %e, "Repeating timer {device_id} started its next round but that could not be saved: {e}. It keeps running; after a restart it may show its old state");
    }
    let device_name = dev.effective_name().to_string();
    let current = dev.attributes;
    let changed: Vec<String> = current
        .keys()
        .filter(|k| previous.get(*k) != current.get(*k))
        .chain(previous.keys().filter(|k| !current.contains_key(*k)))
        .cloned()
        .collect();
    let _ = bus.publish(Event::DeviceStateChanged {
        timestamp: Utc::now(),
        device_id: device_id.to_string(),
        device_name: Some(device_name.clone()),
        previous,
        current,
        changed,
        change,
    });
}

// ---------------------------------------------------------------------------
// Topic parsing
// ---------------------------------------------------------------------------

fn parse_timer_cmd_topic(topic: &str) -> Option<String> {
    hc_types::device_id::cmd_for_prefix(topic, TIMER_ID_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::device::DeviceState;

    async fn manager() -> TimerManager {
        let tmp = std::env::temp_dir().join(format!("hc_timer_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("temp dir");
        let store = StateStore::open(
            tmp.join("state.redb").to_str().unwrap(),
            tmp.join("history.db").to_str().unwrap(),
        )
        .await
        .expect("store opens");
        let mut dev = DeviceState::new("core.timer_tea", "Tea", "core.glue");
        dev.device_type = Some("timer".into());
        for (k, v) in [
            ("state", serde_json::json!("idle")),
            ("duration_secs", serde_json::json!(240)),
            ("default_secs", serde_json::json!(240)),
            ("remaining_secs", serde_json::json!(0)),
            ("repeat", serde_json::json!(true)),
        ] {
            dev.attributes.insert(k.into(), v);
        }
        store.upsert_device(&dev).await.unwrap();
        TimerManager::new(EventBus::new(16), EventBus::new(16), store)
    }

    async fn attrs(m: &TimerManager) -> HashMap<String, serde_json::Value> {
        let d = m.state.get_device("core.timer_tea").await.unwrap().unwrap();
        d.attributes.into_iter().collect()
    }

    #[tokio::test]
    async fn a_start_keeps_the_timers_own_length_and_repeat() {
        let m = manager().await;
        m.handle_cmd("core.timer_tea", br#"{"command":"start"}"#)
            .await
            .unwrap();
        let a = attrs(&m).await;
        assert_eq!(a["state"], "running");
        assert_eq!(a["duration_secs"], 240, "its own length");
        assert_eq!(a["repeat"], true, "a start doesn't turn repeating off");

        // A rule's longer start is this run only.
        m.handle_cmd(
            "core.timer_tea",
            br#"{"command":"start","duration_secs":600}"#,
        )
        .await
        .unwrap();
        let a = attrs(&m).await;
        assert_eq!(a["duration_secs"], 600);
        assert_eq!(a["default_secs"], 240, "its own length is kept");
        assert_eq!(a["repeat"], true);
        m.cancel_task("core.timer_tea").await;
    }

    /// A timer cancelled (or started again) just as it ran out: its task
    /// might already have woken, and then marked the timer finished over the
    /// cancel, and took away the handle of the task that replaced it — which
    /// could no longer be paused or cancelled.
    #[tokio::test]
    async fn a_replaced_timer_task_neither_fires_nor_takes_the_new_handle() {
        let m = manager().await;
        for _ in 0..20 {
            m.spawn_timer_task("core.timer_tea", 0, 240, false).await;
            m.cancel_task("core.timer_tea").await;
            m.set_state(
                "core.timer_tea",
                "cancelled",
                None,
                DeviceChange::homecore("test"),
            )
            .await
            .unwrap();
            m.spawn_timer_task("core.timer_tea", 100, 100, false).await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert_eq!(attrs(&m).await["state"], "cancelled");
            assert!(
                m.handles.read().await.contains_key("core.timer_tea"),
                "the new task's handle is gone"
            );
            m.cancel_task("core.timer_tea").await;
        }
    }

    /// Restart runs the usual length, and says so: after an extend, the
    /// longer length stayed behind and a pause worked out too much left.
    #[tokio::test]
    async fn a_restart_after_an_extend_records_the_usual_length() {
        let m = manager().await;
        m.handle_cmd("core.timer_tea", br#"{"command":"start"}"#)
            .await
            .unwrap();
        m.handle_cmd(
            "core.timer_tea",
            br#"{"command":"extend","duration_secs":300}"#,
        )
        .await
        .unwrap();
        assert_eq!(attrs(&m).await["duration_secs"], 540);
        m.handle_cmd("core.timer_tea", br#"{"command":"restart"}"#)
            .await
            .unwrap();
        m.handle_cmd("core.timer_tea", br#"{"command":"pause"}"#)
            .await
            .unwrap();
        let a = attrs(&m).await;
        assert_eq!(a["duration_secs"], 240);
        assert!(a["remaining_secs"].as_u64().unwrap() <= 240, "{a:?}");
    }

    /// A start for a timer that isn't there started a task anyway, which
    /// held a handle and later fired at nothing.
    /// A repeating timer that ran out while homeCore was down goes round
    /// again at the next start.
    #[tokio::test]
    async fn a_repeating_timer_that_ran_out_while_down_starts_again() {
        let m = manager().await;
        let mut d = m.state.get_device("core.timer_tea").await.unwrap().unwrap();
        d.attributes
            .insert("state".into(), serde_json::json!("running"));
        d.attributes.insert(
            "started_at".into(),
            serde_json::json!((Utc::now() - chrono::Duration::hours(1)).to_rfc3339()),
        );
        m.state.upsert_device(&d).await.unwrap();
        m.reconstruct_timers().await;
        let a = attrs(&m).await;
        assert_eq!(a["state"], "running", "left finished");
        assert_eq!(a["remaining_secs"], 240);
    }

    /// Writing the state a timer already has is no change, and no event.
    #[tokio::test]
    async fn a_state_written_again_is_not_announced() {
        let m = manager().await;
        let set = || {
            m.set_state(
                "core.timer_tea",
                "cancelled",
                None,
                DeviceChange::homecore("test"),
            )
        };
        set().await.unwrap();
        let mut rx = m.pub_bus.subscribe();
        set().await.unwrap();
        assert!(rx.try_recv().is_err(), "an unchanged timer was announced");
    }

    #[tokio::test]
    async fn a_start_for_no_such_timer_starts_nothing() {
        let m = manager().await;
        let e = m
            .handle_cmd(
                "core.timer_ghost",
                br#"{"command":"start","duration_secs":60}"#,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, "not_found");
        assert!(!m.handles.read().await.contains_key("core.timer_ghost"));
        assert!(m
            .state
            .get_device("core.timer_ghost")
            .await
            .unwrap()
            .is_none());
    }

    /// A repeating timer removed while it ran went round for ever: each
    /// cycle found no device, recorded nothing and slept again.
    #[tokio::test]
    async fn a_repeating_timer_removed_while_it_runs_stops() {
        let m = manager().await;
        m.spawn_timer_task("core.timer_gone", 0, 0, true).await;
        let mut stopped = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if !m.handles.read().await.contains_key("core.timer_gone") {
                stopped = true;
                break;
            }
        }
        assert!(stopped, "the task let go of its handle and ended");
    }
}
