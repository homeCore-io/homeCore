//! Every thermostat's decisions, as one state machine.
//!
//! **Nothing here touches MQTT.** Each input — a sensor's state, a switch's
//! state or availability, a command, the 10 s tick — changes the state and
//! queues [`Effect`]s, which `bridge` carries out in order. It runs on one
//! task (the bridge's actor), so a decision and what it publishes can never be
//! interleaved with another's; it used to be one `tokio::spawn` per MQTT
//! message, racing each other between deciding and publishing. And it can be
//! driven with a fake clock, which is how the tests below walk through a cold
//! start, a quiet sensor, a hand flip and a plug that never answers.
//!
//! # What it promises
//!
//! - **Before [`Controller::start`] it only listens.** Readings, switch states,
//!   its own retained state and learned state are taken in; nothing is sent.
//!   `start` then makes one settling pass. A thermostat that is Off is never
//!   switched at boot.
//! - **A reading counts while it is current**: from a sensor that is online,
//!   within −40…60 °C, received within `sensor_timeout_secs`. With none left
//!   it turns the switch off (`on_stale = "off"`, the default) and says so
//!   (`sensors_stale`, an alert).
//! - **Every on and off is checked.** The switch has [`CONFIRM_SECS`] to report
//!   the state asked for; until then it is not "cooling", after that it is
//!   `actuator_not_responding` (an alert) and it is asked again, backing off.
//! - **Someone flipping the switch is a manual override**, left alone for
//!   `override_secs` or until the target or mode changes.
//! - **Off means off, then hands off**: one OFF, then the switch is the
//!   household's.
//! - **A heater is never left running**: off after `max_run_secs`, off when a
//!   thermostat is removed or the plugin stops.

use crate::config::{setpoint_problem, Kind, Loaded, SkippedEntry, ThermostatEntry};
use crate::control::{aggregate, compute_call_for, lockout_remaining};
use chrono::{DateTime, Duration, TimeZone, Utc};
use plugin_sdk_rs::types::temperature::{is_temperature_name, TemperatureScale};
use plugin_sdk_rs::types::DeviceSchema;
use plugin_sdk_rs::types::{
    AlertAction, AlertActionTarget, AlertSeverity, PluginAlert, PluginNotice,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use tracing::{info, warn};

/// How long a switch has to report the state it was asked for.
pub const CONFIRM_SECS: i64 = 30;
/// The longest wait between two tries of an unconfirmed command.
pub const MAX_RETRY_SECS: i64 = 600;
/// A reading outside this is a broken sensor, not a room.
pub const READING_RANGE: std::ops::RangeInclusive<f64> = -40.0..=60.0;
/// A sensor's published `at` moves on this often when its value doesn't —
/// so the thermostat doesn't change state every time a sensor repeats itself.
pub const SHOWN_AT_EVERY_SECS: i64 = 300;
/// How long a newly chosen switch has to show it is a switch.
pub const CANDIDATE_SECS: i64 = 10;
/// The longest hold.
pub const MAX_HOLD_SECS: u64 = 7 * 24 * 3600;
/// How long a new thermostat (or new sensors) has for the first reading
/// before having none counts as quiet.
pub const FIRST_READING_SECS: i64 = 15;
/// The same at start. homeCore's broker forgets retained state when homeCore
/// restarts (it restarts every plugin with it), so a sensor's reading can
/// take as long as its plugin needs to come back and say it again.
pub const STARTUP_GRACE_SECS: i64 = 120;

/// What the bridge is to do, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Register the device, its schema, its command topic, and say it is online.
    Register(Box<ThermostatEntry>),
    /// Take a removed thermostat's device away.
    Unregister(String),
    /// Unregister anything registered in an earlier run that is not these.
    Reconcile(Vec<String>),
    /// The device's whole state (retained).
    PublishState {
        device_id: String,
        state: Value,
    },
    /// A command to a switch, at least once.
    Command {
        actuator: String,
        payload: Value,
    },
    /// The thermostat's alerts, the whole list.
    Alerts {
        device_id: String,
        alerts: Vec<PluginAlert>,
    },
    /// The plugin's own alerts, the whole list.
    PluginAlerts(Vec<PluginAlert>),
    /// The plugin's notices, the whole list.
    Notices(Vec<PluginNotice>),
    /// Hear another device's state and availability.
    Subscribe(String),
    Unsubscribe(String),
    /// Stop hearing our own retained state (after start).
    UnsubscribeOwn(String),
    /// How a command went, as a `plugin_command_result` event.
    CommandResult {
        device_id: String,
        operation: String,
        /// The command's own id (`_hc.command_id`), so core settles it.
        command_id: Option<String>,
        error: Option<String>,
    },
    /// Runtime changes, to core's learned state.
    PersistLearned(Value),
}

// ── Small pure helpers ───────────────────────────────────────────────────────

/// Interpret a switch's state payload as on/off: `on`, then `state`, then
/// `power`. `None` when it says neither.
pub fn interpret_actuator_on(payload: &Value) -> Option<bool> {
    if let Some(b) = payload.get("on").and_then(Value::as_bool) {
        return Some(b);
    }
    let word = |v: &Value| match v.as_str()?.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    };
    if let Some(b) = payload.get("state").and_then(word) {
        return Some(b);
    }
    if let Some(b) = payload.get("power").and_then(Value::as_bool) {
        return Some(b);
    }
    payload.get("power").and_then(word)
}

/// Which command a payload asks for: `{"action": …}`. The older `command`
/// spelling is still read (undocumented) so a payload written by hand keeps
/// working.
pub fn command_of(payload: &Value) -> &str {
    ["action", "command"]
        .iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_str))
        .unwrap_or("")
}

/// The attribute writes a command carries: `{"setpoint": 21}` and
/// `{"hvac_mode": "cool"}` (`mode` is the old spelling, still read).
pub fn attribute_writes(payload: &Value) -> (Option<f64>, Option<&str>) {
    let setpoint = payload.get("setpoint").and_then(Value::as_f64);
    let mode = ["hvac_mode", "mode"]
        .iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_str));
    (setpoint, mode)
}

/// Why `id` can't name a sensor or a switch: another plugin's device is named
/// by its full id, `<instance>.<local id>` (`yolink.d88b4c01000413df`).
/// Anything else has no topics, so it would never be heard from or obey.
pub fn device_id_problem(id: &str) -> Option<String> {
    hc_types::device_id::split(id).is_none().then(|| {
        format!("\"{id}\" isn't a device id (<plugin>.<id>, like yolink.d88b4c01000413df)")
    })
}

/// The sensor ids a `set_sensors` command names: a list, or one string of
/// ids separated by commas.
pub fn sensor_ids_of(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(ids) => Some(
            ids.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        ),
        Value::String(s) => Some(
            s.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        _ => None,
    }
}

/// What a command asked, for `plugin_command_result`.
pub fn operation_of(cmd: &Value) -> String {
    let c = command_of(cmd);
    if !c.is_empty() {
        return c.to_string();
    }
    cmd.as_object()
        .map(|o| {
            o.keys()
                .filter(|k| !k.starts_with('_') && k.as_str() != "correlation_id")
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default()
}

/// The runtime changes to keep for one thermostat, or `None` when it is as the
/// config file has it. `based_on` is the file's entry the change was made
/// over, so an edit to the file afterwards wins (see [`learned_entry`]).
pub fn runtime_change(file: &ThermostatEntry, now: &ThermostatEntry) -> Option<Value> {
    let (file, now) = (
        serde_json::to_value(file).ok()?,
        serde_json::to_value(now).ok()?,
    );
    (file != now).then(|| json!({ "based_on": file, "entry": now }))
}

/// A thermostat as learned state left it, if the config file still says what
/// it said when the change was made — and the change is still one it can run.
pub fn learned_entry(file: &ThermostatEntry, kept: &Value) -> Option<ThermostatEntry> {
    if kept.get("based_on")? != &serde_json::to_value(file).ok()? {
        return None;
    }
    let entry: ThermostatEntry = serde_json::from_value(kept.get("entry")?.clone()).ok()?;
    (entry.id == file.id && entry.problem().is_none()).then_some(entry)
}

/// Where a runtime change that no longer applies (see [`learned_entry`]) had
/// the thermostat on other devices than the file names: what it goes back
/// to, in words. `None` when the devices are the same either way.
pub fn devices_given_up(file: &ThermostatEntry, kept: &Value) -> Option<String> {
    let entry: ThermostatEntry = serde_json::from_value(kept.get("entry")?.clone()).ok()?;
    let mut back = Vec::new();
    if entry.sensor_device_ids != file.sensor_device_ids {
        back.push(format!(
            "sensors {} in place of {}",
            file.sensor_device_ids.join(", "),
            entry.sensor_device_ids.join(", ")
        ));
    }
    if entry.actuator_device_id != file.actuator_device_id {
        back.push(format!(
            "switch {} in place of {}",
            file.actuator_device_id, entry.actuator_device_id
        ));
    }
    (!back.is_empty()).then(|| back.join("; "))
}

/// The part of a thermostat's state worth keeping over a homeCore restart:
/// when its switch last changed, a hold or override, and today's figures.
/// Readings are left out — they change all day, and every sensor says its
/// reading again when its plugin comes back.
pub fn runtime_of(state: &Value) -> Value {
    const KEEP: [&str; 10] = [
        "actuator_last_change",
        "on_since",
        "reason",
        "hold_setpoint",
        "hold_until",
        "override_until",
        "today_from",
        "run_secs_today",
        "cycles_today",
        "longest_run_secs_today",
    ];
    KEEP.iter()
        .filter_map(|k| Some((k.to_string(), state.get(*k)?.clone())))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// `hvac_action`'s word for running in a mode.
fn running_word(mode: &str) -> &'static str {
    if mode == "heat" {
        "heating"
    } else {
        "cooling"
    }
}

/// The wait before the `attempts`th try: 30 s, 60, 120 … up to 10 min.
fn backoff_secs(attempts: u32) -> i64 {
    (CONFIRM_SECS << attempts.saturating_sub(1).min(5)).min(MAX_RETRY_SECS)
}

fn local_midnight(t: DateTime<Utc>) -> DateTime<Utc> {
    let tz = hc_time::configured_tz();
    let d = t.with_timezone(&tz).date_naive();
    tz.from_local_datetime(&d.and_hms_opt(0, 0, 0).expect("midnight"))
        .earliest()
        .map(|x| x.with_timezone(&Utc))
        .unwrap_or(t)
}

fn clock(t: DateTime<Utc>) -> String {
    t.with_timezone(&hc_time::configured_tz())
        .format("%H:%M")
        .to_string()
}

fn iso(t: Option<DateTime<Utc>>) -> Value {
    t.map(|t| json!(t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)))
        .unwrap_or(Value::Null)
}

fn parse_time(v: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v?.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

// ── State ────────────────────────────────────────────────────────────────────

/// A sensor's device id and the attribute read from it.
type SensorKey = (String, String);

fn rkey(sensor: &str, attribute: &str) -> SensorKey {
    (sensor.to_string(), attribute.to_string())
}

/// The last reading of one sensor's attribute.
#[derive(Debug, Clone, Default)]
struct Reading {
    value: Option<f64>,
    /// When it was received.
    at: Option<DateTime<Utc>>,
    /// The `at` published: moved on when the value changes, or every
    /// [`SHOWN_AT_EVERY_SECS`].
    shown_at: Option<DateTime<Utc>>,
}

/// What another device has said about itself.
#[derive(Debug, Clone, Default)]
struct Seen {
    on: Option<bool>,
    online: Option<bool>,
    /// It has a boolean `on`.
    has_on: bool,
    /// It has a `locked` — a lock is never a thermostat's switch.
    lockish: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Hold {
    setpoint: f64,
    until: DateTime<Utc>,
}

/// A switch someone chose with `set_actuator`, waiting to show it is one.
#[derive(Debug, Clone)]
struct Candidate {
    thermostat: String,
    deadline: DateTime<Utc>,
    /// The `set_actuator` command answered when it settles.
    command_id: Option<String>,
}

#[derive(Debug, Clone)]
struct Thermo {
    cfg: ThermostatEntry,
    /// Its device id, `<instance>.<id>` ([`device_id_of`]).
    device_id: String,
    temperature: Option<f64>,
    /// The hysteresis call: wants the switch on.
    calling: bool,
    stale: bool,

    /// What it last asked the switch for, and whether the switch said so.
    commanded: Option<bool>,
    confirmed: bool,
    /// When the current, unconfirmed command was first sent.
    waiting_since: Option<DateTime<Utc>>,
    attempts: u32,
    retry_at: Option<DateTime<Utc>>,
    not_responding: bool,
    /// When the switch last changed, for the short-cycle guards.
    last_change: Option<DateTime<Utc>>,
    /// Since when it has been on.
    on_since: Option<DateTime<Utc>>,
    pending: Option<&'static str>,
    lockout_until: Option<DateTime<Utc>>,
    /// Send the desired state even if it seems so already (start, `resync`).
    force: bool,
    /// Skip the short-cycle guard once (`start_now`).
    bypass_guard: bool,
    /// Just set to Off: one OFF is owed.
    entering_off: bool,
    override_until: Option<DateTime<Utc>>,
    override_at: Option<DateTime<Utc>>,
    hold: Option<Hold>,
    max_run_tripped: bool,
    tripped_at: Option<DateTime<Utc>>,
    /// The longest run ended a hand-flip override at this time. Keeps the
    /// `max_run_exceeded` alert up — even once the room no longer wants the
    /// switch on — until a person changes it or the thermostat runs the
    /// switch again itself.
    override_cut: Option<DateTime<Utc>>,
    /// Just added, or given new sensors: their first readings are on their
    /// way, so having none yet is not "quiet".
    grace_until: Option<DateTime<Utc>>,

    /// When the day today's figures count began (local midnight).
    day_start: Option<DateTime<Utc>>,
    run_secs_today: u64,
    cycles_today: u32,
    longest_run_secs_today: u64,

    last_command_error: Option<String>,
    published: Option<Value>,
    alerts_sent: Option<Value>,
}

impl Thermo {
    fn new(cfg: ThermostatEntry, device_id: String) -> Self {
        Self {
            cfg,
            device_id,
            temperature: None,
            calling: false,
            stale: false,
            commanded: None,
            confirmed: false,
            waiting_since: None,
            attempts: 0,
            retry_at: None,
            not_responding: false,
            last_change: None,
            on_since: None,
            pending: None,
            lockout_until: None,
            force: false,
            bypass_guard: false,
            entering_off: false,
            override_until: None,
            override_at: None,
            hold: None,
            max_run_tripped: false,
            tripped_at: None,
            override_cut: None,
            grace_until: None,
            day_start: None,
            run_secs_today: 0,
            cycles_today: 0,
            longest_run_secs_today: 0,
            last_command_error: None,
            published: None,
            alerts_sent: None,
        }
    }

    fn kind(&self) -> Kind {
        self.cfg.kind()
    }
    fn active(&self) -> bool {
        self.cfg.mode != "off"
    }
    fn target(&self) -> f64 {
        self.hold.map(|h| h.setpoint).unwrap_or(self.cfg.setpoint)
    }

    /// A new day: today's figures start again (a run going on counts from
    /// midnight).
    ///
    /// The house's timezone arrives a moment after the plugin connects, so
    /// "local midnight" can move by up to a zone's offset once at startup.
    /// That moves the day's start, never ends the day: only a midnight 20 h
    /// or more after the one counted from is a new day.
    fn roll_day(&mut self, now: DateTime<Utc>, on: bool) {
        let midnight = local_midnight(now);
        let Some(start) = self.day_start else {
            self.day_start = Some(midnight);
            return;
        };
        if midnight - start < Duration::hours(20) {
            self.day_start = Some(midnight);
            return;
        }
        self.day_start = Some(midnight);
        self.run_secs_today = 0;
        self.longest_run_secs_today = 0;
        self.cycles_today = u32::from(on);
    }

    /// The switch went on or off (as it reported it).
    fn note_switch(&mut self, on: bool, now: DateTime<Utc>) {
        self.roll_day(now, !on);
        if on {
            // From when it said so, not from when it was asked.
            self.on_since = Some(now);
            self.cycles_today += 1;
        } else if let Some(since) = self.on_since.take() {
            // Today's part of it: a run going on over midnight counts from there.
            let from = since.max(local_midnight(now));
            let secs = (now - from).num_seconds().max(0) as u64;
            self.run_secs_today += secs;
            self.longest_run_secs_today = self.longest_run_secs_today.max(secs);
        }
    }

    /// Any change of target or mode ends a hand-flip override and a tripped
    /// longest run.
    fn person_changed_it(&mut self) {
        self.override_until = None;
        self.override_at = None;
        self.max_run_tripped = false;
        self.tripped_at = None;
        self.override_cut = None;
    }

    fn reset_switch(&mut self) {
        self.commanded = None;
        self.confirmed = false;
        self.waiting_since = None;
        self.attempts = 0;
        self.retry_at = None;
        self.not_responding = false;
        self.pending = None;
        self.lockout_until = None;
        self.on_since = None;
        self.force = true;
    }
}

/// The device id of the thermostat with config id `id`: `<instance>.<id>`
/// (`thermostat.office`), as the SDK's `device_id` builds it. Every id that
/// runs passed the local-id rule when the config was read
/// ([`crate::config::id_problem`]); only a plugin id that names no instance
/// leaves it empty, and then the SDK refuses its registration too.
pub fn device_id_of(plugin_id: &str, id: &str) -> String {
    hc_types::device_id::device_id_for(plugin_id, id).unwrap_or_default()
}

/// The plugin's thermostats and everything they read.
pub struct Controller {
    started: bool,
    /// This plugin's id (`plugin.thermostat`), which names the instance its
    /// devices are under.
    plugin_id: String,
    therms: BTreeMap<String, Thermo>,
    /// Each thermostat as the config file had it — what a runtime change is
    /// kept relative to.
    file_entries: HashMap<String, ThermostatEntry>,
    skipped: Vec<SkippedEntry>,
    capped: Vec<(String, Vec<String>)>,
    /// Each sensor's reading, by sensor and attribute: two thermostats may
    /// read one sensor's different attributes (`temperature`, `probe_temp`).
    readings: HashMap<SensorKey, Reading>,
    seen: HashMap<String, Seen>,
    /// Readings as our own retained state had them, for their age at a restart.
    restored: HashMap<SensorKey, (f64, DateTime<Utc>)>,
    /// Thermostats whose own retained state was heard before start — fresher
    /// than what learned state kept, so that is not applied to them.
    own_restored: HashSet<String>,
    /// The running state last kept in learned state (see [`runtime_of`]).
    runtime_kept: Option<Value>,
    candidates: HashMap<String, Candidate>,
    sync_pending: Option<HashSet<String>>,
    /// Each sensor's readings that its schema declares in °F or K, by
    /// attribute. Empty for a sensor in °C, which is every one today.
    source_units: HashMap<String, HashMap<String, TemperatureScale>>,
    fx: Vec<Effect>,
}

impl Controller {
    pub fn new(loaded: Loaded) -> Self {
        let plugin_id = loaded.config.homecore.plugin_id.clone();
        let therms = loaded
            .config
            .thermostats
            .iter()
            .cloned()
            .map(|t| {
                let device_id = device_id_of(&plugin_id, &t.id);
                (t.id.clone(), Thermo::new(t, device_id))
            })
            .collect();
        let mut c = Self {
            started: false,
            plugin_id,
            therms,
            file_entries: loaded
                .config
                .thermostats
                .iter()
                .map(|t| (t.id.clone(), t.clone()))
                .collect(),
            skipped: loaded.skipped,
            capped: loaded.capped,
            readings: HashMap::new(),
            seen: HashMap::new(),
            restored: HashMap::new(),
            own_restored: HashSet::new(),
            runtime_kept: None,
            candidates: HashMap::new(),
            sync_pending: None,
            source_units: HashMap::new(),
            fx: Vec::new(),
        };
        c.refresh_notices();
        c
    }

    /// What to do now, in order.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        self.keep_runtime();
        std::mem::take(&mut self.fx)
    }

    /// Keep every thermostat's running state in core's learned state when it
    /// has changed: our own retained state is lost when homeCore restarts
    /// (its broker keeps none), learned state is not.
    fn keep_runtime(&mut self) {
        if !self.started {
            return;
        }
        let now: serde_json::Map<String, Value> = self
            .therms
            .iter()
            .filter_map(|(id, t)| Some((id.clone(), runtime_of(t.published.as_ref()?))))
            .collect();
        let now = Value::Object(now);
        if self.runtime_kept.as_ref() != Some(&now) {
            self.runtime_kept = Some(now.clone());
            // Learned state merges at the top level, so the whole set is sent.
            self.fx
                .push(Effect::PersistLearned(json!({ "runtime": now })));
        }
    }

    pub fn started(&self) -> bool {
        self.started
    }

    /// Every sensor and switch any thermostat uses.
    pub fn external_ids(&self) -> Vec<String> {
        let mut s: Vec<String> = self.used_ids().into_iter().collect();
        s.sort();
        s
    }

    fn used_ids(&self) -> HashSet<String> {
        let mut s = HashSet::new();
        for t in self.therms.values() {
            s.extend(t.cfg.sensor_device_ids.iter().cloned());
            if !t.cfg.actuator_device_id.is_empty() {
                s.insert(t.cfg.actuator_device_id.clone());
            }
        }
        s.extend(self.candidates.keys().cloned());
        s
    }

    pub fn own_ids(&self) -> Vec<String> {
        self.therms.values().map(|t| t.device_id.clone()).collect()
    }

    /// The device id of thermostat `id`, configured or not.
    pub fn device_id_of(&self, id: &str) -> String {
        device_id_of(&self.plugin_id, id)
    }

    /// One of our devices, by its device id: the thermostat's config id.
    fn own_id(&self, device_id: &str) -> Option<String> {
        self.therms
            .iter()
            .find(|(_, t)| t.device_id == device_id)
            .map(|(id, _)| id.clone())
    }

    /// Whether a device is this plugin instance's, so a thermostat: told by
    /// the instance in its id, which no other plugin's device can have.
    pub fn is_ours(&self, device_id: &str) -> bool {
        let instance = hc_types::device_id::instance_of(&self.plugin_id);
        hc_types::device_id::split(device_id).is_some_and(|(i, _)| i == instance)
    }

    pub fn taken(&self, id: &str) -> bool {
        self.therms.contains_key(id)
    }

    pub fn entries(&self) -> Vec<ThermostatEntry> {
        self.therms.values().map(|t| t.cfg.clone()).collect()
    }

    // ── Startup ──────────────────────────────────────────────────────────

    pub fn begin_sync(&mut self, ids: Vec<String>) {
        self.sync_pending = Some(ids.into_iter().collect());
    }

    /// How many subscribed devices have not said anything yet.
    pub fn sync_remaining(&self) -> Vec<String> {
        self.sync_pending
            .as_ref()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn heard(&mut self, id: &str) {
        if let Some(s) = &mut self.sync_pending {
            s.remove(id);
        }
    }

    /// Start: register every device, then one settling pass — with what
    /// learned state, our own retained state, the sensors and the switches
    /// said in the meantime.
    pub fn start(&mut self, now: DateTime<Utc>) {
        self.started = true;
        self.sync_pending = None;
        let ids: Vec<String> = self.therms.keys().cloned().collect();
        for id in &ids {
            let t = &self.therms[id];
            self.fx.push(Effect::Register(Box::new(t.cfg.clone())));
            self.fx.push(Effect::UnsubscribeOwn(t.device_id.clone()));
        }
        self.fx.push(Effect::Reconcile(self.own_ids()));
        for id in &ids {
            let observed = self.observed(id);
            let t = self.therms.get_mut(id).expect("listed");
            // What the switch said beats what we remembered.
            if observed == Some(false) {
                t.on_since = None;
            }
            if observed == Some(true) && t.on_since.is_none() {
                t.on_since = Some(now);
            }
            if observed == Some(true) && t.cycles_today == 0 {
                // Running now is at least one run today.
                t.cycles_today = 1;
            }
            t.day_start.get_or_insert(local_midnight(now));
            // Off: never switched at boot. Otherwise settle — send what it
            // should be even if it seems so already.
            t.force = t.active();
            t.grace_until = Some(now + Duration::seconds(STARTUP_GRACE_SECS));
            info!(thermostat = %id, mode = %t.cfg.mode, "Thermostat {id} starts in {} mode; its switch is set to what its readings call for, and its sensors have {STARTUP_GRACE_SECS} s to report before missing readings count", t.cfg.mode);
        }
        for id in &ids {
            self.evaluate(id, now);
        }
        self.refresh_notices();
    }

    /// Our own retained state from the last run: when the switch last changed
    /// (for the short-cycle guards), a hold or override still running, today's
    /// figures, and how old each reading was. Only before start — afterwards
    /// it is our own echo.
    fn restore_own(&mut self, id: &str, p: &Value, now: DateTime<Utc>) {
        let Some(t) = self.therms.get_mut(id) else {
            return;
        };
        if let Some(ts) = parse_time(p.get("actuator_last_change")) {
            t.last_change = Some(ts);
        }
        t.override_until = parse_time(p.get("override_until")).filter(|u| *u > now);
        if t.override_until.is_some() {
            t.override_at = t.last_change;
        }
        if let (Some(until), Some(sp)) = (
            parse_time(p.get("hold_until")),
            p.get("hold_setpoint").and_then(Value::as_f64),
        ) {
            if until > now && setpoint_problem(sp).is_none() {
                t.hold = Some(Hold {
                    setpoint: sp,
                    until,
                });
            }
        }
        t.on_since = parse_time(p.get("on_since"));
        t.calling = matches!(
            p.get("reason").and_then(Value::as_str),
            Some("heating" | "cooling" | "waiting_min_off")
        );
        if let Some(from) = parse_time(p.get("today_from")) {
            // The figures of a day that began less than a day ago — told by
            // the instant, which needs no timezone (it may not have arrived).
            if now >= from && now - from < Duration::hours(25) {
                t.day_start = Some(from);
                let n = |k: &str| p.get(k).and_then(Value::as_u64).unwrap_or(0);
                t.run_secs_today = n("run_secs_today");
                t.cycles_today = n("cycles_today") as u32;
                t.longest_run_secs_today = n("longest_run_secs_today");
            }
        }
        let attr = t.cfg.sensor_attribute.clone();
        if let Some(readings) = p.get("sensor_readings").and_then(Value::as_object) {
            for (sid, r) in readings {
                if let (Some(v), Some(at)) = (
                    r.get("temperature").and_then(Value::as_f64),
                    parse_time(r.get("at")),
                ) {
                    let k = rkey(sid, &attr);
                    self.restored.insert(k.clone(), (v, at));
                    // A reading already heard with the same value is that old.
                    if let Some(cur) = self.readings.get_mut(&k) {
                        if cur.value.is_some_and(|c| (c - v).abs() < 1e-6) {
                            cur.at = Some(at);
                            cur.shown_at = Some(at);
                        }
                    }
                }
            }
        }
    }

    /// The runtime changes learned state kept, where the config file has not
    /// been edited since. Only before start: afterwards we are its writer.
    pub fn apply_learned(&mut self, doc: &Value, now: DateTime<Utc>) {
        if self.started {
            return;
        }
        // The running state kept there, where our own retained state (newer)
        // is gone — after homeCore restarted.
        if let Some(runtime) = doc.get("runtime").and_then(Value::as_object) {
            for (id, p) in runtime {
                if !self.own_restored.contains(id) && self.therms.contains_key(id) {
                    info!(thermostat = %id, "Thermostat {id} took up its running state from homeCore's learned state, as its own retained state is gone (homeCore restarted)");
                    self.restore_own(id, p, now);
                }
            }
        }
        let Some(kept) = doc.get("thermostats").and_then(Value::as_object) else {
            return;
        };
        let before = self.used_ids();
        for (id, k) in kept {
            let Some(file) = self.file_entries.get(id) else {
                continue;
            };
            if let Some(entry) = learned_entry(file, k) {
                if let Some(t) = self.therms.get_mut(id) {
                    info!(thermostat = %id, "Thermostat {id} uses the settings changed at runtime (kept in homeCore's learned state) over those in the settings file");
                    t.cfg = entry;
                }
            } else if let Some(devices) = devices_given_up(file, k) {
                // The file was edited after a change made while running, so
                // the file wins, and with it the devices it names. Where one
                // of those was replaced, that is the old device back.
                warn!(thermostat = %id, "Thermostat {id}: its entry in the settings file was edited after its devices were changed while running, so the file is used and it is back on the devices the file names ({devices}). If one of those was replaced or is gone, put the new device's id in the file, or choose it again on the thermostat's page");
            }
        }
        self.resubscribe(&before);
    }

    /// Subscribe what is newly used, unsubscribe what no longer is.
    fn resubscribe(&mut self, before: &HashSet<String>) {
        let after = self.used_ids();
        let mut added: Vec<_> = after.difference(before).cloned().collect();
        let mut gone: Vec<_> = before.difference(&after).cloned().collect();
        added.sort();
        gone.sort();
        for id in added {
            self.fx.push(Effect::Subscribe(id));
        }
        for id in gone {
            self.readings.retain(|(s, _), _| *s != id);
            self.seen.remove(&id);
            self.fx.push(Effect::Unsubscribe(id));
        }
    }

    // ── What others say ──────────────────────────────────────────────────

    /// A state message on a subscribed topic, newly reported.
    #[cfg(test)]
    pub fn on_state(&mut self, device_id: &str, payload: &Value, now: DateTime<Utc>) {
        self.on_state_retained(device_id, payload, false, now);
    }

    /// A state message on a subscribed topic. `retained`: the broker's stored
    /// copy, delivered because we (re)subscribed — after a reconnect it may be
    /// the last thing a sensor that died hours ago said, so it is no news of
    /// when that sensor last spoke.
    pub fn on_state_retained(
        &mut self,
        device_id: &str,
        payload: &Value,
        retained: bool,
        now: DateTime<Utc>,
    ) {
        self.on_state_as(device_id, payload, retained, false, now);
    }

    /// A state message. `celsius`: its temperatures are °C whatever the
    /// sensor's schema says — what homeCore holds, converted at ingest.
    fn on_state_as(
        &mut self,
        device_id: &str,
        payload: &Value,
        retained: bool,
        celsius: bool,
        now: DateTime<Utc>,
    ) {
        if let Some(id) = self.own_id(device_id) {
            if !self.started {
                self.heard(device_id);
                self.own_restored.insert(id.clone());
                self.restore_own(&id, payload, now);
            }
            return;
        }
        self.heard(device_id);
        {
            let s = self.seen.entry(device_id.to_string()).or_default();
            if payload.get("on").is_some_and(Value::is_boolean) {
                s.has_on = true;
            }
            if payload.get("locked").is_some() {
                s.lockish = true;
            }
        }
        if self.candidates.contains_key(device_id) {
            self.settle_candidate(device_id, now);
        }
        self.on_sensor_state(device_id, payload, retained, celsius, now);
        if let Some(on) = interpret_actuator_on(payload) {
            self.on_switch_state(device_id, on, now);
        }
    }

    /// Sensors with no reading yet and switches with no on/off yet. A plugin
    /// that only sends partial updates (YoLink) leaves nothing retained on
    /// the broker, so until its next report what homeCore holds is read
    /// instead (`current.rs`).
    pub fn unheard(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .used_ids()
            .into_iter()
            .filter(|id| !self.candidates.contains_key(id))
            .filter(|id| {
                let sensor = self.is_sensor(id);
                let switch = self.is_actuator(id);
                (sensor
                    && self
                        .attributes_of(id)
                        .iter()
                        .any(|a| self.readings.get(&rkey(id, a)).and_then(|r| r.at).is_none()))
                    || (switch && self.seen.get(id).and_then(|s| s.on).is_none())
            })
            .collect();
        out.sort();
        out
    }

    /// What homeCore holds for a device this plugin hasn't heard from: its
    /// attributes and when it last spoke (`last_seen`), which a reading keeps
    /// as its age, so a sensor quiet for hours is still stale. Ignored once
    /// the device has spoken over MQTT, which is newer.
    pub fn on_current(
        &mut self,
        device_id: &str,
        payload: &Value,
        last_seen: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) {
        if !self.unheard().iter().any(|id| id == device_id) {
            return;
        }
        // Readings MQTT has already given are newer than homeCore's: left out.
        let mut payload = payload.clone();
        for a in self.attributes_of(device_id) {
            let k = rkey(device_id, &a);
            if self.readings.get(&k).and_then(|r| r.at).is_some() {
                if let Some(o) = payload.as_object_mut() {
                    o.remove(&a);
                }
            } else if payload.get(&a).is_some() {
                if let Some(at) = last_seen.filter(|at| *at <= now) {
                    self.readings.entry(k).or_default().at = Some(at);
                }
            }
        }
        // As a retained copy: its age is the one just set, not now. In °C:
        // homeCore converted it when it came in.
        self.on_state_as(device_id, &payload, true, true, now);
    }

    /// The attributes the thermostats using sensor `id` read from it.
    fn attributes_of(&self, id: &str) -> Vec<String> {
        let mut a: Vec<String> = self
            .therms
            .values()
            .filter(|t| t.cfg.sensor_device_ids.iter().any(|s| s == id))
            .map(|t| t.cfg.sensor_attribute.clone())
            .collect();
        a.sort();
        a.dedup();
        a
    }

    fn is_sensor(&self, id: &str) -> bool {
        self.therms
            .values()
            .any(|t| t.cfg.sensor_device_ids.iter().any(|s| s == id))
    }

    fn is_actuator(&self, id: &str) -> bool {
        self.therms.values().any(|t| t.cfg.actuator_device_id == id)
    }

    fn on_sensor_state(
        &mut self,
        device_id: &str,
        payload: &Value,
        retained: bool,
        celsius: bool,
        now: DateTime<Utc>,
    ) {
        // Each attribute any thermostat reads from this sensor, on its own:
        // two thermostats may read different ones.
        let mut any = false;
        for attr in self.attributes_of(device_id) {
            let Some(raw) = payload.get(&attr) else {
                continue; // a partial without this reading
            };
            // Readings are °C; a sensor whose schema says otherwise is
            // converted. Core stores °C, but this is the plugin's own
            // publish, as it sent it.
            let scale = self
                .source_units
                .get(device_id)
                .and_then(|u| u.get(&attr))
                .copied()
                .filter(|_| !celsius);
            let key = rkey(device_id, &attr);
            let restored = self.restored.get(&key).copied();
            let started = self.started;
            let r = self.readings.entry(key).or_default();
            // A retained copy of a sensor already heard says nothing about
            // when it last spoke: it keeps the age it had. (Heard first as
            // retained — at start — it is taken as new, or as old as our own
            // retained state says; a sensor silent since goes stale
            // `sensor_timeout_secs` on.)
            let known_at = r.at.filter(|_| retained);
            match raw.as_f64().map(|v| scale.map_or(v, |s| s.to_celsius(v))) {
                // "No reading" is something heard: the sensor is there and has none.
                None if raw.is_null() => {
                    r.value = None;
                    r.at = Some(known_at.unwrap_or(now));
                    r.shown_at = r.at;
                }
                None => {
                    warn!(
                        sensor = device_id,
                        attribute = %attr,
                        value = %raw,
                        "Ignored {attr} from sensor {device_id}: {raw} is not a number. The previous reading stands"
                    );
                    continue;
                }
                Some(v) if !READING_RANGE.contains(&v) => {
                    warn!(
                        sensor = device_id,
                        attribute = %attr,
                        value = v,
                        "Ignored {attr} from sensor {device_id}: {v:.1} °C is outside −40 to 60 °C, so likely a sensor fault. The previous reading stands"
                    );
                    continue;
                }
                Some(v) => {
                    let mut at = known_at.unwrap_or(now);
                    if known_at.is_none() && !started {
                        if let Some((rv, rat)) = restored {
                            if (rv - v).abs() < 1e-6 {
                                at = rat;
                            }
                        }
                    }
                    let changed = r.value != Some(v);
                    r.value = Some(v);
                    r.at = Some(at);
                    if changed
                        || r.shown_at
                            .is_none_or(|s| (at - s).num_seconds() >= SHOWN_AT_EVERY_SECS)
                    {
                        r.shown_at = Some(at);
                    }
                }
            }
            any = true;
        }
        if any {
            self.evaluate_using(device_id, now);
        }
    }

    fn on_switch_state(&mut self, device_id: &str, on: bool, now: DateTime<Utc>) {
        let prev = {
            let s = self.seen.entry(device_id.to_string()).or_default();
            let prev = s.on;
            s.on = Some(on);
            prev
        };
        let started = self.started;
        let ids: Vec<String> = self
            .therms
            .values()
            .filter(|t| t.cfg.actuator_device_id == device_id)
            .map(|t| t.cfg.id.clone())
            .collect();
        for id in ids {
            let t = self.therms.get_mut(&id).expect("listed");
            if prev.is_some() && prev != Some(on) {
                t.note_switch(on, now);
            } else if prev.is_none() && on && t.on_since.is_none() && started {
                t.on_since = Some(now);
            }
            if t.commanded == Some(on) && !t.confirmed {
                // The echo of what we asked for.
                t.confirmed = true;
                t.attempts = 0;
                t.retry_at = None;
                t.waiting_since = None;
                t.not_responding = false;
                if !on {
                    t.entering_off = false;
                }
            } else if t.commanded == Some(!on) && !t.confirmed {
                // Still on its way — not a person.
            } else if started && prev.is_some() && prev != Some(on) {
                // Nobody here asked for that: a person, a rule, a voice
                // assistant.
                t.last_change = Some(now);
                t.commanded = Some(on);
                t.confirmed = true;
                if t.active() && !t.cfg.actuator_device_id.is_empty() {
                    let secs = t.cfg.override_secs();
                    if secs > 0 {
                        info!(thermostat = %id, on, "Switch {} of thermostat {id} was turned {} by something else (a person, a rule, a voice assistant); leaving it alone for {secs} s", t.cfg.actuator_device_id, if on { "on" } else { "off" });
                        t.override_until = Some(now + Duration::seconds(secs as i64));
                        t.override_at = Some(now);
                    }
                }
            }
            self.evaluate(&id, now);
        }
    }

    /// An availability message: a sensor offline no longer counts; a switch
    /// offline can't be told anything, and back online it is asked again.
    /// A sensor's schema: note the temperatures it declares in °F or K, so
    /// their readings are converted to °C. One that doesn't parse changes
    /// nothing, and is said: a sensor in °F would then be read as °C.
    /// (An empty payload is a schema cleared, not one that failed.)
    pub fn on_schema(&mut self, device_id: &str, schema: &Value) {
        let schema = match serde_json::from_value::<DeviceSchema>(schema.clone()) {
            Ok(s) => s,
            Err(_) if schema.is_null() => return,
            Err(e) => {
                warn!(
                    sensor = device_id,
                    error = %e,
                    "Could not read the schema of sensor {device_id}: {e}. Its units are unknown, so its readings are taken as °C"
                );
                return;
            }
        };
        let units: HashMap<String, TemperatureScale> = schema
            .attributes
            .iter()
            .filter_map(|(name, a)| {
                let s = TemperatureScale::parse(a.unit.as_deref()?)?;
                // K alone is also a colour temperature.
                let temperature = s == TemperatureScale::Fahrenheit
                    || (s == TemperatureScale::Kelvin && is_temperature_name(name));
                temperature.then(|| (name.clone(), s))
            })
            .collect();
        if units.is_empty() {
            self.source_units.remove(device_id);
        } else {
            warn!(
                sensor = device_id,
                attributes = ?units.keys().collect::<Vec<_>>(),
                "Sensor {device_id} reports {} in °F or K rather than °C; converting its readings to °C",
                units.keys().cloned().collect::<Vec<_>>().join(", ")
            );
            self.source_units.insert(device_id.to_string(), units);
        }
    }

    pub fn on_availability(&mut self, device_id: &str, online: bool, now: DateTime<Utc>) {
        if self.own_id(device_id).is_some() {
            return;
        }
        let s = self.seen.entry(device_id.to_string()).or_default();
        let was = s.online;
        s.online = Some(online);
        if online && was == Some(false) {
            for t in self.therms.values_mut() {
                if t.cfg.actuator_device_id == device_id && t.commanded.is_some() && !t.confirmed {
                    t.retry_at = Some(now);
                }
            }
        }
        self.evaluate_using(device_id, now);
    }

    fn evaluate_using(&mut self, device_id: &str, now: DateTime<Utc>) {
        let ids: Vec<String> = self
            .therms
            .values()
            .filter(|t| {
                t.cfg.actuator_device_id == device_id
                    || t.cfg.sensor_device_ids.iter().any(|s| s == device_id)
            })
            .map(|t| t.cfg.id.clone())
            .collect();
        for id in ids {
            self.evaluate(&id, now);
        }
    }

    fn observed(&self, id: &str) -> Option<bool> {
        let t = self.therms.get(id)?;
        self.seen.get(&t.cfg.actuator_device_id)?.on
    }

    // ── Deciding ─────────────────────────────────────────────────────────

    /// Decide one thermostat now, send what is owed, publish what changed.
    fn evaluate(&mut self, id: &str, now: DateTime<Utc>) {
        if !self.started {
            return;
        }
        let Controller {
            therms,
            readings,
            seen,
            fx,
            ..
        } = self;
        let Some(t) = therms.get_mut(id) else {
            return;
        };
        let act = t.cfg.actuator_device_id.clone();
        let sw = seen.get(&act).cloned().unwrap_or_default();
        let observed = sw.on;
        let now_on = observed.or(t.commanded);
        t.roll_day(now, now_on == Some(true));

        if t.hold.is_some_and(|h| now >= h.until) {
            t.hold = None;
            info!(thermostat = %id, "Thermostat {id}'s hold has ended; back to its usual target of {:.1} °C", t.target());
        }
        if t.override_until.is_some_and(|u| now >= u) {
            info!(thermostat = %id, "The hand override of thermostat {id} has ended; it controls switch {act} again");
            t.override_until = None;
            t.override_at = None;
            t.force = true;
        }

        // What it reads: current readings only.
        let timeout = t.cfg.sensor_timeout_secs() as i64;
        let fresh: Vec<f64> = t
            .cfg
            .sensor_device_ids
            .iter()
            .filter(|s| seen.get(*s).and_then(|x| x.online) != Some(false))
            .filter_map(|s| readings.get(&rkey(s, &t.cfg.sensor_attribute)))
            .filter(|r| r.at.is_some_and(|at| (now - at).num_seconds() <= timeout))
            .filter_map(|r| r.value)
            .collect();
        t.temperature = aggregate(&fresh, &t.cfg.aggregation);
        let active = t.active();
        let was_stale = t.stale;
        if t.grace_until.is_some_and(|g| now >= g) {
            t.grace_until = None;
        }
        // Nothing at all heard from any of its sensors yet — not even an old
        // reading or "offline" — while its grace runs: not quiet, unknown.
        let heard_any = t.cfg.sensor_device_ids.iter().any(|s| {
            readings
                .get(&rkey(s, &t.cfg.sensor_attribute))
                .is_some_and(|r| r.at.is_some())
                || seen.get(s).and_then(|x| x.online) == Some(false)
        });
        let waiting_for_first = t.grace_until.is_some() && fresh.is_empty() && !heard_any;
        t.stale = active && fresh.is_empty() && !waiting_for_first;
        if t.stale && !was_stale {
            warn!(thermostat = %id, "Thermostat {id} has no current reading: none of its sensors ({}) reported within {timeout} s while online. {}", t.cfg.sensor_device_ids.join(", "), if t.cfg.off_when_stale() { "Its switch is turned off until a reading returns" } else { "Its switch is left as it is (on_stale = hold) until a reading returns, but not past the longest run" });
        }

        // The longest run.
        let max_run = t.cfg.max_run_secs() as i64;
        if active && max_run > 0 && now_on == Some(true) && !t.max_run_tripped {
            if let Some(since) = t.on_since {
                if (now - since).num_seconds() >= max_run {
                    warn!(thermostat = %id, "Switch {act} of thermostat {id} has run for its longest run of {max_run} s; turning it off until the thermostat stops calling for it");
                    t.max_run_tripped = true;
                    t.tripped_at = Some(now);
                }
            }
        }
        // A hand flip doesn't outlast the longest run: a heater is never left
        // running. The override ends here, and the alert says why.
        if t.max_run_tripped && t.override_until.is_some() {
            warn!(thermostat = %id, "Switch {act} of thermostat {id}, turned on by hand, reached the longest run of {max_run} s; ending the hand override and turning it off");
            t.override_until = None;
            t.override_at = None;
            t.override_cut = Some(now);
        }

        // What the switch should be: None is "leave it alone".
        let mut safety = false;
        let desired: Option<bool> = if act.is_empty() {
            t.entering_off = false;
            None
        } else if t.entering_off {
            safety = true;
            Some(false)
        } else if !active || t.override_until.is_some() || (waiting_for_first && !t.max_run_tripped)
        {
            None
        } else if t.stale {
            t.calling = false;
            // `on_stale = "hold"` leaves the switch, but not past the
            // longest run: a heater is never left running.
            if t.cfg.off_when_stale() || t.max_run_tripped {
                safety = true;
                Some(false)
            } else {
                None
            }
        } else {
            let prev = if t.calling {
                t.cfg.mode.as_str()
            } else {
                "idle"
            };
            let current = t.temperature.unwrap_or(t.target());
            t.calling = compute_call_for(current, t.target(), t.cfg.hysteresis, &t.cfg.mode, prev)
                != "idle";
            if t.max_run_tripped && !t.calling {
                t.max_run_tripped = false;
                t.tripped_at = None;
            }
            if t.max_run_tripped {
                safety = true;
            }
            Some(t.calling && !t.max_run_tripped)
        };

        t.pending = None;
        t.lockout_until = None;
        let mut send: Option<bool> = None;
        match desired {
            Some(w) if t.commanded == Some(w) && !t.confirmed && !t.force => {
                // Waiting for the switch to say so; ask again when due.
                if sw.online != Some(false) && t.retry_at.is_some_and(|r| now >= r) {
                    send = Some(w);
                }
            }
            // As it should be, unless the opposite is still on its way: that
            // is taken back (below), or a late echo of it would read as a
            // hand flip and be left alone.
            Some(w)
                if now_on == Some(w) && !t.force && !(t.commanded == Some(!w) && !t.confirmed) =>
            {
                if observed == Some(w) {
                    t.commanded = Some(w);
                    t.confirmed = true;
                }
            }
            Some(w) => {
                // Asking again for what it was already asked is no new switch:
                // the guards count from the first ask.
                let transition = now_on != Some(w) && t.commanded != Some(w);
                let remaining = if safety || t.bypass_guard || !transition {
                    0
                } else {
                    lockout_remaining(
                        now_on == Some(true),
                        t.cfg.min_on_secs,
                        t.cfg.min_off_secs,
                        t.last_change,
                        now,
                    )
                };
                if remaining > 0 {
                    t.pending = Some(if now_on == Some(true) {
                        "waiting_min_on"
                    } else {
                        "waiting_min_off"
                    });
                    t.lockout_until = Some(now + Duration::seconds(remaining as i64));
                } else {
                    if transition {
                        t.last_change = Some(now);
                    }
                    send = Some(w);
                }
            }
            None => {
                t.retry_at = None;
                t.force = false;
            }
        }

        if let Some(w) = send {
            let retry = t.commanded == Some(w) && !t.confirmed;
            if retry {
                t.attempts += 1;
                info!(thermostat = %id, actuator = %act, on = w, attempt = t.attempts, "Switch {act} has not confirmed it is {} for thermostat {id}; asking again (attempt {})", if w { "on" } else { "off" }, t.attempts);
            } else {
                t.attempts = 1;
                t.waiting_since = Some(now);
                info!(thermostat = %id, actuator = %act, on = w, "Thermostat {id} turns switch {act} {} (reading {}, target {:.1} °C, {} mode)", if w { "on" } else { "off" }, t.temperature.map_or_else(|| "none".to_string(), |v| format!("{v:.1} °C")), t.target(), t.cfg.mode);
            }
            t.commanded = Some(w);
            // Sent again while it already says so: it may not report a
            // change that isn't one, so that is its confirmation.
            t.confirmed = observed == Some(w);
            t.retry_at = Some(now + Duration::seconds(backoff_secs(t.attempts)));
            t.force = false;
            t.bypass_guard = false;
            // Turning on a switch not known to be on starts a run now; an
            // `on_since` kept from the last run is not this one.
            if w && (t.on_since.is_none() || now_on != Some(true)) {
                t.on_since = Some(now);
            }
            if w {
                // Running it again itself: the cut override is history.
                t.override_cut = None;
            }
            if !w && observed.is_none() {
                t.on_since = None;
            }
            let payload = if w {
                t.cfg.actuator_on_cmd.clone().unwrap_or(json!({"on": true}))
            } else {
                t.cfg
                    .actuator_off_cmd
                    .clone()
                    .unwrap_or(json!({"on": false}))
            };
            fx.push(Effect::Command {
                actuator: act.clone(),
                payload,
            });
        }

        t.not_responding = desired.is_some()
            && (sw.online == Some(false)
                || (t.commanded.is_some()
                    && !t.confirmed
                    && t.waiting_since
                        .is_some_and(|s| (now - s).num_seconds() >= CONFIRM_SECS)));

        let state = state_payload(t, readings, seen, now);
        if t.published.as_ref() != Some(&state) {
            t.published = Some(state.clone());
            fx.push(Effect::PublishState {
                device_id: t.device_id.clone(),
                state,
            });
        }
        let alerts = alerts_of(t, &sw);
        let key = serde_json::to_value(&alerts).unwrap_or_default();
        if t.alerts_sent.as_ref() != Some(&key) {
            t.alerts_sent = Some(key);
            fx.push(Effect::Alerts {
                device_id: t.device_id.clone(),
                alerts,
            });
        }
    }

    /// Every 10 s: holds and overrides ending, readings going quiet, guards
    /// ending, switches to ask again, a run getting too long, a chosen switch
    /// that never showed itself.
    pub fn tick(&mut self, now: DateTime<Utc>) {
        let expired: Vec<String> = self
            .candidates
            .iter()
            .filter(|(_, c)| now >= c.deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(c) = self.candidates.remove(&id) {
                let before = self.used_ids_with(&id);
                self.report(
                    &c.thermostat,
                    "set_actuator",
                    c.command_id.clone(),
                    Err(format!(
                        "{id} didn't report a state in {CANDIDATE_SECS} s. Is it a plug or switch?"
                    )),
                );
                self.resubscribe(&before);
            }
        }
        let ids: Vec<String> = self.therms.keys().cloned().collect();
        for id in ids {
            self.evaluate(&id, now);
        }
    }

    /// Publishing a thermostat's state (`state`) or its alerts didn't reach
    /// the broker: forget what was sent, so the next pass (the tick, 10 s at
    /// most) sends it again instead of thinking it is there.
    pub fn unsent(&mut self, device_id: &str, state: bool) {
        if let Some(t) = self.therms.values_mut().find(|t| t.device_id == device_id) {
            if state {
                t.published = None;
            } else {
                t.alerts_sent = None;
            }
        }
    }

    fn used_ids_with(&self, extra: &str) -> HashSet<String> {
        let mut s = self.used_ids();
        s.insert(extra.to_string());
        s
    }

    /// Stopping: every heater this plugin may have left running is turned
    /// off, and every OFF still unconfirmed (any kind — an Off thermostat's
    /// included) is sent once more: nothing retries it after this.
    pub fn shutdown(&mut self) {
        let mut done = HashSet::new();
        for t in self.therms.values() {
            if t.cfg.actuator_device_id.is_empty() {
                continue;
            }
            let observed = self.seen.get(&t.cfg.actuator_device_id).and_then(|s| s.on);
            let heater_on = t.kind() == Kind::Heater
                && t.active()
                && (observed == Some(true) || t.commanded == Some(true));
            let off_owed = t.commanded == Some(false) && !t.confirmed;
            if (heater_on || off_owed) && done.insert(t.cfg.actuator_device_id.clone()) {
                if off_owed {
                    warn!(thermostat = %t.cfg.id, "Stopping while switch {} of thermostat {} has not confirmed it is off; sending OFF again before exiting", t.cfg.actuator_device_id, t.cfg.id);
                } else {
                    info!(thermostat = %t.cfg.id, "Stopping: turning off heater switch {} of thermostat {} so it is not left running", t.cfg.actuator_device_id, t.cfg.id);
                }
                self.fx.push(Effect::Command {
                    actuator: t.cfg.actuator_device_id.clone(),
                    payload: t
                        .cfg
                        .actuator_off_cmd
                        .clone()
                        .unwrap_or(json!({"on": false})),
                });
            }
        }
    }

    // ── Commands ─────────────────────────────────────────────────────────

    /// Say how a command went: on the device and as an event.
    fn report(
        &mut self,
        id: &str,
        operation: &str,
        command_id: Option<String>,
        result: Result<(), String>,
    ) {
        let Some(t) = self.therms.get_mut(id) else {
            return;
        };
        if let Err(e) = &result {
            warn!(thermostat = %id, operation, error = %e, "Refused the {operation} command for thermostat {id}: {e}. Nothing changed; the reason is sent back to homeCore");
        }
        t.last_command_error = result.as_ref().err().cloned();
        self.fx.push(Effect::CommandResult {
            device_id: t.device_id.clone(),
            operation: operation.to_string(),
            command_id,
            error: result.err(),
        });
    }

    /// A command on one of our devices.
    pub fn on_command(&mut self, device_id: &str, payload: &Value, now: DateTime<Utc>) {
        let Some(id) = self.own_id(device_id) else {
            warn!(
                device_id,
                "Got a command for {device_id}, which is not one of this plugin's thermostats (removed, or never added). Refused, with an answer so the sender does not wait"
            );
            // Answered all the same: the sender would otherwise wait.
            self.fx.push(Effect::CommandResult {
                device_id: device_id.to_string(),
                operation: operation_of(payload),
                command_id: plugin_sdk_rs::command_id(payload).map(str::to_string),
                error: Some(format!("no thermostat {device_id} here")),
            });
            return;
        };
        let op = operation_of(payload);
        let cmd = command_of(payload).to_string();
        let command_id = plugin_sdk_rs::command_id(payload).map(str::to_string);
        let before = self.used_ids();
        let result = self.apply_command(&id, &cmd, payload, now);
        match result {
            // Reported when the chosen switch shows itself (or doesn't),
            // naming this command.
            Ok(Outcome::Later) => {
                for c in self.candidates.values_mut() {
                    if c.thermostat == id && c.command_id.is_none() {
                        c.command_id = command_id.clone();
                    }
                }
            }
            Ok(Outcome::Done { changed }) => {
                self.report(&id, &op, command_id, Ok(()));
                if changed {
                    self.keep_runtime_changes();
                }
            }
            Err(e) => self.report(&id, &op, command_id, Err(e)),
        }
        self.resubscribe(&before);
        self.evaluate(&id, now);
        // `report` changed `last_command_error`; evaluate published it.
    }

    fn apply_command(
        &mut self,
        id: &str,
        cmd: &str,
        p: &Value,
        now: DateTime<Utc>,
    ) -> Result<Outcome, String> {
        let num = |k: &str| p.get(k).and_then(Value::as_f64);
        match cmd {
            "set_setpoint" => {
                let v = num("value").ok_or("set_setpoint needs a number `value` (°C)")?;
                self.set_setpoint(id, v)
            }
            "set_mode" => {
                let m = p
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or("set_mode needs `value`")?
                    .to_string();
                self.set_mode(id, &m)
            }
            "" => {
                let (sp, mode) = attribute_writes(p);
                let mode = mode.map(str::to_string);
                if sp.is_none() && mode.is_none() {
                    return Err("nothing to do: send setpoint, hvac_mode or an action".to_string());
                }
                // Both or neither: the target is checked before the mode is set.
                if let Some(problem) = sp.and_then(setpoint_problem) {
                    return Err(problem.message);
                }
                let mut changed = false;
                if let Some(m) = mode {
                    changed |= self.set_mode(id, &m)?.changed();
                }
                if let Some(v) = sp {
                    changed |= self.set_setpoint(id, v)?.changed();
                }
                Ok(Outcome::Done { changed })
            }
            "hold" => {
                let sp = num("setpoint").ok_or("hold needs `setpoint` (°C)")?;
                if let Some(problem) = setpoint_problem(sp) {
                    return Err(problem.message);
                }
                let secs = match (
                    p.get("for_secs").and_then(Value::as_u64),
                    parse_time(p.get("until")),
                ) {
                    (Some(s), _) => s,
                    (None, Some(u)) => (u - now).num_seconds().max(0) as u64,
                    _ => return Err("hold needs `for_secs` (or `until`)".into()),
                };
                if !(60..=MAX_HOLD_SECS).contains(&secs) {
                    return Err(format!(
                        "a hold lasts from a minute to {} days",
                        MAX_HOLD_SECS / 86400
                    ));
                }
                let t = self.therm(id)?;
                t.person_changed_it();
                t.hold = Some(Hold {
                    setpoint: sp,
                    until: now + Duration::seconds(secs as i64),
                });
                Ok(Outcome::Done { changed: false })
            }
            "resume" => {
                let t = self.therm(id)?;
                t.hold = None;
                t.person_changed_it();
                t.force = t.active();
                Ok(Outcome::Done { changed: false })
            }
            "resync" | "recalculate" => {
                let t = self.therm(id)?;
                t.force = t.active() && !t.cfg.actuator_device_id.is_empty();
                // An unconfirmed command (an Off's OFF included) goes again now.
                if t.commanded.is_some() && !t.confirmed {
                    t.retry_at = Some(now);
                }
                Ok(Outcome::Done { changed: false })
            }
            "start_now" => {
                let t = self.therm(id)?;
                t.bypass_guard = true;
                Ok(Outcome::Done { changed: false })
            }
            "set_hysteresis" => {
                let v = num("value").ok_or("set_hysteresis needs a number `value` (°C)")?;
                if !(0.0..=crate::config::MAX_HYSTERESIS).contains(&v) {
                    return Err(format!(
                        "the swing is 0 to {} °C",
                        crate::config::MAX_HYSTERESIS
                    ));
                }
                self.therm(id)?.cfg.hysteresis = v;
                Ok(Outcome::Done { changed: true })
            }
            "set_aggregation" => {
                let v = p.get("value").and_then(Value::as_str).unwrap_or("");
                if !matches!(v, "average" | "min" | "max") {
                    return Err("aggregation is average, min or max".into());
                }
                self.therm(id)?.cfg.aggregation = v.to_string();
                Ok(Outcome::Done { changed: true })
            }
            "set_short_cycle" => {
                let on = p.get("min_on_secs").and_then(Value::as_u64);
                let off = p.get("min_off_secs").and_then(Value::as_u64);
                if on.is_none() && off.is_none() {
                    return Err("set_short_cycle needs min_on_secs or min_off_secs".into());
                }
                let max = crate::config::MAX_GUARD_SECS;
                if on.is_some_and(|v| v > max) || off.is_some_and(|v| v > max) {
                    return Err(format!("a guard is at most {max} s"));
                }
                let t = self.therm(id)?;
                if let Some(v) = on {
                    t.cfg.min_on_secs = v;
                }
                if let Some(v) = off {
                    t.cfg.min_off_secs = v;
                }
                Ok(Outcome::Done { changed: true })
            }
            "set_sensors" => {
                let own: Vec<String> = self.own_ids();
                let ids = p.get("sensor_ids").and_then(sensor_ids_of);
                let attr = p
                    .get("attribute")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let t = self.therm(id)?;
                if let Some(ids) = &ids {
                    if let Some(p) = ids.iter().find_map(|s| device_id_problem(s)) {
                        return Err(p);
                    }
                    if ids.iter().any(|s| own.contains(s)) {
                        return Err("a thermostat isn't a sensor".into());
                    }
                    if ids.is_empty() && t.active() {
                        return Err(format!(
                            "it is set to {} and needs at least one sensor",
                            t.cfg.mode
                        ));
                    }
                    if ids.contains(&t.cfg.actuator_device_id) {
                        return Err("its switch can't be one of its sensors".into());
                    }
                }
                if ids.is_none() && attr.is_none() {
                    return Err("set_sensors needs sensor_ids".into());
                }
                if attr.as_deref().is_some_and(|a| a.trim().is_empty()) {
                    return Err("the attribute to read can't be empty".into());
                }
                if let Some(ids) = ids {
                    if ids != t.cfg.sensor_device_ids {
                        t.grace_until = Some(now + Duration::seconds(FIRST_READING_SECS));
                    }
                    t.cfg.sensor_device_ids = ids;
                }
                if let Some(a) = attr {
                    if a != t.cfg.sensor_attribute {
                        // A sensor already followed says it again only on its
                        // next report; homeCore is asked for it within a
                        // minute (`current.rs`).
                        let g = now + Duration::seconds(STARTUP_GRACE_SECS);
                        t.grace_until = Some(t.grace_until.map_or(g, |x| x.max(g)));
                    }
                    t.cfg.sensor_attribute = a;
                }
                Ok(Outcome::Done { changed: true })
            }
            "set_actuator" => self.set_actuator(id, p, now),
            other => Err(format!("unknown command \"{other}\"")),
        }
    }

    fn therm(&mut self, id: &str) -> Result<&mut Thermo, String> {
        self.therms
            .get_mut(id)
            .ok_or_else(|| format!("no thermostat {id}"))
    }

    fn set_setpoint(&mut self, id: &str, v: f64) -> Result<Outcome, String> {
        if let Some(problem) = setpoint_problem(v) {
            return Err(problem.message);
        }
        let t = self.therm(id)?;
        let changed = t.cfg.setpoint != v;
        t.cfg.setpoint = v;
        t.hold = None;
        t.person_changed_it();
        Ok(Outcome::Done { changed })
    }

    fn set_mode(&mut self, id: &str, m: &str) -> Result<Outcome, String> {
        let t = self.therm(id)?;
        let kind = t.kind();
        if !kind.modes().contains(&m) {
            return Err(format!(
                "{}: {m} isn't one of its modes ({})",
                kind.only(),
                kind.modes().join(" or ")
            ));
        }
        let changed = t.cfg.mode != m;
        if changed {
            // An entry from before kinds is what its mode said; it stays that
            // when the mode changes (a heater set to Off is still a heater).
            t.cfg.kind.get_or_insert_with(|| kind.as_str().to_string());
            t.cfg.mode = m.to_string();
            t.calling = false;
            if m == "off" {
                // One OFF, then hands off.
                t.entering_off = !t.cfg.actuator_device_id.is_empty();
                t.force = true;
                t.hold = None;
            } else {
                t.entering_off = false;
            }
        }
        t.person_changed_it();
        Ok(Outcome::Done { changed })
    }

    /// Choose the switch. Only a plug or switch — a device that reports a
    /// boolean `on` and isn't a lock, a thermostat, or one of its sensors —
    /// and only `{"on": …}`: a custom payload comes from the config file, or
    /// anyone allowed to command a thermostat could send anything to any
    /// device.
    fn set_actuator(&mut self, id: &str, p: &Value, now: DateTime<Utc>) -> Result<Outcome, String> {
        if p.get("on_cmd").is_some() || p.get("off_cmd").is_some() {
            return Err("custom on/off payloads come from the config file only".into());
        }
        let new = p
            .get("device_id")
            .and_then(Value::as_str)
            .ok_or("set_actuator needs `device_id`")?
            .to_string();
        let t = self.therms.get(id).ok_or("no such thermostat")?;
        if new.is_empty() {
            self.switch_to(id, String::new(), now);
            return Ok(Outcome::Done { changed: true });
        }
        if let Some(p) = device_id_problem(&new) {
            return Err(p);
        }
        if self.is_ours(&new) {
            return Err("a thermostat can't switch a thermostat".into());
        }
        if t.cfg.sensor_device_ids.contains(&new) {
            return Err(format!("{new} is one of its sensors"));
        }
        if new == t.cfg.actuator_device_id {
            return Ok(Outcome::Done { changed: false });
        }
        match self.seen.get(&new) {
            Some(s) if s.has_on && !s.lockish => {
                self.switch_to(id, new, now);
                Ok(Outcome::Done { changed: true })
            }
            Some(s) if s.lockish => Err(format!("{new} is a lock, not a plug or switch")),
            _ => {
                self.candidates.insert(
                    new,
                    Candidate {
                        thermostat: id.to_string(),
                        deadline: now + Duration::seconds(CANDIDATE_SECS),
                        command_id: None,
                    },
                );
                Ok(Outcome::Later)
            }
        }
    }

    fn settle_candidate(&mut self, device_id: &str, now: DateTime<Utc>) {
        let s = self.seen.get(device_id).cloned().unwrap_or_default();
        if !(s.has_on || s.lockish) {
            return; // a partial that says nothing yet
        }
        let Some(c) = self.candidates.remove(device_id) else {
            return;
        };
        let before = self.used_ids_with(device_id);
        if s.has_on && !s.lockish {
            self.switch_to(&c.thermostat, device_id.to_string(), now);
            self.report(&c.thermostat, "set_actuator", c.command_id.clone(), Ok(()));
            self.keep_runtime_changes();
        } else {
            self.report(
                &c.thermostat,
                "set_actuator",
                c.command_id.clone(),
                Err(format!("{device_id} is a lock, not a plug or switch")),
            );
        }
        self.resubscribe(&before);
        self.evaluate(&c.thermostat, now);
    }

    /// Move to another switch, turning the old one off first if it is on and
    /// this thermostat runs it.
    fn switch_to(&mut self, id: &str, new: String, now: DateTime<Utc>) {
        let observed = self.observed(id);
        let Some(t) = self.therms.get_mut(id) else {
            return;
        };
        let old = std::mem::replace(&mut t.cfg.actuator_device_id, new);
        if !old.is_empty() && t.active() && (observed == Some(true) || t.commanded == Some(true)) {
            info!(thermostat = %id, actuator = %old, "Thermostat {id} moves to switch {}; turning its old switch {old} off first", t.cfg.actuator_device_id);
            self.fx.push(Effect::Command {
                actuator: old,
                payload: t
                    .cfg
                    .actuator_off_cmd
                    .clone()
                    .unwrap_or(json!({"on": false})),
            });
        }
        t.reset_switch();
        t.last_change = Some(now);
        t.force = t.active();
    }

    /// Keep every thermostat's runtime changes in core's learned state.
    fn keep_runtime_changes(&mut self) {
        let kept: serde_json::Map<String, Value> = self
            .therms
            .iter()
            .filter_map(|(id, t)| {
                let file = self.file_entries.get(id)?;
                Some((id.clone(), runtime_change(file, &t.cfg)?))
            })
            .collect();
        // Learned state merges at the top level, so the whole set is sent.
        self.fx
            .push(Effect::PersistLearned(json!({ "thermostats": kept })));
        self.refresh_notices();
    }

    // ── Adding and removing ──────────────────────────────────────────────

    /// A thermostat added from the page (already written to the file).
    pub fn add(&mut self, entry: ThermostatEntry, now: DateTime<Utc>) {
        let before = self.used_ids();
        let id = entry.id.clone();
        self.file_entries.insert(id.clone(), entry.clone());
        let mut t = Thermo::new(entry.clone(), self.device_id_of(&id));
        t.force = t.active();
        t.grace_until = Some(now + Duration::seconds(FIRST_READING_SECS));
        t.day_start = Some(local_midnight(now));
        self.therms.insert(id.clone(), t);
        self.resubscribe(&before);
        if self.started {
            self.fx.push(Effect::Register(Box::new(entry)));
        }
        self.evaluate(&id, now);
        self.refresh_notices();
    }

    /// Remove a thermostat: its switch off first if it runs it and it is on,
    /// then its device. Returns whether it was one that ran.
    pub fn remove(&mut self, id: &str) -> bool {
        let observed = self.observed(id);
        let Some(t) = self.therms.get(id) else {
            let before = self.skipped.len();
            self.skipped.retain(|s| s.id.as_deref() != Some(id));
            if self.skipped.len() != before {
                self.refresh_notices();
            }
            return false;
        };
        let before = self.used_ids();
        if !t.cfg.actuator_device_id.is_empty()
            && t.active()
            && (observed == Some(true) || t.commanded == Some(true))
        {
            info!(thermostat = %id, "Thermostat {id} was removed; turning its switch {} off", t.cfg.actuator_device_id);
            self.fx.push(Effect::Command {
                actuator: t.cfg.actuator_device_id.clone(),
                payload: t
                    .cfg
                    .actuator_off_cmd
                    .clone()
                    .unwrap_or(json!({"on": false})),
            });
        }
        let device_id = t.device_id.clone();
        self.therms.remove(id);
        self.file_entries.remove(id);
        self.fx.push(Effect::Alerts {
            device_id: device_id.clone(),
            alerts: vec![],
        });
        self.fx.push(Effect::Unregister(device_id));
        self.resubscribe(&before);
        self.refresh_notices();
        true
    }

    /// `recalculate_all`: every thermostat again; with `force`, every switch
    /// is sent what it should be.
    pub fn recalculate_all(&mut self, force: bool, now: DateTime<Utc>) {
        if force {
            for t in self.therms.values_mut() {
                t.force = t.active() && !t.cfg.actuator_device_id.is_empty();
            }
        }
        self.tick(now);
    }

    // ── Saying ───────────────────────────────────────────────────────────

    /// The plugin's notices and its own alerts, the whole set.
    fn refresh_notices(&mut self) {
        let mut n = Vec::new();
        if self.therms.is_empty() && self.skipped.is_empty() {
            n.push(
                PluginNotice::warning(
                    "no_thermostats_configured",
                    "No thermostats yet, so this plugin publishes no devices.",
                )
                .with_remedy(
                    "Add one from this page: a temperature sensor in the room and the plug or \
                     switch that runs the AC, heater or fan.",
                ),
            );
        }
        let mut alerts = Vec::new();
        for s in &self.skipped {
            let notice = PluginNotice::warning(
                s.code(),
                format!("Not running: “{}”, {}.", s.called(), s.problem),
            );
            n.push(match &s.fix {
                Some(f) => notice.with_remedy(format!(
                    "Make it {} °F ({} °C) from this page, or change it in Settings.",
                    f.fahrenheit, f.celsius
                )),
                None => notice.with_remedy("Change it in Settings; the others run as normal."),
            });
            alerts.push(
                PluginAlert::new(
                    "config_entry_skipped",
                    format!("“{}” isn't running: {}", s.called(), s.problem),
                )
                .key(s.id.clone().unwrap_or_else(|| s.index.to_string())),
            );
        }
        for (id, said) in &self.capped {
            n.push(PluginNotice::info(
                format!("config_value_capped:{id}"),
                format!("{id}: {}. The largest is used.", said.join("; ")),
            ));
        }
        for t in self.therms.values() {
            // A sensor or switch named in the settings by something that isn't
            // a device id is never heard from: said, not left to look idle.
            let bad: Vec<&str> = t
                .cfg
                .sensor_device_ids
                .iter()
                .chain(std::iter::once(&t.cfg.actuator_device_id).filter(|a| !a.is_empty()))
                .map(String::as_str)
                .filter(|id| device_id_problem(id).is_some())
                .collect();
            if !bad.is_empty() {
                n.push(
                    PluginNotice::warning(
                        format!("not_a_device_id:{}", t.cfg.id),
                        format!(
                            "“{}” names {} in its settings, which {} no device id \
                             (<plugin>.<id>, like yolink.d88b4c01000413df): it never hears \
                             from {}.",
                            t.cfg.name,
                            bad.iter()
                                .map(|b| format!("“{b}”"))
                                .collect::<Vec<_>>()
                                .join(", "),
                            if bad.len() == 1 { "is" } else { "are" },
                            if bad.len() == 1 { "it" } else { "them" },
                        ),
                    )
                    .with_remedy("Choose its sensors and switch again on this page."),
                );
            }
            if t.kind() == Kind::Ac && t.cfg.min_on_secs == 0 && t.cfg.min_off_secs == 0 {
                n.push(
                    PluginNotice::warning(
                        format!("short_cycle_unguarded:{}", t.cfg.id),
                        format!(
                            "“{}” runs an AC with no short-cycle guard: it can be switched \
                             back on seconds after it went off, which wears out a compressor.",
                            t.cfg.name
                        ),
                    )
                    .with_remedy("Set Once on 3 min and Once off 5 min under How it switches."),
                );
            }
        }
        self.fx.push(Effect::Notices(n));
        self.fx.push(Effect::PluginAlerts(alerts));
    }

    // ── Other plugins' devices it names ─────────────────────────────────

    /// What a thermostat is called where a person reads it.
    fn called(name: &str) -> String {
        if name.to_lowercase().contains("thermostat") {
            name.to_string()
        } else {
            format!("{name} thermostat")
        }
    }

    /// Every sensor and switch the running thermostats name (homeCore's
    /// `device_references`): only those in `only`, when given.
    pub fn references(&self, only: Option<&[String]>) -> Vec<Value> {
        let wanted = |id: &str| only.is_none_or(|ids| ids.iter().any(|x| x == id));
        let mut out = Vec::new();
        for (id, t) in &self.therms {
            let called = Self::called(&t.cfg.name);
            for sensor in t.cfg.sensor_device_ids.iter().filter(|x| wanted(x)) {
                out.push(json!({
                    "id": format!("{id}:sensor"),
                    "device_id": sensor,
                    "where": format!("{called}, sensor"),
                    "attribute": t.cfg.sensor_attribute,
                    "access": "read",
                }));
            }
            let switch = &t.cfg.actuator_device_id;
            if !switch.is_empty() && wanted(switch) {
                let mut place = json!({
                    "id": format!("{id}:switch"),
                    "device_id": switch,
                    "where": format!("{called}, switch"),
                });
                // Its own payloads from the settings file say nothing homeCore
                // can check.
                if t.cfg.actuator_on_cmd.is_none() && t.cfg.actuator_off_cmd.is_none() {
                    place["attribute"] = json!("on");
                    place["access"] = json!("set");
                }
                out.push(place);
            }
        }
        out
    }

    /// The thermostats in the settings file that are not running.
    pub fn skipped(&self) -> &[SkippedEntry] {
        &self.skipped
    }

    /// Why `to` can't be thermostat `id`'s sensor, from the device as
    /// homeCore describes it.
    fn sensor_problem(&self, id: &str, to: &str, to_device: &Value) -> Option<String> {
        let t = self.therms.get(id)?;
        let name = to_device["name"].as_str().unwrap_or(to);
        if let Some(p) = device_id_problem(to) {
            return Some(p);
        }
        if self.is_ours(to) {
            return Some("a thermostat isn't a sensor".into());
        }
        if t.cfg.actuator_device_id == to {
            return Some(format!("{name} is this thermostat's switch"));
        }
        let attr = &t.cfg.sensor_attribute;
        let reports = to_device["attributes"][attr].is_number();
        let declares = matches!(
            to_device["schema"]["attributes"][attr]["kind"].as_str(),
            Some("integer" | "float")
        );
        (!reports && !declares).then(|| {
            format!("{name} does not report `{attr}` as a number, which this thermostat reads")
        })
    }

    /// Why `to` can't be thermostat `id`'s switch.
    fn switch_problem(&self, id: &str, to: &str, to_device: &Value) -> Option<String> {
        let t = self.therms.get(id)?;
        let name = to_device["name"].as_str().unwrap_or(to);
        if let Some(p) = device_id_problem(to) {
            return Some(p);
        }
        if t.cfg.actuator_on_cmd.is_some() || t.cfg.actuator_off_cmd.is_some() {
            return Some(
                "this thermostat sends its own on and off payloads from the settings file, \
                 which may not suit another device: change the switch in the settings file"
                    .into(),
            );
        }
        if self.is_ours(to) {
            return Some("a thermostat can't switch a thermostat".into());
        }
        if t.cfg.sensor_device_ids.iter().any(|x| x == to) {
            return Some(format!("{name} is one of this thermostat's sensors"));
        }
        let declared = &to_device["schema"]["attributes"];
        if to_device["attributes"].get("locked").is_some() || declared.get("locked").is_some() {
            return Some(format!("{name} is a lock, not a plug or switch"));
        }
        let on = &declared["on"];
        let reports = to_device["attributes"]["on"].is_boolean();
        let declares = on["kind"].as_str() == Some("bool");
        if !reports && !declares {
            return Some(format!(
                "{name} does not report `on` as on or off, so it is not a plug or switch"
            ));
        }
        if on.is_object() && on["writable"] == json!(false) {
            return Some(format!(
                "{name} reports `on` but does not take it as a command"
            ));
        }
        None
    }

    /// Use `to` wherever a running thermostat names `from` (homeCore's
    /// `replace_device_reference`), or with `dry_run` say what that would do.
    /// One answer per place; a place `to` does not suit is refused with why
    /// and stays as it is.
    ///
    /// A switch is moved as `set_actuator` moves it: the old one is turned
    /// off first when this thermostat has it on. The change is kept as the
    /// thermostat's own page keeps one, in homeCore's learned state.
    ///
    /// `from_exists` is false when homeCore no longer has the old device: a
    /// switch that is gone, or offline, cannot be turned off, and the place's
    /// `note` says so instead of reading as a clean move.
    pub fn replace_reference(
        &mut self,
        from: &str,
        from_exists: bool,
        to: &str,
        to_device: &Value,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Vec<Value> {
        let before = self.used_ids();
        let mut places = Vec::new();
        let mut touched = Vec::new();
        let done = if dry_run { "would_change" } else { "changed" };
        let ids: Vec<String> = self.therms.keys().cloned().collect();
        for id in ids {
            let (called, attr, is_sensor, is_switch, plain) = {
                let t = &self.therms[&id];
                (
                    Self::called(&t.cfg.name),
                    t.cfg.sensor_attribute.clone(),
                    t.cfg.sensor_device_ids.iter().any(|x| x == from),
                    t.cfg.actuator_device_id == from,
                    t.cfg.actuator_on_cmd.is_none() && t.cfg.actuator_off_cmd.is_none(),
                )
            };
            if is_sensor {
                let mut place = json!({
                    "id": format!("{id}:sensor"),
                    "where": format!("{called}, sensor"),
                    "attribute": attr,
                    "access": "read",
                });
                match self.sensor_problem(&id, to, to_device) {
                    Some(reason) => {
                        place["result"] = json!("refused");
                        place["reason"] = json!(reason);
                    }
                    None => {
                        place["result"] = json!(done);
                        if !dry_run {
                            let t = self.therms.get_mut(&id).expect("listed above");
                            let mut sensors = Vec::new();
                            for x in &t.cfg.sensor_device_ids {
                                let x = if x == from { to } else { x.as_str() };
                                if !sensors.iter().any(|y: &String| y == x) {
                                    sensors.push(x.to_string());
                                }
                            }
                            t.cfg.sensor_device_ids = sensors;
                            t.grace_until = Some(now + Duration::seconds(FIRST_READING_SECS));
                            info!(thermostat = %id, from, to, "Thermostat {id} now reads sensor {to} in place of {from}, as homeCore asked when the device was replaced");
                            touched.push(id.clone());
                        }
                    }
                }
                places.push(place);
            }
            if is_switch {
                let mut place = json!({
                    "id": format!("{id}:switch"),
                    "where": format!("{called}, switch"),
                });
                if plain {
                    place["attribute"] = json!("on");
                    place["access"] = json!("set");
                }
                match self.switch_problem(&id, to, to_device) {
                    Some(reason) => {
                        place["result"] = json!("refused");
                        place["reason"] = json!(reason);
                    }
                    None => {
                        place["result"] = json!(done);
                        // The old switch is turned off first when this
                        // thermostat has it on. Said when that can't work.
                        let t = &self.therms[&id];
                        let on = t.active()
                            && (self.observed(&id) == Some(true) || t.commanded == Some(true));
                        let offline = self.seen.get(from).and_then(|s| s.online) == Some(false);
                        let unreachable = if !from_exists {
                            Some("is no longer in homeCore")
                        } else if offline {
                            Some("is offline")
                        } else {
                            None
                        };
                        if let (true, Some(why)) = (on, unreachable) {
                            place["note"] = json!(format!(
                                "The old switch {from} was on and {why}, so it {} be turned off. \
                                 Check that it is off.",
                                if dry_run { "can't" } else { "could not" }
                            ));
                            if !dry_run {
                                warn!(thermostat = %id, from, to, "Thermostat {id} had its old switch {from} on, and {from} {why}: the off command sent before moving to {to} cannot reach it. Check by hand that {from} is off; the thermostat no longer watches it");
                            }
                        }
                        if !dry_run {
                            // What homeCore knows of the new switch, until it
                            // says so itself.
                            let seen = self.seen.entry(to.to_string()).or_default();
                            seen.has_on = true;
                            if seen.on.is_none() {
                                seen.on = to_device["attributes"]["on"].as_bool();
                            }
                            info!(thermostat = %id, from, to, "Thermostat {id} now switches {to} in place of {from}, as homeCore asked when the device was replaced");
                            self.switch_to(&id, to.to_string(), now);
                            touched.push(id.clone());
                        }
                    }
                }
                places.push(place);
            }
        }
        for place in places.iter().filter(|p| p["result"] == json!("refused")) {
            warn!(
                from, to,
                place = %place["where"].as_str().unwrap_or_default(),
                "Not using {to} in place of {from} for {}: {}. It keeps {from}; choose another device for it on the thermostat's page",
                place["where"].as_str().unwrap_or_default(),
                place["reason"].as_str().unwrap_or_default()
            );
        }
        if !touched.is_empty() {
            self.candidates.remove(from);
            self.keep_runtime_changes();
            self.resubscribe(&before);
            touched.dedup();
            for id in touched {
                self.evaluate(&id, now);
            }
        }
        places
    }

    /// What the page reads: the skipped entries, and each thermostat's settings.
    pub fn status(&self) -> Value {
        json!({
            "skipped": self.skipped,
            "thermostats": self.therms.values().map(|t| json!({
                "id": t.cfg.id,
                "device_id": t.device_id.clone(),
                "name": t.cfg.name,
                "kind": t.kind().as_str(),
                "custom_payloads": t.cfg.actuator_on_cmd.is_some() || t.cfg.actuator_off_cmd.is_some(),
            })).collect::<Vec<_>>(),
            "started": self.started,
        })
    }

    #[cfg(test)]
    fn t(&self, id: &str) -> &Thermo {
        &self.therms[id]
    }
}

/// What `apply_command` did.
enum Outcome {
    Done {
        changed: bool,
    },
    /// Answered once the chosen switch shows itself.
    Later,
}

impl Outcome {
    fn changed(&self) -> bool {
        matches!(self, Outcome::Done { changed: true })
    }
}

/// What a thermostat publishes. `schema.rs` declares exactly these.
fn state_payload(
    t: &Thermo,
    readings: &HashMap<SensorKey, Reading>,
    seen: &HashMap<String, Seen>,
    now: DateTime<Utc>,
) -> Value {
    let sw = seen.get(&t.cfg.actuator_device_id);
    let observed = sw.and_then(|s| s.on);
    let active = t.active();
    let timeout = t.cfg.sensor_timeout_secs() as i64;
    let sensor_readings: serde_json::Map<String, Value> = t
        .cfg
        .sensor_device_ids
        .iter()
        .map(|s| {
            let r = readings
                .get(&rkey(s, &t.cfg.sensor_attribute))
                .cloned()
                .unwrap_or_default();
            let online = seen.get(s).and_then(|x| x.online) != Some(false);
            let current = online
                && r.value.is_some()
                && r.at.is_some_and(|at| (now - at).num_seconds() <= timeout);
            (
                s.clone(),
                json!({
                    "temperature": r.value,
                    "at": iso(r.shown_at),
                    "stale": !current,
                    "online": online,
                }),
            )
        })
        .collect();
    let hvac_action = if !active {
        "off"
    } else if observed == Some(true) {
        running_word(&t.cfg.mode)
    } else {
        "idle"
    };
    let reason = if !active && t.not_responding {
        // Set to Off, and its switch hasn't confirmed the OFF.
        "actuator_not_responding"
    } else if !active {
        "off"
    } else if t.cfg.actuator_device_id.is_empty() {
        "no_switch"
    } else if t.stale {
        "sensors_stale"
    } else if t.override_until.is_some() {
        "override"
    } else if t.max_run_tripped || t.override_cut.is_some() {
        "max_run_exceeded"
    } else if t.not_responding {
        "actuator_not_responding"
    } else if let Some(p) = t.pending {
        p
    } else if t.calling {
        running_word(&t.cfg.mode)
    } else {
        "idle_in_band"
    };
    json!({
        "kind": t.kind().as_str(),
        "temperature": t.temperature.map(|v| (v * 10.0).round() / 10.0),
        "setpoint": t.cfg.setpoint,
        "hvac_mode": t.cfg.mode,
        "hvac_action": hvac_action,
        "reason": reason,
        "hold_setpoint": t.hold.map(|h| h.setpoint),
        "hold_until": iso(t.hold.map(|h| h.until)),
        "override_until": iso(t.override_until),
        "sensors_stale": t.stale,
        "sensor_readings": sensor_readings,
        "actuator_state": observed.or(t.commanded).unwrap_or(false),
        "actuator_confirmed": t.commanded.is_none() || t.confirmed,
        "actuator_online": sw.and_then(|s| s.online).unwrap_or(true),
        "actuator_last_change": iso(t.last_change),
        "on_since": iso(t.on_since),
        "pending_call": t.pending.map(|_| running_word(&t.cfg.mode)),
        "lockout_until": iso(t.lockout_until),
        "last_command_error": t.last_command_error,
        "today_from": iso(t.day_start),
        "run_secs_today": t.run_secs_today,
        "cycles_today": t.cycles_today,
        "longest_run_secs_today": t.longest_run_secs_today,
        "settled": true,

        "hysteresis": t.cfg.hysteresis,
        "aggregation": t.cfg.aggregation,
        "sensor_ids": t.cfg.sensor_device_ids,
        "sensor_attribute": t.cfg.sensor_attribute,
        "actuator_device_id": t.cfg.actuator_device_id,
        "min_on_secs": t.cfg.min_on_secs,
        "min_off_secs": t.cfg.min_off_secs,
        "max_run_secs": t.cfg.max_run_secs(),
        "sensor_timeout_secs": t.cfg.sensor_timeout_secs(),
        "on_stale": if t.cfg.off_when_stale() { "off" } else { "hold" },
        "override_secs": t.cfg.override_secs(),
    })
}

/// A thermostat's alerts now. The words leave the device names to the app:
/// the plugin only knows ids.
fn alerts_of(t: &Thermo, sw: &Seen) -> Vec<PluginAlert> {
    let mut a = Vec::new();
    if t.stale {
        a.push(PluginAlert::new(
            "sensors_stale",
            if t.cfg.off_when_stale() {
                "No current temperature reading, so its switch was turned off"
            } else {
                "No current temperature reading; its switch is left as it is"
            },
        ));
    }
    let again = || AlertAction {
        label: "Send it again".into(),
        id: "resync".into(),
        target: AlertActionTarget::Device,
        params: Value::Null,
        confirm: false,
    };
    // Told to turn off and it still says it is on: the one that matters
    // most, so its own kind — at error, and a person can send it to their
    // phone without the routine "not answering" coming too.
    let stuck_on = t.not_responding && t.commanded == Some(false) && sw.on == Some(true);
    if stuck_on {
        let reason = if sw.online == Some(false) {
            "Its switch was last heard on and is offline, so it can't be told to turn off; \
             it is asked again the moment it is back"
                .to_string()
        } else {
            format!(
                "Its switch still says it is on after being told to turn off (asked {} time{}); \
                 it keeps being asked",
                t.attempts,
                if t.attempts == 1 { "" } else { "s" }
            )
        };
        a.push(
            PluginAlert::new("off_not_confirmed", reason)
                .severity(AlertSeverity::Error)
                .action(again()),
        );
    } else if t.not_responding {
        let reason = if sw.online == Some(false) {
            "Its switch is offline and can't be told anything".to_string()
        } else {
            format!(
                "Its switch hasn't confirmed turning {} (asked {} time{})",
                if t.commanded == Some(true) {
                    "on"
                } else {
                    "off"
                },
                t.attempts,
                if t.attempts == 1 { "" } else { "s" }
            )
        };
        a.push(PluginAlert::new("actuator_not_responding", reason).action(again()));
    }
    if t.max_run_tripped || t.override_cut.is_some() {
        let secs = t.cfg.max_run_secs();
        let reason = match t.override_cut {
            Some(cut) => format!(
                "Switched on by hand and ran {} without a break, so the override was ended \
                 and it was turned off at {}",
                words_secs(secs),
                clock(cut)
            ),
            None => format!(
                "Ran {} without a break, so it was turned off{}",
                words_secs(secs),
                t.tripped_at
                    .map(|x| format!(" at {}", clock(x)))
                    .unwrap_or_default()
            ),
        };
        a.push(
            PluginAlert::new("max_run_exceeded", reason).action(AlertAction {
                label: "Start it again".into(),
                id: "resume".into(),
                target: AlertActionTarget::Device,
                params: Value::Null,
                confirm: true,
            }),
        );
    }
    if let (Some(until), true) = (t.override_until, t.active()) {
        a.push(
            PluginAlert::new(
                "manual_override",
                format!(
                    "Switched by hand{}, left alone until {}",
                    t.override_at
                        .map(|x| format!(" at {}", clock(x)))
                        .unwrap_or_default(),
                    clock(until)
                ),
            )
            .action(AlertAction {
                label: "Take over now".into(),
                id: "resume".into(),
                target: AlertActionTarget::Device,
                params: Value::Null,
                confirm: false,
            }),
        );
    }
    a
}

/// "4 h", "90 min".
pub fn words_secs(s: u64) -> String {
    if s >= 3600 && s.is_multiple_of(3600) {
        format!("{} h", s / 3600)
    } else if s >= 60 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

#[cfg(test)]
pub fn sample_state_payload() -> Value {
    let cfg: ThermostatEntry = serde_json::from_value(json!({
        "id": "t1", "name": "Test", "sensor_device_ids": ["sensor_a"], "setpoint": 21.0,
    }))
    .expect("minimal thermostat entry deserialises");
    state_payload(
        &Thermo::new(cfg, "thermostat.t1".into()),
        &HashMap::new(),
        &HashMap::new(),
        Utc::now(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const T0: &str = "2026-10-21T14:00:00Z";

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(T0)
            .unwrap()
            .with_timezone(&Utc)
            + Duration::seconds(secs)
    }

    /// The house's two ACs, as a stand-in: the MBR AC with no guards (as the
    /// house has it), the office with 5 min each way, and a garage heater.
    fn house() -> Controller {
        Controller::new(
            Config::parse(
                r#"
[[thermostat]]
id = "mbr"
name = "Master Bedroom AC Thermostat"
sensor_device_ids = ["yolink.mbr_temp"]
setpoint = 20.0
hysteresis = 1.0
mode = "cool"
actuator_device_id = "zwave.mbr_ac"

[[thermostat]]
id = "office"
name = "Office AC Thermostat"
sensor_device_ids = ["yolink.office_temp"]
setpoint = 20.0
hysteresis = 1.0
mode = "cool"
actuator_device_id = "zwave.office_ac"
min_on_secs = 300
min_off_secs = 300

[[thermostat]]
id = "garage"
name = "Garage Heater Thermostat"
kind = "heater"
sensor_device_ids = ["yolink.garage_temp"]
setpoint = 7.0
mode = "heat"
actuator_device_id = "heater"

[[thermostat]]
id = "den"
name = "Den"
sensor_device_ids = ["yolink.den_temp"]
setpoint = 20.0
mode = "off"
actuator_device_id = "zwave.den_ac"
"#,
            )
            .unwrap(),
        )
    }

    fn cmds(fx: &[Effect]) -> Vec<(String, bool)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Command { actuator, payload } => {
                    Some((actuator.clone(), payload["on"].as_bool().unwrap()))
                }
                _ => None,
            })
            .collect()
    }

    /// What was sent to one switch.
    fn sent(fx: &[Effect], to: &str) -> Vec<bool> {
        cmds(fx)
            .into_iter()
            .filter(|(a, _)| a == to)
            .map(|(_, on)| on)
            .collect()
    }

    fn last_state(fx: &[Effect], device: &str) -> Option<Value> {
        fx.iter().rev().find_map(|e| match e {
            Effect::PublishState { device_id, state } if device_id == device => Some(state.clone()),
            _ => None,
        })
    }

    fn alert_topics(fx: &[Effect], device: &str) -> Option<Vec<String>> {
        fx.iter().rev().find_map(|e| match e {
            Effect::Alerts { device_id, alerts } if device_id == device => {
                Some(alerts.iter().map(|a| a.topic.clone()).collect())
            }
            _ => None,
        })
    }

    fn results(fx: &[Effect]) -> Vec<(String, Option<String>)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::CommandResult {
                    operation, error, ..
                } => Some((operation.clone(), error.clone())),
                _ => None,
            })
            .collect()
    }

    fn temp(c: &mut Controller, id: &str, v: f64, s: i64) {
        c.on_state(id, &json!({ "temperature": v }), at(s));
    }
    fn switch(c: &mut Controller, id: &str, on: bool, s: i64) {
        c.on_state(id, &json!({ "on": on }), at(s));
    }

    /// Started with every switch off and every room at `room`.
    fn started(room: f64) -> Controller {
        let mut c = house();
        for (s, a) in [
            ("yolink.mbr_temp", "zwave.mbr_ac"),
            ("yolink.office_temp", "zwave.office_ac"),
            ("yolink.garage_temp", "heater"),
            ("yolink.den_temp", "zwave.den_ac"),
        ] {
            temp(
                &mut c,
                s,
                if s == "yolink.garage_temp" { 3.0 } else { room },
                0,
            );
            switch(&mut c, a, false, 0);
        }
        c.start(at(0));
        c
    }

    /// H2: before start nothing is sent, whatever arrives; at start one pass,
    /// and an Off thermostat's switch is never touched — even if it is on.
    #[test]
    fn nothing_is_sent_before_start_and_off_is_never_switched_at_boot() {
        let mut c = house();
        temp(&mut c, "yolink.mbr_temp", 25.0, 0);
        switch(&mut c, "zwave.mbr_ac", false, 0);
        switch(&mut c, "zwave.den_ac", true, 0);
        temp(&mut c, "yolink.den_temp", 30.0, 0);
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "set_setpoint", "value": 21.0}),
            at(0),
        );
        let fx = c.take_effects();
        assert!(cmds(&fx).is_empty(), "{fx:?}");
        assert!(last_state(&fx, "thermostat.mbr").is_none());

        c.start(at(1));
        let fx = c.take_effects();
        let sent = cmds(&fx);
        assert!(sent.contains(&("zwave.mbr_ac".into(), true)), "{sent:?}");
        assert!(!sent.iter().any(|(a, _)| a == "zwave.den_ac"), "{sent:?}");
        // Registered before anything is published for it.
        let reg = fx
            .iter()
            .position(|e| matches!(e, Effect::Register(t) if t.id == "mbr"))
            .unwrap();
        let pubd = fx
            .iter()
            .position(|e| matches!(e, Effect::PublishState { device_id, .. } if device_id == "thermostat.mbr"))
            .unwrap();
        assert!(reg < pubd);
    }

    /// H2: settling sends the state even when it seems so already — the
    /// cached switch state may be wrong after a restart.
    #[test]
    fn the_settling_pass_resends_what_it_should_be() {
        let c = started(19.0);
        let mut c = c;
        let fx = c.take_effects();
        let sent = cmds(&fx);
        assert!(sent.contains(&("zwave.mbr_ac".into(), false)), "{sent:?}");
        assert!(
            sent.contains(&("zwave.office_ac".into(), false)),
            "{sent:?}"
        );
    }

    /// H1: the reading ages out; with none current the switch is turned off,
    /// `sensors_stale` is true and the alert is up — and a fresh reading
    /// brings it back.
    #[test]
    fn a_quiet_sensor_turns_the_switch_off_and_says_so() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        c.take_effects();
        c.tick(at(7000));
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
        c.tick(at(7210));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [false]);
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["sensors_stale"], json!(true));
        assert_eq!(s["reason"], json!("sensors_stale"));
        assert_eq!(
            s["sensor_readings"]["yolink.mbr_temp"]["stale"],
            json!(true)
        );
        assert_eq!(s["temperature"], Value::Null);
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            ["sensors_stale"]
        );
        switch(&mut c, "zwave.mbr_ac", false, 7215);
        temp(&mut c, "yolink.mbr_temp", 25.0, 7300);
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [true]);
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            Vec::<String>::new()
        );
    }

    /// H1: offline, null and impossible readings don't count.
    #[test]
    fn offline_null_and_impossible_readings_do_not_count() {
        let mut c = started(25.0);
        c.take_effects();
        c.on_availability("yolink.mbr_temp", false, at(10));
        let s = last_state(&c.take_effects(), "thermostat.mbr").unwrap();
        assert_eq!(s["sensors_stale"], json!(true));
        assert_eq!(
            s["sensor_readings"]["yolink.mbr_temp"]["online"],
            json!(false)
        );
        c.on_availability("yolink.mbr_temp", true, at(20));
        assert_eq!(
            last_state(&c.take_effects(), "thermostat.mbr").unwrap()["sensors_stale"],
            json!(false)
        );
        c.on_state("yolink.mbr_temp", &json!({"temperature": null}), at(30));
        assert_eq!(
            last_state(&c.take_effects(), "thermostat.mbr").unwrap()["sensors_stale"],
            json!(true)
        );
        temp(&mut c, "yolink.mbr_temp", 85.0, 40);
        assert!(last_state(&c.take_effects(), "thermostat.mbr").is_none());
        assert!(c.t("mbr").stale);
    }

    /// A sensor whose schema says °F has its reading taken as °C: 77 °F is a
    /// warm 25 °C room the AC cools, not a broken sensor.
    #[test]
    fn a_sensor_declared_in_fahrenheit_is_read_in_celsius() {
        let mut c = started(19.0);
        c.take_effects();
        c.on_schema(
            "yolink.mbr_temp",
            &json!({"attributes": {"temperature": {"kind": "float", "unit": "°F"}}}),
        );
        temp(&mut c, "yolink.mbr_temp", 77.0, 10);
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [true]);
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["temperature"], json!(25.0));

        // Back to °C: the same number is read as it is, and is impossible.
        c.on_schema(
            "yolink.mbr_temp",
            &json!({"attributes": {"temperature": {"kind": "float", "unit": "°C"}}}),
        );
        temp(&mut c, "yolink.mbr_temp", 77.0, 20);
        assert!(last_state(&c.take_effects(), "thermostat.mbr").is_none());
    }

    /// H1: `on_stale = "hold"` keeps the switch as it is, still said.
    #[test]
    fn on_stale_hold_leaves_the_switch() {
        let mut c = Controller::new(
            Config::parse(
                "[[thermostat]]\nid=\"a\"\nname=\"A\"\nsensor_device_ids=[\"s\"]\nsetpoint=20.0\nmode=\"cool\"\nactuator_device_id=\"p\"\non_stale=\"hold\"\n",
            )
            .unwrap(),
        );
        temp(&mut c, "s", 25.0, 0);
        switch(&mut c, "p", true, 0);
        c.start(at(0));
        c.take_effects();
        c.tick(at(8000));
        let fx = c.take_effects();
        assert!(cmds(&fx).is_empty());
        assert_eq!(
            last_state(&fx, "thermostat.a").unwrap()["reason"],
            json!("sensors_stale")
        );
    }

    /// A reading's age survives a restart: our own retained state says when
    /// the value it still has was heard.
    #[test]
    fn a_reading_keeps_its_age_across_a_restart() {
        let mut c = house();
        c.on_state(
            "thermostat.mbr",
            &json!({"sensor_readings": {"yolink.mbr_temp": {"temperature": 25.0, "at": "2026-10-21T10:00:00Z"}}}),
            at(0),
        );
        temp(&mut c, "yolink.mbr_temp", 25.0, 0);
        switch(&mut c, "zwave.mbr_ac", true, 0);
        c.start(at(0));
        let fx = c.take_effects();
        assert_eq!(
            last_state(&fx, "thermostat.mbr").unwrap()["sensors_stale"],
            json!(true)
        );
        assert!(cmds(&fx).contains(&("zwave.mbr_ac".to_string(), false)));
    }

    /// H3: a switch that never says it went on is "not responding" after
    /// 30 s, asked again with backoff, and confirmed by its echo.
    #[test]
    fn an_unconfirmed_command_is_retried_and_alerted() {
        let mut c = started(19.0);
        switch(&mut c, "zwave.mbr_ac", false, 1);
        c.take_effects();
        temp(&mut c, "yolink.mbr_temp", 25.0, 10);
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [true]);
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["actuator_confirmed"], json!(false));
        assert_eq!(
            s["hvac_action"],
            json!("idle"),
            "not cooling until it says so"
        );
        c.tick(at(30));
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
        c.tick(at(41));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [true]);
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            ["actuator_not_responding"]
        );
        assert_eq!(
            last_state(&fx, "thermostat.mbr").unwrap()["reason"],
            json!("actuator_not_responding")
        );
        // Next try 60 s later, not 30.
        c.tick(at(80));
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
        c.tick(at(102));
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac").len(), 1);
        switch(&mut c, "zwave.mbr_ac", true, 105);
        let fx = c.take_effects();
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["actuator_confirmed"], json!(true));
        assert_eq!(s["hvac_action"], json!("cooling"));
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            Vec::<String>::new()
        );
        assert!(
            c.t("mbr").override_until.is_none(),
            "an echo is not a hand flip"
        );
    }

    /// homeCore's own devices are on MQTT like a plugin's: a helper switch
    /// (`core.switch_*`) as the actuator and a helper number (`core.number_*`)
    /// as the sensor work as any plugin's would. Their state is core's whole
    /// retained state on `homecore/devices/core/<local id>/state`; the
    /// switch's echo confirms the command, so nothing is retried or alerted.
    #[test]
    fn homecores_own_switch_and_sensor_drive_a_thermostat() {
        let mut c = Controller::new(
            Config::parse(
                r#"
[[thermostat]]
id = "porch"
name = "Porch Heater"
kind = "heater"
sensor_device_ids = ["core.number_porch_temp"]
sensor_attribute = "value"
setpoint = 7.0
mode = "heat"
actuator_device_id = "core.switch_porch_heat"
"#,
            )
            .unwrap(),
        );
        for id in ["core.number_porch_temp", "core.switch_porch_heat"] {
            assert_eq!(
                hc_types::device_id::device_topic(id, "state").unwrap(),
                format!(
                    "homecore/devices/core/{}/state",
                    id.trim_start_matches("core.")
                ),
                "followed on core's branch"
            );
            c.on_availability(id, true, at(0));
        }
        // As core publishes them: the whole state, retained.
        c.on_state_retained(
            "core.number_porch_temp",
            &json!({"value": 3.0, "min": -20.0, "max": 40.0, "step": 0.5}),
            true,
            at(0),
        );
        c.on_state_retained("core.switch_porch_heat", &json!({"on": false}), true, at(0));
        c.start(at(0));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "core.switch_porch_heat"), [true], "{fx:?}");

        // Core carries the command out and publishes the switch's new state.
        c.on_state("core.switch_porch_heat", &json!({"on": true}), at(1));
        let fx = c.take_effects();
        let s = last_state(&fx, "thermostat.porch").unwrap();
        assert_eq!(s["actuator_confirmed"], json!(true));
        assert_eq!(s["hvac_action"], json!("heating"));
        c.tick(at(60));
        let fx = c.take_effects();
        assert!(sent(&fx, "core.switch_porch_heat").is_empty(), "{fx:?}");
        assert!(
            c.t("porch").override_until.is_none(),
            "an echo, not a hand flip"
        );

        // Warm enough: off, and confirmed the same way.
        c.on_state("core.number_porch_temp", &json!({"value": 9.0}), at(120));
        assert_eq!(sent(&c.take_effects(), "core.switch_porch_heat"), [false]);
        c.on_state("core.switch_porch_heat", &json!({"on": false}), at(121));
        let s = last_state(&c.take_effects(), "thermostat.porch").unwrap();
        assert_eq!(s["actuator_confirmed"], json!(true));
        assert_eq!(s["hvac_action"], json!("idle"));
    }

    /// H3: a switch that goes offline is said at once, and asked again the
    /// moment it is back.
    #[test]
    fn an_offline_switch_is_said_and_asked_again_when_back() {
        let mut c = started(19.0);
        switch(&mut c, "zwave.mbr_ac", false, 1);
        c.on_availability("zwave.mbr_ac", false, at(5));
        let fx = c.take_effects();
        assert_eq!(
            last_state(&fx, "thermostat.mbr").unwrap()["actuator_online"],
            json!(false)
        );
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            ["actuator_not_responding"]
        );
        temp(&mut c, "yolink.mbr_temp", 25.0, 10);
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac").len(), 1);
        c.tick(at(100));
        assert!(
            sent(&c.take_effects(), "zwave.mbr_ac").is_empty(),
            "not sent into the void"
        );
        c.on_availability("zwave.mbr_ac", true, at(110));
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac"), [true]);
    }

    /// M1: a hand flip is an override — left alone, said, and over when the
    /// time is up or a person changes the target.
    #[test]
    fn a_hand_flip_is_left_alone_until_the_override_ends() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        c.take_effects();
        switch(&mut c, "zwave.mbr_ac", false, 100);
        let fx = c.take_effects();
        assert!(sent(&fx, "zwave.mbr_ac").is_empty());
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["reason"], json!("override"));
        assert_eq!(s["override_until"], json!("2026-10-21T15:01:40Z"));
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            ["manual_override"]
        );
        c.tick(at(3000));
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
        c.tick(at(3700));
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac"), [true]);

        // …or a person changing the target ends it now.
        switch(&mut c, "zwave.mbr_ac", true, 3705);
        switch(&mut c, "zwave.mbr_ac", false, 3800);
        c.take_effects();
        c.on_command("thermostat.mbr", &json!({"setpoint": 19.5}), at(3810));
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac"), [true]);
    }

    /// M1: Off sends one OFF and then leaves the switch to the household.
    #[test]
    fn off_sends_one_off_then_hands_off() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        c.take_effects();
        c.on_command("thermostat.mbr", &json!({"hvac_mode": "off"}), at(10));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [false]);
        assert_eq!(results(&fx), vec![("hvac_mode".to_string(), None)]);
        switch(&mut c, "zwave.mbr_ac", false, 11);
        switch(&mut c, "zwave.mbr_ac", true, 200);
        c.tick(at(400));
        let fx = c.take_effects();
        assert!(sent(&fx, "zwave.mbr_ac").is_empty());
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["hvac_action"], json!("off"));
        assert_eq!(
            s["override_until"],
            Value::Null,
            "Off: a hand flip is no override"
        );
    }

    /// A command for a thermostat that isn't here (removed, say) is answered
    /// with an error, not left unanswered.
    #[test]
    fn a_command_for_a_missing_thermostat_is_answered() {
        let mut c = started(25.0);
        c.take_effects();
        c.on_command("thermostat.gone", &json!({"setpoint": 21.0}), at(5));
        let r = results(&c.take_effects());
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].0, "setpoint");
        assert!(r[0].1.as_ref().unwrap().contains("no thermostat"));
    }

    /// State or alerts that didn't reach the broker go again on the next pass.
    #[test]
    fn what_failed_to_publish_is_sent_again() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", false, 1);
        c.on_availability("zwave.mbr_ac", false, at(2));
        c.take_effects();
        c.tick(at(5));
        let fx = c.take_effects();
        assert!(last_state(&fx, "thermostat.mbr").is_none(), "nothing new");
        assert!(alert_topics(&fx, "thermostat.mbr").is_none());
        c.unsent("thermostat.mbr", true);
        c.unsent("thermostat.mbr", false);
        c.tick(at(15));
        let fx = c.take_effects();
        assert!(last_state(&fx, "thermostat.mbr").is_some());
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            ["actuator_not_responding"]
        );
    }

    /// Off's OFF that the switch never obeys is asked again, with backoff,
    /// for as long as the switch says it is on — never given up — and the
    /// "won't turn off" alert (error) stays up until it confirms.
    #[test]
    fn an_off_the_switch_ignores_is_asked_for_until_it_obeys() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        c.take_effects();
        c.on_command("thermostat.mbr", &json!({"hvac_mode": "off"}), at(10));
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac"), [false]);
        let mut asked = 1;
        let mut last = None;
        for s in (20..=4 * 3600).step_by(10) {
            c.tick(at(s));
            let fx = c.take_effects();
            asked += sent(&fx, "zwave.mbr_ac").len();
            if let Some(a) = fx.iter().rev().find_map(|e| match e {
                Effect::Alerts { device_id, alerts } if device_id == "thermostat.mbr" => {
                    Some(alerts.clone())
                }
                _ => None,
            }) {
                last = Some(a);
            }
        }
        // 30, 60, 120 … then every 10 min: well past three tries.
        assert!(asked > 20, "asked {asked} times");
        let alerts = last.unwrap();
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].topic, "off_not_confirmed");
        assert_eq!(alerts[0].severity, Some(AlertSeverity::Error));
        let s = c.t("mbr").published.clone().unwrap();
        assert_eq!(s["reason"], json!("actuator_not_responding"));
        assert_eq!(s["hvac_action"], json!("off"));

        // "Send it again" sends now.
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "resync"}),
            at(4 * 3600 + 1),
        );
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac"), [false]);

        // It obeys: the alert clears, and it is the household's again.
        switch(&mut c, "zwave.mbr_ac", false, 4 * 3600 + 5);
        let fx = c.take_effects();
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            last_state(&fx, "thermostat.mbr").unwrap()["reason"],
            json!("off")
        );
        switch(&mut c, "zwave.mbr_ac", true, 4 * 3600 + 100);
        c.tick(at(5 * 3600));
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
    }

    /// M2 + guards: a lockout delays; a forced re-sync is not lost behind it.
    #[test]
    fn the_short_cycle_guard_waits_and_a_resync_survives_it() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.office_ac", true, 1);
        c.take_effects();
        temp(&mut c, "yolink.office_temp", 18.0, 60);
        let fx = c.take_effects();
        assert!(sent(&fx, "zwave.office_ac").is_empty());
        let s = last_state(&fx, "thermostat.office").unwrap();
        assert_eq!(s["reason"], json!("waiting_min_on"));
        assert_eq!(s["lockout_until"], json!("2026-10-21T14:05:00Z"));
        c.on_command("thermostat.office", &json!({"action": "resync"}), at(70));
        assert!(sent(&c.take_effects(), "zwave.office_ac").is_empty());
        c.tick(at(301));
        assert_eq!(sent(&c.take_effects(), "zwave.office_ac"), [false]);
        // start_now skips the guard once.
        switch(&mut c, "zwave.office_ac", false, 302);
        temp(&mut c, "yolink.office_temp", 25.0, 310);
        assert_eq!(
            last_state(&c.take_effects(), "thermostat.office").unwrap()["reason"],
            json!("waiting_min_off")
        );
        c.on_command(
            "thermostat.office",
            &json!({"action": "start_now"}),
            at(320),
        );
        assert_eq!(sent(&c.take_effects(), "zwave.office_ac"), [true]);
    }

    /// H5: removing a thermostat turns its running switch off first; one that
    /// is Off is left alone.
    #[test]
    fn removing_turns_its_switch_off_first() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        switch(&mut c, "zwave.den_ac", true, 1);
        c.take_effects();
        assert!(c.remove("mbr"));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [false]);
        assert!(fx.contains(&Effect::Unregister("thermostat.mbr".into())));
        assert!(fx.contains(&Effect::Unsubscribe("zwave.mbr_ac".into())));
        assert!(c.remove("den"));
        assert!(sent(&c.take_effects(), "zwave.den_ac").is_empty());
    }

    fn plug(id: &str, on: bool) -> Value {
        json!({
            "device_id": id, "name": "New plug", "attributes": {"on": on},
            "schema": {"attributes": {"on": {"kind": "bool", "writable": true}}},
        })
    }

    /// homeCore replaces a device: a heater that is on must not be left on
    /// by the old switch. The old one is turned off before the new one is
    /// used, the change is kept, and the old id is named nowhere after.
    #[test]
    fn replacing_a_switch_that_is_on_turns_the_old_one_off_first() {
        let mut c = started(25.0);
        // The garage is at 3 °C: its heater runs.
        switch(&mut c, "heater", true, 1);
        c.take_effects();
        assert_eq!(c.t("garage").commanded, Some(true));

        let to = plug("zigbee.plug_9", false);
        // Asking first changes nothing.
        let dry = c.replace_reference("heater", true, "zigbee.plug_9", &to, true, at(5));
        assert_eq!(dry.len(), 1);
        assert_eq!(dry[0]["result"], json!("would_change"));
        assert_eq!(dry[0]["where"], json!("Garage Heater Thermostat, switch"));
        assert_eq!(c.t("garage").cfg.actuator_device_id, "heater");
        assert!(cmds(&c.take_effects()).is_empty());

        let done = c.replace_reference("heater", true, "zigbee.plug_9", &to, false, at(6));
        assert_eq!(done[0]["result"], json!("changed"));
        let fx = c.take_effects();
        let sent = cmds(&fx);
        assert_eq!(sent[0], ("heater".to_string(), false), "{sent:?}");
        let new_on = sent
            .iter()
            .position(|x| x == &("zigbee.plug_9".to_string(), true))
            .unwrap_or_else(|| panic!("the new switch was not turned on: {sent:?}"));
        assert!(new_on > 0);
        assert!(!sent.contains(&("heater".to_string(), true)));
        assert!(fx.contains(&Effect::Subscribe("zigbee.plug_9".into())));
        assert!(fx.contains(&Effect::Unsubscribe("heater".into())));
        // Kept as the thermostat's page keeps a change.
        let kept = fx
            .iter()
            .find_map(|e| match e {
                Effect::PersistLearned(doc) => Some(doc.clone()),
                _ => None,
            })
            .expect("kept in learned state");
        assert_eq!(
            kept["thermostats"]["garage"]["entry"]["actuator_device_id"],
            json!("zigbee.plug_9")
        );
        assert_eq!(c.t("garage").cfg.actuator_device_id, "zigbee.plug_9");

        // Sent again, nothing names the old switch: nothing to do.
        assert!(c
            .replace_reference("heater", true, "zigbee.plug_9", &to, false, at(7))
            .is_empty());
        assert!(cmds(&c.take_effects()).is_empty());
        let only = ["heater".to_string()];
        assert!(c.references(Some(&only)).is_empty());
        let only = ["zigbee.plug_9".to_string()];
        let refs = c.references(Some(&only));
        assert_eq!(refs[0]["id"], json!("garage:switch"));
        assert_eq!(refs[0]["access"], json!("set"));
    }

    /// The old switch is on but offline, or gone from homeCore: it cannot be
    /// turned off, and the answer says so rather than reading as a clean move.
    #[test]
    fn an_old_switch_that_cannot_be_turned_off_is_said() {
        for (exists, offline, says) in [
            (false, false, "is no longer in homeCore"),
            (true, true, "is offline"),
        ] {
            let mut c = started(25.0);
            switch(&mut c, "heater", true, 1);
            if offline {
                c.on_availability("heater", false, at(2));
            }
            c.take_effects();
            let to = plug("zigbee.plug_9", false);
            let dry = c.replace_reference("heater", exists, "zigbee.plug_9", &to, true, at(5));
            assert!(dry[0]["note"]
                .as_str()
                .unwrap()
                .contains("can't be turned off"));
            let done = c.replace_reference("heater", exists, "zigbee.plug_9", &to, false, at(6));
            assert_eq!(done[0]["result"], json!("changed"));
            let note = done[0]["note"].as_str().unwrap();
            assert!(
                note.contains(says) && note.contains("Check that it is off"),
                "{note}"
            );
            // The off is still sent first, in case it does arrive.
            assert_eq!(cmds(&c.take_effects())[0], ("heater".to_string(), false));
        }
        // A switch that is on and reachable moves with nothing to add.
        let mut c = started(25.0);
        switch(&mut c, "heater", true, 1);
        c.take_effects();
        let to = plug("zigbee.plug_9", false);
        let done = c.replace_reference("heater", true, "zigbee.plug_9", &to, false, at(6));
        assert!(done[0].get("note").is_none(), "{done:?}");
    }

    /// A thermostat set to Off leaves its switch alone when it is replaced.
    #[test]
    fn replacing_the_switch_of_a_thermostat_that_is_off_sends_nothing() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.den_ac", true, 1);
        c.take_effects();
        let done = c.replace_reference(
            "zwave.den_ac",
            true,
            "zigbee.plug_9",
            &plug("zigbee.plug_9", false),
            false,
            at(5),
        );
        assert_eq!(done[0]["result"], json!("changed"));
        assert!(cmds(&c.take_effects()).is_empty());
    }

    /// A new device that is not what the place needs is refused with why,
    /// and the place keeps the old device.
    #[test]
    fn a_device_that_is_no_sensor_or_no_switch_is_refused_per_place() {
        let mut c = started(25.0);
        c.take_effects();
        let refused = |c: &mut Controller, from: &str, to: Value| -> String {
            let id = to["device_id"].as_str().unwrap().to_string();
            let got = c.replace_reference(from, true, &id, &to, false, at(5));
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0]["result"], json!("refused"), "{got:?}");
            got[0]["reason"].as_str().unwrap().to_string()
        };
        // A door sensor reports no temperature.
        let why = refused(
            &mut c,
            "yolink.mbr_temp",
            json!({"device_id": "yolink.door", "name": "Door", "attributes": {"open": false}}),
        );
        assert!(why.contains("does not report `temperature`"), "{why}");
        // A lock, a sensor with no `on`, a read-only `on`, a thermostat, and
        // the thermostat's own sensor are no switch.
        for (to, says) in [
            (
                json!({"device_id": "zwave.lock", "name": "Lock",
                       "attributes": {"on": true, "locked": true}}),
                "is a lock",
            ),
            (
                json!({"device_id": "yolink.door", "name": "Door", "attributes": {"open": false}}),
                "does not report `on`",
            ),
            (
                json!({"device_id": "shelly.meter", "name": "Meter", "attributes": {"on": true},
                       "schema": {"attributes": {"on": {"kind": "bool", "writable": false}}}}),
                "does not take it as a command",
            ),
            (
                json!({"device_id": "thermostat.office", "attributes": {"on": true}}),
                "can't switch a thermostat",
            ),
            (
                json!({"device_id": "yolink.mbr_temp", "attributes": {"on": true}}),
                "one of this thermostat's sensors",
            ),
        ] {
            let why = refused(&mut c, "zwave.mbr_ac", to);
            assert!(why.contains(says), "{why}");
        }
        assert_eq!(c.t("mbr").cfg.actuator_device_id, "zwave.mbr_ac");
        assert_eq!(c.t("mbr").cfg.sensor_device_ids, ["yolink.mbr_temp"]);
        let fx = c.take_effects();
        assert!(cmds(&fx).is_empty());
        assert!(!fx.iter().any(|e| matches!(e, Effect::PersistLearned(_))));
    }

    /// A replaced sensor is read from then on, and the old one no longer is.
    #[test]
    fn a_replaced_sensor_is_the_one_read() {
        let mut c = started(19.0);
        c.take_effects();
        let to = json!({"device_id": "zigbee.temp_2", "name": "New sensor",
                        "attributes": {"temperature": 19.0}});
        let done = c.replace_reference("yolink.mbr_temp", true, "zigbee.temp_2", &to, false, at(5));
        assert_eq!(done[0]["result"], json!("changed"));
        assert_eq!(done[0]["attribute"], json!("temperature"));
        let fx = c.take_effects();
        assert!(fx.contains(&Effect::Subscribe("zigbee.temp_2".into())));
        assert!(fx.contains(&Effect::Unsubscribe("yolink.mbr_temp".into())));
        // The new sensor says the room is warm: the AC comes on. The old
        // one saying so does nothing.
        temp(&mut c, "yolink.mbr_temp", 30.0, 30);
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
        temp(&mut c, "zigbee.temp_2", 25.0, 31);
        assert_eq!(sent(&c.take_effects(), "zwave.mbr_ac"), [true]);
    }

    /// H5 + M7: a new switch must show it is one; the old one is turned off.
    #[test]
    fn choosing_another_switch_checks_it_and_turns_the_old_one_off() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        c.take_effects();
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "set_actuator", "device_id": "zwave.front_door"}),
            at(10),
        );
        let fx = c.take_effects();
        assert!(fx.contains(&Effect::Subscribe("zwave.front_door".into())));
        assert!(results(&fx).is_empty(), "answered once it shows itself");
        c.on_state(
            "zwave.front_door",
            &json!({"locked": true, "battery_pct": 80}),
            at(11),
        );
        let fx = c.take_effects();
        assert!(results(&fx)[0].1.as_ref().unwrap().contains("lock"));
        assert!(fx.contains(&Effect::Unsubscribe("zwave.front_door".into())));
        assert_eq!(c.t("mbr").cfg.actuator_device_id, "zwave.mbr_ac");

        for bad in [
            json!({"action": "set_actuator", "device_id": "thermostat.office"}),
            json!({"action": "set_actuator", "device_id": "yolink.mbr_temp"}),
            json!({"action": "set_actuator", "device_id": "x", "on_cmd": {"open": true}}),
        ] {
            c.on_command("thermostat.mbr", &bad, at(12));
            assert!(results(&c.take_effects())[0].1.is_some(), "{bad}");
        }

        c.on_command(
            "thermostat.mbr",
            &json!({"action": "set_actuator", "device_id": "zwave.plug_2"}),
            at(20),
        );
        c.take_effects();
        c.on_state("zwave.plug_2", &json!({"on": false}), at(21));
        let fx = c.take_effects();
        assert_eq!(results(&fx), vec![("set_actuator".to_string(), None)]);
        let sent = cmds(&fx);
        assert_eq!(sent[0], ("zwave.mbr_ac".to_string(), false), "{sent:?}");
        assert!(
            sent.contains(&("zwave.plug_2".to_string(), true)),
            "{sent:?}"
        );
        assert!(fx.iter().any(|e| matches!(e, Effect::PersistLearned(_))));

        // One that never answers is refused after 10 s.
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "set_actuator", "device_id": "zwave.ghost"}),
            at(30),
        );
        c.take_effects();
        c.tick(at(41));
        let fx = c.take_effects();
        assert!(results(&fx)[0]
            .1
            .as_ref()
            .unwrap()
            .contains("didn't report"));
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert!(s["last_command_error"]
            .as_str()
            .unwrap()
            .contains("zwave.ghost"));
    }

    /// H8: an AC offers Cool and Off; Heat is refused with a command error.
    #[test]
    fn a_mode_its_kind_hasnt_got_is_refused() {
        let mut c = started(25.0);
        c.take_effects();
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "set_mode", "value": "heat"}),
            at(5),
        );
        let fx = c.take_effects();
        let e = results(&fx)[0].1.clone().unwrap();
        assert!(e.contains("An AC only cools"), "{e}");
        assert_eq!(c.t("mbr").cfg.mode, "cool");
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["last_command_error"], json!(e));
        c.on_command("thermostat.garage", &json!({"hvac_mode": "cool"}), at(6));
        assert!(results(&c.take_effects())[0]
            .1
            .as_ref()
            .unwrap()
            .contains("heats"));
        // A good command clears the error.
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "set_setpoint", "value": 21.0}),
            at(7),
        );
        let fx = c.take_effects();
        assert_eq!(
            last_state(&fx, "thermostat.mbr").unwrap()["last_command_error"],
            Value::Null
        );
        // °F is refused, not obeyed.
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "set_setpoint", "value": 68}),
            at(8),
        );
        assert!(results(&c.take_effects())[0]
            .1
            .as_ref()
            .unwrap()
            .contains("°F"));
    }

    /// H9: the longest run turns a heater off and says so; stopping turns
    /// running heaters off and leaves ACs alone.
    #[test]
    fn a_heater_is_never_left_running() {
        let mut c = started(25.0);
        switch(&mut c, "heater", true, 2);
        switch(&mut c, "zwave.mbr_ac", true, 2);
        c.take_effects();
        temp(&mut c, "yolink.garage_temp", 3.0, 4 * 3600);
        // The MBR AC keeps cooling as asked.
        temp(&mut c, "yolink.mbr_temp", 25.0, 4 * 3600);
        c.tick(at(4 * 3600 + 5));
        let fx = c.take_effects();
        assert!(cmds(&fx).contains(&("heater".to_string(), false)));
        assert_eq!(
            last_state(&fx, "thermostat.garage").unwrap()["reason"],
            json!("max_run_exceeded")
        );
        assert_eq!(
            alert_topics(&fx, "thermostat.garage").unwrap(),
            ["max_run_exceeded"]
        );
        switch(&mut c, "heater", false, 4 * 3600 + 6);
        c.take_effects();
        c.on_command(
            "thermostat.garage",
            &json!({"action": "resume"}),
            at(4 * 3600 + 60),
        );
        assert!(cmds(&c.take_effects()).contains(&("heater".to_string(), true)));
        switch(&mut c, "heater", true, 4 * 3600 + 61);
        c.take_effects();
        c.shutdown();
        // The heater only: an AC left running is not a fire risk.
        assert_eq!(cmds(&c.take_effects()), vec![("heater".to_string(), false)]);
    }

    /// Stopping resends an OFF not yet confirmed — an Off thermostat's, an
    /// AC's — once; nothing would retry it afterwards.
    #[test]
    fn stopping_resends_an_unconfirmed_off() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        switch(&mut c, "zwave.office_ac", true, 1);
        switch(&mut c, "heater", true, 1);
        c.take_effects();
        // The office set to Off; its switch never says so.
        c.on_command("thermostat.office", &json!({"hvac_mode": "off"}), at(10));
        // The garage heater set to Off; its switch never says so either.
        c.on_command("thermostat.garage", &json!({"hvac_mode": "off"}), at(10));
        c.take_effects();
        c.shutdown();
        let mut sent = cmds(&c.take_effects());
        sent.sort();
        assert_eq!(
            sent,
            vec![
                ("heater".to_string(), false),
                ("zwave.office_ac".to_string(), false)
            ],
            "the MBR AC runs as asked and is left"
        );
    }

    /// Two thermostats reading different attributes of one sensor each get
    /// their own reading — before, both got whichever was found first.
    #[test]
    fn two_thermostats_on_one_sensor_read_their_own_attribute() {
        let mut c = Controller::new(
            Config::parse(
                r#"
[[thermostat]]
id = "room"
name = "Room AC"
sensor_device_ids = ["multi"]
setpoint = 20.0
mode = "cool"
actuator_device_id = "ac"

[[thermostat]]
id = "tank"
name = "Tank Heater"
kind = "heater"
sensor_device_ids = ["multi"]
sensor_attribute = "probe_temperature"
setpoint = 7.0
mode = "heat"
actuator_device_id = "heater"
"#,
            )
            .unwrap(),
        );
        c.on_state(
            "multi",
            &json!({"temperature": 25.0, "probe_temperature": 3.0}),
            at(0),
        );
        switch(&mut c, "ac", false, 0);
        switch(&mut c, "heater", false, 0);
        c.start(at(0));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "ac"), [true]);
        assert_eq!(sent(&fx, "heater"), [true]);
        let room = last_state(&fx, "thermostat.room").unwrap();
        let tank = last_state(&fx, "thermostat.tank").unwrap();
        assert_eq!(room["temperature"], json!(25.0));
        assert_eq!(tank["temperature"], json!(3.0));
        assert_eq!(tank["sensor_readings"]["multi"]["temperature"], json!(3.0));
        // A partial with one of them leaves the other as it was.
        c.on_state("multi", &json!({"probe_temperature": 4.0}), at(60));
        assert_eq!(c.t("room").temperature, Some(25.0));
        assert_eq!(c.t("tank").temperature, Some(4.0));
    }

    /// A heater left alone for 24 h after a hand flip, warm at 0 and off.
    fn long_override_heater() -> Controller {
        let mut c = Controller::new(
            Config::parse(
                r#"
[[thermostat]]
id = "shed"
name = "Shed Heater"
kind = "heater"
sensor_device_ids = ["shed_temp"]
setpoint = 7.0
mode = "heat"
actuator_device_id = "shed_heater"
override_secs = 86400
"#,
            )
            .unwrap(),
        );
        temp(&mut c, "shed_temp", 15.0, 0);
        switch(&mut c, "shed_heater", false, 0);
        c.start(at(0));
        c.take_effects();
        c
    }

    /// The longest run holds during a hand-flip override too: the heater
    /// goes off, the override ends, and the max-run alert says so — and
    /// stays until a person changes something.
    #[test]
    fn a_hand_flip_override_does_not_outlast_the_longest_run() {
        let mut c = long_override_heater();
        switch(&mut c, "shed_heater", true, 100);
        let fx = c.take_effects();
        assert!(sent(&fx, "shed_heater").is_empty());
        assert_eq!(
            last_state(&fx, "thermostat.shed").unwrap()["reason"],
            json!("override")
        );
        for h in 1..=4 {
            temp(&mut c, "shed_temp", 15.0, h * 3600);
        }
        c.tick(at(100 + 4 * 3600 - 10));
        assert!(sent(&c.take_effects(), "shed_heater").is_empty());
        c.tick(at(100 + 4 * 3600 + 1));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "shed_heater"), [false], "{fx:?}");
        let s = last_state(&fx, "thermostat.shed").unwrap();
        assert_eq!(s["override_until"], Value::Null);
        assert_eq!(s["reason"], json!("max_run_exceeded"));
        assert_eq!(
            alert_topics(&fx, "thermostat.shed").unwrap(),
            ["max_run_exceeded"]
        );
        // Off now, and the room doesn't want heat: the alert stays all the same.
        switch(&mut c, "shed_heater", false, 100 + 4 * 3600 + 2);
        c.tick(at(100 + 4 * 3600 + 600));
        c.take_effects();
        assert!(c.t("shed").override_cut.is_some());
        assert!(alerts_of(c.t("shed"), &Seen::default())[0]
            .reason
            .contains("by hand"));
        // A person changing the target ends it.
        c.on_command(
            "thermostat.shed",
            &json!({"setpoint": 8.0}),
            at(100 + 4 * 3600 + 700),
        );
        assert_eq!(
            alert_topics(&c.take_effects(), "thermostat.shed").unwrap(),
            Vec::<String>::new()
        );
    }

    /// The garage heater running on a 3 °C reading heard at 0.
    fn heating() -> Controller {
        let mut c = started(25.0);
        switch(&mut c, "heater", true, 1);
        c.take_effects();
        c
    }

    /// A retained copy redelivered after a reconnect is not a new report: a
    /// sensor that has said nothing since 0 goes stale at the timeout (2 h)
    /// and the heater goes off, whatever the broker repeats meanwhile.
    #[test]
    fn a_retained_reading_after_a_reconnect_does_not_refresh_it() {
        let mut c = heating();
        c.on_state_retained(
            "yolink.garage_temp",
            &json!({"temperature": 3.0}),
            true,
            at(7000),
        );
        // Retained with a different value: the value, not the age.
        c.on_state_retained(
            "yolink.garage_temp",
            &json!({"temperature": 3.5}),
            true,
            at(7100),
        );
        c.take_effects();
        c.tick(at(7210));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "heater"), [false]);
        let s = last_state(&fx, "thermostat.garage").unwrap();
        assert_eq!(s["sensors_stale"], json!(true));
        assert!(!c.t("garage").calling);
    }

    /// The same reading newly reported does count, retained flag or not on
    /// the copies before it.
    #[test]
    fn a_new_report_of_the_same_reading_refreshes_it() {
        let mut c = heating();
        c.on_state_retained(
            "yolink.garage_temp",
            &json!({"temperature": 3.0}),
            true,
            at(3000),
        );
        c.on_state_retained(
            "yolink.garage_temp",
            &json!({"temperature": 3.0}),
            false,
            at(7000),
        );
        c.take_effects();
        c.tick(at(7210));
        let fx = c.take_effects();
        assert!(sent(&fx, "heater").is_empty());
        assert!(!c.t("garage").stale);
        assert!(c.t("garage").calling);
    }

    /// Every sensor stale: no heat call, and the heater is turned off — with
    /// `on_stale = "hold"` too, once it has run its longest.
    #[test]
    fn with_every_sensor_stale_the_heater_does_not_stay_on() {
        let mut c = heating();
        c.tick(at(7210));
        assert_eq!(sent(&c.take_effects(), "heater"), [false]);
        assert!(c.t("garage").stale && !c.t("garage").calling);

        let mut c = Controller::new(
            Config::parse(
                "[[thermostat]]\nid=\"g\"\nname=\"G\"\nkind=\"heater\"\nsensor_device_ids=[\"s\"]\nsetpoint=7.0\nmode=\"heat\"\nactuator_device_id=\"h\"\non_stale=\"hold\"\n",
            )
            .unwrap(),
        );
        temp(&mut c, "s", 3.0, 0);
        switch(&mut c, "h", true, 0);
        c.start(at(0));
        c.take_effects();
        c.tick(at(8000));
        assert!(cmds(&c.take_effects()).is_empty(), "hold leaves it");
        assert!(c.t("g").stale && !c.t("g").calling);
        c.tick(at(4 * 3600 + 5));
        assert_eq!(sent(&c.take_effects(), "h"), [false]);
    }

    /// A sensor that only sends partial updates leaves the broker nothing to
    /// keep: what homeCore holds is taken, with the age it has there.
    #[test]
    fn a_sensor_the_broker_kept_nothing_for_is_read_from_homecore() {
        let mut c = house();
        assert!(c.unheard().contains(&"yolink.garage_temp".to_string()));
        assert!(c.unheard().contains(&"heater".to_string()));
        // Last spoke 10 minutes before now.
        c.on_current(
            "yolink.garage_temp",
            &json!({"temperature": 3.0, "humidity": 50.0}),
            Some(at(-600)),
            at(0),
        );
        c.on_current("heater", &json!({"on": false}), Some(at(-60)), at(0));
        assert!(!c.unheard().contains(&"yolink.garage_temp".to_string()));
        assert!(!c.unheard().contains(&"heater".to_string()));
        c.start(at(0));
        assert!(!c.t("garage").stale);
        assert_eq!(
            sent(&c.take_effects(), "heater"),
            [true],
            "3 °C under 7 °C: heat"
        );
        // Its age is the one homeCore gave: stale 2 h after it last spoke,
        // not 2 h after it was read.
        c.tick(at(7200 - 600 + 5));
        assert!(c.t("garage").stale);
    }

    /// Once a device has spoken over MQTT, what homeCore held is older news.
    #[test]
    fn what_mqtt_said_wins_over_homecore() {
        let mut c = house();
        temp(&mut c, "yolink.garage_temp", 9.0, 0);
        c.on_current(
            "yolink.garage_temp",
            &json!({"temperature": 3.0}),
            Some(at(-600)),
            at(1),
        );
        assert_eq!(
            c.readings[&rkey("yolink.garage_temp", "temperature")].value,
            Some(9.0)
        );
        assert!(!c.unheard().contains(&"yolink.garage_temp".to_string()));
    }

    /// Hold: a different target for a while, then back by itself.
    #[test]
    fn a_hold_ends_by_itself() {
        let mut c = started(19.8);
        c.take_effects();
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "hold", "setpoint": 19.0, "for_secs": 3600}),
            at(10),
        );
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [true]);
        let s = last_state(&fx, "thermostat.mbr").unwrap();
        assert_eq!(s["hold_setpoint"], json!(19.0));
        assert_eq!(s["hold_until"], json!("2026-10-21T15:00:10Z"));
        switch(&mut c, "zwave.mbr_ac", true, 11);
        // Cooled to 19.4: still above the hold's band, below the usual one.
        temp(&mut c, "yolink.mbr_temp", 19.4, 3000);
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
        c.tick(at(3611));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [false]);
        assert_eq!(
            last_state(&fx, "thermostat.mbr").unwrap()["hold_until"],
            Value::Null
        );
        // Refused: too short, or °F.
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "hold", "setpoint": 19.0, "for_secs": 5}),
            at(4000),
        );
        assert!(results(&c.take_effects())[0].1.is_some());
    }

    /// L4: a sensor repeating itself doesn't change the thermostat.
    #[test]
    fn nothing_changes_by_itself() {
        let mut c = started(19.0);
        c.take_effects();
        temp(&mut c, "yolink.mbr_temp", 19.0, 60);
        c.tick(at(70));
        assert!(last_state(&c.take_effects(), "thermostat.mbr").is_none());
        temp(&mut c, "yolink.mbr_temp", 19.0, 400);
        assert!(last_state(&c.take_effects(), "thermostat.mbr").is_some());
    }

    /// Today's figures, from what the switch reported.
    #[test]
    fn today_counts_runs() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 10);
        switch(&mut c, "zwave.mbr_ac", false, 610);
        c.take_effects();
        c.on_command("thermostat.mbr", &json!({"action": "resume"}), at(700));
        switch(&mut c, "zwave.mbr_ac", true, 701);
        switch(&mut c, "zwave.mbr_ac", false, 1001);
        let s = last_state(&c.take_effects(), "thermostat.mbr").unwrap();
        assert_eq!(s["cycles_today"], json!(2));
        assert_eq!(s["run_secs_today"], json!(900));
        assert_eq!(s["longest_run_secs_today"], json!(600));
    }

    /// L1: what our own retained state remembered is used at start — the
    /// guard's clock, a hold — and our own state after start is an echo.
    #[test]
    fn own_retained_state_is_used_at_start_and_ignored_after() {
        let mut c = house();
        c.on_state(
            "thermostat.office",
            &json!({"actuator_last_change": "2026-10-21T13:58:00Z",
                    "hold_until": "2026-10-21T16:00:00Z", "hold_setpoint": 19.0}),
            at(0),
        );
        temp(&mut c, "yolink.office_temp", 25.0, 0);
        switch(&mut c, "zwave.office_ac", false, 0);
        c.start(at(0));
        let fx = c.take_effects();
        assert!(
            !cmds(&fx).iter().any(|(a, _)| a == "zwave.office_ac"),
            "{fx:?}"
        );
        let s = last_state(&fx, "thermostat.office").unwrap();
        assert_eq!(s["reason"], json!("waiting_min_off"));
        assert_eq!(s["hold_setpoint"], json!(19.0));
        c.on_state("thermostat.office", &json!({"hold_until": null}), at(5));
        assert!(c.t("office").hold.is_some());
        // An id that only looks like ours is someone else's device.
        assert!(c.own_id("thermostat.nobody").is_none());
    }

    /// Its devices are `<instance>.<id>`, told apart by the instance, never a
    /// prefix; at start each is registered before the reconcile, which keeps
    /// exactly the configured ones live.
    #[test]
    fn device_ids_carry_the_instance() {
        let mut c = house();
        assert_eq!(c.device_id_of("office"), "thermostat.office");
        assert_eq!(c.own_id("thermostat.office").as_deref(), Some("office"));
        assert!(c.own_id("thermostat_office").is_none(), "no instance");
        assert!(c.is_ours("thermostat.anything"));
        assert!(!c.is_ours("thermostat_office"));
        assert!(!c.is_ours("thermostat-2.office"));
        assert!(!c.is_ours("zwave.39"));
        c.start(at(0));
        let fx = c.take_effects();
        let reconcile = fx
            .iter()
            .position(|e| matches!(e, Effect::Reconcile(_)))
            .unwrap();
        assert!(fx[..reconcile]
            .iter()
            .any(|e| matches!(e, Effect::Register(t) if t.id == "office")));
        let Effect::Reconcile(live) = &fx[reconcile] else {
            unreachable!()
        };
        let mut live: Vec<&str> = live.iter().map(String::as_str).collect();
        live.sort();
        assert_eq!(
            live,
            [
                "thermostat.den",
                "thermostat.garage",
                "thermostat.mbr",
                "thermostat.office"
            ]
        );
    }

    /// What a homeCore restart would lose (our own retained state with it) is
    /// kept in learned state when it changes, and only then.
    #[test]
    fn the_running_state_is_kept_in_learned_state() {
        let mut c = started(19.8);
        c.take_effects();
        c.on_command(
            "thermostat.mbr",
            &json!({"action": "hold", "setpoint": 19.0, "for_secs": 3600}),
            at(10),
        );
        let fx = c.take_effects();
        let kept: Vec<_> = fx
            .iter()
            .filter_map(|e| match e {
                Effect::PersistLearned(d) => d.get("runtime").cloned(),
                _ => None,
            })
            .collect();
        assert_eq!(kept.len(), 1, "{fx:?}");
        assert_eq!(kept[0]["mbr"]["hold_setpoint"], json!(19.0));
        assert_eq!(kept[0]["mbr"]["hold_until"], json!("2026-10-21T15:00:10Z"));
        assert!(kept[0]["mbr"].get("sensor_readings").is_none());
        // A new reading alone changes nothing kept.
        temp(&mut c, "yolink.mbr_temp", 19.7, 20);
        assert!(!c
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::PersistLearned(d) if d.get("runtime").is_some())));
    }

    /// After homeCore restarted, our own retained state is gone: learned
    /// state brings back the hold and the guard's clock. Our own retained
    /// state, when there is any, is newer and wins whichever comes first.
    #[test]
    fn learned_state_stands_in_for_lost_retained_state() {
        let runtime = json!({"runtime": {"office": {
            "actuator_last_change": "2026-10-21T13:58:00Z",
            "hold_until": "2026-10-21T16:00:00Z", "hold_setpoint": 19.0}}});
        let mut c = house();
        c.apply_learned(&runtime, at(0));
        temp(&mut c, "yolink.office_temp", 25.0, 0);
        switch(&mut c, "zwave.office_ac", false, 0);
        c.start(at(0));
        let fx = c.take_effects();
        assert!(
            !cmds(&fx).iter().any(|(a, _)| a == "zwave.office_ac"),
            "{fx:?}"
        );
        let s = last_state(&fx, "thermostat.office").unwrap();
        assert_eq!(s["reason"], json!("waiting_min_off"));
        assert_eq!(s["hold_setpoint"], json!(19.0));

        let mut c = house();
        c.on_state("thermostat.office", &json!({"hold_until": null}), at(0));
        c.apply_learned(&runtime, at(0));
        assert!(c.t("office").hold.is_none());
    }

    /// Today's figures survive a restart — told by the instant the day began,
    /// not a date that needs the timezone — and start again at midnight.
    #[test]
    fn todays_figures_survive_a_restart_and_end_at_midnight() {
        let mut c = house();
        c.on_state(
            "thermostat.mbr",
            &json!({"today_from": "2026-10-21T00:00:00Z", "run_secs_today": 600,
                    "cycles_today": 2, "longest_run_secs_today": 400}),
            at(0),
        );
        temp(&mut c, "yolink.mbr_temp", 19.0, 0);
        switch(&mut c, "zwave.mbr_ac", false, 0);
        c.start(at(0));
        let s = last_state(&c.take_effects(), "thermostat.mbr").unwrap();
        assert_eq!(
            (s["cycles_today"].clone(), s["run_secs_today"].clone()),
            (json!(2), json!(600))
        );
        temp(&mut c, "yolink.mbr_temp", 19.0, 11 * 3600 - 60);
        c.tick(at(11 * 3600));
        let s = last_state(&c.take_effects(), "thermostat.mbr").unwrap();
        assert_eq!(s["cycles_today"], json!(0));
        assert_eq!(s["today_from"], json!("2026-10-22T00:00:00Z"));
        // A day that ended long ago isn't today's.
        let mut c = house();
        c.on_state(
            "thermostat.mbr",
            &json!({"today_from": "2026-10-19T00:00:00Z", "cycles_today": 7}),
            at(0),
        );
        c.start(at(0));
        assert_eq!(
            last_state(&c.take_effects(), "thermostat.mbr").unwrap()["cycles_today"],
            json!(0)
        );
    }

    /// Learned changes apply before start, when the file hasn't moved on.
    #[test]
    fn learned_changes_apply_before_start() {
        let mut c = house();
        let mut changed = c.t("mbr").cfg.clone();
        changed.setpoint = 21.5;
        let doc =
            json!({"thermostats": {"mbr": runtime_change(&c.t("mbr").cfg, &changed).unwrap()}});
        c.apply_learned(&doc, Utc::now());
        assert_eq!(c.t("mbr").cfg.setpoint, 21.5);
    }

    /// Adding registers it (once started) and subscribes what it reads.
    #[test]
    fn adding_registers_and_subscribes() {
        let mut c = started(20.0);
        c.take_effects();
        let e: ThermostatEntry = serde_json::from_value(json!({
            "id": "new", "name": "New", "kind": "fan", "sensor_device_ids": ["n_temp"],
            "setpoint": 26.0, "mode": "cool", "actuator_device_id": "n_fan"
        }))
        .unwrap();
        c.add(e, at(5));
        let fx = c.take_effects();
        assert!(fx.contains(&Effect::Subscribe("n_temp".into())));
        assert!(fx.contains(&Effect::Subscribe("n_fan".into())));
        assert!(fx
            .iter()
            .any(|e| matches!(e, Effect::Register(t) if t.id == "new")));
    }

    /// A thermostat just added waits for its sensor's first reading before
    /// calling it quiet — no OFF and alert flicker on the way in.
    #[test]
    fn a_new_thermostat_waits_for_its_first_reading() {
        let mut c = started(20.0);
        c.take_effects();
        let e: ThermostatEntry = serde_json::from_value(json!({
            "id": "new", "name": "New", "kind": "ac", "sensor_device_ids": ["n_temp"],
            "setpoint": 20.0, "mode": "cool", "actuator_device_id": "n_ac"
        }))
        .unwrap();
        c.add(e, at(5));
        let fx = c.take_effects();
        assert!(sent(&fx, "n_ac").is_empty());
        assert_eq!(
            alert_topics(&fx, "thermostat.new").unwrap(),
            Vec::<String>::new()
        );
        temp(&mut c, "n_temp", 25.0, 6);
        assert_eq!(sent(&c.take_effects(), "n_ac"), [true]);
        // One whose sensor never says anything is quiet once the grace is over.
        let e: ThermostatEntry = serde_json::from_value(json!({
            "id": "mute", "name": "Mute", "kind": "ac", "sensor_device_ids": ["m_temp"],
            "setpoint": 20.0, "mode": "cool", "actuator_device_id": "m_ac"
        }))
        .unwrap();
        c.add(e, at(10));
        c.tick(at(30));
        let fx = c.take_effects();
        assert_eq!(
            alert_topics(&fx, "thermostat.mute").unwrap(),
            ["sensors_stale"]
        );
    }

    /// At start a sensor not heard from yet is unknown, not quiet: its plugin
    /// may still be coming back (homeCore's broker forgets retained state when
    /// homeCore restarts). Nothing is switched for it until it reports, or the
    /// grace is over.
    #[test]
    fn at_start_an_unheard_sensor_gets_a_grace() {
        let mut c = house();
        switch(&mut c, "zwave.mbr_ac", true, 0);
        c.start(at(0));
        let fx = c.take_effects();
        assert!(sent(&fx, "zwave.mbr_ac").is_empty(), "{fx:?}");
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            Vec::<String>::new()
        );
        c.tick(at(60));
        assert!(sent(&c.take_effects(), "zwave.mbr_ac").is_empty());
        c.tick(at(121));
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "zwave.mbr_ac"), [false]);
        assert_eq!(
            alert_topics(&fx, "thermostat.mbr").unwrap(),
            ["sensors_stale"]
        );
    }

    /// M3: an AC with no guards is warned about.
    #[test]
    fn an_unguarded_ac_is_a_notice() {
        let mut c = house();
        let fx = c.take_effects();
        let n = fx
            .iter()
            .find_map(|e| match e {
                Effect::Notices(n) => Some(n.clone()),
                _ => None,
            })
            .unwrap();
        assert!(n.iter().any(|n| n.code == "short_cycle_unguarded:mbr"));
        assert!(!n.iter().any(|n| n.code == "short_cycle_unguarded:office"));
    }

    /// A sensor or switch named by an id without an instance (`heater`, or a
    /// flat id from before 0.3 such as `zwave_39`) is a notice naming it, and
    /// the page can't choose one.
    #[test]
    fn an_id_without_an_instance_is_said_and_refused() {
        let mut c = house();
        let fx = c.take_effects();
        let n = fx
            .iter()
            .find_map(|e| match e {
                Effect::Notices(n) => Some(n.clone()),
                _ => None,
            })
            .unwrap();
        let garage = n
            .iter()
            .find(|n| n.code == "not_a_device_id:garage")
            .expect("the garage's switch is said");
        assert!(garage.message.contains("“heater”"), "{}", garage.message);
        assert!(!n.iter().any(|n| n.code == "not_a_device_id:mbr"));

        let mut c = started(25.0);
        c.take_effects();
        for bad in [
            json!({"action": "set_actuator", "device_id": "zwave_39"}),
            json!({"action": "set_sensors", "sensor_ids": ["yolink.a", "yolink_b"]}),
        ] {
            c.on_command("thermostat.mbr", &bad, at(5));
            let fx = c.take_effects();
            let e = results(&fx)[0].1.clone().expect("refused");
            assert!(e.contains("isn't a device id"), "{bad}: {e}");
        }
        assert_eq!(c.t("mbr").cfg.actuator_device_id, "zwave.mbr_ac");
        assert_eq!(c.t("mbr").cfg.sensor_device_ids, ["yolink.mbr_temp"]);
    }

    #[test]
    fn interprets_switch_states() {
        assert_eq!(interpret_actuator_on(&json!({"on": true})), Some(true));
        assert_eq!(interpret_actuator_on(&json!({"state": "OFF"})), Some(false));
        assert_eq!(interpret_actuator_on(&json!({"power": "on"})), Some(true));
        assert_eq!(
            interpret_actuator_on(&json!({"on": false, "state": "on"})),
            Some(false)
        );
        assert_eq!(interpret_actuator_on(&json!({"brightness": 1})), None);
    }

    #[test]
    fn commands_are_read_as_the_app_sends_them() {
        assert_eq!(command_of(&json!({"action": "hold"})), "hold");
        assert_eq!(command_of(&json!({"command": "set_mode"})), "set_mode");
        assert_eq!(
            attribute_writes(&json!({"mode": "cool", "hvac_mode": "off"})),
            (None, Some("off"))
        );
        assert_eq!(
            sensor_ids_of(&json!("a, b,")),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(
            operation_of(&json!({"setpoint": 20, "_hc": {}})),
            "setpoint"
        );
    }

    #[test]
    fn a_kept_fahrenheit_setpoint_is_dropped() {
        let f: ThermostatEntry = serde_json::from_value(
            json!({"id": "o", "name": "O", "sensor_device_ids": ["t"], "setpoint": 21.0}),
        )
        .unwrap();
        let mut g = f.clone();
        g.setpoint = 68.0;
        assert!(learned_entry(&f, &runtime_change(&f, &g).unwrap()).is_none());
        g.setpoint = 20.5;
        assert_eq!(
            learned_entry(&f, &runtime_change(&f, &g).unwrap())
                .unwrap()
                .setpoint,
            20.5
        );
        let mut h = f.clone();
        h.setpoint = 22.0;
        assert!(learned_entry(&h, &runtime_change(&f, &g).unwrap()).is_none());
    }

    /// A replaced sensor is kept as a runtime change. Editing the file's
    /// entry afterwards makes the file win, old sensor and all, and that is
    /// said rather than passed over.
    #[test]
    fn a_file_edit_after_a_replacement_goes_back_to_the_files_devices_and_says_so() {
        let f: ThermostatEntry = serde_json::from_value(
            json!({"id": "o", "name": "O", "sensor_device_ids": ["old"], "setpoint": 21.0}),
        )
        .unwrap();
        let mut replaced = f.clone();
        replaced.sensor_device_ids = vec!["new".into()];
        let kept = runtime_change(&f, &replaced).unwrap();
        // Untouched file: the replacement holds over a restart.
        assert_eq!(learned_entry(&f, &kept).unwrap().sensor_device_ids, ["new"]);
        assert!(devices_given_up(&f, &kept).is_some());
        // Edited file: the file wins, and names the old sensor.
        let mut edited = f.clone();
        edited.setpoint = 22.0;
        assert!(learned_entry(&edited, &kept).is_none());
        assert_eq!(
            devices_given_up(&edited, &kept).unwrap(),
            "sensors old in place of new"
        );
        // A change of target only has no devices to go back to.
        let mut warmer = f.clone();
        warmer.setpoint = 20.0;
        assert!(devices_given_up(&edited, &runtime_change(&f, &warmer).unwrap()).is_none());
    }

    /// What homeCore holds is °C already — core converted it at ingest — so a
    /// sensor whose schema says °F is not converted a second time when it is
    /// read from homeCore: 10 °C is not 10 °F (−12 °C) and runs no heater.
    #[test]
    fn what_homecore_holds_is_not_converted_again() {
        let mut c = house();
        c.on_schema(
            "yolink.garage_temp",
            &json!({"attributes": {"temperature": {"kind": "float", "unit": "°F"}}}),
        );
        c.on_current(
            "yolink.garage_temp",
            &json!({"temperature": 10.0}),
            Some(at(-60)),
            at(0),
        );
        switch(&mut c, "heater", false, 0);
        c.start(at(0));
        let fx = c.take_effects();
        assert_eq!(
            c.readings[&rkey("yolink.garage_temp", "temperature")].value,
            Some(10.0)
        );
        // The settling pass: off, as 10 °C is over its 7 °C.
        assert_eq!(sent(&fx, "heater"), [false]);
        // Over MQTT the plugin's own °F is still converted.
        temp(&mut c, "yolink.garage_temp", 50.0, 10);
        assert_eq!(
            c.readings[&rkey("yolink.garage_temp", "temperature")].value,
            Some(10.0)
        );
    }

    /// An entry from before kinds is a heater because it heats. Set to Off it
    /// is still a heater: it can be set back to Heat and keeps a heater's
    /// longest run.
    #[test]
    fn a_heater_without_a_kind_stays_a_heater_when_set_off() {
        let mut c = Controller::new(
            Config::parse(
                "[[thermostat]]\nid=\"g\"\nname=\"G\"\nsensor_device_ids=[\"s\"]\nsetpoint=7.0\nmode=\"heat\"\nactuator_device_id=\"h\"\n",
            )
            .unwrap(),
        );
        temp(&mut c, "s", 10.0, 0);
        switch(&mut c, "h", false, 0);
        c.start(at(0));
        assert_eq!(c.t("g").kind(), Kind::Heater);
        c.on_command("thermostat.g", &json!({"hvac_mode": "off"}), at(10));
        assert_eq!(c.t("g").kind(), Kind::Heater);
        c.take_effects();
        c.on_command("thermostat.g", &json!({"hvac_mode": "heat"}), at(20));
        let fx = c.take_effects();
        assert_eq!(results(&fx), vec![("hvac_mode".to_string(), None)]);
        assert_eq!(c.t("g").cfg.mode, "heat");
        assert_eq!(c.t("g").cfg.max_run_secs(), 4 * 3600);
    }

    /// Asked to go on, the heater hasn't said so yet when the room is warm
    /// enough again: the ON on its way is taken back with an OFF, so a switch
    /// that carries it out late is not left running (its late "on" would
    /// otherwise read as a hand flip and be left alone for the override).
    #[test]
    fn an_on_still_on_its_way_is_taken_back() {
        let mut c = started(25.0);
        let fx = c.take_effects();
        assert_eq!(sent(&fx, "heater"), [true], "3 °C under 7 °C: heat");
        temp(&mut c, "yolink.garage_temp", 8.0, 5);
        assert_eq!(sent(&c.take_effects(), "heater"), [false]);
    }

    /// A write of mode and target together is taken whole or refused whole:
    /// a target that can't be used leaves the mode as it was, rather than
    /// changing it behind a refusal (and not keeping the change).
    #[test]
    fn a_refused_target_leaves_the_mode_written_with_it() {
        let mut c = started(25.0);
        switch(&mut c, "zwave.mbr_ac", true, 1);
        c.take_effects();
        c.on_command(
            "thermostat.mbr",
            &json!({"hvac_mode": "off", "setpoint": 77.0}),
            at(10),
        );
        let fx = c.take_effects();
        let r = results(&fx);
        assert_eq!(r.len(), 1);
        assert!(
            r[0].1.as_deref().unwrap().contains("looks like °F"),
            "{r:?}"
        );
        assert_eq!(c.t("mbr").cfg.mode, "cool");
        assert!(sent(&fx, "zwave.mbr_ac").is_empty());
    }

    /// A run remembered from the last run (homeCore restarted while the
    /// heater ran) is not this run: turning on a switch that hasn't said
    /// it is on starts the clock now, so the longest run isn't tripped at once.
    #[test]
    fn a_remembered_run_does_not_trip_the_longest_run_after_a_restart() {
        let mut c = house();
        c.apply_learned(
            &json!({"runtime": {"garage": {
                "on_since": "2026-10-21T09:00:00Z", "reason": "heating"}}}),
            at(0),
        );
        temp(&mut c, "yolink.garage_temp", 3.0, 0);
        c.start(at(0));
        assert_eq!(sent(&c.take_effects(), "heater"), [true]);
        switch(&mut c, "heater", true, 2);
        c.tick(at(12));
        let fx = c.take_effects();
        assert!(sent(&fx, "heater").is_empty(), "{:?}", cmds(&fx));
        assert!(!c.t("garage").max_run_tripped);
        // …and it still trips 4 h on.
        temp(&mut c, "yolink.garage_temp", 3.0, 4 * 3600);
        c.tick(at(4 * 3600 + 5));
        assert_eq!(sent(&c.take_effects(), "heater"), [false]);
    }
}
