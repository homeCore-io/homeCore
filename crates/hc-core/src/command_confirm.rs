//! Whether a command sent to a device was seen to work.
//!
//! Sending a command on MQTT says nothing about whether anything acted on it.
//! For three days in December 2026 every command to hc-hue's 49 devices went
//! to a stale connection and was lost, and every rule step still said "ok".
//!
//! # Which commands are held
//!
//! Only a command core can expect to see answered. A command to a plugin's
//! device (`plugin.*`, not the Matter controller) is held when either
//!
//! - its plugin is known to answer: it has sent `cmd/result` or a
//!   `plugin_command_result` event since core started; or
//! - it would change what core sees of the device: some key of the command
//!   (not `_`-prefixed, not a diagnostic key) is in the device's current state
//!   with a different value.
//!
//! Anything else — `{"action": …}`, keys the device doesn't report, values it
//! already has, sent to a plugin that never answers — isn't held: a plugin
//! that only reports changes (hc-matter, hc-isy) would never answer it, and
//! it would count against the plugin for nothing.
//!
//! A command to one of core's own devices (`core.*`) is always held once
//! core's devices are on MQTT ([`crate::core_mqtt`]): core answers every one
//! on its `cmd/result`. It counts against no plugin's health.
//!
//! # How a held command settles
//!
//! Each is held for its window (see [`CommandConfirm::track`]) and settles one
//! of three ways:
//!
//! - **confirmed**: its plugin sent `cmd/result` with `ok: true`; or the device
//!   reported state carrying the command's correlation id; or the device's
//!   reports, taken together, carried every key the command was expected to
//!   change — booleans and strings at the commanded value, numbers present
//!   (plugins round and convert). A report touching none of those keys, or
//!   only diagnostic keys (`last_command*`, `connection`, `pushed`,
//!   `last_seen`), confirms nothing, and nor does one with `last_command_error`
//!   set;
//! - **failed**: its plugin sent `cmd/result` with `ok: false` (or the older
//!   `plugin_command_result` event with `success: false`), with its words;
//! - **unconfirmed**: neither, within the window.
//!
//! Results settle a device's commands oldest first, as plugins act on them.
//!
//! Nothing waits on the answer: the sender gets a receiver it may read later.
//! A rule run patches its trace once its commands settle; the API only hears
//! about the plugin's health at once. Every command that is not confirmed is
//! announced as `device_command_unconfirmed`, and each settled command is
//! counted against its plugin for [`crate::plugin_health`]'s `unconfirmed`.
//!
//! Memory is bounded: at most [`MAX_PER_DEVICE`] commands per device and
//! [`MAX_PENDING`] in all are held, each for at most [`MAX_WINDOW`]; beyond
//! that a command simply isn't tracked.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hc_types::event::Event;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::{oneshot, Notify};
use tracing::{debug, info, warn};

use crate::alerts::PluginAlerts;
use crate::EventBus;

/// How long a device has to show it acted on a command, when nothing else
/// is waiting on its plugin.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(5);
/// How much longer a command has for each command to the same plugin already
/// held when it was sent: a plugin that acts on one command at a time
/// (hc-yolink, over a cloud API) gets to the sixth light of a room last.
pub const WINDOW_PER_QUEUED: Duration = Duration::from_secs(1);
/// The longest any command is held.
pub const MAX_WINDOW: Duration = Duration::from_secs(30);
/// Commands held per device at once.
pub const MAX_PER_DEVICE: usize = 16;
/// Commands held in all at once.
pub const MAX_PENDING: usize = 1024;
/// How many settled commands are kept per plugin for its health.
pub const OUTCOMES_KEPT: usize = 10;
/// How many commands that were not confirmed are remembered, newest kept,
/// for `GET /diagnostics`.
pub const NOT_CONFIRMED_KEPT: usize = 200;

/// The words the `device_command_unconfirmed` event uses for an unconfirmed
/// command. A command's window varies (see [`CommandConfirm::track`]); a rule
/// step's trace says how long each device had.
pub const UNCONFIRMED_MESSAGE: &str = "didn't report back in time";

/// A command being sent.
#[derive(Debug, Clone)]
pub struct Sent {
    pub device_id: String,
    pub device_name: Option<String>,
    pub plugin_id: String,
    /// The command as its sender wrote it, without the `_hc` metadata added
    /// on the way out.
    pub command: JsonValue,
    /// Where it came from: `rule`, `api`, `scene`, `room_lights`, …
    pub source: String,
    pub source_id: Option<String>,
    pub correlation_id: Option<String>,
    /// Its own id, `_hc.command_id` in the payload sent
    /// ([`hc_types::device::command_id`]). An answer or a state report
    /// carrying it settles this command and no other.
    pub command_id: Option<String>,
}

/// How a command settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Confirmed,
    Failed {
        code: Option<String>,
        message: Option<String>,
    },
    /// Nothing answered within `waited`.
    Unconfirmed {
        waited: Duration,
    },
}

impl Resolution {
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Resolution::Confirmed)
    }
}

/// One settled command, kept per plugin for its health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    pub at: DateTime<Utc>,
    /// Confirmed. `false` is unconfirmed or failed.
    pub ok: bool,
    /// The device commanded: trouble with one device is told from trouble
    /// with the plugin.
    #[serde(default)]
    pub device_id: String,
}

struct Pending {
    id: u64,
    sent: Sent,
    sent_at: DateTime<Utc>,
    window: Duration,
    /// The keys a report must still carry for this command to be confirmed by
    /// state, with the commanded values. `None` when no report can confirm it
    /// by its keys (it changes nothing core can see): only a result or its
    /// correlation id can.
    expect: Option<serde_json::Map<String, JsonValue>>,
    tx: oneshot::Sender<Resolution>,
}

#[derive(Default)]
struct PluginsSeen {
    /// Plugins that have sent `cmd/result` or `plugin_command_result` since
    /// core started: their commands are held even when they change nothing.
    answer: HashSet<String>,
    /// Plugins that have sent `cmd/result`: their older
    /// `plugin_command_result` events are ignored, so one command cannot
    /// settle two. Per plugin, not per device, so a plugin's first failure
    /// on each device after a restart isn't counted twice.
    speak_result: HashSet<String>,
    /// Each device a command was sent to, and its plugin.
    of_device: HashMap<String, String>,
}

struct Inner {
    pending: Mutex<HashMap<String, VecDeque<Pending>>>,
    seen: Mutex<PluginsSeen>,
    next_id: AtomicU64,
    plugins: Arc<RwLock<PluginAlerts>>,
    wake: Arc<Notify>,
    bus: OnceLock<EventBus>,
    window: Duration,
    per_queued: Duration,
    max_window: Duration,
    /// The last [`NOT_CONFIRMED_KEPT`] commands that settled unconfirmed or
    /// failed, oldest first, each as the `device_command_unconfirmed` event
    /// announced for it.
    not_confirmed: Mutex<VecDeque<Event>>,
    /// Whether core answers commands to its own devices (`core.*`) on
    /// `cmd/result`: set when its devices are on MQTT
    /// ([`crate::core_mqtt`]). Until then they aren't held.
    core_answers: AtomicBool,
}

/// The commands awaiting confirmation. Cheap to clone; one per homeCore,
/// held by [`crate::alerts::AlertsHandle`].
#[derive(Clone)]
pub struct CommandConfirm {
    inner: Arc<Inner>,
}

/// Whether the command is to one of core's own devices (`core.mode_night`,
/// of `core.mode` or `core.glue`).
fn is_core(device_id: &str, plugin_id: &str) -> bool {
    plugin_id.starts_with("core.") && crate::core_mqtt::is_core_device(device_id)
}

/// Keys a device reports about itself rather than about what it was told:
/// never matched against a command, never a sign it would change.
fn diagnostic(key: &str) -> bool {
    key.starts_with('_')
        || key.starts_with("last_command")
        || matches!(
            key,
            "connection" | "pushed" | "last_seen" | "correlation_id"
        )
}

/// The same value, as far as a device's state goes: numbers by value
/// (`50` is `50.0`), anything else exactly.
fn same(a: &JsonValue, b: &JsonValue) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// Whether a reported value shows the commanded one took: booleans and
/// strings must equal it (strings ignoring ASCII case), anything else need
/// only be there — plugins round and convert numbers.
fn reported_as(commanded: &JsonValue, reported: &JsonValue) -> bool {
    match commanded {
        JsonValue::Bool(c) => reported.as_bool() == Some(*c),
        JsonValue::String(c) => reported.as_str().is_some_and(|r| r.eq_ignore_ascii_case(c)),
        _ => true,
    }
}

/// The command id a state report carries: `_hc.command_id`, put there by a
/// plugin publishing state for a command.
fn report_command_id(incoming: &JsonValue) -> Option<&str> {
    hc_types::device::command_id(incoming)
}

/// The correlation id a state report carries: `_hc.change.correlation_id`,
/// or the legacy top-level `correlation_id`.
fn report_correlation(incoming: &JsonValue) -> Option<&str> {
    incoming
        .get("_hc")
        .and_then(|h| h.get("change"))
        .and_then(|c| c.get("correlation_id"))
        .and_then(JsonValue::as_str)
        .or_else(|| incoming.get("correlation_id").and_then(JsonValue::as_str))
}

/// What a command is expected to change, given the device's state now: its
/// keys whose value differs from the current one; with `current` unknown,
/// all its keys. Never a diagnostic key.
fn expected_change(
    command: &JsonValue,
    current: Option<&HashMap<String, JsonValue>>,
) -> serde_json::Map<String, JsonValue> {
    let Some(cmd) = command.as_object() else {
        return serde_json::Map::new();
    };
    cmd.iter()
        .filter(|(k, _)| !diagnostic(k))
        .filter(|(k, v)| match current {
            Some(state) => state.get(k.as_str()).is_some_and(|now| !same(now, v)),
            None => true,
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

impl CommandConfirm {
    /// Counting settled commands into `plugins`, and waking the alert engine
    /// through `wake` when a plugin's commands start or stop going wrong.
    pub fn new(plugins: Arc<RwLock<PluginAlerts>>, wake: Arc<Notify>) -> Self {
        Self {
            inner: Arc::new(Inner {
                pending: Mutex::new(HashMap::new()),
                seen: Mutex::new(PluginsSeen::default()),
                next_id: AtomicU64::new(1),
                plugins,
                wake,
                bus: OnceLock::new(),
                window: CONFIRM_WINDOW,
                per_queued: WINDOW_PER_QUEUED,
                max_window: MAX_WINDOW,
                not_confirmed: Mutex::new(VecDeque::new()),
                core_answers: AtomicBool::new(false),
            }),
        }
    }

    /// The same, with a shorter window and no extension for queued commands,
    /// for tests.
    #[cfg(test)]
    pub(crate) fn with_window(plugins: Arc<RwLock<PluginAlerts>>, window: Duration) -> Self {
        Self::with_windows(plugins, window, Duration::ZERO, window)
    }

    /// The same, with every window given, for tests.
    #[cfg(test)]
    pub(crate) fn with_windows(
        plugins: Arc<RwLock<PluginAlerts>>,
        window: Duration,
        per_queued: Duration,
        max_window: Duration,
    ) -> Self {
        let mut c = Self::new(plugins, Arc::new(Notify::new()));
        let inner = Arc::get_mut(&mut c.inner).expect("new");
        inner.window = window;
        inner.per_queued = per_queued;
        inner.max_window = max_window;
        c
    }

    /// Announce commands that aren't confirmed on `bus`. Set once.
    pub fn set_bus(&self, bus: EventBus) {
        let _ = self.inner.bus.set(bus);
    }

    /// Whether commands to `device_id` of `plugin_id` can be held at all: a
    /// plugin's (`plugin.*`), and one of core's own devices (`core.*`, see
    /// [`Self::set_core_answers`]). Profile devices have nothing that answers.
    pub fn tracks(device_id: &str, plugin_id: &str) -> bool {
        plugin_id.starts_with("plugin.") || is_core(device_id, plugin_id)
    }

    /// Core answers every command to its own devices on their `cmd/result`
    /// ([`crate::core_mqtt`]): from now on each is held until that answer
    /// comes, like a command to a plugin that answers. Not set (no broker),
    /// they aren't held: nothing would answer.
    pub fn set_core_answers(&self) {
        self.inner.core_answers.store(true, Ordering::Relaxed);
    }

    /// Whether `plugin_id` has said how a command went since core started.
    pub fn answers(&self, plugin_id: &str) -> bool {
        self.inner.seen.lock().unwrap().answer.contains(plugin_id)
    }

    /// Hold `sent` until it settles, if it is one core can expect to see
    /// answered (see the module docs). `current` is the device's state now,
    /// `None` if unknown. Call before publishing it, so a quick echo isn't
    /// missed. `None` when it isn't held. Needs a Tokio runtime.
    ///
    /// Its window is [`CONFIRM_WINDOW`], plus [`WINDOW_PER_QUEUED`] for each
    /// command to the same plugin already held when it is sent — a plugin
    /// that acts on one command at a time reaches the last of a burst last —
    /// but never more than [`MAX_WINDOW`]. So the sixth light of a room
    /// turned off at once has 10 s.
    pub fn track(
        &self,
        sent: Sent,
        current: Option<&HashMap<String, JsonValue>>,
    ) -> Option<oneshot::Receiver<Resolution>> {
        if !Self::tracks(&sent.device_id, &sent.plugin_id) {
            return None;
        }
        let core = is_core(&sent.device_id, &sent.plugin_id);
        if core && !self.inner.core_answers.load(Ordering::Relaxed) {
            return None;
        }
        let answers = core || {
            let mut seen = self.inner.seen.lock().unwrap();
            seen.of_device
                .insert(sent.device_id.clone(), sent.plugin_id.clone());
            seen.answer.contains(&sent.plugin_id)
        };
        let change = expected_change(&sent.command, current);
        let changes = current.is_some() && !change.is_empty();
        if !answers && !changes {
            return None;
        }
        let expect = (!change.is_empty()).then_some(change);
        let (tx, rx) = oneshot::channel();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let device_id = sent.device_id.clone();
        let window = {
            let mut pending = self.inner.pending.lock().unwrap();
            let total: usize = pending.values().map(VecDeque::len).sum();
            let here = pending.get(&device_id).map_or(0, VecDeque::len);
            if total >= MAX_PENDING || here >= MAX_PER_DEVICE {
                return None;
            }
            let queued = pending
                .values()
                .flatten()
                .filter(|p| p.sent.plugin_id == sent.plugin_id)
                .count();
            let window = self
                .inner
                .window
                .saturating_add(
                    self.inner
                        .per_queued
                        .saturating_mul(u32::try_from(queued).unwrap_or(u32::MAX)),
                )
                .min(self.inner.max_window);
            pending
                .entry(device_id.clone())
                .or_default()
                .push_back(Pending {
                    id,
                    sent,
                    sent_at: Utc::now(),
                    window,
                    expect,
                    tx,
                });
            window
        };
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(window).await;
            this.expire(&device_id, id);
        });
        Some(rx)
    }

    /// The device published state. It confirms the oldest command held for
    /// the device whose correlation id it carries, and each command whose
    /// expected keys it, with the device's earlier reports, has now carried
    /// (see the module docs). Not a report whose `last_command_error` is
    /// set — a plugin saying a command failed (hc-caseta, hc-sonos) before
    /// its result arrives.
    pub fn state_seen(&self, device_id: &str, incoming: &JsonValue) {
        if incoming
            .get("last_command_error")
            .is_some_and(|e| !e.is_null())
        {
            return;
        }
        let Some(report) = incoming.as_object() else {
            return;
        };
        let correlation = report_correlation(incoming);
        let command_id = report_command_id(incoming);
        let settled: Vec<Pending> = {
            let mut pending = self.inner.pending.lock().unwrap();
            let Some(q) = pending.get_mut(device_id) else {
                return;
            };
            // Its own command by id, else the oldest of its run.
            let mut by_id = match command_id {
                Some(c) => q
                    .iter()
                    .position(|p| p.sent.command_id.as_deref() == Some(c)),
                None => correlation.and_then(|c| {
                    q.iter()
                        .position(|p| p.sent.correlation_id.as_deref() == Some(c))
                }),
            };
            let mut settled = Vec::new();
            let mut kept = VecDeque::with_capacity(q.len());
            for (i, mut p) in q.drain(..).enumerate() {
                if by_id == Some(i) {
                    by_id = None;
                    settled.push(p);
                    continue;
                }
                if let Some(expect) = &mut p.expect {
                    expect
                        .retain(|k, want| !report.get(k).is_some_and(|got| reported_as(want, got)));
                    if expect.is_empty() {
                        settled.push(p);
                        continue;
                    }
                }
                kept.push_back(p);
            }
            if kept.is_empty() {
                pending.remove(device_id);
            } else {
                *q = kept;
            }
            settled
        };
        for p in settled {
            self.finish(p, Resolution::Confirmed);
        }
    }

    /// The plugin of `device_id`, as the commands sent to it said.
    fn plugin_of(&self, device_id: &str) -> Option<String> {
        self.inner
            .seen
            .lock()
            .unwrap()
            .of_device
            .get(device_id)
            .cloned()
    }

    /// A `cmd/result` from the device. From then on its plugin's
    /// `plugin_command_result` events are ignored, for every device.
    pub fn cmd_result(&self, device_id: &str, answer: CmdResult) {
        if let Some(plugin) = self.plugin_of(device_id) {
            let mut seen = self.inner.seen.lock().unwrap();
            seen.answer.insert(plugin.clone());
            seen.speak_result.insert(plugin);
        }
        match answer.command_id.as_deref() {
            Some(id) => self.result_for(device_id, id, answer.ok, answer.code, answer.message),
            None => self.result(device_id, answer.ok, answer.code, answer.message),
        }
    }

    /// An answer naming its command: it settles that command, if it is
    /// still held. One no longer held (already confirmed by its state, or
    /// its window over) settles nothing: before command ids, it would have
    /// settled the next command instead.
    fn result_for(
        &self,
        device_id: &str,
        command_id: &str,
        ok: bool,
        code: Option<String>,
        message: Option<String>,
    ) {
        let p = {
            let mut pending = self.inner.pending.lock().unwrap();
            let Some(q) = pending.get_mut(device_id) else {
                return self.unheld_answer(device_id, command_id, ok, message.as_deref());
            };
            let Some(at) = q
                .iter()
                .position(|p| p.sent.command_id.as_deref() == Some(command_id))
            else {
                return self.unheld_answer(device_id, command_id, ok, message.as_deref());
            };
            let p = q.remove(at);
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

    /// An answer for a command not held now. Said, so a late failure still
    /// reaches the log; it changes nothing.
    fn unheld_answer(&self, device_id: &str, command_id: &str, ok: bool, message: Option<&str>) {
        if ok {
            debug!(device_id, command_id, "An answer for command {command_id} to {device_id}, which is no longer waited on (confirmed already, or its time was up): it worked. Nothing else is settled by it");
        } else {
            let why = message.unwrap_or("no reason given");
            info!(device_id, command_id, why, "A late answer for command {command_id} to {device_id}, which is no longer waited on: it failed ({why}). The command already shows as not confirmed; nothing else is settled by it");
        }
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
        if let Some(plugin) = self.plugin_of(device_id) {
            let mut seen = self.inner.seen.lock().unwrap();
            if seen.speak_result.contains(&plugin) {
                return;
            }
            seen.answer.insert(plugin);
        }
        self.result(device_id, ok, code, message);
    }

    /// The device's plugin said how a command went (`cmd/result`, or a
    /// `plugin_command_result` event). It settles the oldest command held
    /// for the device, as plugins act on them in order; with none held it
    /// is ignored.
    pub fn result(&self, device_id: &str, ok: bool, code: Option<String>, message: Option<String>) {
        let p = {
            let mut pending = self.inner.pending.lock().unwrap();
            let Some(q) = pending.get_mut(device_id) else {
                return;
            };
            let p = q.pop_front();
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
            let waited = p.window;
            self.finish(p, Resolution::Unconfirmed { waited });
        }
    }

    fn finish(&self, p: Pending, r: Resolution) {
        let ok = r.is_confirmed();
        // Core is no plugin: its commands have no plugin health to count
        // against (one turning on a mode that follows the sun is the
        // sender's mistake). Those not confirmed are still announced.
        if !is_core(&p.sent.device_id, &p.sent.plugin_id) {
            self.record(&p.sent.plugin_id, &p.sent.device_id, ok);
        }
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
                "{}",
                if status == "failed" {
                    format!(
                        "The command from {} to {} failed: its plugin {} said {message}. homeCore shows what the device last reported",
                        p.sent.source, p.sent.device_id, p.sent.plugin_id
                    )
                } else {
                    format!(
                        "{} did not confirm the command from {} within {} s; homeCore shows what the device last reported. Its plugin {} may be down or the device unreachable",
                        p.sent.device_id,
                        p.sent.source,
                        p.window.as_secs(),
                        p.sent.plugin_id
                    )
                }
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
    fn record(&self, plugin_id: &str, device_id: &str, ok: bool) {
        let changed = match self.inner.plugins.write() {
            Ok(mut plugins) => {
                let log = plugins.commands.entry(plugin_id.to_string()).or_default();
                let changed = log.back().map_or(!ok, |last| last.ok != ok);
                log.push_back(CommandOutcome {
                    at: Utc::now(),
                    ok,
                    device_id: device_id.to_string(),
                });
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
pub fn parse_cmd_result(payload: &[u8]) -> Option<CmdResult> {
    let v: JsonValue = serde_json::from_slice(payload).ok()?;
    let ok = v.get("ok")?.as_bool()?;
    let text = |k: &str| v.get(k).and_then(JsonValue::as_str).map(str::to_string);
    Some(CmdResult {
        ok,
        code: text("code"),
        message: text("message"),
        command_id: text(hc_types::device::COMMAND_ID),
    })
}

/// A `cmd/result`: `{"ok", "code"?, "message"?, "command_id"?}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdResult {
    pub ok: bool,
    pub code: Option<String>,
    pub message: Option<String>,
    /// The command it answers (`_hc.command_id` of the command sent). Without
    /// one, it settles the device's oldest held command.
    pub command_id: Option<String>,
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
    /// `"{device} didn't report back within {N} s"` for each command that
    /// got no response.
    pub unconfirmed: Vec<String>,
    /// `"{device}: {the plugin's words}"` for each failure.
    pub failed: Vec<String>,
}

/// Wait for each step's commands to settle (each within its window, at most
/// [`MAX_WINDOW`]).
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
                Ok(Resolution::Unconfirmed { waited }) => {
                    any = true;
                    unconfirmed.push(format!(
                        "{name} didn't report back within {}",
                        seconds(waited)
                    ));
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

/// `5 s`, or `0.3 s` for a window that isn't a whole number of seconds.
fn seconds(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        format!("{} s", d.as_secs())
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A `cmd/result` naming no command, as plugins sent before command ids.
    fn plain(ok: bool, code: Option<String>, message: Option<String>) -> CmdResult {
        CmdResult {
            ok,
            code,
            message,
            command_id: None,
        }
    }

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
            command_id: None,
        }
    }

    /// `sent(device)` with its own command id.
    fn sent_as(device: &str, id: &str) -> Sent {
        Sent {
            command_id: Some(id.into()),
            ..sent(device)
        }
    }

    fn answer(ok: bool, id: &str) -> CmdResult {
        CmdResult {
            ok,
            code: None,
            message: (!ok).then(|| "it failed".to_string()),
            command_id: Some(id.into()),
        }
    }

    /// An answer naming its command settles that one, even when an older
    /// command is held: the older one stays held.
    #[tokio::test]
    async fn an_answer_settles_the_command_it_names() {
        let (c, _, _) = tracker();
        let first = c.track(sent_as("hue_1", "a"), Some(&off())).unwrap();
        let second = c.track(sent_as("hue_1", "b"), Some(&off())).unwrap();
        c.cmd_result("hue_1", answer(false, "b"));
        assert!(matches!(
            second.await.unwrap(),
            Resolution::Failed { message: Some(m), .. } if m == "it failed"
        ));
        assert_eq!(c.pending_count(), 1, "the first is still held");
        c.cmd_result("hue_1", answer(true, "a"));
        assert_eq!(first.await.unwrap(), Resolution::Confirmed);
    }

    /// The 2026-12 failure: a plugin answered a command after core stopped
    /// waiting, and the late answer settled the next command. Named, a late
    /// answer settles nothing.
    #[tokio::test]
    async fn a_late_answer_settles_no_other_command() {
        let (c, _, _) = tracker();
        let late = c.track(sent_as("roku_1", "a"), Some(&off())).unwrap();
        assert!(matches!(
            late.await.unwrap(),
            Resolution::Unconfirmed { .. }
        ));
        let next = c.track(sent_as("roku_1", "b"), Some(&off())).unwrap();
        c.cmd_result("roku_1", answer(false, "a"));
        assert_eq!(c.pending_count(), 1, "the next is untouched");
        c.cmd_result("roku_1", answer(true, "b"));
        assert_eq!(next.await.unwrap(), Resolution::Confirmed);
    }

    /// State carrying the command's id confirms it; the answer that follows
    /// (hc-yolink, hc-zwave send both) then settles no second command.
    #[tokio::test]
    async fn state_then_answer_settles_one_command() {
        let (c, _, _) = tracker();
        let a = c.track(sent_as("yo_1", "a"), Some(&off())).unwrap();
        let b = c.track(sent_as("yo_1", "b"), Some(&off())).unwrap();
        c.state_seen("yo_1", &json!({"rssi": -50, "_hc": {"command_id": "a"}}));
        assert_eq!(a.await.unwrap(), Resolution::Confirmed);
        c.cmd_result("yo_1", answer(true, "a"));
        assert_eq!(c.pending_count(), 1, "b is still held");
        c.cmd_result("yo_1", answer(true, "b"));
        assert_eq!(b.await.unwrap(), Resolution::Confirmed);
    }

    /// An answer without an id (a plugin from before command ids) settles
    /// the oldest held command, as before.
    #[tokio::test]
    async fn an_answer_without_an_id_settles_the_oldest() {
        let (c, _, _) = tracker();
        let first = c.track(sent_as("hue_1", "a"), Some(&off())).unwrap();
        let _second = c.track(sent_as("hue_1", "b"), Some(&off())).unwrap();
        c.cmd_result("hue_1", plain(true, None, None));
        assert_eq!(first.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 1);
    }

    /// A device that is off, so `{"on": true}` changes it.
    fn off() -> HashMap<String, JsonValue> {
        HashMap::from([("on".to_string(), json!(false))])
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
        let rx = c.track(sent("hue_1"), Some(&off())).unwrap();
        c.state_seen("hue_1", &json!({"on": true}));
        assert_eq!(rx.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 0);
        assert_eq!(outcomes(&plugins), [true]);
    }

    #[tokio::test]
    async fn a_report_of_a_command_error_is_not_a_confirmation() {
        let (c, _plugins, _bus) = tracker();
        let rx = c.track(sent("hue_1"), Some(&off())).unwrap();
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
    async fn results_settle_the_oldest_command_first() {
        let (c, _plugins, _bus) = tracker();
        let first = c.track(sent("hue_1"), Some(&off())).unwrap();
        let second = c.track(sent("hue_1"), Some(&off())).unwrap();
        c.result("hue_1", true, None, None);
        assert_eq!(first.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 1);
        c.result("hue_1", false, None, Some("busy".into()));
        assert!(matches!(second.await.unwrap(), Resolution::Failed { .. }));
    }

    #[tokio::test]
    async fn a_plugin_that_sends_cmd_result_has_its_older_event_ignored_on_every_device() {
        let (c, _plugins, _bus) = tracker();
        let first = c.track(sent("hue_1"), Some(&off())).unwrap();
        let second = c.track(sent("hue_1"), Some(&off())).unwrap();
        c.cmd_result("hue_1", plain(true, None, None));
        // The same command's plugin_command_result must not settle `second`.
        c.legacy_result("hue_1", true, None, None);
        assert_eq!(first.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 1);
        c.state_seen("hue_1", &json!({"on": true}));
        assert_eq!(second.await.unwrap(), Resolution::Confirmed);

        // Another device of the same plugin, its first failure since core
        // started: the event that comes with `cmd/result` settles nothing.
        let a = c.track(sent("hue_2"), Some(&off())).unwrap();
        let b = c.track(sent("hue_2"), Some(&off())).unwrap();
        c.cmd_result("hue_2", plain(false, None, Some("bridge gone".into())));
        c.legacy_result("hue_2", false, None, Some("bridge gone".into()));
        assert!(matches!(a.await.unwrap(), Resolution::Failed { .. }));
        assert_eq!(c.pending_count(), 1);
        c.cmd_result("hue_2", plain(true, None, None));
        assert_eq!(b.await.unwrap(), Resolution::Confirmed);

        // A plugin that only sends the event is still heard.
        let mut s = sent("caseta_1");
        s.plugin_id = "plugin.caseta".into();
        let other = c.track(s, Some(&off())).unwrap();
        c.legacy_result("caseta_1", true, None, None);
        assert_eq!(other.await.unwrap(), Resolution::Confirmed);
        assert!(c.answers("plugin.caseta"));
    }

    /// Hc-matter and hc-isy report only what changed: a command that leaves
    /// the device as it was gets no report, so it isn't held — unless its
    /// plugin is known to answer commands.
    #[tokio::test]
    async fn only_commands_that_can_be_seen_answered_are_held() {
        let (c, _plugins, _bus) = tracker();
        let on = HashMap::from([("on".to_string(), json!(true))]);
        let mut s = sent("matter_1");
        s.plugin_id = "plugin.matter".into();
        // Already on, an action, keys the device doesn't report: not held.
        assert!(c.track(s.clone(), Some(&on)).is_none());
        let mut act = s.clone();
        act.command = json!({"action": "identify"});
        assert!(c.track(act.clone(), Some(&on)).is_none());
        let mut unseen = s.clone();
        unseen.command = json!({"transition_ms": 400, "_hc": {"x": 1}});
        assert!(c.track(unseen, Some(&on)).is_none());
        // State unknown: not held either.
        assert!(c.track(s.clone(), None).is_none());
        // A number equal to the one there, written as a float: no change.
        let lvl = HashMap::from([("brightness_pct".to_string(), json!(50))]);
        let mut same = s.clone();
        same.command = json!({"brightness_pct": 50.0});
        assert!(c.track(same, Some(&lvl)).is_none());
        // It would change the device: held.
        assert!(c.track(s.clone(), Some(&off())).is_some());
        assert_eq!(c.pending_count(), 1);
        c.cmd_result("matter_1", plain(true, None, None));
        // Once the plugin is heard answering, even no-change commands are held,
        assert!(c.answers("plugin.matter"));
        let rx = c.track(act, Some(&on)).unwrap();
        // and no state report confirms one by its keys.
        c.state_seen("matter_1", &json!({"on": true, "action": "identify"}));
        assert_eq!(c.pending_count(), 1);
        c.cmd_result("matter_1", plain(true, None, None));
        assert_eq!(rx.await.unwrap(), Resolution::Confirmed);
    }

    /// A report confirms a command only when it shows the command took.
    #[tokio::test]
    async fn only_a_report_that_shows_the_command_took_confirms_it() {
        let (c, _plugins, _bus) = tracker();
        let state = HashMap::from([
            ("on".to_string(), json!(false)),
            ("brightness_pct".to_string(), json!(30)),
            ("lock_state".to_string(), json!("locked")),
        ]);
        let mut s = sent("dev_1");
        s.correlation_id = Some("cid-1".into());
        s.command = json!({"on": true, "brightness_pct": 50, "transition_ms": 400});
        let rx = c.track(s.clone(), Some(&state)).unwrap();
        // Unrelated reports, diagnostics and a contrary value: nothing.
        c.state_seen("dev_1", &json!({"connection": "push"}));
        c.state_seen("dev_1", &json!({"position_ms": 1200, "pushed": true}));
        c.state_seen("dev_1", &json!({"last_command": "on", "last_seen": "now"}));
        c.state_seen("dev_1", &json!({"on": false}));
        assert_eq!(c.pending_count(), 1);
        // Change-only reports, taken together: on, then the level (a number
        // the plugin converted — present is enough).
        c.state_seen("dev_1", &json!({"on": true}));
        assert_eq!(c.pending_count(), 1);
        c.state_seen("dev_1", &json!({"brightness_pct": 49.8}));
        assert_eq!(rx.await.unwrap(), Resolution::Confirmed);

        // A refused lock command republishes the unchanged state.
        let mut lock = sent("lock_1");
        lock.command = json!({"lock_state": "unlocked"});
        let rx = c.track(lock, Some(&state)).unwrap();
        c.state_seen("lock_1", &json!({"lock_state": "locked", "on": false}));
        assert_eq!(c.pending_count(), 1);
        c.state_seen("lock_1", &json!({"lock_state": "Unlocked"}));
        assert_eq!(rx.await.unwrap(), Resolution::Confirmed);

        // A report carrying the command's correlation id confirms it — the
        // oldest command with that id only.
        let a = c.track(s.clone(), Some(&state)).unwrap();
        let b = c.track(s.clone(), Some(&state)).unwrap();
        c.state_seen(
            "dev_1",
            &json!({"brightness_pct": 30, "_hc": {"change": {"correlation_id": "cid-1"}}}),
        );
        assert_eq!(a.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 1);
        c.state_seen("dev_1", &json!({"correlation_id": "cid-1"}));
        assert_eq!(b.await.unwrap(), Resolution::Confirmed);
        assert_eq!(c.pending_count(), 0);
    }

    /// A plugin working one command at a time reaches the last of a burst
    /// last: each command has longer for those already held for its plugin.
    #[tokio::test]
    async fn a_burst_to_one_plugin_gets_longer_windows() {
        let plugins = Arc::new(RwLock::new(PluginAlerts::default()));
        let c = CommandConfirm::with_windows(
            plugins,
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(500),
        );
        let rxs: Vec<_> = (0..4)
            .map(|i| c.track(sent(&format!("yo_{i}")), Some(&off())).unwrap())
            .collect();
        let mut waited = Vec::new();
        for rx in rxs {
            match rx.await.unwrap() {
                Resolution::Unconfirmed { waited: w } => waited.push(w.as_millis()),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(waited, [200, 400, 500, 500]);
    }

    #[tokio::test]
    async fn a_command_turned_away_leaves_no_empty_queue() {
        let (c, _plugins, _bus) = tracker();
        for i in 0..MAX_PENDING / MAX_PER_DEVICE {
            for _ in 0..MAX_PER_DEVICE {
                c.track(sent(&format!("hue_{i}")), Some(&off())).unwrap();
            }
        }
        let devices = c.inner.pending.lock().unwrap().len();
        assert!(c.track(sent("hue_new"), Some(&off())).is_none());
        assert_eq!(c.inner.pending.lock().unwrap().len(), devices);
    }

    #[tokio::test]
    async fn commands_not_confirmed_are_remembered_boundedly() {
        let (c, _plugins, _bus) = tracker();
        let ok = c.track(sent("hue_1"), Some(&off())).unwrap();
        c.state_seen("hue_1", &json!({"on": true}));
        ok.await.unwrap();
        assert!(c.not_confirmed().is_empty());
        let failed = c.track(sent("hue_2"), Some(&off())).unwrap();
        c.result("hue_2", false, None, Some("bridge gone".into()));
        failed.await.unwrap();
        let lost = c.track(sent("hue_3"), Some(&off())).unwrap();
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
            let rx = c.track(sent("hue_4"), Some(&off())).unwrap();
            c.result("hue_4", false, None, None);
            rx.await.unwrap();
        }
        assert_eq!(c.not_confirmed().len(), NOT_CONFIRMED_KEPT);
    }

    #[tokio::test]
    async fn a_result_not_ok_fails_and_is_announced() {
        let (c, plugins, bus) = tracker();
        let mut events = bus.subscribe();
        let rx = c.track(sent("hue_1"), Some(&off())).unwrap();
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
        let rx = c.track(sent("hue_1"), Some(&off())).unwrap();
        tokio::time::sleep(WINDOW - Duration::from_millis(100)).await;
        assert_eq!(c.pending_count(), 1);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            rx.await.unwrap(),
            Resolution::Unconfirmed { waited: WINDOW }
        );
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
        assert!(c.track(s, Some(&off())).is_none());
        let held: Vec<_> = (0..MAX_PER_DEVICE + 3)
            .filter_map(|_| c.track(sent("hue_1"), Some(&off())))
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
            Some(plain(true, None, None))
        );
        assert_eq!(
            parse_cmd_result(br#"{"ok":false,"message":"gone","command_id":"c-7"}"#),
            Some(CmdResult {
                ok: false,
                code: None,
                message: Some("gone".into()),
                command_id: Some("c-7".into()),
            })
        );
        assert_eq!(parse_cmd_result(br#"{"code":"x"}"#), None);
    }

    #[tokio::test]
    async fn a_step_settles_to_its_worst_command() {
        let (c, _plugins, _bus) = tracker();
        let run = RunConfirm::default();
        for d in ["hue_1", "hue_2"] {
            let rx = c.track(sent(d), Some(&off())).unwrap();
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
        assert_eq!(
            settled[0].1.unconfirmed,
            ["hue_2 name didn't report back within 0.3 s"]
        );
    }
}
