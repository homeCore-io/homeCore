//! What a plugin says about its own connection, beyond "I am alive".
//!
//! From about 2026-12-02 two MQTT clients named `plugin.hue` ran in one hc-hue
//! process for three days and pushed each other off the broker every two
//! seconds. Nothing a plugin sent could tell homeCore that. This module holds
//! what can:
//!
//! - a guard so one process cannot connect the same plugin id to the same
//!   broker twice ([`claim`]);
//! - an `instance_id` chosen once per process, and the process id, so core can
//!   see two processes (or two clients) heartbeating under one id;
//! - counts of connects, of connections replaced within seconds of being made
//!   (the sign of another client with this id), and of commands the plugin
//!   received but could not act on;
//! - free-form `diagnostics` a plugin fills in (last good upstream contact and
//!   the like), passed through to the plugin page unchanged;
//! - the `cmd/result` payload a plugin publishes after acting on a command.
//!
//! Every field is optional on the wire; core accepts heartbeats without them.

use hc_types::PluginNotice;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::warn;

use crate::PluginNotices;

/// A disconnect this soon after a ConnAck counts as being replaced: the broker
/// accepted us and then dropped us, which is what it does when another client
/// logs in with the same id.
pub(crate) const REPLACED_WITHIN: Duration = Duration::from_secs(5);
/// More than this many replacements inside [`REPLACED_WINDOW`] raises the
/// `connection_replaced` notice.
pub(crate) const REPLACED_THRESHOLD: usize = 3;
pub(crate) const REPLACED_WINDOW: Duration = Duration::from_secs(5 * 60);
/// The notice clears after this long with no replacement.
pub(crate) const REPLACED_QUIET: Duration = Duration::from_secs(5 * 60);

pub(crate) const NOTICE_REPLACED: &str = "connection_replaced";
pub(crate) const NOTICE_LOGIN_REFUSED: &str = "login_refused";
pub(crate) const NOTICE_SUBSCRIPTION_REFUSED: &str = "subscription_refused";

/// How often a dropped command is logged at most (the count always goes up).
const DROPPED_WARN_EVERY: Duration = Duration::from_secs(30);

// ── Process identity ──────────────────────────────────────────────────────

/// Random id chosen once per process start, the same across reconnects.
///
/// No `rand` dependency: std's `RandomState` is seeded from the OS's random
/// source per process, which is all an id needs to differ between two
/// processes.
pub fn instance_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u32(std::process::id());
        if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            h.write_u128(t.as_nanos());
        }
        format!("{:016x}", h.finish())
    })
}

// ── One connection per plugin id ──────────────────────────────────────────

fn live_ids() -> &'static Mutex<HashSet<String>> {
    static LIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LIVE.get_or_init(Default::default)
}

/// Held by a [`PluginClient`](crate::PluginClient); releases its id when the
/// client is dropped (its run loop ended or its task was aborted).
#[derive(Debug)]
pub(crate) struct LiveIdGuard(String);

impl Drop for LiveIdGuard {
    fn drop(&mut self) {
        // Recover a poisoned lock, as `claim` does: leaving the id in the set
        // would refuse every later connect for it.
        live_ids()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

/// Claim `plugin_id` on `host:port` for this process.
///
/// Keyed by broker as well as id: two clients with one id only fight when
/// they share a broker, and tests that run an in-process broker each on its
/// own port legitimately reuse a plugin id in parallel.
pub(crate) fn claim(plugin_id: &str, host: &str, port: u16) -> anyhow::Result<LiveIdGuard> {
    let key = format!("{plugin_id}@{host}:{port}");
    let mut set = live_ids().lock().unwrap_or_else(|p| p.into_inner());
    if !set.insert(key.clone()) {
        anyhow::bail!(
            "{plugin_id} is already connected to the broker at {host}:{port} from this \
             process. A second connection with the same id would push the first off the \
             broker every few seconds and commands would be lost. Keep using the first \
             client, or drop it (end its run loop) before connecting again."
        );
    }
    Ok(LiveIdGuard(key))
}

// ── Connection watch ──────────────────────────────────────────────────────

/// What the notice should do after an evaluation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoticeChange {
    Raise,
    Clear,
    Keep,
}

/// What one failed poll of the event loop says about the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollFailure {
    /// The broker answered the login with a refusal code (an external broker
    /// such as Mosquitto does this).
    Refused(&'static str),
    /// No connection could be opened at all: nothing listening, no route, a
    /// timeout. The broker is down or elsewhere; no login was tried.
    Unreachable,
    /// The connection was open and the broker closed or reset it without a
    /// reason. Before a ConnAck this is how homeCore's own broker (rumqttd)
    /// refuses a login — it sends no CONNACK, it hangs up. Seconds after one,
    /// it is how it drops a client whose id another client has just taken.
    Closed,
    /// Ended by something on this side or by a protocol fault: a message too
    /// large to send, bytes that did not parse, an unanswered ping. Never a
    /// sign of another client with this id.
    Local,
}

impl PollFailure {
    pub(crate) fn of(e: &rumqttc::ConnectionError) -> Self {
        use rumqttc::{ConnectReturnCode as Code, ConnectionError as E, StateError as S};
        match e {
            E::ConnectionRefused(Code::BadUserNamePassword) => {
                Self::Refused("bad username or password")
            }
            E::ConnectionRefused(Code::NotAuthorized) => Self::Refused("not authorized"),
            // rumqttc returns `Io` and `NetworkTimeout` only while opening the
            // socket; once it is open every error comes back as `MqttState`.
            E::Io(_) | E::NetworkTimeout => Self::Unreachable,
            E::MqttState(S::ConnectionAborted | S::Io(_)) | E::FlushTimeout => Self::Closed,
            _ => Self::Local,
        }
    }
}

/// This many connections in a row closed by the broker before it accepted the
/// login (no ConnAck since start or since the last good session) are taken as
/// a refused login.
pub(crate) const CLOSED_BEFORE_CONNACK_REFUSED: u32 = 3;

/// A spell of refused logins is logged at warn at most this often.
pub(crate) const REFUSED_WARN_EVERY: Duration = Duration::from_secs(5 * 60);

/// What the run loop should do about a failed poll.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Pushed off seconds after connecting: another client may hold this id.
    Replaced,
    /// The login was refused: say so, and wait `wait` before the next try.
    LoginRefused {
        reason: &'static str,
        wait: Duration,
        /// Whether this one is due a warn line: the first of a spell, then at
        /// most every [`REFUSED_WARN_EVERY`].
        log: bool,
        /// Refused logins in this spell, this one included.
        attempts: u32,
    },
    /// Anything else: log it and retry shortly.
    Failed,
}

/// Connects and replacements, with the times needed to judge them.
#[derive(Debug, Default)]
pub(crate) struct ConnWatch {
    last_connack: Option<Instant>,
    replaced_at: VecDeque<Instant>,
    notice_raised: bool,
    /// Logins refused in a row; drives the slower retry.
    pub(crate) refused_streak: u32,
    /// Connections in a row the broker closed before its ConnAck.
    closed_before_connack: u32,
    /// When a refused login was last logged at warn.
    refused_warned: Option<Instant>,
}

impl ConnWatch {
    pub(crate) fn on_connack(&mut self, now: Instant) {
        self.last_connack = Some(now);
        self.refused_streak = 0;
        self.closed_before_connack = 0;
        self.refused_warned = None;
    }

    /// The connection dropped, or an attempt to make one failed.
    pub(crate) fn on_failure(&mut self, now: Instant, failure: PollFailure) -> Verdict {
        if let Some(at) = self.last_connack.take() {
            // We were connected. Only a drop the broker made, with nothing on
            // this side to explain it, counts as being replaced.
            if failure == PollFailure::Closed
                && now.saturating_duration_since(at) <= REPLACED_WITHIN
            {
                self.replaced_at.push_back(now);
                return Verdict::Replaced;
            }
            return Verdict::Failed;
        }
        // Still trying to connect: a failed attempt, never a replacement.
        let reason = match failure {
            PollFailure::Refused(reason) => reason,
            PollFailure::Closed => {
                self.closed_before_connack = self.closed_before_connack.saturating_add(1);
                if self.closed_before_connack < CLOSED_BEFORE_CONNACK_REFUSED {
                    return Verdict::Failed;
                }
                "it hung up before accepting the login, several times in a row"
            }
            PollFailure::Unreachable => {
                // The broker could not be reached at all, which says nothing
                // about the login.
                self.closed_before_connack = 0;
                return Verdict::Failed;
            }
            PollFailure::Local => return Verdict::Failed,
        };
        let wait = self.refused_backoff();
        let log = self
            .refused_warned
            .is_none_or(|t| now.saturating_duration_since(t) >= REFUSED_WARN_EVERY);
        if log {
            self.refused_warned = Some(now);
        }
        Verdict::LoginRefused {
            reason,
            wait,
            log,
            attempts: self.refused_streak,
        }
    }

    fn recent(&mut self, now: Instant) -> usize {
        while let Some(&t) = self.replaced_at.front() {
            if now.saturating_duration_since(t) > REPLACED_WINDOW {
                self.replaced_at.pop_front();
            } else {
                break;
            }
        }
        self.replaced_at.len()
    }

    /// Whether the `connection_replaced` notice should go up, come down, or
    /// stay as it is.
    pub(crate) fn evaluate(&mut self, now: Instant) -> NoticeChange {
        let last = self.replaced_at.back().copied();
        let recent = self.recent(now);
        if !self.notice_raised && recent > REPLACED_THRESHOLD {
            self.notice_raised = true;
            return NoticeChange::Raise;
        }
        if self.notice_raised {
            let quiet = last.is_none_or(|t| now.saturating_duration_since(t) >= REPLACED_QUIET);
            if quiet {
                self.notice_raised = false;
                return NoticeChange::Clear;
            }
        }
        NoticeChange::Keep
    }

    /// The wait before trying again after a refused login: 2 s doubling to a
    /// minute. Wrong credentials do not fix themselves in two seconds, and
    /// retrying that fast fills the broker's log.
    pub(crate) fn refused_backoff(&mut self) -> Duration {
        self.refused_streak = self.refused_streak.saturating_add(1);
        let secs = 2u64.saturating_mul(1 << self.refused_streak.min(6).saturating_sub(1));
        Duration::from_secs(secs.min(60))
    }
}

// ── Shared counters ───────────────────────────────────────────────────────

/// Everything the heartbeat reports beyond the basics, shared by the client,
/// its publishers, the run loop and the heartbeat task.
#[derive(Debug, Default)]
pub(crate) struct Telemetry {
    pub(crate) connects: AtomicU64,
    pub(crate) replaced: AtomicU64,
    pub(crate) dropped_commands: AtomicU64,
    pub(crate) conn: Mutex<ConnWatch>,
    diagnostics: Mutex<Map<String, Value>>,
    dropped_log: Mutex<DroppedLog>,
    /// Wakes the heartbeat task so a changed notice goes out now, not at the
    /// next interval.
    pub(crate) wake: Arc<Notify>,
    /// Which subscription each broker answer is for (see `sub_acks`).
    pub(crate) subscriptions: crate::sub_acks::Ledger,
    /// Topics the broker refused on this connection.
    refused: Mutex<std::collections::BTreeSet<String>>,
    /// A refused topic was unsubscribed: the notice is said again on the
    /// next event, answer or not.
    refused_forgotten: std::sync::atomic::AtomicBool,
}

#[derive(Debug, Default)]
struct DroppedLog {
    last_warn: Option<Instant>,
    suppressed: u64,
}

impl Telemetry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn wake_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    /// Follow the event loop's subscriptions: say so, on the plugin page and
    /// in the log, while the broker refuses any. A refused subscription is
    /// otherwise silent — the plugin just never hears what it asked for.
    pub(crate) fn on_subscriptions(
        &self,
        plugin_id: &str,
        event: &Result<rumqttc::Event, rumqttc::ConnectionError>,
        pending: &VecDeque<rumqttc::Request>,
        notices: &PluginNotices,
    ) {
        let connack = matches!(
            event,
            Ok(rumqttc::Event::Incoming(rumqttc::Packet::ConnAck(_)))
        );
        if connack {
            // Every subscription is asked for again on a new connection; the
            // notice stays until their answers say otherwise.
            self.refused
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        let answers = self.subscriptions.observe(event, pending);
        let forgotten = !connack && self.refused_forgotten.swap(false, Ordering::Relaxed);
        if answers.is_empty() && !forgotten {
            return;
        }
        let mut refused = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        for answer in answers {
            match answer {
                crate::sub_acks::Answer::Refused(topic) => {
                    if refused.insert(topic.clone()) {
                        tracing::error!(
                            topic,
                            "The broker refused plugin {plugin_id}'s subscription to {topic}, so nothing on that \
                             topic reaches the plugin; the plugin page shows a notice. Check the broker's permissions for this plugin"
                        );
                    }
                }
                crate::sub_acks::Answer::Accepted(topic) => {
                    refused.remove(&topic);
                }
            }
        }
        if refused.is_empty() {
            notices.clear(NOTICE_SUBSCRIPTION_REFUSED);
        } else {
            notices.raise(subscription_refused_notice(&refused));
        }
    }

    /// The plugin unsubscribed from `topic`: a refusal of it no longer
    /// matters, and the notice says so on the next event.
    pub(crate) fn forget_subscription(&self, topic: &str) {
        let removed = self
            .refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(topic);
        if removed {
            self.refused_forgotten.store(true, Ordering::Relaxed);
        }
    }

    /// A ConnAck arrived.
    pub(crate) fn on_connack(&self, now: Instant, notices: &PluginNotices) {
        self.connects.fetch_add(1, Ordering::Relaxed);
        self.conn.lock().unwrap().on_connack(now);
        notices.clear(NOTICE_LOGIN_REFUSED);
    }

    /// A poll of the event loop failed: the connection dropped, or an attempt
    /// to make one did not succeed. Counts replacements, raises
    /// `connection_replaced` or `login_refused` as the counts say, and tells
    /// the run loop what to do next.
    pub(crate) fn on_failure(
        &self,
        now: Instant,
        failure: PollFailure,
        notices: &PluginNotices,
    ) -> Verdict {
        let verdict = self.conn.lock().unwrap().on_failure(now, failure);
        match &verdict {
            Verdict::Replaced => {
                self.replaced.fetch_add(1, Ordering::Relaxed);
            }
            Verdict::LoginRefused { reason, .. } => notices.raise(login_refused_notice(reason)),
            Verdict::Failed => {}
        }
        self.evaluate(now, notices);
        verdict
    }

    /// Raise or clear `connection_replaced` as the counts say.
    pub(crate) fn evaluate(&self, now: Instant, notices: &PluginNotices) {
        let change = self.conn.lock().unwrap().evaluate(now);
        match change {
            NoticeChange::Raise => notices.raise(replaced_notice()),
            NoticeChange::Clear => notices.clear(NOTICE_REPLACED),
            NoticeChange::Keep => {}
        }
    }

    fn record_dropped(&self, plugin: &str, device_id: &str, reason: &str) {
        let total = self.dropped_commands.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        let mut log = self.dropped_log.lock().unwrap();
        let due = log
            .last_warn
            .is_none_or(|t| now.saturating_duration_since(t) >= DROPPED_WARN_EVERY);
        if due {
            warn!(
                plugin_id = plugin,
                device_id,
                reason,
                total,
                also_dropped_since_last_warning = log.suppressed,
                "Plugin {plugin} dropped a command for device {device_id}: it could not queue it ({reason}). \
                 The device does not act on it; {total} dropped since the plugin started, {} more since the last such line (said at most every 30 s)",
                log.suppressed
            );
            log.last_warn = Some(now);
            log.suppressed = 0;
        } else {
            log.suppressed += 1;
        }
    }

    pub(crate) fn diagnostics_snapshot(&self) -> Map<String, Value> {
        self.diagnostics.lock().unwrap().clone()
    }
}

fn subscription_refused_notice(topics: &std::collections::BTreeSet<String>) -> PluginNotice {
    let listed: Vec<&str> = topics.iter().take(5).map(String::as_str).collect();
    let more = topics.len().saturating_sub(listed.len());
    let mut message = format!(
        "The broker refused this plugin's subscription to {}",
        listed.join(", ")
    );
    if more > 0 {
        message.push_str(&format!(" and {more} more"));
    }
    message.push_str(": nothing on those topics reaches the plugin.");
    PluginNotice::error(NOTICE_SUBSCRIPTION_REFUSED, message).with_remedy(
        "Check the broker's permissions for this plugin. With homeCore's Mosquitto \
         setup a plugin may subscribe to its own homecore/plugins/<plugin id>/ topics \
         and to device topics, and hears commands only for its own devices.",
    )
}

fn login_refused_notice(reason: &str) -> PluginNotice {
    PluginNotice::error(
        NOTICE_LOGIN_REFUSED,
        format!("homeCore's broker refused this plugin's login ({reason})."),
    )
    .with_remedy(
        "Check the plugin's broker password matches the one homeCore has for it. \
         Restarting the plugin from homeCore gives it fresh credentials.",
    )
}

fn replaced_notice() -> PluginNotice {
    PluginNotice::error(
        NOTICE_REPLACED,
        "Another connection keeps taking this plugin's place on the broker. Commands sent \
         while it is pushed off are lost.",
    )
    .with_remedy(
        "Usually a second copy of the plugin is running with the same id. The broker \
         connections list in homeCore shows where each one connects from; stop the extra \
         copy, or restart this plugin from homeCore.",
    )
}

// ── Handles for plugins ───────────────────────────────────────────────────

/// Counts commands a plugin received but could not queue or handle. Sent as
/// `dropped_commands` in every heartbeat, and logged at warn (at most once
/// every 30 s, with how many were dropped since).
///
/// Take it before `run()` consumes the client and move it into the command
/// callback:
///
/// ```rust,ignore
/// let dropped = client.dropped_commands();
/// let busy = client.device_publisher();
/// client.run_managed(move |device_id, payload| {
///     // Read before the payload moves into the queue.
///     let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
///     if let Err(e) = cmd_tx.try_send((device_id.clone(), payload)) {
///         dropped.record(&device_id, &e.to_string());
///         // Queue full: tell the sender now (`cmd/result`, code "busy").
///         if matches!(e, mpsc::error::TrySendError::Full(_)) {
///             busy.report_busy(&device_id, "My plugin", command_id.as_deref());
///         }
///     }
/// }, mgmt).await
/// ```
#[derive(Clone)]
pub struct DroppedCommands {
    pub(crate) plugin_id: String,
    pub(crate) telemetry: Arc<Telemetry>,
}

impl DroppedCommands {
    /// One command was dropped. `reason` is said in the log line.
    pub fn record(&self, device_id: &str, reason: &str) {
        self.telemetry
            .record_dropped(&self.plugin_id, device_id, reason);
    }

    /// How many have been dropped since the process started.
    pub fn count(&self) -> u64 {
        self.telemetry.dropped_commands.load(Ordering::Relaxed)
    }

    /// A detached counter for unit tests.
    pub fn test_instance() -> Self {
        Self {
            plugin_id: "plugin.test".into(),
            telemetry: Telemetry::new(),
        }
    }
}

/// Free-form, plugin-specific facts sent as `diagnostics` in every heartbeat:
/// the last good contact with the upstream device, whether an event stream is
/// up, a firmware version. Core passes the object through unchanged to the
/// plugin endpoints, so keep values small and keys stable.
#[derive(Clone)]
pub struct PluginDiagnostics {
    pub(crate) telemetry: Arc<Telemetry>,
}

impl PluginDiagnostics {
    /// Set one key, replacing what was there.
    pub fn set(&self, key: impl Into<String>, value: impl Into<Value>) {
        self.telemetry
            .diagnostics
            .lock()
            .unwrap()
            .insert(key.into(), value.into());
    }

    /// Remove one key.
    pub fn remove(&self, key: &str) {
        self.telemetry.diagnostics.lock().unwrap().remove(key);
    }

    /// Replace the whole object.
    pub fn replace(&self, all: Map<String, Value>) {
        *self.telemetry.diagnostics.lock().unwrap() = all;
    }

    /// What the next heartbeat will carry.
    pub fn current(&self) -> Map<String, Value> {
        self.telemetry.diagnostics_snapshot()
    }

    /// A detached handle for unit tests.
    pub fn test_instance() -> Self {
        Self {
            telemetry: Telemetry::new(),
        }
    }
}

/// The outcome of acting on one command, published to
/// `homecore/devices/<instance>/<local>/cmd/result` with
/// [`DevicePublisher::publish_command_result`](crate::DevicePublisher::publish_command_result).
///
/// Name the command it answers with [`CommandResult::for_command`]: core then
/// settles exactly that command, and an answer that comes after core stopped
/// waiting settles nothing. Without it, core settles the *oldest* command it
/// holds for the device, so a late answer, or one sent after state already
/// confirmed the command, lands on the next command instead.
///
/// `ok: false` marks the command failed with `message`, which a rule run then
/// shows; `ok: true` confirms it even when the device's state did not change
/// (setting a light to the level it already had).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The command it answers: `_hc.command_id` of the command's payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
}

impl CommandResult {
    /// The command was carried out.
    pub fn ok() -> Self {
        Self {
            ok: true,
            code: None,
            message: None,
            command_id: None,
        }
    }

    /// Naming the command it answers, from the command's payload as the
    /// plugin received it. A payload without an id (a core from before
    /// command ids) leaves it unnamed.
    pub fn for_command(mut self, command: &serde_json::Value) -> Self {
        self.command_id = hc_types::device::command_id(command).map(str::to_string);
        self
    }

    /// The command could not be carried out. `message` is shown to people:
    /// say what happened in plain words.
    pub fn failed(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            code: Some(code.into()),
            message: Some(message.into()),
            command_id: None,
        }
    }
}

// ── The heartbeat ─────────────────────────────────────────────────────────

/// The heartbeat payload. Pulled out of the heartbeat task so it can be tested.
pub(crate) fn heartbeat_payload(
    version: Option<&str>,
    uptime_secs: u64,
    device_count: u64,
    notices: &[PluginNotice],
    telemetry: &Telemetry,
) -> Value {
    let mut payload = serde_json::json!({
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "version": version,
        // This crate's own version. Informational only: it tells an operator
        // which SDK to rebuild against, and appears in core's logs beside any
        // protocol complaint.
        //
        // It is deliberately NOT what core checks compatibility on. It used to
        // be, compared against hc_types::PROTOCOL_VERSION — but this crate and
        // hc-types are versioned independently (0.3.x against 0.1.x), and below
        // 1.0 a differing MINOR reads as breaking, so the check could never
        // pass and warned about every plugin forever.
        "sdk_version": env!("CARGO_PKG_VERSION"),
        // The wire protocol this plugin was compiled against — the hc-types
        // version, which is what actually decides whether core and this plugin
        // agree on the shape of a device, an event, or a command. Core
        // compares it against its own.
        "protocol_version": hc_types::PROTOCOL_VERSION,
        "uptime_secs": uptime_secs,
        "device_count": device_count,
        // Full current set every beat — core replaces rather than merges, so a
        // cleared condition disappears on its own and there is nothing to
        // expire.
        "notices": notices,
        // Who is speaking: two instance ids under one plugin id inside two
        // beats means two copies are running.
        "instance_id": instance_id(),
        "pid": std::process::id(),
        "connects": telemetry.connects.load(Ordering::Relaxed),
        "replaced": telemetry.replaced.load(Ordering::Relaxed),
        "dropped_commands": telemetry.dropped_commands.load(Ordering::Relaxed),
    });
    let diagnostics = telemetry.diagnostics_snapshot();
    if !diagnostics.is_empty() {
        payload["diagnostics"] = Value::Object(diagnostics);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_id_is_stable_within_a_process() {
        assert_eq!(instance_id(), instance_id());
        assert_eq!(instance_id().len(), 16);
    }

    #[test]
    fn a_second_claim_for_one_id_on_one_broker_is_refused() {
        let first = claim("plugin.dup-test", "127.0.0.1", 41883).unwrap();
        let err = claim("plugin.dup-test", "127.0.0.1", 41883).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("already connected"), "{msg}");
        assert!(msg.contains("plugin.dup-test"), "{msg}");
        // Another broker, or another id, is fine.
        let _other_port = claim("plugin.dup-test", "127.0.0.1", 41884).unwrap();
        let _other_id = claim("plugin.dup-test-2", "127.0.0.1", 41883).unwrap();
        // Dropping the first lets the id connect again.
        drop(first);
        let _again = claim("plugin.dup-test", "127.0.0.1", 41883).unwrap();
    }

    #[test]
    fn a_disconnect_soon_after_connack_counts_as_replaced() {
        let mut w = ConnWatch::default();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        w.on_connack(t0);
        assert_eq!(w.on_failure(at(2), PollFailure::Closed), Verdict::Replaced);
        // A long-lived connection that drops is not a replacement.
        w.on_connack(at(10));
        assert_eq!(w.on_failure(at(100), PollFailure::Closed), Verdict::Failed);
        // A failed attempt with no ConnAck before it is not one either.
        assert_eq!(w.on_failure(at(101), PollFailure::Closed), Verdict::Failed);
    }

    #[test]
    fn a_drop_with_a_local_cause_is_not_replaced() {
        let mut w = ConnWatch::default();
        let t0 = Instant::now();
        // A publish too large to send ends the connection on this side,
        // milliseconds after the ConnAck, on every reconnect.
        for i in 0..10u64 {
            w.on_connack(t0 + Duration::from_secs(i * 3));
            let v = w.on_failure(
                t0 + Duration::from_secs(i * 3) + Duration::from_millis(5),
                PollFailure::Local,
            );
            assert_eq!(v, Verdict::Failed);
        }
        assert_eq!(w.recent(t0 + Duration::from_secs(31)), 0);
    }

    #[test]
    fn the_failures_rumqttc_reports_are_told_apart() {
        use rumqttc::{ConnectReturnCode as Code, ConnectionError as E, StateError as S};
        let io = |k| std::io::Error::from(k);
        assert_eq!(
            PollFailure::of(&E::ConnectionRefused(Code::BadUserNamePassword)),
            PollFailure::Refused("bad username or password")
        );
        assert_eq!(
            PollFailure::of(&E::Io(io(std::io::ErrorKind::ConnectionRefused))),
            PollFailure::Unreachable
        );
        assert_eq!(
            PollFailure::of(&E::NetworkTimeout),
            PollFailure::Unreachable
        );
        assert_eq!(
            PollFailure::of(&E::MqttState(S::ConnectionAborted)),
            PollFailure::Closed
        );
        assert_eq!(
            PollFailure::of(&E::MqttState(S::Io(io(
                std::io::ErrorKind::ConnectionReset
            )))),
            PollFailure::Closed
        );
        let too_big = rumqttc::mqttbytes::Error::OutgoingPacketTooLarge {
            pkt_size: 300_000,
            max: 262_144,
        };
        assert_eq!(
            PollFailure::of(&E::MqttState(S::Deserialization(too_big))),
            PollFailure::Local
        );
    }

    #[test]
    fn three_hang_ups_before_connack_are_a_refused_login() {
        let t = Telemetry::new();
        let notices = PluginNotices::test_instance();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        assert_eq!(
            t.on_failure(at(0), PollFailure::Closed, &notices),
            Verdict::Failed
        );
        // Not reaching the broker at all says nothing about the login, and
        // starts the count again.
        assert_eq!(
            t.on_failure(at(2), PollFailure::Unreachable, &notices),
            Verdict::Failed
        );
        assert_eq!(
            t.on_failure(at(4), PollFailure::Closed, &notices),
            Verdict::Failed
        );
        assert_eq!(
            t.on_failure(at(6), PollFailure::Closed, &notices),
            Verdict::Failed
        );
        assert!(notices.current().is_empty());
        let Verdict::LoginRefused {
            wait,
            log,
            attempts,
            ..
        } = t.on_failure(at(8), PollFailure::Closed, &notices)
        else {
            panic!("third hang-up in a row should read as a refused login");
        };
        assert_eq!((wait.as_secs(), log, attempts), (2, true, 1));
        assert_eq!(notices.current()[0].code, NOTICE_LOGIN_REFUSED);
        // The next is logged only after five minutes.
        let Verdict::LoginRefused { wait, log, .. } =
            t.on_failure(at(10), PollFailure::Closed, &notices)
        else {
            panic!()
        };
        assert_eq!((wait.as_secs(), log), (4, false));
        let Verdict::LoginRefused { log, .. } =
            t.on_failure(at(400), PollFailure::Closed, &notices)
        else {
            panic!()
        };
        assert!(log);
        // Never counted as replaced.
        assert_eq!(t.replaced.load(Ordering::Relaxed), 0);
        // A good login clears the notice and the count.
        t.on_connack(at(500), &notices);
        assert!(notices.current().is_empty());
        t.on_failure(at(900), PollFailure::Closed, &notices);
        assert_eq!(
            t.on_failure(at(902), PollFailure::Closed, &notices),
            Verdict::Failed
        );
    }

    #[test]
    fn replaced_notice_rises_past_three_in_five_minutes_and_clears_after_quiet() {
        let t = Telemetry::new();
        let notices = PluginNotices::test_instance();
        let t0 = Instant::now();
        for i in 0..4u64 {
            let at = t0 + Duration::from_secs(i * 10);
            t.on_connack(at, &notices);
            assert_eq!(
                t.on_failure(at + Duration::from_secs(1), PollFailure::Closed, &notices),
                Verdict::Replaced
            );
            let raised = notices.current().iter().any(|n| n.code == NOTICE_REPLACED);
            // Raised on the fourth, i.e. past three.
            assert_eq!(raised, i == 3, "after {} replacements", i + 1);
        }
        assert_eq!(t.replaced.load(Ordering::Relaxed), 4);
        assert_eq!(t.connects.load(Ordering::Relaxed), 4);
        let notice = notices.current().into_iter().next().unwrap();
        assert_eq!(notice.level, hc_types::NoticeLevel::Error);

        // Four minutes after the last one: still up.
        t.evaluate(t0 + Duration::from_secs(31 + 240), &notices);
        assert!(!notices.current().is_empty());
        // Five quiet minutes: cleared.
        t.evaluate(t0 + Duration::from_secs(31 + 300), &notices);
        assert!(notices.current().is_empty());
    }

    #[test]
    fn replacements_spread_out_do_not_raise() {
        let t = Telemetry::new();
        let notices = PluginNotices::test_instance();
        let t0 = Instant::now();
        for i in 0..6u64 {
            let at = t0 + Duration::from_secs(i * 120);
            t.on_connack(at, &notices);
            t.on_failure(at + Duration::from_secs(1), PollFailure::Closed, &notices);
        }
        assert_eq!(t.replaced.load(Ordering::Relaxed), 6);
        assert!(notices.current().is_empty());
    }

    #[test]
    fn refused_login_raises_a_notice_backs_off_and_clears_on_connect() {
        let t = Telemetry::new();
        let notices = PluginNotices::test_instance();
        let refused = PollFailure::Refused("bad username or password");
        let wait = |t: &Telemetry| match t.on_failure(Instant::now(), refused, &notices) {
            Verdict::LoginRefused { wait, .. } => wait.as_secs(),
            v => panic!("{v:?}"),
        };
        let waits: Vec<u64> = (0..8).map(|_| wait(&t)).collect();
        assert_eq!(waits, vec![2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(notices.current()[0].code, NOTICE_LOGIN_REFUSED);
        t.on_connack(Instant::now(), &notices);
        assert!(notices.current().is_empty());
        // Connected: a refusal code can only come with a login, which needs
        // the connection to drop first.
        t.on_failure(Instant::now(), PollFailure::Closed, &notices);
        assert_eq!(wait(&t), 2);
    }

    #[test]
    fn dropped_commands_count_every_one() {
        let d = DroppedCommands::test_instance();
        for _ in 0..5 {
            d.record("dev1", "queue full");
        }
        assert_eq!(d.count(), 5);
    }

    #[test]
    fn heartbeat_carries_the_contract_fields() {
        let t = Telemetry::new();
        t.connects.store(2, Ordering::Relaxed);
        t.replaced.store(1, Ordering::Relaxed);
        DroppedCommands {
            plugin_id: "p".into(),
            telemetry: Arc::clone(&t),
        }
        .record("d", "full");
        let p = heartbeat_payload(Some("1.2.3"), 5, 7, &[], &t);
        assert_eq!(p["instance_id"], instance_id());
        assert_eq!(p["pid"], std::process::id());
        assert_eq!(p["connects"], 2);
        assert_eq!(p["replaced"], 1);
        assert_eq!(p["dropped_commands"], 1);
        assert_eq!(p["version"], "1.2.3");
        assert_eq!(p["device_count"], 7);
        assert_eq!(p["notices"], serde_json::json!([]));
        // Empty diagnostics are left out.
        assert!(p.get("diagnostics").is_none());

        let diag = PluginDiagnostics {
            telemetry: Arc::clone(&t),
        };
        diag.set("event_stream", "up");
        diag.set("bridges", 2);
        let p = heartbeat_payload(None, 5, 7, &[], &t);
        assert_eq!(
            p["diagnostics"],
            serde_json::json!({"event_stream": "up", "bridges": 2})
        );
        diag.remove("bridges");
        assert_eq!(diag.current().len(), 1);
    }

    #[test]
    fn command_result_serialises_per_contract() {
        assert_eq!(
            serde_json::to_value(CommandResult::ok()).unwrap(),
            serde_json::json!({"ok": true})
        );
        assert_eq!(
            serde_json::to_value(CommandResult::failed("unreachable", "No answer")).unwrap(),
            serde_json::json!({"ok": false, "code": "unreachable", "message": "No answer"})
        );
    }
}
