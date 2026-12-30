//! ModeManager — named boolean modes with hot-reload from `config/modes.toml`.
//!
//! # Concept
//!
//! A *mode* is a named boolean device (`plugin_id = "core.mode"`, id
//! `core.mode_<name>`, which is also its mode id) whose on/off
//! state is driven by a *kind*:
//!
//! - `solar`  — turned on/off automatically by sunrise/sunset (+ configurable offsets)
//! - `manual` — purely user/rule controlled; the manager only creates the device
//!
//! # Built-in solar modes
//!
//! `core.mode_night` and `core.mode_day` are always present — written to `modes.toml` on
//! first startup if missing, and rejected by the DELETE API.
//!
//! # Hot-reload
//!
//! `ModeWatcher` monitors `modes.toml` for changes (create/modify).  Any edit
//! — including one made by the API — triggers a debounced reload.
//! New modes get devices created; removed modes get devices deleted from the
//! state store; changed configs (e.g. offsets edited in the file) are applied
//! immediately.
//!
//! # Offset persistence
//!
//! `on_offset_minutes` and `off_offset_minutes` for solar modes live in
//! `modes.toml` as the single source of truth.  When the user PATCHes an
//! offset the manager writes the new value back to the file, which triggers
//! the watcher and a clean reload — no separate redb storage needed.

use anyhow::{Context, Result};
use chrono::{NaiveDate, NaiveDateTime, TimeZone, Timelike};
use chrono_tz::Tz;
use hc_types::device::{extract_change_from_command_payload, DeviceChange};
use hc_types::event::Event;
use hc_types::rule::SunEventType;
use notify::{Event as NotifyEvent, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::core_mqtt::{CmdFailure, CmdOutcome, CoreAnswers};
use crate::scheduler::solar_event_time;
use crate::{EventBus, LocationConfig};
use hc_state::StateStore;

// ── Constants ──────────────────────────────────────────────────────────────

pub const MODE_PLUGIN_ID: &str = "core.mode";
/// The local ids of modes start with this: `core.mode_night`.
pub const MODE_PREFIX: &str = "mode_";
pub const MODE_DAY_ID: &str = "core.mode_day";
pub const MODE_NIGHT_ID: &str = "core.mode_night";

// ── Config types ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeKind {
    Solar,
    Manual,
}

impl ModeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Solar => "solar",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeConfig {
    pub id: String,
    pub name: String,
    pub kind: ModeKind,

    // Solar-only fields — skipped when serialising manual modes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_event: Option<SunEventType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_event: Option<SunEventType>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub on_offset_minutes: i32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub off_offset_minutes: i32,
}

fn is_zero(v: &i32) -> bool {
    *v == 0
}

/// One end of a solar window: which sun event, and how far from it.
///
/// The two always travel together — an `on_event` means nothing without its
/// `on_offset_minutes` — but they were passed as four loose parameters, which
/// is what made [`solar_mode_is_on`] an eight-argument function and made every
/// call site a column of bare values whose order was the only thing keeping
/// "on" and "off" apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SolarEdge {
    event: SunEventType,
    offset_minutes: i32,
}

impl SolarEdge {
    const fn new(event: SunEventType, offset_minutes: i32) -> Self {
        Self {
            event,
            offset_minutes,
        }
    }
}

impl ModeConfig {
    /// The window this mode is on across, when it is a solar mode with both
    /// ends configured. `None` for a manual mode, or a half-declared solar one.
    fn solar_window(&self) -> Option<(SolarEdge, SolarEdge)> {
        Some((
            SolarEdge::new(self.on_event?, self.on_offset_minutes),
            SolarEdge::new(self.off_event?, self.off_offset_minutes),
        ))
    }
}

// Internal wrapper for TOML array-of-tables serialisation.
#[derive(Debug, Serialize, Deserialize)]
struct ModesFile {
    #[serde(default)]
    modes: Vec<ModeConfig>,
}

// ── File helpers ───────────────────────────────────────────────────────────

fn default_mode_night() -> ModeConfig {
    ModeConfig {
        id: MODE_NIGHT_ID.to_string(),
        name: "Night Mode".to_string(),
        kind: ModeKind::Solar,
        on_event: Some(SunEventType::Sunset),
        off_event: Some(SunEventType::Sunrise),
        on_offset_minutes: 0,
        off_offset_minutes: 0,
    }
}

fn default_mode_day() -> ModeConfig {
    ModeConfig {
        id: MODE_DAY_ID.to_string(),
        name: "Day Mode".to_string(),
        kind: ModeKind::Solar,
        on_event: Some(SunEventType::Sunrise),
        off_event: Some(SunEventType::Sunset),
        on_offset_minutes: 0,
        off_offset_minutes: 0,
    }
}

/// Every entry of `modes.toml` as written, valid or not: for changing the
/// file without losing what is in it. Empty when the file does not yet exist.
pub(crate) fn read_modes_file(path: &Path) -> Result<Vec<ModeConfig>> {
    if !path.exists() {
        return Ok(vec![]);
    }
    let content =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let file: ModesFile =
        toml::from_str(&content).with_context(|| format!("parsing {}", path.display()))?;
    Ok(file.modes)
}

/// The modes in `modes.toml`. A mode whose id is not `core.mode_<name>` is
/// left out and said so (it stays in the file, to be fixed there). Empty when
/// the file does not yet exist.
pub fn load_modes(path: &Path) -> Result<Vec<ModeConfig>> {
    let mut modes = read_modes_file(path)?;
    modes.retain(|m| {
        let ok = crate::core_ids::is_core_kind(&m.id, MODE_PREFIX);
        if !ok {
            warn!(
                mode_id = %m.id,
                path = %path.display(),
                expected = %crate::core_ids::expected(MODE_PREFIX),
                "Mode {} in {} left out: its id is not a mode id (expected {}); it stays in the file and is not run. Rename it there",
                m.id,
                path.display(),
                crate::core_ids::expected(MODE_PREFIX)
            );
        }
        ok
    });
    Ok(modes)
}

/// Write the complete modes list (with header comment) to `modes.toml`.
pub fn write_modes(path: &Path, modes: &[ModeConfig]) -> Result<()> {
    let header = "\
# homeCore mode definitions.\n\
# This file is managed automatically — API-created modes are appended here.\n\
# Edit directly or use POST /api/v1/modes.\n\n";
    let body = toml::to_string(&ModesFile {
        modes: modes.to_vec(),
    })
    .context("serialising modes to TOML")?;
    std::fs::write(path, format!("{header}{body}"))
        .with_context(|| format!("writing {}", path.display()))
}

/// Ensure `modes.toml` exists and contains the built-in solar modes.
/// Idempotent — safe to call on every startup.
pub fn ensure_default_modes(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating config dir {}", parent.display()))?;
    }
    let mut modes = read_modes_file(path)?;
    let mut changed = false;
    if !modes.iter().any(|m| m.id == MODE_DAY_ID) {
        modes.insert(0, default_mode_day());
        changed = true;
    }
    if !modes.iter().any(|m| m.id == MODE_NIGHT_ID) {
        modes.insert(0, default_mode_night());
        changed = true;
    }
    if changed {
        write_modes(path, &modes)?;
        info!(path = %path.display(), "Added the built-in day and night solar modes to {}, because one or both were missing", path.display());
    }
    Ok(())
}

/// Append a new mode entry to `modes.toml`.
/// Returns an error if a mode with the same id already exists.
pub fn append_mode(path: &Path, mode: ModeConfig) -> Result<()> {
    if !crate::core_ids::is_core_kind(&mode.id, MODE_PREFIX) {
        anyhow::bail!(
            "mode id {:?} is not {}",
            mode.id,
            crate::core_ids::expected(MODE_PREFIX)
        );
    }
    let mut modes = read_modes_file(path)?;
    if modes.iter().any(|m| m.id == mode.id) {
        anyhow::bail!("mode '{}' already exists in modes.toml", mode.id);
    }
    modes.push(mode);
    write_modes(path, &modes)
}

/// Write `mode` over the entry of `modes.toml` with its id, keeping every
/// other entry as written — one [`load_modes`] left out included, so a change
/// to one mode never drops an entry waiting to be fixed in the file.
pub fn replace_mode(path: &Path, mode: &ModeConfig) -> Result<()> {
    let mut modes = read_modes_file(path)?;
    let Some(entry) = modes.iter_mut().find(|m| m.id == mode.id) else {
        anyhow::bail!("mode '{}' not found in modes.toml", mode.id);
    };
    *entry = mode.clone();
    write_modes(path, &modes)
}

/// Remove a mode entry from `modes.toml`.
pub fn remove_mode(path: &Path, id: &str) -> Result<()> {
    let mut modes = read_modes_file(path)?;
    let before = modes.len();
    modes.retain(|m| m.id != id);
    if modes.len() == before {
        anyhow::bail!("mode '{}' not found in modes.toml", id);
    }
    write_modes(path, &modes)
}

/// Take the mode out of the modes file if it is listed there. Whether it was.
pub fn remove_mode_if_listed(path: &Path, id: &str) -> Result<bool> {
    let mut modes = read_modes_file(path)?;
    let before = modes.len();
    modes.retain(|m| m.id != id);
    if modes.len() == before {
        return Ok(false);
    }
    write_modes(path, &modes)?;
    Ok(true)
}

// ── Solar helpers ──────────────────────────────────────────────────────────

/// Whether a solar mode is currently active based on local clock.
///
/// `now_time` is the wall-clock time-of-day in the configured zone.
/// Plumbed as a parameter (rather than read inline from
/// `hc_time::now_local()`) so unit tests can pin behavior at exact
/// boundary instants — sunrise/sunset edge cases are otherwise
/// impossible to hit reliably with clock-based testing.
///
/// Handles overnight windows (e.g. sunset → sunrise wraps midnight)
/// and the simultaneous-edge case where `on_t == off_t` (two inverse
/// modes share a transition instant — `>=` on both sides ensures the
/// mode is on at the boundary rather than off).
fn solar_mode_is_on(
    lat: f64,
    lon: f64,
    today: NaiveDate,
    now_time: chrono::NaiveTime,
    on: SolarEdge,
    off: SolarEdge,
) -> Option<bool> {
    let on_t = solar_event_time(lat, lon, today, on.event, on.offset_minutes)?;
    let off_t = solar_event_time(lat, lon, today, off.event, off.offset_minutes)?;
    // Overnight window (sunset → sunrise): on_t is later in the day than off_t.
    Some(if on_t > off_t {
        now_time >= on_t || now_time < off_t
    } else {
        now_time >= on_t && now_time < off_t
    })
}

/// Find the soonest upcoming solar transition across all solar modes.
///
/// Checks today and tomorrow for each event so transitions after midnight
/// (e.g. sunrise tomorrow when it is currently 23:00) are found correctly.
fn next_solar_transition(
    modes: &[ModeConfig],
    lat: f64,
    lon: f64,
) -> Option<(chrono::DateTime<Tz>, String, bool)> {
    let tz = hc_time::configured_tz();
    let now = hc_time::now_local();
    let mut candidates: Vec<(chrono::DateTime<Tz>, String, bool)> = Vec::new();

    for mode in modes {
        if mode.kind != ModeKind::Solar {
            continue;
        }
        let Some((on_edge, off_edge)) = mode.solar_window() else {
            continue;
        };

        for days_ahead in 0i64..=1 {
            let date = now.date_naive() + chrono::Duration::days(days_ahead);
            for (edge, new_on) in [(on_edge, true), (off_edge, false)] {
                if let Some(t) = solar_event_time(lat, lon, date, edge.event, edge.offset_minutes) {
                    let naive = NaiveDateTime::new(date, t);
                    if let Some(local_dt) = tz.from_local_datetime(&naive).latest() {
                        if local_dt > now {
                            candidates.push((local_dt, mode.id.clone(), new_on));
                        }
                    }
                }
            }
        }
    }

    candidates.sort_by_key(|(dt, _, _)| *dt);
    candidates.into_iter().next()
}

// ── ModeWatcher ────────────────────────────────────────────────────────────

/// Watches `modes.toml` for file-system changes and notifies the manager.
pub struct ModeWatcher {
    _watcher: RecommendedWatcher,
}

impl ModeWatcher {
    pub fn start(path: PathBuf, tx: mpsc::Sender<()>) -> Result<Self> {
        let parent = path.parent().unwrap_or(&path).to_path_buf();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<NotifyEvent>| {
            let Ok(event) = res else { return };
            let relevant = matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
                && event.paths.iter().any(|p| p.ends_with("modes.toml"));
            if relevant {
                let _ = tx.blocking_send(());
            }
        })?;
        watcher.watch(&parent, RecursiveMode::NonRecursive)?;
        info!(dir = %parent.display(), "Watching {} for changes to modes.toml; edits there are loaded without a restart", parent.display());
        Ok(Self { _watcher: watcher })
    }
}

// ── ModeManager ────────────────────────────────────────────────────────────

pub struct ModeManager {
    bus: EventBus,
    pub_bus: EventBus,
    state: StateStore,
    location: LocationConfig,
    modes_path: PathBuf,
    startup_delay_secs: u64,
    answers: CoreAnswers,
    /// Where what modes.toml's load leaves out is reported.
    alerts: Option<crate::alerts::AlertsHandle>,
}

/// The longest the mode loop sleeps before it looks at the clock again.
const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// How often every mode is worked out again from the sun with no transition
/// due: the daily refresh of "today" times, and anything missed.
const RECONCILE_EVERY: Duration = Duration::from_secs(3600);

/// How long to sleep towards a transition `until` away: no more than a
/// minute, so a clock that steps is noticed within one.
fn nap(until: Duration) -> Duration {
    until.min(LOOK_AGAIN)
}

impl ModeManager {
    pub fn new(
        bus: EventBus,
        pub_bus: EventBus,
        state: StateStore,
        location: LocationConfig,
        modes_path: PathBuf,
        startup_delay_secs: u64,
    ) -> Self {
        Self {
            bus,
            pub_bus,
            state,
            location,
            modes_path,
            startup_delay_secs,
            answers: CoreAnswers::none(),
            alerts: None,
        }
    }

    /// Report the modes a load of modes.toml leaves out as alerts.
    pub fn with_alerts(mut self, alerts: crate::alerts::AlertsHandle) -> Self {
        self.alerts = Some(alerts);
        self
    }

    /// Say what modes.toml's last load left out ([`crate::config_problems`]).
    fn report_problems(&self) {
        if let Some(a) = &self.alerts {
            a.set_config_problems(
                &crate::config_problems::file_name(&self.modes_path, "modes.toml"),
                crate::config_problems::mode_problems(&self.modes_path),
            );
        }
    }

    /// Where how each command went is said (its `cmd/result`).
    pub fn with_answers(mut self, answers: CoreAnswers) -> Self {
        self.answers = answers;
        self
    }

    pub async fn start(self) {
        if let Err(e) = ensure_default_modes(&self.modes_path) {
            warn!(path = %self.modes_path.display(), error = %e, "Could not add the built-in day and night modes to {}: {e}. homeCore goes on with the modes the file already has", self.modes_path.display());
        }

        let mut modes = match load_modes(&self.modes_path) {
            Ok(m) => m,
            Err(e) => {
                warn!(path = %self.modes_path.display(), error = %e, "Could not load modes from {}: {e}. homeCore starts with no modes; fix the file and it is loaded again when saved", self.modes_path.display());
                vec![]
            }
        };
        self.report_problems();

        // Listening for commands from the start: subscribed only after the
        // wait below, a command sent meanwhile (a rule's SetMode at startup)
        // was never seen, and never answered.
        let mut bus_rx = self.bus.subscribe();
        let mut early: Vec<(String, Vec<u8>)> = Vec::new();

        // Wait for plugins to connect and subscribe before publishing initial
        // mode states.  Without this delay, commands triggered by the initial
        // state (e.g. "mode_night on → turn on wled_deck") are published before
        // the plugin has subscribed to its cmd topic and are silently dropped.
        // Mode commands that come meanwhile are kept, and carried out once
        // the modes have their state.
        if self.startup_delay_secs > 0 {
            info!(
                secs = self.startup_delay_secs,
                "Modes wait {} s for plugins to connect before setting their starting state, so commands they trigger are not lost; mode commands sent meanwhile are kept and carried out after",
                self.startup_delay_secs
            );
            let wait = tokio::time::sleep(Duration::from_secs(self.startup_delay_secs));
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    _ = &mut wait => break,
                    event = bus_rx.recv() => match event {
                        Ok(Event::MqttMessage { topic, payload, .. }) => {
                            if let Some(mode_id) = parse_mode_cmd_topic(&topic) {
                                early.push((mode_id, payload));
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Mode manager fell behind the event bus by {n} events while starting; any mode commands among them are lost and must be sent again");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    },
                }
            }
        }

        // Set correct on/off state after plugins are ready.
        self.apply_initial_states(&modes).await;
        for (mode_id, payload) in early {
            self.command(&mode_id, &payload, &mut modes).await;
        }

        let (reload_tx, mut reload_rx) = mpsc::channel::<()>(4);
        let _watcher = ModeWatcher::start(self.modes_path.clone(), reload_tx)
            .map_err(|e| warn!(path = %self.modes_path.display(), error = %e, "Could not watch {} for changes: {e}. Edits to it take effect only after homeCore restarts", self.modes_path.display()))
            .ok();

        info!(
            modes = modes.len(),
            "Mode manager started with {} modes from {}",
            modes.len(),
            self.modes_path.display()
        );

        let mut reconciled = tokio::time::Instant::now();
        loop {
            let (sleep_dur, next_transition) = self.compute_sleep(&modes);

            tokio::select! {
                // ── Solar transition ──────────────────────────────────────
                // The wait is worked out from the wall clock and slept on
                // one that never steps. Slept in one piece, hours long, a
                // clock put right meanwhile (a board with no clock of its
                // own that started three hours behind, a machine paused)
                // left the mode that much late; a clock put back flipped
                // it early, and the reconcile below flipped it back. So
                // the clock is looked at again every minute, and a mode
                // flips only once the clock says its time has come.
                _ = tokio::time::sleep(nap(sleep_dur)) => {
                    let due = next_transition
                        .as_ref()
                        .is_some_and(|(at, _, _)| hc_time::now_local() >= *at);
                    if !due && reconciled.elapsed() < RECONCILE_EVERY {
                        continue;
                    }
                    reconciled = tokio::time::Instant::now();
                    if let (true, Some((_, ref mode_id, new_on))) = (due, &next_transition) {
                        self.flip_mode(mode_id, *new_on, &modes).await;
                    }
                    // Reconcile every mode against the current solar position.
                    // Handles the simultaneous-edge case (e.g. sunset =
                    // mode_day OFF + mode_night ON, where next_solar_transition
                    // surfaces only one of the two candidates), plus DST jumps,
                    // NTP slews, missed wakes, and the daily refresh of
                    // "today" times — replaces the previous midnight-only
                    // refresh.
                    //
                    self.apply_initial_states(&modes).await;
                }

                // ── modes.toml changed on disk ────────────────────────────
                _ = reload_rx.recv() => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    while reload_rx.try_recv().is_ok() {} // drain extras
                    match load_modes(&self.modes_path) {
                        Ok(new_modes) => {
                            self.handle_reload(&modes, &new_modes).await;
                            modes = new_modes;
                        }
                        Err(e) => warn!(path = %self.modes_path.display(), error = %e, "{} changed but could not be read: {e}. homeCore keeps the modes it had; fix the file and save it again", self.modes_path.display()),
                    }
                    self.report_problems();
                }

                // ── Event bus: offset-change commands ─────────────────────
                event = bus_rx.recv() => {
                    match event {
                        Ok(Event::MqttMessage { topic, payload, .. }) => {
                            if let Some(mode_id) = parse_mode_cmd_topic(&topic) {
                                self.command(&mode_id, &payload, &mut modes).await;
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Mode manager fell behind the event bus by {n} events; any mode commands among them are lost and must be sent again");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }

    // ── Private helpers ────────────────────────────────────────────────────

    fn compute_sleep(
        &self,
        modes: &[ModeConfig],
    ) -> (Duration, Option<(chrono::DateTime<Tz>, String, bool)>) {
        let next = next_solar_transition(modes, self.location.latitude, self.location.longitude);
        let duration = next
            .as_ref()
            .and_then(|(dt, _, _)| (*dt - hc_time::now_local()).to_std().ok())
            .unwrap_or(Duration::from_secs(3600));
        (duration, next)
    }

    /// Determine and write the correct on/off state for every mode right now.
    ///
    /// Called at startup and after every solar wake. Re-deriving from solar
    /// position is what makes the simultaneous-edge case (two inverse modes
    /// sharing a transition instant) self-heal: regardless of which single
    /// candidate `next_solar_transition` surfaced, every mode ends up in the
    /// correct state for the current moment.
    async fn apply_initial_states(&self, modes: &[ModeConfig]) {
        let now = hc_time::now_local();
        let today = now.date_naive();
        let now_time = now.time();
        let lat = self.location.latitude;
        let lon = self.location.longitude;

        for mode in modes {
            match mode.kind {
                ModeKind::Solar => {
                    let Some((on_edge, off_edge)) = mode.solar_window() else {
                        continue;
                    };
                    let on = solar_mode_is_on(lat, lon, today, now_time, on_edge, off_edge)
                        .unwrap_or(false);
                    let _ = self.write_mode_state(mode, on, None).await;
                }
                ModeKind::Manual => {
                    // Only initialise if device doesn't exist yet.
                    if let Ok(None) = self.state.get_device(&mode.id).await {
                        let _ = self.write_mode_state(mode, false, None).await;
                    }
                }
            }
        }
    }

    async fn flip_mode(&self, mode_id: &str, new_on: bool, modes: &[ModeConfig]) {
        if let Some(mode) = modes.iter().find(|m| m.id == mode_id) {
            info!(
                mode_id,
                on = new_on,
                "Mode {mode_id} turns {} at its sun time",
                if new_on { "on" } else { "off" }
            );
            let _ = self.write_mode_state(mode, new_on, None).await;
        }
    }

    /// Persist the device state for a mode and publish `DeviceStateChanged`.
    /// An error (also warned of here) when it couldn't be saved.
    async fn write_mode_state(
        &self,
        mode: &ModeConfig,
        on: bool,
        change: Option<DeviceChange>,
    ) -> CmdOutcome {
        let today = hc_time::now_local().date_naive();
        let lat = self.location.latitude;
        let lon = self.location.longitude;

        let mut dev = match self.state.get_device(&mode.id).await {
            Ok(Some(d)) => d,
            _ => hc_types::device::DeviceState::new(&mode.id, &mode.name, MODE_PLUGIN_ID),
        };
        // A mode is the only device family in the house that registered with
        // no `device_type` at all, so every client filtering or ranking by
        // type skipped it — the two devices reporting nothing in the reference
        // house were both modes.
        if dev.device_type.is_none() {
            dev.device_type = Some("mode".to_string());
        }

        let previous = dev.attributes.clone();
        dev.attributes.insert("on".into(), json!(on));
        dev.attributes
            .insert("kind".into(), json!(mode.kind.as_str()));

        if mode.kind == ModeKind::Solar {
            dev.attributes
                .insert("on_offset_minutes".into(), json!(mode.on_offset_minutes));
            dev.attributes
                .insert("off_offset_minutes".into(), json!(mode.off_offset_minutes));

            if let (Some(on_ev), Some(off_ev)) = (mode.on_event, mode.off_event) {
                // Base times (no offset) — for human reference in TUI.
                if let Some(t) = solar_event_time(lat, lon, today, off_ev, 0) {
                    let key = if off_ev == SunEventType::Sunrise {
                        "sunrise_today"
                    } else {
                        "sunset_today"
                    };
                    dev.attributes.insert(key.into(), json!(fmt_time(t)));
                }
                if let Some(t) = solar_event_time(lat, lon, today, on_ev, 0) {
                    let key = if on_ev == SunEventType::Sunset {
                        "sunset_today"
                    } else {
                        "sunrise_today"
                    };
                    dev.attributes.insert(key.into(), json!(fmt_time(t)));
                }
                // Effective times (with offset applied) — what the scheduler actually uses.
                if let Some(t) = solar_event_time(lat, lon, today, on_ev, mode.on_offset_minutes) {
                    dev.attributes
                        .insert("effective_on".into(), json!(fmt_time(t)));
                }
                if let Some(t) = solar_event_time(lat, lon, today, off_ev, mode.off_offset_minutes)
                {
                    dev.attributes
                        .insert("effective_off".into(), json!(fmt_time(t)));
                }
            }
        }

        dev.last_seen = chrono::Utc::now();
        dev.available = true;
        let change = change.unwrap_or_else(|| DeviceChange::homecore("mode_manager"));
        dev.last_change = Some(change.clone());

        if let Err(e) = crate::glue::upsert_device_with_schema(&self.state, &dev).await {
            warn!(device_id = %mode.id, error = %e, "Could not save the state of mode {}: {e}. The change is not applied and the command fails", mode.id);
            return Err(CmdFailure::internal(format!(
                "could not save the mode's state: {e}"
            )));
        }

        let current = dev.attributes;
        let changed: Vec<String> = current
            .keys()
            .filter(|k| previous.get(*k) != current.get(*k))
            .chain(previous.keys().filter(|k| !current.contains_key(*k)))
            .cloned()
            .collect();

        // Fire mode_changed events so Trigger::ModeChanged rules can react.
        if changed.contains(&"on".to_string()) {
            // First-class event for activity stream and filtering.
            let _ = self.pub_bus.publish(Event::ModeChanged {
                timestamp: chrono::Utc::now(),
                mode_id: mode.id.clone(),
                mode_name: mode.name.clone(),
                on,
            });
            // Keep the Custom event for backward compatibility with existing
            // Trigger::ModeChanged rules that match on event_type == "mode_changed".
            let _ = self.pub_bus.publish(Event::Custom {
                timestamp: chrono::Utc::now(),
                event_type: "mode_changed".to_string(),
                payload: json!({ "mode_id": mode.id, "on": on }),
            });
        }

        // Nothing changed, nothing to say. Every sun mode is written again at
        // each sunrise, sunset and start; announcing those made a rule on
        // "the night mode changed" (no attribute named) run again each time.
        if changed.is_empty() {
            return Ok(());
        }
        let _ = self.pub_bus.publish(Event::DeviceStateChanged {
            timestamp: chrono::Utc::now(),
            device_id: mode.id.clone(),
            device_name: Some(mode.name.clone()),
            previous,
            current,
            changed,
            change,
        });
        Ok(())
    }

    /// A command on a mode's topic, carried out and answered. A command that
    /// does nothing says so: a rule's SetMode to a mode that follows the sun,
    /// or to a mode that isn't there, did nothing quietly. How it went is the
    /// command's `cmd/result`.
    async fn command(&self, mode_id: &str, payload: &[u8], modes: &mut [ModeConfig]) {
        let done = match serde_json::from_slice::<serde_json::Value>(
            &crate::glue::action_as_command(payload),
        ) {
            Ok(v) => self.handle_mode_cmd(mode_id, &v, modes).await,
            Err(e) => Err(CmdFailure::bad_payload(format!("not JSON: {e}"))),
        };
        self.answers.answer(mode_id, payload, done);
    }

    /// Handle commands arriving on the event bus.
    ///
    /// For **solar** modes: handles `on_offset_minutes` / `off_offset_minutes`
    /// and writes back to `modes.toml`.
    ///
    /// For **manual** modes: handles `{ "command": "on|off|toggle" }` and
    /// `{ "on": bool }` payloads to change mode state directly.
    async fn handle_mode_cmd(
        &self,
        mode_id: &str,
        cmd: &serde_json::Value,
        modes: &mut [ModeConfig],
    ) -> CmdOutcome {
        let Some(mode_idx) = modes.iter().position(|m| m.id == mode_id) else {
            return Err(CmdFailure::not_found(format!(
                "there is no mode {mode_id} in modes.toml"
            )));
        };
        let mode = &modes[mode_idx];

        // ── Manual mode: on / off / toggle ────────────────────────────────
        if mode.kind == ModeKind::Manual {
            // Determine desired new state.
            let current_on = self
                .state
                .get_device(mode_id)
                .await
                .ok()
                .flatten()
                .and_then(|d| d.attributes.get("on").and_then(|v| v.as_bool()))
                .unwrap_or(false);

            let new_on = if let Some(command) = cmd.get("command").and_then(|v| v.as_str()) {
                match command {
                    "on" => Some(true),
                    "off" => Some(false),
                    "toggle" => Some(!current_on),
                    _ => None,
                }
            } else {
                cmd.get("on").and_then(|v| v.as_bool())
            };

            let Some(on) = new_on else {
                return Err(CmdFailure::bad_payload(
                    "a manual mode takes {\"command\": \"on\" | \"off\" | \"toggle\"} or {\"on\": true | false}",
                ));
            };
            info!(
                mode_id,
                on,
                "Mode {mode_id} turned {} by a command",
                if on { "on" } else { "off" }
            );
            let mode_cfg = modes[mode_idx].clone();
            let change = extract_change_from_command_payload(cmd).unwrap_or_default();
            return self.write_mode_state(&mode_cfg, on, Some(change)).await;
        }

        // ── Solar mode: offset changes ────────────────────────────────────
        let mode = &mut modes[mode_idx];
        let mut changed = false;
        if let Some(v) = cmd.get("on_offset_minutes").and_then(|v| v.as_i64()) {
            mode.on_offset_minutes = v as i32;
            changed = true;
        }
        if let Some(v) = cmd.get("off_offset_minutes").and_then(|v| v.as_i64()) {
            mode.off_offset_minutes = v as i32;
            changed = true;
        }

        if !changed {
            return Err(CmdFailure::unsupported(
                "a mode that follows the sun is turned on and off by it: it takes on_offset_minutes and off_offset_minutes only",
            ));
        }
        info!(
            mode_id,
            on_off = mode.on_offset_minutes,
            off_off = mode.off_offset_minutes,
            "Mode {mode_id} sun offsets changed by a command: on {} min, off {} min; saving them to modes.toml",
            mode.on_offset_minutes,
            mode.off_offset_minutes
        );
        // Write back to modes.toml — watcher will reload and reschedule.
        // Only this mode's entry: `modes` holds the valid ones alone.
        // Not written, the change is lost at the next reload or restart:
        // the command failed, though today's times follow it until then.
        let written = replace_mode(&self.modes_path, &modes[mode_idx]).map_err(|e| {
            CmdFailure::internal(format!(
                "could not write the new offsets to modes.toml: {e}"
            ))
        });
        // The reload that follows sees the config it already has (changed
        // in place above), so it wouldn't touch the device: today's on and
        // off times are worked out again here, and the state with them.
        let mode_cfg = modes[mode_idx].clone();
        if let Some((on_edge, off_edge)) = mode_cfg.solar_window() {
            let now = hc_time::now_local();
            let on = solar_mode_is_on(
                self.location.latitude,
                self.location.longitude,
                now.date_naive(),
                now.time(),
                on_edge,
                off_edge,
            )
            .unwrap_or(false);
            let change = extract_change_from_command_payload(cmd).unwrap_or_default();
            self.write_mode_state(&mode_cfg, on, Some(change)).await?;
        }
        written
    }

    /// Reconcile running modes against a freshly loaded config.
    async fn handle_reload(&self, old: &[ModeConfig], new: &[ModeConfig]) {
        // Deleted modes → remove device from state store.
        for old_mode in old {
            if !new.iter().any(|m| m.id == old_mode.id) {
                info!(mode_id = %old_mode.id, "Mode {} is no longer in modes.toml; removing its device", old_mode.id);
                if let Err(e) = self.state.delete_device(&old_mode.id).await {
                    warn!(mode_id = %old_mode.id, error = %e,
                        "Could not remove the device of deleted mode {}: {e}. It stays until removed by hand", old_mode.id);
                }
            }
        }

        // New or changed modes → recompute and apply state.
        let now = hc_time::now_local();
        let today = now.date_naive();
        let now_time = now.time();
        let lat = self.location.latitude;
        let lon = self.location.longitude;

        for new_mode in new {
            let existed = old.iter().any(|m| m.id == new_mode.id);
            let changed = old.iter().any(|m| m.id == new_mode.id && m != new_mode);
            if !existed || changed {
                let on = match new_mode.kind {
                    ModeKind::Solar => {
                        if let Some((on_edge, off_edge)) = new_mode.solar_window() {
                            solar_mode_is_on(lat, lon, today, now_time, on_edge, off_edge)
                                .unwrap_or(false)
                        } else {
                            false
                        }
                    }
                    ModeKind::Manual => {
                        // For a new manual mode start off; preserve existing state if just config changed.
                        if existed {
                            self.state
                                .get_device(&new_mode.id)
                                .await
                                .ok()
                                .flatten()
                                .and_then(|d| d.attributes.get("on").and_then(|v| v.as_bool()))
                                .unwrap_or(false)
                        } else {
                            false
                        }
                    }
                };
                let _ = self.write_mode_state(new_mode, on, None).await;
            }
        }
    }
}

// ── Topic parsing ──────────────────────────────────────────────────────────

fn parse_mode_cmd_topic(topic: &str) -> Option<String> {
    hc_types::device_id::cmd_for_prefix(topic, MODE_PREFIX)
}

// ── Formatting ─────────────────────────────────────────────────────────────

fn fmt_time(t: chrono::NaiveTime) -> String {
    format!("{:02}:{:02}", t.hour(), t.minute())
}

#[cfg(test)]
mod tests {
    //! Tests pin `solar_mode_is_on` behavior at boundary instants —
    //! sunrise/sunset edges and overnight wraps. Solar event times
    //! are computed deterministically from lat/lon/date, so the
    //! expected `on/off` is checkable by inspection: pick a `now_time`
    //! relative to the day's actual sunrise/sunset and assert.
    //!
    //! Closes the MODE-1 simultaneous-edge follow-up — mode_manager
    //! had no existing test scaffold; adding one required only that
    //! `solar_mode_is_on` accept `now_time` as a parameter (TZ-1.d).
    use super::*;
    use chrono::NaiveDate;
    use hc_types::rule::SunEventType;
    // Washington, DC — same coordinates as the default config so
    // expected sunrise/sunset numbers match what users see.
    const LAT: f64 = 38.9072;
    const LON: f64 = -77.0369;

    fn naive_time(h: u32, m: u32) -> chrono::NaiveTime {
        chrono::NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    /// The wait for a sun time was slept in one piece, worked out from the
    /// wall clock and slept on one that never steps: hours long, so a clock
    /// put right meanwhile (a board started three hours behind) left the
    /// mode that much late. The clock is looked at again within a minute.
    #[test]
    fn the_wait_for_a_sun_time_looks_at_the_clock_every_minute() {
        assert_eq!(nap(Duration::from_secs(8 * 3600)), Duration::from_secs(60));
        assert_eq!(nap(Duration::from_secs(60)), Duration::from_secs(60));
        // The last stretch is slept exactly, so the mode flips on time.
        assert_eq!(
            nap(Duration::from_millis(12_345)),
            Duration::from_millis(12_345)
        );
        assert_eq!(nap(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn day_mode_on_during_daylight() {
        // 2026-06-21 (summer solstice) — high noon DC is unambiguously
        // between sunrise and sunset. Use UTC noon so we don't have to
        // think about offsets; solar_event_time returns UTC times for
        // sun position, which is what the rest of the function compares
        // against.
        let date = NaiveDate::from_ymd_opt(2026, 6, 21).unwrap();
        let on = solar_mode_is_on(
            LAT,
            LON,
            date,
            naive_time(16, 0), // noon EDT ≈ 16:00 UTC
            SolarEdge::new(SunEventType::Sunrise, 0),
            SolarEdge::new(SunEventType::Sunset, 0),
        );
        assert_eq!(on, Some(true), "day mode should be ON at solar noon");
    }

    #[test]
    fn night_mode_on_during_overnight_window() {
        // mode_night uses inverse events: ON at sunset, OFF at sunrise.
        // 03:00 UTC mid-summer is well after sunset and before sunrise
        // — overnight window is active.
        let date = NaiveDate::from_ymd_opt(2026, 6, 21).unwrap();
        let on = solar_mode_is_on(
            LAT,
            LON,
            date,
            naive_time(3, 0),
            SolarEdge::new(SunEventType::Sunset, 0),
            SolarEdge::new(SunEventType::Sunrise, 0),
        );
        assert_eq!(on, Some(true), "night mode should be ON at 03:00 UTC");
    }

    #[test]
    fn simultaneous_edge_admits_mode_on_at_boundary() {
        // The bug MODE-1 surfaced: at the exact transition instant, an
        // off-by-one in the `>` vs `>=` comparison would leave the
        // about-to-flip mode in the wrong state for one tick. With the
        // `>= on_t` rule, a mode whose ON window starts NOW is reported
        // active immediately, not on the next tick.
        //
        // Construct a same-day window (on=sunrise, off=sunset) and ask
        // at exactly the day's computed sunrise time. Expected: ON.
        let date = NaiveDate::from_ymd_opt(2026, 6, 21).unwrap();
        let sunrise = solar_event_time(LAT, LON, date, SunEventType::Sunrise, 0).unwrap();
        let on_at_edge = solar_mode_is_on(
            LAT,
            LON,
            date,
            sunrise,
            SolarEdge::new(SunEventType::Sunrise, 0),
            SolarEdge::new(SunEventType::Sunset, 0),
        );
        assert_eq!(
            on_at_edge,
            Some(true),
            "mode whose ON window starts at `now` must be reported active at the boundary"
        );
    }

    #[test]
    fn dst_jump_doesnt_skew_solar_eval() {
        // DST jumps the wall clock by one hour but solar position
        // doesn't care — `solar_event_time` returns a UTC `NaiveTime`
        // and we feed in a UTC `now_time`. The test pins that the
        // function's "is now between on and off" answer is identical
        // for two days bracketing a DST transition (March 8 2026 is
        // US spring-forward) when called with the same UTC instant.
        //
        // This is a regression guard: any future "convenience"
        // refactor that introduces a `chrono::Local` somewhere
        // inside the helper would skew here.
        let pre = NaiveDate::from_ymd_opt(2026, 3, 7).unwrap();
        let post = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        let probe = naive_time(17, 0); // mid-afternoon UTC, daytime both days
        let pre_on = solar_mode_is_on(
            LAT,
            LON,
            pre,
            probe,
            SolarEdge::new(SunEventType::Sunrise, 0),
            SolarEdge::new(SunEventType::Sunset, 0),
        );
        let post_on = solar_mode_is_on(
            LAT,
            LON,
            post,
            probe,
            SolarEdge::new(SunEventType::Sunrise, 0),
            SolarEdge::new(SunEventType::Sunset, 0),
        );
        assert_eq!(
            pre_on, post_on,
            "DST transition shouldn't change the answer for the same UTC probe time"
        );
    }

    fn guest_mode_with_a_bare_id() -> ModeConfig {
        ModeConfig {
            id: "mode_guest".into(),
            name: "Guest".into(),
            kind: ModeKind::Manual,
            on_event: None,
            off_event: None,
            on_offset_minutes: 0,
            off_offset_minutes: 0,
        }
    }

    /// The mode manager reports the modes modes.toml's load leaves out, and
    /// that none are once the file is fixed.
    #[tokio::test]
    async fn a_mode_left_out_is_reported_until_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.toml");
        ensure_default_modes(&path).unwrap();
        let mut all = read_modes_file(&path).unwrap();
        all.push(guest_mode_with_a_bare_id());
        write_modes(&path, &all).unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let alerts = crate::alerts::AlertsHandle::new();
        let manager = ModeManager::new(
            EventBus::new(16),
            EventBus::new(16),
            state,
            LocationConfig::default(),
            path.clone(),
            0,
        )
        .with_alerts(alerts.clone());
        manager.report_problems();
        let p = alerts.list_config_problems();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].entry, "mode_guest");
        assert_eq!(p[0].fix, "use core.mode_guest");

        all.retain(|m| m.id != "mode_guest");
        write_modes(&path, &all).unwrap();
        manager.report_problems();
        assert!(alerts.list_config_problems().is_empty());
    }

    /// A mode left out for its id stays in `modes.toml` "to be fixed there":
    /// changing another mode's offset rewrote the file from the valid modes
    /// alone and dropped it.
    #[tokio::test]
    async fn an_offset_change_keeps_a_mode_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.toml");
        ensure_default_modes(&path).unwrap();
        let mut all = read_modes_file(&path).unwrap();
        all.push(guest_mode_with_a_bare_id());
        write_modes(&path, &all).unwrap();

        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let manager = ModeManager::new(
            EventBus::new(16),
            EventBus::new(16),
            state,
            LocationConfig::default(),
            path.clone(),
            0,
        );
        let mut modes = load_modes(&path).unwrap();
        assert!(!modes.iter().any(|m| m.id == "mode_guest"), "left out");
        manager
            .handle_mode_cmd(
                MODE_NIGHT_ID,
                &json!({ "on_offset_minutes": 15 }),
                &mut modes,
            )
            .await
            .expect("an offset is taken");

        let written = read_modes_file(&path).unwrap();
        assert!(
            written.iter().any(|m| m.id == "mode_guest"),
            "the entry left out is still in the file: {written:?}"
        );
        let night = written.iter().find(|m| m.id == MODE_NIGHT_ID).unwrap();
        assert_eq!(night.on_offset_minutes, 15, "the change is written");
    }

    /// A mode command that does nothing said nothing: a rule's SetMode to a
    /// mode that follows the sun, to a mode that isn't there, or with a
    /// command a manual mode doesn't take. Each is now an error the manager
    /// warns of; one it carries out is not.
    #[tokio::test]
    async fn a_mode_command_that_does_nothing_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.toml");
        ensure_default_modes(&path).unwrap();
        append_mode(
            &path,
            ModeConfig {
                id: "core.mode_guest".into(),
                ..guest_mode_with_a_bare_id()
            },
        )
        .unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let manager = ModeManager::new(
            EventBus::new(16),
            EventBus::new(16),
            state.clone(),
            LocationConfig::default(),
            path.clone(),
            0,
        );
        let mut modes = load_modes(&path).unwrap();
        let on = json!({ "command": "on" });

        let sun = manager
            .handle_mode_cmd(MODE_NIGHT_ID, &on, &mut modes)
            .await
            .unwrap_err();
        assert!(sun.to_string().contains("follows the sun"), "{sun}");
        assert!(manager
            .handle_mode_cmd("core.mode_ghost", &on, &mut modes)
            .await
            .is_err());
        assert!(manager
            .handle_mode_cmd("core.mode_guest", &json!({ "command": "up" }), &mut modes)
            .await
            .is_err());

        manager
            .handle_mode_cmd("core.mode_guest", &on, &mut modes)
            .await
            .expect("a manual mode turns on");
        let guest = state.get_device("core.mode_guest").await.unwrap().unwrap();
        assert_eq!(guest.attributes.get("on"), Some(&json!(true)));
    }

    /// The loop itself, on a clock that is run forward: waking from its
    /// minute's sleep with no sun time come, it changes nothing (it used to
    /// flip the mode whenever its sleep ended, whatever the clock said), and
    /// once an hour it works every mode out again and puts right one that is
    /// wrong.
    #[tokio::test(start_paused = true)]
    async fn the_mode_loop_leaves_modes_alone_between_sun_times_and_puts_them_right_each_hour() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let manager = ModeManager::new(
            EventBus::new(64),
            EventBus::new(64),
            state.clone(),
            LocationConfig::default(),
            dir.path().join("modes.toml"),
            0,
        );
        let running = tokio::spawn(manager.start());
        let night_is = |state: StateStore| async move {
            let d = state.get_device(MODE_NIGHT_ID).await.unwrap()?;
            d.attributes.get("on").and_then(|v| v.as_bool())
        };
        // Real time for the store's writes, a millisecond of the test's
        // clock a turn: far from the loop's minute.
        let settle = || async {
            std::thread::sleep(Duration::from_millis(2));
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        let mut right = None;
        for _ in 0..2500 {
            right = night_is(state.clone()).await;
            if right.is_some() {
                break;
            }
            settle().await;
        }
        let right = right.expect("the loop gives the night mode its state at start");

        // Someone (a write gone wrong, a missed wake) leaves it wrong.
        let mut d = state.get_device(MODE_NIGHT_ID).await.unwrap().unwrap();
        d.attributes.insert("on".into(), json!(!right));
        state.upsert_device(&d).await.unwrap();

        // Thirty wakes later nothing has been touched: no sun time has come
        // by the real clock, and the hour is not up. (Only a sunrise or
        // sunset in the very milliseconds this test runs would say otherwise.)
        tokio::time::sleep(Duration::from_secs(30 * 60)).await;
        settle().await;
        assert_eq!(night_is(state.clone()).await, Some(!right));

        // Past the hour it is worked out again.
        tokio::time::sleep(Duration::from_secs(31 * 60)).await;
        let mut now = None;
        for _ in 0..2500 {
            now = night_is(state.clone()).await;
            if now == Some(right) {
                break;
            }
            settle().await;
        }
        assert_eq!(now, Some(right), "put right at the hourly look");
        running.abort();
    }

    #[test]
    fn replacing_a_mode_keeps_the_others_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.toml");
        ensure_default_modes(&path).unwrap();
        let mut all = read_modes_file(&path).unwrap();
        all.push(guest_mode_with_a_bare_id());
        write_modes(&path, &all).unwrap();
        let mut day = default_mode_day();
        day.name = "Daytime".into();
        replace_mode(&path, &day).unwrap();
        let written = read_modes_file(&path).unwrap();
        assert_eq!(written.len(), 3, "{written:?}");
        assert!(written
            .iter()
            .any(|m| m.id == MODE_DAY_ID && m.name == "Daytime"));
        let mut ghost = default_mode_day();
        ghost.id = "core.mode_ghost".into();
        assert!(replace_mode(&path, &ghost).is_err(), "no such mode");
    }
}
