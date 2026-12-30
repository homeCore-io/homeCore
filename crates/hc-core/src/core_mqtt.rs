//! Core's own devices on MQTT, like a plugin's.
//!
//! Core's devices — modes (`core.mode_*`), timers (`core.timer_*`),
//! switches (`core.switch_*`) and the other glue devices (groups,
//! thresholds, counters…) — are on `homecore/devices/core/<local id>/…` the
//! way a plugin's are on its instance's branch:
//!
//! - `state`: the device's whole state, retained, as a plugin publishes it;
//! - `availability`: `online` (or `offline`), retained;
//! - `schema`: what the device declares, retained;
//! - `cmd/result`: how each command to it went, `{"ok": true}` or
//!   `{"ok": false, "code": …, "message": …}`, not retained.
//!
//! So a plugin (hc-thermostat) can follow a core device by subscribing to its
//! state, and a command to one is confirmed like a command to a plugin's.
//!
//! # Off the hot path
//!
//! The managers never wait on the broker. They change the store and announce
//! the change on the public bus as before; the publisher here follows the bus
//! in its own task. A manager says how a command went through
//! [`CoreAnswers`], a bounded queue it never waits on.
//!
//! What the publisher has to send is a set of devices (each with which of its
//! topics changed), not a queue of messages: a burst of changes to one
//! device — a timer started, extended and paused in one rule — is one
//! publish of its latest state, and a state the broker already has from core
//! isn't sent again. At most one entry per core device is ever waiting.
//!
//! When core is away from the broker nothing is sent; when it is back, every
//! core device is sent again (the broker may be a new one). A publisher that
//! falls behind the bus sends everything again rather than miss a change.
//! A device removed has its retained topics cleared (an empty retained
//! message).
//!
//! The state bridge ignores the state, availability and schema core hears
//! back on its own branch (core is their source: taking them in again would
//! write each change twice); it takes `cmd/result`, which is how a command
//! to a core device is confirmed.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use hc_mqtt_client::PublishHandle;
use hc_state::StateStore;
use hc_types::device_id::{device_topic, split};
use hc_types::event::Event;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

use crate::core_ids::CORE;
use crate::EventBus;

/// How many command results may wait to be sent. A manager never waits on a
/// full queue: the result is dropped, with a warning.
pub const ANSWERS_QUEUED: usize = 1024;

/// How long the publisher waits before trying again after a publish failed.
const RETRY: Duration = Duration::from_secs(1);

/// The kinds of a device's retained topics core publishes.
const STATE: u8 = 1;
const AVAILABILITY: u8 = 2;
const SCHEMA: u8 = 4;
const ALL: u8 = STATE | AVAILABILITY | SCHEMA;

/// Whether `device_id` is one of core's own (`core.<local id>`).
pub fn is_core_device(device_id: &str) -> bool {
    split(device_id).is_some_and(|(instance, _)| instance == CORE)
}

/// Why a command to a core device wasn't carried out: its `cmd/result`
/// `code` and `message`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdFailure {
    pub code: &'static str,
    pub message: String,
}

impl CmdFailure {
    /// The payload isn't a command the device takes.
    pub fn bad_payload(message: impl Into<String>) -> Self {
        Self {
            code: "bad_payload",
            message: message.into(),
        }
    }

    /// There is no such device.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: "not_found",
            message: message.into(),
        }
    }

    /// The device takes the command, but not as it is now (pausing a timer
    /// that isn't running).
    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_state",
            message: message.into(),
        }
    }

    /// The device takes no such command (turning on a mode that follows the
    /// sun; any command to a threshold).
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            code: "unsupported",
            message: message.into(),
        }
    }

    /// Core couldn't read or write the device.
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: "internal",
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CmdFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for CmdFailure {}

/// How a command to a core device went.
pub type CmdOutcome = Result<(), CmdFailure>;

/// The `cmd/result` payload for an outcome, naming the command it answers
/// when that had an id.
pub fn result_payload(outcome: &CmdOutcome, command_id: Option<&str>) -> serde_json::Value {
    let mut v = match outcome {
        Ok(()) => json!({ "ok": true }),
        Err(f) => json!({ "ok": false, "code": f.code, "message": f.message }),
    };
    if let Some(id) = command_id {
        v[hc_types::device::COMMAND_ID] = json!(id);
    }
    v
}

/// The id of a command as it came on the broker, if it has one.
fn command_id_in(command: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(command).ok()?;
    hc_types::device::command_id(&v).map(str::to_string)
}

struct Answer {
    device_id: String,
    command_id: Option<String>,
    outcome: CmdOutcome,
}

/// Where a manager says how a command to one of core's devices went. Cheap to
/// clone; never waits. [`CoreAnswers::none`] only logs (no broker: tests, or a
/// core without MQTT).
#[derive(Clone, Default)]
pub struct CoreAnswers {
    tx: Option<mpsc::Sender<Answer>>,
}

impl CoreAnswers {
    /// Answers that go nowhere but the log.
    pub fn none() -> Self {
        Self { tx: None }
    }

    /// A command to `device_id` (`command`, as it came on the broker) went as
    /// `outcome`: a failure is logged at warn, and either is published on the
    /// device's `cmd/result`, naming the command.
    pub fn answer(&self, device_id: &str, command: &[u8], outcome: CmdOutcome) {
        match &outcome {
            Ok(()) => debug!(device_id, "core device command carried out"),
            Err(f) => warn!(
                device_id,
                code = f.code,
                message = %f.message,
                "Command to {device_id} not carried out ({}): {}. The sender is told on its cmd/result topic",
                f.code,
                f.message
            ),
        }
        let Some(tx) = &self.tx else { return };
        let answer = Answer {
            device_id: device_id.to_string(),
            command_id: command_id_in(command),
            outcome,
        };
        match tx.try_send(answer) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => warn!(
                device_id,
                "Result of the command to {device_id} not published: over {ANSWERS_QUEUED} results are already waiting to go out. It is dropped; the sender sees no result for it"
            ),
            Err(mpsc::error::TrySendError::Closed(_)) => warn!(
                device_id,
                "Result of the command to {device_id} not published: the publisher of homeCore's own devices has stopped. It is dropped; the sender sees no result for it"
            ),
        }
    }
}

/// Start publishing core's devices through `publish`, following `pub_bus`.
/// Call before the managers start, so no change is announced before the
/// publisher listens. Returns where the managers answer commands.
pub fn spawn(publish: PublishHandle, pub_bus: &EventBus, state: StateStore) -> CoreAnswers {
    let (tx, rx) = mpsc::channel(ANSWERS_QUEUED);
    let events = pub_bus.subscribe();
    // The receivers outlive a publisher that panics: the next one takes them
    // over, so the managers' answer handles stay good.
    let queues = Arc::new(tokio::sync::Mutex::new((events, rx)));
    tokio::spawn(async move {
        loop {
            let queues = Arc::clone(&queues);
            let (publish, state) = (publish.clone(), state.clone());
            let run = tokio::spawn(async move {
                let mut q = queues.lock().await;
                let (events, answers) = &mut *q;
                Publisher {
                    publish,
                    state,
                    dirty: HashMap::new(),
                    sent: HashMap::new(),
                    answers: Vec::new(),
                }
                .run(events, answers)
                .await
            });
            match run.await {
                Ok(()) => return,
                Err(e) => {
                    error!(error = %e, "The publisher of homeCore's own devices to MQTT crashed: {e}. Starting it again in {} s; it then publishes every device again", RESTART_AFTER.as_secs());
                    tokio::time::sleep(RESTART_AFTER).await;
                }
            }
        }
    });
    CoreAnswers { tx: Some(tx) }
}

/// How long after a failed publisher the next one starts.
const RESTART_AFTER: Duration = Duration::from_secs(1);

struct Publisher {
    publish: PublishHandle,
    state: StateStore,
    /// Devices with topics to send, and which.
    dirty: HashMap<String, u8>,
    /// The retained payload last sent on each topic, so an unchanged one
    /// isn't sent again. Forgotten when the broker connection comes back.
    sent: HashMap<String, Vec<u8>>,
    /// Results waiting to go, oldest first.
    answers: Vec<Answer>,
}

impl Publisher {
    async fn run(
        mut self,
        events: &mut broadcast::Receiver<Event>,
        answers: &mut mpsc::Receiver<Answer>,
    ) {
        let mut link = self.publish.link();
        let _ = link.borrow_and_update();
        self.resync();
        info!(
            "Publishing homeCore's own devices (helpers, timers, modes) on homecore/devices/core/"
        );
        loop {
            let up = self.publish.connected();
            if up {
                self.flush().await;
                self.send_answers().await;
            } else if !self.answers.is_empty() {
                // A command reached core through the broker, which is gone
                // before its result could go out.
                warn!(
                    results = self.answers.len(),
                    "{} command results for homeCore's own devices not published: not connected to the MQTT broker. They are dropped; the senders see no result",
                    self.answers.len()
                );
                self.answers.clear();
            }
            let retry = up && !self.dirty.is_empty();
            tokio::select! {
                ev = events.recv() => {
                    match ev {
                        Ok(e) => self.note(&e),
                        Err(broadcast::error::RecvError::Lagged(n)) => self.lagged(n),
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                    // Everything already waiting, before publishing: a burst
                    // of changes to one device is one publish.
                    self.drain(events);
                }
                a = answers.recv() => {
                    let Some(a) = a else { break };
                    self.answers.push(a);
                    while let Ok(a) = answers.try_recv() {
                        self.answers.push(a);
                    }
                    // A manager announces a change before it answers: the
                    // state goes out first, as a plugin's does.
                    self.drain(events);
                }
                changed = link.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    if *link.borrow_and_update() {
                        // The broker may be a new one, or have lost what it
                        // kept: send everything again.
                        info!("Connected to the MQTT broker: publishing every one of homeCore's own devices, since a broker that restarted has lost them");
                        self.sent.clear();
                        self.resync();
                    }
                }
                _ = tokio::time::sleep(RETRY), if retry => {}
            }
        }
        warn!("Stopped publishing homeCore's own devices to MQTT: the event bus or command results channel closed (homeCore is shutting down)");
    }

    /// Note every event already waiting on the bus.
    fn drain(&mut self, events: &mut broadcast::Receiver<Event>) {
        loop {
            match events.try_recv() {
                Ok(e) => self.note(&e),
                Err(broadcast::error::TryRecvError::Lagged(n)) => self.lagged(n),
                Err(_) => break,
            }
        }
    }

    fn lagged(&mut self, n: u64) {
        warn!(
            missed = n,
            "Publisher of homeCore's own devices fell behind the event bus by {n} events; publishing every one of them again so none is left stale"
        );
        self.resync();
    }

    /// Every core device to send: those in the store, and those sent before
    /// (one no longer in the store is cleared).
    fn resync(&mut self) {
        for d in self.state.list_devices_with_prefix(&format!("{CORE}.")) {
            if is_core_device(&d.device_id) {
                *self.dirty.entry(d.device_id).or_default() |= ALL;
            }
        }
        let known: Vec<String> = self
            .sent
            .keys()
            .filter_map(|topic| device_of_topic(topic))
            .collect();
        for id in known {
            *self.dirty.entry(id).or_default() |= ALL;
        }
    }

    /// What an event changes of core's devices.
    fn note(&mut self, event: &Event) {
        let (id, kinds) = match event {
            Event::DeviceStateChanged { device_id, .. } => (device_id.as_str(), STATE),
            Event::DeviceAvailabilityChanged { device_id, .. } => {
                (device_id.as_str(), AVAILABILITY)
            }
            Event::DeviceSchemaChanged { device_id, .. } => (device_id.as_str(), SCHEMA),
            Event::DeviceAdded { device, .. } | Event::DeviceMetadataChanged { device, .. } => {
                (device.device_id.as_str(), ALL)
            }
            Event::DeviceRemoved { device_id, .. } => (device_id.as_str(), ALL),
            _ => return,
        };
        if is_core_device(id) {
            *self.dirty.entry(id.to_string()).or_default() |= kinds;
        }
    }

    /// Send every device waiting: its latest state from the store, or, for
    /// one no longer there, its topics cleared.
    async fn flush(&mut self) {
        let dirty = std::mem::take(&mut self.dirty);
        for (id, kinds) in dirty {
            let device = match self.state.get_device(&id).await {
                Ok(d) => d,
                Err(e) => {
                    warn!(device_id = %id, error = %e, "Could not read {id} from the state store to publish it: {e}. Trying again in {} s, or when the broker is back", RETRY.as_secs());
                    *self.dirty.entry(id).or_default() |= kinds;
                    continue;
                }
            };
            let mut failed = 0u8;
            match device {
                Some(dev) => {
                    if kinds & STATE != 0 {
                        // Sorted, so the same state is the same bytes.
                        let attrs: BTreeMap<_, _> = dev.attributes.iter().collect();
                        let payload = serde_json::to_vec(&attrs).unwrap_or_default();
                        if !self.put(&id, "state", payload).await {
                            failed |= STATE;
                        }
                    }
                    if kinds & AVAILABILITY != 0 {
                        let payload = if dev.available { "online" } else { "offline" };
                        if !self.put(&id, "availability", payload.into()).await {
                            failed |= AVAILABILITY;
                        }
                    }
                    if kinds & SCHEMA != 0 {
                        let schema = match crate::glue::schema::for_device(
                            &dev.plugin_id,
                            dev.device_type.as_deref(),
                        ) {
                            Some(s) => Some(s),
                            None => self.state.get_device_schema(&id).await.ok().flatten(),
                        };
                        if let Some(schema) = schema {
                            // By way of a JSON value, whose maps are ordered:
                            // a schema's attributes are a hash map, and its
                            // bytes must come out the same each time for
                            // `put` to see that nothing changed.
                            match serde_json::to_value(&schema).and_then(|v| serde_json::to_vec(&v))
                            {
                                Ok(payload) => {
                                    if !self.put(&id, "schema", payload).await {
                                        failed |= SCHEMA;
                                    }
                                }
                                Err(e) => {
                                    warn!(device_id = %id, error = %e, "Schema of {id} could not be turned into JSON: {e}. It is not published; clients guess its attributes")
                                }
                            }
                        }
                    }
                }
                None => {
                    for (kind, bit) in [
                        ("state", STATE),
                        ("availability", AVAILABILITY),
                        ("schema", SCHEMA),
                    ] {
                        if !self.put(&id, kind, Vec::new()).await {
                            failed |= bit;
                        }
                    }
                }
            }
            if failed != 0 {
                *self.dirty.entry(id).or_default() |= failed;
            }
        }
    }

    /// Publish `payload` retained on the device's `kind` topic, unless the
    /// broker already has it from core. An empty payload clears the topic.
    /// False when it failed (it is tried again).
    async fn put(&mut self, device_id: &str, kind: &str, payload: Vec<u8>) -> bool {
        let Some(topic) = device_topic(device_id, kind) else {
            return true;
        };
        if payload.is_empty() {
            // Cleared once: a device never published is cleared anyway (it
            // may be left on the broker from before core restarted).
            if self.sent.get(&topic).is_some_and(Vec::is_empty) {
                return true;
            }
        } else if self.sent.get(&topic) == Some(&payload) {
            return true;
        }
        match self.publish.publish_retained(&topic, payload.clone()).await {
            Ok(()) => {
                self.sent.insert(topic, payload);
                true
            }
            Err(e) => {
                warn!(topic, error = %e, "Could not publish {topic}: {e}. Trying again in {} s, or when the broker is back", RETRY.as_secs());
                false
            }
        }
    }

    async fn send_answers(&mut self) {
        for a in std::mem::take(&mut self.answers) {
            let Some(topic) = device_topic(&a.device_id, "cmd/result") else {
                continue;
            };
            if let Err(e) = self
                .publish
                .publish_json(
                    &topic,
                    &result_payload(&a.outcome, a.command_id.as_deref()),
                    false,
                )
                .await
            {
                warn!(topic, error = %e, "Could not publish the command result on {topic}: {e}. It is not sent again; the sender sees no result");
            }
        }
    }
}

/// The device a core topic is for: `homecore/devices/core/x/state` → `core.x`.
fn device_of_topic(topic: &str) -> Option<String> {
    hc_types::device_id::parse_device_topic(topic).map(|t| t.device_id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_core_device_is_one_in_cores_branch() {
        assert!(is_core_device("core.switch_porch"));
        assert!(is_core_device("core.mode_night"));
        assert!(!is_core_device("hue.1"));
        assert!(!is_core_device("mode_night"));
    }

    #[test]
    fn a_result_says_ok_or_why_not() {
        assert_eq!(result_payload(&Ok(()), None), json!({ "ok": true }));
        assert_eq!(
            result_payload(&Err(CmdFailure::unsupported("no")), None),
            json!({ "ok": false, "code": "unsupported", "message": "no" })
        );
    }

    /// An answer names the command it answers, so core settles that one.
    #[test]
    fn a_result_names_its_command() {
        let cmd = br#"{"action":"on","_hc":{"command_id":"c-9"}}"#;
        let id = command_id_in(cmd);
        assert_eq!(id.as_deref(), Some("c-9"));
        assert_eq!(
            result_payload(&Ok(()), id.as_deref()),
            json!({ "ok": true, "command_id": "c-9" })
        );
        assert_eq!(command_id_in(br#"{"action":"on"}"#), None);
        assert_eq!(command_id_in(b"not json"), None);
    }
}
