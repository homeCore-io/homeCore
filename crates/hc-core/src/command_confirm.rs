//! Whether a command sent to a device was seen to work.
//!
//! Sending a command on MQTT says nothing about whether anything acted on it.
//! For three days in December 2026 every command to hc-hue's 49 devices went
//! to a stale connection and was lost, and every rule step still said "ok".
//!
//! Each command a rule or `PATCH /devices/{id}/state` sends to a plugin's
//! device is held here for [`CONFIRM_WINDOW`] and settles one of three ways:
//!
//! - **confirmed**: the device published state (`state` or `state/partial`),
//!   or its plugin sent `cmd/result` with `ok: true`;
//! - **failed**: its plugin sent `cmd/result` with `ok: false` (or the older
//!   `plugin_command_result` event with `success: false`), with its words;
//! - **unconfirmed**: neither, within the window.
//!
//! Nothing waits on the answer: the sender gets a receiver it may read later.
//! A rule run patches its trace once its commands settle; the API only hears
//! about the plugin's health at once. Every command that is not confirmed is
//! announced as `device_command_unconfirmed`, and each settled command is
//! counted against its plugin for [`crate::plugin_health`]'s `unconfirmed`.
//!
//! Memory is bounded: at most [`MAX_PER_DEVICE`] commands per device and
//! [`MAX_PENDING`] in all are held, each for at most the window; beyond that a
//! command simply isn't tracked.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hc_types::event::Event;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::{oneshot, Notify};
use tracing::warn;

use crate::alerts::PluginAlerts;
use crate::EventBus;

/// How long a device has to show it acted on a command.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(5);
/// Commands held per device at once.
pub const MAX_PER_DEVICE: usize = 16;
/// Commands held in all at once.
pub const MAX_PENDING: usize = 1024;
/// How many settled commands are kept per plugin for its health.
pub const OUTCOMES_KEPT: usize = 10;
/// How many commands that were not confirmed are remembered, newest kept,
/// for `GET /diagnostics`.
pub const NOT_CONFIRMED_KEPT: usize = 200;

/// The words a rule step and the event use for an unconfirmed command.
pub const UNCONFIRMED_MESSAGE: &str = "no state change followed within 5 s";

/// A command being sent.
#[derive(Debug, Clone)]
pub struct Sent {
    pub device_id: String,
    pub device_name: Option<String>,
    pub plugin_id: String,
    pub command: JsonValue,
    /// `rule` or `api`.
    pub source: String,
    pub source_id: Option<String>,
    pub correlation_id: Option<String>,
}

/// How a command settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Confirmed,
    Failed {
        code: Option<String>,
        message: Option<String>,
    },
    Unconfirmed,
}

impl Resolution {
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Resolution::Confirmed)
    }
}

/// One settled command, kept per plugin for its health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    pub at: DateTime<Utc>,
    /// Confirmed. `false` is unconfirmed or failed.
    pub ok: bool,
}

struct Pending {
    id: u64,
    sent: Sent,
    sent_at: DateTime<Utc>,
    tx: oneshot::Sender<Resolution>,
}

struct Inner {
    pending: Mutex<HashMap<String, VecDeque<Pending>>>,
    /// Devices whose plugin has sent `cmd/result`: their older
    /// `plugin_command_result` events are ignored, so one command cannot
    /// settle two.
    speaks_result: Mutex<HashSet<String>>,
    next_id: AtomicU64,
    plugins: Arc<RwLock<PluginAlerts>>,
    wake: Arc<Notify>,
    bus: OnceLock<EventBus>,
    window: Duration,
    /// The last [`NOT_CONFIRMED_KEPT`] commands that settled unconfirmed or
    /// failed, oldest first, each as the `device_command_unconfirmed` event
    /// announced for it.
    not_confirmed: Mutex<VecDeque<Event>>,
}

/// The commands awaiting confirmation. Cheap to clone; one per homeCore,
/// held by [`crate::alerts::AlertsHandle`].
#[derive(Clone)]
pub struct CommandConfirm {
    inner: Arc<Inner>,
}

impl CommandConfirm {
    /// Counting settled commands into `plugins`, and waking the alert engine
    /// through `wake` when a plugin's commands start or stop going wrong.
    pub fn new(plugins: Arc<RwLock<PluginAlerts>>, wake: Arc<Notify>) -> Self {
        Self {
            inner: Arc::new(Inner {
                pending: Mutex::new(HashMap::new()),
                speaks_result: Mutex::new(HashSet::new()),
                next_id: AtomicU64::new(1),
                plugins,
                wake,
                bus: OnceLock::new(),
                window: CONFIRM_WINDOW,
                not_confirmed: Mutex::new(VecDeque::new()),
            }),
        }
    }

    /// The same, with a shorter window, for tests.
    #[cfg(test)]
    pub(crate) fn with_window(plugins: Arc<RwLock<PluginAlerts>>, window: Duration) -> Self {
        let mut c = Self::new(plugins, Arc::new(Notify::new()));
        Arc::get_mut(&mut c.inner).expect("new").window = window;
        c
    }

    /// Announce commands that aren't confirmed on `bus`. Set once.
    pub fn set_bus(&self, bus: EventBus) {
        let _ = self.inner.bus.set(bus);
    }

    /// Whether commands to a device of `plugin_id` are tracked: a plugin's
    /// (`plugin.*`). Core's own devices (`core.*`) and profile devices have
    /// no plugin to hold to account.
    pub fn tracks(plugin_id: &str) -> bool {
        plugin_id.starts_with("plugin.")
    }

    /// Hold `sent` until it settles. Call before publishing it, so a quick
    /// echo isn't missed. `None` when it isn't tracked (not a plugin's
    /// device, or too many held already). Needs a Tokio runtime.
    pub fn track(&self, sent: Sent) -> Option<oneshot::Receiver<Resolution>> {
        if !Self::tracks(&sent.plugin_id) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let device_id = sent.device_id.clone();
        {
            let mut pending = self.inner.pending.lock().unwrap();
            let total: usize = pending.values().map(VecDeque::len).sum();
            let queue = pending.entry(device_id.clone()).or_default();
            if total >= MAX_PENDING || queue.len() >= MAX_PER_DEVICE {
                return None;
            }
            queue.push_back(Pending {
                id,
                sent,
                sent_at: Utc::now(),
                tx,
            });
        }
        let this = self.clone();
        let window = self.inner.window;
        tokio::spawn(async move {
            tokio::time::sleep(window).await;
            this.expire(&device_id, id);
        });
        Some(rx)
    }

    /// The device published state: every command held for it is confirmed.
    /// Not a report whose `last_command_error` is set — a plugin saying a
    /// command failed (hc-caseta, hc-sonos) before its result arrives.
    pub fn state_seen(&self, device_id: &str, incoming: &JsonValue) {
        if incoming
            .get("last_command_error")
            .is_some_and(|e| !e.is_null())
        {
            return;
        }
        let settled: Vec<Pending> = {
            let mut pending = self.inner.pending.lock().unwrap();
            match pending.remove(device_id) {
                Some(q) => q.into_iter().collect(),
                None => return,
            }
        };
        for p in settled {
            self.finish(p, Resolution::Confirmed);
        }
    }

    /// A `cmd/result` from the device. From then on its
    /// `plugin_command_result` events are ignored.
    pub fn cmd_result(
        &self,
        device_id: &str,
        ok: bool,
        code: Option<String>,
        message: Option<String>,
    ) {
        self.inner
            .speaks_result
            .lock()
            .unwrap()
            .insert(device_id.to_string());
        self.result(device_id, ok, code, message);
    }

    /// A `plugin_command_result` event for the device, ignored when the
    /// device's plugin also sends `cmd/result`.
    pub fn legacy_result(
        &self,
        device_id: &str,
        ok: bool,
        code: Option<String>,
        message: Option<String>,
    ) {
        if self.inner.speaks_result.lock().unwrap().contains(device_id) {
            return;
        }
        self.result(device_id, ok, code, message);
    }

    /// The device's plugin said how a command went (`cmd/result`, or a
    /// `plugin_command_result` event). It settles the most recent command
    /// held for the device; with none held it is ignored.
    pub fn result(&self, device_id: &str, ok: bool, code: Option<String>, message: Option<String>) {
        let p = {
            let mut pending = self.inner.pending.lock().unwrap();
            let Some(q) = pending.get_mut(device_id) else {
                return;
            };
            let p = q.pop_back();
            if q.is_empty() {
                pending.remove(device_id);
            }
            p
        };
        if let Some(p) = p {
            let r = if ok {
                Resolution::Confirmed
            } else {
                Resolution::Failed { code, message }
            };
            self.finish(p, r);
        }
    }

    /// How many commands are held now.
    pub fn pending_count(&self) -> usize {
        self.inner
            .pending
            .lock()
            .unwrap()
            .values()
            .map(VecDeque::len)
            .sum()
    }

    /// The latest commands that settled unconfirmed or failed (at most
    /// [`NOT_CONFIRMED_KEPT`]), oldest first, as the
    /// `device_command_unconfirmed` events announced for them.
    pub fn not_confirmed(&self) -> Vec<Event> {
        self.inner
            .not_confirmed
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }

    fn expire(&self, device_id: &str, id: u64) {
        let p = {
            let mut pending = self.inner.pending.lock().unwrap();
            let Some(q) = pending.get_mut(device_id) else {
                return;
            };
            let p = q.iter().position(|p| p.id == id).and_then(|i| q.remove(i));
            if q.is_empty() {
                pending.remove(device_id);
            }
            p
        };
        if let Some(p) = p {
            self.finish(p, Resolution::Unconfirmed);
        }
    }

    fn finish(&self, p: Pending, r: Resolution) {
        let ok = r.is_confirmed();
        self.record(&p.sent.plugin_id, ok);
        if !ok {
            let (status, message, code) = match &r {
                Resolution::Failed { code, message } => (
                    "failed",
                    message
                        .clone()
                        .unwrap_or_else(|| "its plugin said the command failed".into()),
                    code.clone(),
                ),
                _ => ("unconfirmed", UNCONFIRMED_MESSAGE.to_string(), None),
            };
            warn!(
                device_id = %p.sent.device_id,
                plugin_id = %p.sent.plugin_id,
                source = %p.sent.source,
                status,
                message = %message,
                "device command not confirmed"
            );
            let event = Event::DeviceCommandUnconfirmed {
                timestamp: Utc::now(),
                device_id: p.sent.device_id.clone(),
                device_name: p.sent.device_name.clone(),
                plugin_id: Some(p.sent.plugin_id.clone()),
                status: status.into(),
                message,
                code,
                command: p.sent.command.clone(),
                source: p.sent.source.clone(),
                source_id: p.sent.source_id.clone(),
                correlation_id: p.sent.correlation_id.clone(),
                sent_at: p.sent_at,
            };
            {
                let mut kept = self.inner.not_confirmed.lock().unwrap();
                kept.push_back(event.clone());
                while kept.len() > NOT_CONFIRMED_KEPT {
                    kept.pop_front();
                }
            }
            if let Some(bus) = self.inner.bus.get() {
                let _ = bus.publish(event);
            }
        }
        let _ = p.tx.send(r);
    }

    /// Count a settled command against its plugin; wake the alert engine
    /// when this one went differently from the last.
    fn record(&self, plugin_id: &str, ok: bool) {
        let changed = match self.inner.plugins.write() {
            Ok(mut plugins) => {
                let log = plugins.commands.entry(plugin_id.to_string()).or_default();
                let changed = log.back().map_or(!ok, |last| last.ok != ok);
                log.push_back(CommandOutcome { at: Utc::now(), ok });
                while log.len() > OUTCOMES_KEPT {
                    log.pop_front();
                }
                changed
            }
            Err(_) => false,
        };
        if changed {
            self.inner.wake.notify_one();
        }
    }
}

/// Read `cmd/result`'s payload: `{"ok": bool, "code"?: string, "message"?: string}`.
pub fn parse_cmd_result(payload: &[u8]) -> Option<(bool, Option<String>, Option<String>)> {
    let v: JsonValue = serde_json::from_slice(payload).ok()?;
    let ok = v.get("ok")?.as_bool()?;
    let text = |k: &str| v.get(k).and_then(JsonValue::as_str).map(str::to_string);
    Some((ok, text("code"), text("message")))
}

/// Read a `plugin_command_result` event (hc-hue, hc-caseta, hc-sonos and
/// others): `{"device_id", "success", "error"?, "error_code"?}`, as
/// `(device_id, ok, code, message)`.
pub fn parse_plugin_command_result(
    payload: &[u8],
) -> Option<(String, bool, Option<String>, Option<String>)> {
    let v: JsonValue = serde_json::from_slice(payload).ok()?;
    let device_id = v.get("device_id")?.as_str()?.to_string();
    let ok = v.get("success")?.as_bool()?;
    let text = |k: &str| v.get(k).and_then(JsonValue::as_str).map(str::to_string);
    Some((device_id, ok, text("error_code"), text("error")))
}

// ---------------------------------------------------------------------------
// Rule runs
// ---------------------------------------------------------------------------

/// A command a rule step sent, still to settle.
pub struct Tracked {
    pub device_id: String,
    pub device_name: Option<String>,
    pub rx: oneshot::Receiver<Resolution>,
}

/// A traced step's place in the trace, and the commands it sent.
pub type StepCommands = (usize, Vec<Tracked>);

/// One rule run's commands: those of the step running now, and those of each
/// step already traced, by its position in the trace. Shared like the
/// executor's warnings, so a called rule's commands count for the calling step.
#[derive(Clone, Default)]
pub struct RunConfirm {
    step: Arc<Mutex<Vec<Tracked>>>,
    steps: Arc<Mutex<Vec<StepCommands>>>,
}

impl RunConfirm {
    /// The step running now sent this.
    pub fn sent(&self, t: Tracked) {
        self.step.lock().unwrap().push(t);
    }

    /// The step running now is traced at `position`: its commands go with it.
    pub fn end_step(&self, position: usize) {
        let sent = std::mem::take(&mut *self.step.lock().unwrap());
        if !sent.is_empty() {
            self.steps.lock().unwrap().push((position, sent));
        }
    }

    /// Every traced step's commands, taken.
    pub fn take(&self) -> Vec<StepCommands> {
        std::mem::take(&mut *self.steps.lock().unwrap())
    }
}

/// How a step's commands settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepConfirmation {
    /// Still within the window.
    Pending,
    /// Every command was confirmed.
    Confirmed,
    /// At least one command got no response.
    Unconfirmed,
    /// At least one command's plugin said it failed.
    Failed,
}

/// A step's settled commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSettled {
    pub confirmation: StepConfirmation,
    /// The devices that got no response, by name.
    pub unconfirmed: Vec<String>,
    /// `"{device}: {the plugin's words}"` for each failure.
    pub failed: Vec<String>,
}

/// Wait for each step's commands to settle (each within [`CONFIRM_WINDOW`]).
/// A command whose receiver closed without an answer is left out.
pub async fn settle(steps: Vec<StepCommands>) -> Vec<(usize, StepSettled)> {
    let mut out = Vec::with_capacity(steps.len());
    for (pos, tracked) in steps {
        let mut unconfirmed = Vec::new();
        let mut failed = Vec::new();
        let mut any = false;
        for t in tracked {
            let name = t.device_name.unwrap_or(t.device_id);
            match t.rx.await {
                Ok(Resolution::Confirmed) => any = true,
                Ok(Resolution::Unconfirmed) => {
                    any = true;
                    unconfirmed.push(name);
                }
                Ok(Resolution::Failed { message, .. }) => {
                    any = true;
                    failed.push(format!(
                        "{name}: {}",
                        message.unwrap_or_else(|| "its plugin said the command failed".into())
                    ));
                }
                Err(_) => {}
            }
        }
        if !any {
            continue;
        }
        let confirmation = if !failed.is_empty() {
            StepConfirmation::Failed
        } else if !unconfirmed.is_empty() {
            StepConfirmation::Unconfirmed
        } else {
            StepConfirmation::Confirmed
        };
        out.push((
            pos,
            StepSettled {
                confirmation,
                unconfirmed,
                failed,
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WINDOW: Duration = Duration::from_millis(300);

    fn tracker() -> (CommandConfirm, Arc<RwLock<PluginAlerts>>, EventBus) {
        let plugins = Arc::new(RwLock::new(PluginAlerts::default()));
        let c = CommandConfirm::with_window(Arc::clone(&plugins), WINDOW);
        let bus = EventBus::new(64);
        c.set_bus(bus.clone());
        (c, plugins, bus)
    }

    fn sent(device: &str) -> Sent {
        Sent {
            device_id: device.into(),
            device_name: Some(format!("{device} name")),
            plugin_id: "plugin.hue".into(),
            command: json!({"on": true}),
            source: "rule".into(),
            source_id: Some("r1".into()),
            correlation_id: Some("c1".into()),
        }
    }

    fn outcomes(p: &Arc<RwLock<PluginAlerts>>) -> Vec<bool> {
        p.read().unwrap().commands["plugin.hue"]
            .iter()
            .map(|o| o.ok)
            .collect()
    }

    #[tokio::test]
    async fn a_state_echo_confirms() {
        let (c, plugins, _bus) = tracker();
        let rx = c.track(sent("hue_1")).unwrap();
        c.state_seen("hue_1", &json!({"on": true}));
        assert_eq!(rx.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 0);
        assert_eq!(outcomes(&plugins), [true]);
    }

    #[tokio::test]
    async fn a_report_of_a_command_error_is_not_a_confirmation() {
        let (c, _plugins, _bus) = tracker();
        let rx = c.track(sent("hue_1")).unwrap();
        c.state_seen("hue_1", &json!({"last_command_error": "no session"}));
        assert_eq!(c.pending_count(), 1);
        c.result(
            "hue_1",
            false,
            Some("offline".into()),
            Some("no session".into()),
        );
        assert_eq!(
            rx.await.unwrap(),
            Resolution::Failed {
                code: Some("offline".into()),
                message: Some("no session".into())
            }
        );
    }

    #[tokio::test]
    async fn a_result_ok_confirms_the_latest_command() {
        let (c, _plugins, _bus) = tracker();
        let first = c.track(sent("hue_1")).unwrap();
        let second = c.track(sent("hue_1")).unwrap();
        c.result("hue_1", true, None, None);
        assert_eq!(second.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 1);
        tokio::time::sleep(WINDOW + Duration::from_millis(50)).await;
        assert_eq!(first.await.unwrap(), Resolution::Unconfirmed);
    }

    #[tokio::test]
    async fn a_device_that_sends_cmd_result_has_its_older_event_ignored() {
        let (c, _plugins, _bus) = tracker();
        let first = c.track(sent("hue_1")).unwrap();
        let second = c.track(sent("hue_1")).unwrap();
        c.cmd_result("hue_1", true, None, None);
        // The same command's plugin_command_result must not settle `first`.
        c.legacy_result("hue_1", true, None, None);
        assert_eq!(second.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 1);
        c.state_seen("hue_1", &json!({"on": true}));
        assert_eq!(first.await.unwrap(), Resolution::Confirmed);

        let other = c.track(sent("caseta_1")).unwrap();
        c.legacy_result("caseta_1", true, None, None);
        assert_eq!(other.await.unwrap(), Resolution::Confirmed);
    }

    #[tokio::test]
    async fn commands_not_confirmed_are_remembered_boundedly() {
        let (c, _plugins, _bus) = tracker();
        let ok = c.track(sent("hue_1")).unwrap();
        c.state_seen("hue_1", &json!({"on": true}));
        ok.await.unwrap();
        assert!(c.not_confirmed().is_empty());
        let failed = c.track(sent("hue_2")).unwrap();
        c.result("hue_2", false, None, Some("bridge gone".into()));
        failed.await.unwrap();
        let lost = c.track(sent("hue_3")).unwrap();
        tokio::time::sleep(WINDOW + Duration::from_millis(50)).await;
        lost.await.unwrap();
        let kept = c.not_confirmed();
        let statuses: Vec<_> = kept
            .iter()
            .map(|e| match e {
                Event::DeviceCommandUnconfirmed {
                    device_id, status, ..
                } => format!("{device_id}:{status}"),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(statuses, ["hue_2:failed", "hue_3:unconfirmed"]);
        for _ in 0..NOT_CONFIRMED_KEPT {
            let rx = c.track(sent("hue_4")).unwrap();
            c.result("hue_4", false, None, None);
            rx.await.unwrap();
        }
        assert_eq!(c.not_confirmed().len(), NOT_CONFIRMED_KEPT);
    }

    #[tokio::test]
    async fn a_result_not_ok_fails_and_is_announced() {
        let (c, plugins, bus) = tracker();
        let mut events = bus.subscribe();
        let rx = c.track(sent("hue_1")).unwrap();
        c.result(
            "hue_1",
            false,
            Some("bridge_unreachable".into()),
            Some("Can't reach the bridge".into()),
        );
        assert!(matches!(
            rx.await.unwrap(),
            Resolution::Failed { message: Some(m), .. } if m == "Can't reach the bridge"
        ));
        assert_eq!(outcomes(&plugins), [false]);
        match events.recv().await.unwrap() {
            Event::DeviceCommandUnconfirmed {
                device_id,
                status,
                message,
                code,
                source_id,
                ..
            } => {
                assert_eq!(device_id, "hue_1");
                assert_eq!(status, "failed");
                assert_eq!(message, "Can't reach the bridge");
                assert_eq!(code.as_deref(), Some("bridge_unreachable"));
                assert_eq!(source_id.as_deref(), Some("r1"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn nothing_within_the_window_is_unconfirmed() {
        let (c, plugins, bus) = tracker();
        let mut events = bus.subscribe();
        let rx = c.track(sent("hue_1")).unwrap();
        tokio::time::sleep(WINDOW - Duration::from_millis(100)).await;
        assert_eq!(c.pending_count(), 1);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(rx.await.unwrap(), Resolution::Unconfirmed);
        assert_eq!(outcomes(&plugins), [false]);
        let e = events.recv().await.unwrap();
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "device_command_unconfirmed");
        assert_eq!(v["status"], "unconfirmed");
        assert_eq!(v["message"], UNCONFIRMED_MESSAGE);
        // A state report after the window settles nothing.
        c.state_seen("hue_1", &json!({"on": true}));
        assert_eq!(outcomes(&plugins), [false]);
    }

    #[tokio::test]
    async fn core_s_own_devices_are_not_tracked_and_memory_is_bounded() {
        let (c, _plugins, _bus) = tracker();
        let mut s = sent("timer_1");
        s.plugin_id = "core.glue".into();
        assert!(c.track(s).is_none());
        let held: Vec<_> = (0..MAX_PER_DEVICE + 3)
            .filter_map(|_| c.track(sent("hue_1")))
            .collect();
        assert_eq!(held.len(), MAX_PER_DEVICE);
        assert_eq!(c.pending_count(), MAX_PER_DEVICE);
    }

    #[test]
    fn plugin_command_result_events_map_onto_results() {
        let p = br#"{"plugin_id":"plugin.caseta","device_id":"caseta_4","operation":"on","success":false,"error":"no session","error_code":"offline"}"#;
        assert_eq!(
            parse_plugin_command_result(p),
            Some((
                "caseta_4".into(),
                false,
                Some("offline".into()),
                Some("no session".into())
            ))
        );
        assert_eq!(
            parse_cmd_result(br#"{"ok":true}"#),
            Some((true, None, None))
        );
        assert_eq!(parse_cmd_result(br#"{"code":"x"}"#), None);
    }

    #[tokio::test]
    async fn a_step_settles_to_its_worst_command() {
        let (c, _plugins, _bus) = tracker();
        let run = RunConfirm::default();
        for d in ["hue_1", "hue_2"] {
            let rx = c.track(sent(d)).unwrap();
            run.sent(Tracked {
                device_id: d.into(),
                device_name: Some(format!("{d} name")),
                rx,
            });
        }
        run.end_step(3);
        c.state_seen("hue_1", &json!({"on": true}));
        let settled = settle(run.take()).await;
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].0, 3);
        assert_eq!(settled[0].1.confirmation, StepConfirmation::Unconfirmed);
        assert_eq!(settled[0].1.unconfirmed, ["hue_2 name"]);
    }
}
