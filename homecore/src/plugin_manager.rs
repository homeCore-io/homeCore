//! Plugin process manager with runtime start/stop/restart support.
//!
//! Replaces the fire-and-forget `plugin_launcher` with a `PluginManager` that
//! retains command channels to each plugin supervisor task, allowing runtime
//! lifecycle control via the REST API.
//!
//! Each `[[plugins]]` entry in `homecore.toml` gets its own supervisor
//! background task.  The supervisor:
//!
//! - Spawns the plugin binary as a child process.
//! - Restarts crashed plugins with exponential backoff (2 s → 60 s max).
//! - Resets backoff when a run lasts ≥ 60 seconds (healthy).
//! - Accepts `Start`, `Stop`, and `Restart` commands via an mpsc channel.
//! - Updates the shared `PluginRecord` in `AppState` on every status change.
//! - Emits `PluginStatusChanged` events on the internal bus.

use chrono::Utc;
use hc_core::EventBus;
use hc_types::event::Event;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::{mpsc, watch, RwLock};

/// How much of a dying plugin's output to keep for its obituary.
const EXIT_CONTEXT_LINES: usize = 12;

/// Drop ANSI colour from a captured line.
///
/// Plugins colour their output whether or not anyone is looking — piping the
/// stream does not stop it — and these lines end up in a JSON log field and on
/// a web page, where escape codes are noise at best and mojibake at worst. The
/// echo to our own stdout keeps its colour; only the copy we store is cleaned.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        // CSI: ESC '[' … final byte in @-~. Anything else after ESC is a short
        // escape whose next character is the whole of it.
        if let Some('[') = chars.next() {
            for f in chars.by_ref() {
                if ('@'..='~').contains(&f) {
                    break;
                }
            }
        }
    }
    out
}

/// Which of a child's two streams a reader task is draining.
enum OutputStream {
    Out(ChildStdout),
    Err(ChildStderr),
}
use tracing::{error, info, warn};

use hc_api::{PluginCommand, PluginCommandChannels, PluginRecord};

// ── Constants ──────────────────────────────────────────────────────────────

const MIN_BACKOFF: u64 = 2;
const MAX_BACKOFF: u64 = 60;
/// A run lasting at least this many seconds resets the backoff.
const HEALTHY_UPTIME: Duration = Duration::from_secs(60);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// How long a plugin has from launch to send its first heartbeat. The SDKs
/// send one as soon as their loop runs, so this is generous; until then the
/// plugin is "starting", never "active".
const CONNECT_GRACE: Duration = Duration::from_secs(120);
/// A plugin that has said nothing for this long has hung. The SDKs beat
/// every 60 s.
const SILENT_AFTER: Duration = Duration::from_secs(300);
/// How often the supervisor looks for a heartbeat.
const QUIET_CHECK: Duration = Duration::from_secs(5);

// ── Types ──────────────────────────────────────────────────────────────────

/// A resolved plugin entry ready for launching.
#[derive(Clone)]
pub struct PluginProcess {
    pub id: String,
    pub binary: PathBuf,
    pub config: PathBuf,
    pub enabled: bool,
}

/// Spawn supervisors for all configured plugins and register their command
/// channels in the shared `PluginCommandChannels` (accessible from API handlers).
pub async fn spawn_all(
    processes: Vec<PluginProcess>,
    plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
    plugin_commands: PluginCommandChannels,
    event_bus: EventBus,
    shutdown: watch::Receiver<bool>,
) {
    for p in processes {
        spawn_one(
            p,
            Arc::clone(&plugins),
            plugin_commands.clone(),
            event_bus.clone(),
            shutdown.clone(),
        )
        .await;
    }
}

/// Register a command channel and spawn a supervisor for a single plugin.
/// Used at boot by [`spawn_all`] and at runtime to activate a freshly-installed
/// plugin without a restart. The caller must have seeded the plugin's
/// `PluginRecord` (supervisor status updates are update-only).
pub async fn spawn_one(
    process: PluginProcess,
    plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
    plugin_commands: PluginCommandChannels,
    event_bus: EventBus,
    shutdown: watch::Receiver<bool>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<PluginCommand>(8);
    plugin_commands
        .write()
        .await
        .insert(process.id.clone(), cmd_tx);
    let task = tokio::spawn(supervise(process, cmd_rx, plugins, event_bus, shutdown));
    if let Ok(mut all) = SUPERVISORS.lock() {
        all.retain(|t| !t.is_finished());
        all.push(task);
    }
}

/// Every supervisor [`spawn_one`] started, so shutdown can wait for them.
static SUPERVISORS: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>> =
    std::sync::Mutex::new(Vec::new());

/// Wait, at most `within`, for every supervisor to end: after shutdown is
/// signalled each stops its plugin (asks, then kills). Core must not exit
/// before they have, or a plugin is never asked to stop, or never killed
/// when it ignores the asking, and runs on without it. Whether all ended.
pub async fn wait_for_supervisors(within: Duration) -> bool {
    let tasks = SUPERVISORS
        .lock()
        .map(|mut all| std::mem::take(&mut *all))
        .unwrap_or_default();
    tokio::time::timeout(within, async {
        for t in tasks {
            let _ = t.await;
        }
    })
    .await
    .is_ok()
}

/// Long enough for a supervisor to ask its plugin to stop and then kill it.
pub const STOP_ALL_WITHIN: Duration = Duration::from_secs(SHUTDOWN_GRACE.as_secs() * 2 + 1);

// ── Supervisor ─────────────────────────────────────────────────────────────

async fn supervise(
    entry: PluginProcess,
    mut cmd_rx: mpsc::Receiver<PluginCommand>,
    plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
    event_bus: EventBus,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff_secs: u64 = MIN_BACKOFF;
    let mut running = entry.enabled;

    // If not enabled, wait for a Start command.
    if !running {
        set_status(&plugins, &event_bus, &entry.id, "stopped").await;
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(PluginCommand::Start | PluginCommand::Restart) => {
                            running = true;
                            break;
                        }
                        Some(PluginCommand::Stop) => {} // already stopped
                        // Settings changed while stopped: it reads them when it starts.
                        Some(PluginCommand::Reload | PluginCommand::RestartIfRunning) => {}
                        None => return, // channel closed
                    }
                }
                _ = wait_for_shutdown(&mut shutdown) => return,
            }
        }
    }

    // Whether the last run went quiet: until it is heard from, a relaunch is
    // still "not responding", not "starting".
    let mut was_quiet = false;
    // Main supervisor loop — exits via break/return, not by mutating `running`.
    #[allow(clippy::while_immutable_condition)]
    while running {
        if shutdown_requested(&shutdown) {
            info!(
                plugin_id = %entry.id,
                "homeCore is shutting down, so {} is not started again",
                entry.id
            );
            break;
        }

        if !was_quiet {
            set_status(&plugins, &event_bus, &entry.id, "starting").await;
        }
        record_restart(&plugins, &entry.id).await;

        // Read binary/config from the plugin's record so an upgrade (which
        // rewrites the record + sends Restart) launches the NEW binary without
        // having to replace this supervisor. Falls back to the spawn-time entry.
        let (binary, config) = {
            let map = plugins.read().await;
            match map.get(&entry.id) {
                Some(r) => (
                    r.binary_path
                        .clone()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| entry.binary.clone()),
                    r.config_path
                        .clone()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| entry.config.clone()),
                ),
                None => (entry.binary.clone(), entry.config.clone()),
            }
        };

        info!(
            plugin_id = %entry.id,
            binary    = %binary.display(),
            config    = %config.display(),
            "Starting {} ({})",
            entry.id,
            binary.display()
        );

        let started_at = Instant::now();

        // Piped, not inherited, so a plugin that dies before it can talk to us
        // still gets to say why.
        //
        // A plugin's log lines normally reach core over MQTT, which is why they
        // show up in Administration › Logs. That channel needs the broker
        // address, which comes from the plugin's config — so the one class of
        // failure it can never carry is a failure to read that config. Those
        // lines went to core's own stdout via `inherit()`, which is to say into
        // the container's console, reachable only by someone who already
        // suspects the plugin and knows to run `docker logs`.
        //
        // hc-zwave spent the better part of an hour exiting 1 at uptime 0 on a
        // 60-second loop. It was saying "Failed to load config" with the
        // missing field and the path every single time. Core recorded
        // `code Some(1)` and nothing else, and the operator was left staring at
        // a plugin that was "offline" for no stated reason.
        let mut child = match Command::new(&binary)
            .arg(&config)
            // Core's own id: a plugin started this way stops if core is gone
            // without stopping it first, rather than running beside the next
            // core's copy (plugin-sdk-rs `SUPERVISED_ENV`).
            .env("HOMECORE_SUPERVISED", std::process::id().to_string())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                error!(
                    plugin_id = %entry.id,
                    binary    = %entry.binary.display(),
                    error     = %e,
                    "Could not start {}: running {} failed ({e}). Trying again in \
                     {backoff_secs} s; check the file is there and may be run",
                    entry.id,
                    binary.display()
                );
                set_status(&plugins, &event_bus, &entry.id, "offline").await;
                backoff_secs = (backoff_secs * 2).min(MAX_BACKOFF);
                match backoff_sleep(backoff_secs, &mut cmd_rx, &mut shutdown).await {
                    Backoff::Over => {}
                    Backoff::Stopped => {
                        set_status(&plugins, &event_bus, &entry.id, "stopped").await;
                        if !wait_while_stopped(&mut cmd_rx, &mut shutdown).await {
                            return;
                        }
                        backoff_secs = MIN_BACKOFF;
                    }
                    Backoff::Quit => break,
                }
                continue;
            }
        };

        // Drain both streams: echo to our own stdout so a terminal still shows
        // plugin output as it always did, and keep the last few lines so the
        // exit can be explained. Only the tail is kept — during a healthy run
        // these same lines arrive over MQTT, and logging them here too would
        // double every plugin's output in the stream.
        let tail = Arc::new(std::sync::Mutex::new(VecDeque::<String>::new()));
        // Until the plugin is heard from over MQTT its output is the only word
        // of it, so it goes into our log, where the app shows it. After that
        // the same lines arrive over MQTT and only the tail is kept.
        let heard = Arc::new(AtomicBool::new(false));
        let launched = Utc::now();
        for stream in [
            child.stdout.take().map(OutputStream::Out),
            child.stderr.take().map(OutputStream::Err),
        ]
        .into_iter()
        .flatten()
        {
            let tail = Arc::clone(&tail);
            let heard = Arc::clone(&heard);
            let plugin_id = entry.id.clone();
            tokio::spawn(async move {
                let mut lines = match stream {
                    OutputStream::Out(o) => {
                        BufReader::new(Box::pin(o) as Pin<Box<dyn AsyncRead + Send>>).lines()
                    }
                    OutputStream::Err(e) => {
                        BufReader::new(Box::pin(e) as Pin<Box<dyn AsyncRead + Send>>).lines()
                    }
                };
                while let Ok(Some(line)) = lines.next_line().await {
                    println!("{line}");
                    let line = strip_ansi(&line);
                    if !heard.load(Ordering::Relaxed) && !line.trim().is_empty() {
                        info!(plugin_id = %plugin_id, "{line}");
                    }
                    if let Ok(mut t) = tail.lock() {
                        if t.len() == EXIT_CONTEXT_LINES {
                            t.pop_front();
                        }
                        t.push_back(line);
                    }
                }
            });
        }

        // The plugin is now running.  PluginRegistered event (from MQTT
        // registration) will set status to "active" via the AppState background
        // task.  We just track uptime here.
        {
            let mut map = plugins.write().await;
            if let Some(rec) = map.get_mut(&entry.id) {
                rec.uptime_started = Some(Utc::now());
            }
        }

        // Wait for exit, command, or shutdown.
        let mut stopped_by_command = false;
        let mut went_quiet = false;
        // Why it ended, for the line that says it starts again.
        let mut ended = String::new();
        let mut asked = false;
        was_quiet = false;
        // A loop only so a Start while running is ignored without leaving
        // the wait: `continue` here used to relaunch the plugin beside the
        // copy already running, which was left orphaned.
        let uptime = 'wait: loop {
            tokio::select! {
                result = child.wait() => {
                    let uptime = started_at.elapsed();
                    match result {
                        Ok(status) if status.success() => {
                            ended = format!("it exited on its own (code 0) after {}", ago(uptime));
                            info!(plugin_id = %entry.id, uptime_secs = uptime.as_secs(), "{} exited on its own after {}, with no error", entry.id, ago(uptime));
                        }
                        Ok(status) => {
                            // The tail is the point: `code Some(1)` on its own has
                            // never told anyone anything.
                            let last = tail
                                .lock()
                                .map(|t| t.iter().cloned().collect::<Vec<_>>().join(" | "))
                                .unwrap_or_default();
                            let code = match status.code() {
                                Some(c) => format!("exit code {c}"),
                                None => {
                                    #[cfg(unix)]
                                    let signal = std::os::unix::process::ExitStatusExt::signal(&status)
                                        .map(|s| match s {
                                            9 => "signal 9 (killed: out of memory, or by someone)".to_string(),
                                            11 => "signal 11 (crashed)".to_string(),
                                            6 => "signal 6 (aborted)".to_string(),
                                            15 => "signal 15 (asked to stop by something other than homeCore)".to_string(),
                                            s => format!("signal {s}"),
                                        });
                                    #[cfg(not(unix))]
                                    let signal: Option<String> = None;
                                    signal.unwrap_or_else(|| "a signal".to_string())
                                }
                            };
                            ended = format!("it stopped with {code} after {}", ago(uptime));
                            warn!(
                                plugin_id = %entry.id,
                                code = ?status.code(),
                                uptime_secs = uptime.as_secs(),
                                output = %last,
                                "{} stopped with {code} after {}. Its last lines of output are in `output`",
                                entry.id,
                                ago(uptime)
                            );
                        }
                        Err(e) => {
                            ended = format!("homeCore lost track of its process ({e})");
                            error!(plugin_id = %entry.id, error = %e, "homeCore lost track of {}'s process: {e}. Starting it again", entry.id);
                        }
                    }
                    break 'wait uptime
                }
                why = gone_quiet(&plugins, &entry.id, launched, &heard) => {
                    // Running but silent is the worst way to fail: it looks fine.
                    // Say so, with what it printed, and start it again.
                    let last = tail
                        .lock()
                        .map(|t| t.iter().cloned().collect::<Vec<_>>().join(" | "))
                        .unwrap_or_default();
                    ended = format!("it {why} (after {})", ago(started_at.elapsed()));
                    warn!(
                        plugin_id = %entry.id,
                        output = %last,
                        "{} {why} ({} since it started); stopping it to start it again. Its last lines of output are in `output`",
                        entry.id,
                        ago(started_at.elapsed())
                    );
                    set_status(&plugins, &event_bus, &entry.id, "not_responding").await;
                    kill_child(&mut child, &entry.id).await;
                    went_quiet = true;
                    break 'wait started_at.elapsed()
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(PluginCommand::Stop) => {
                            info!(plugin_id = %entry.id, "Stopping {}, as asked", entry.id);
                            kill_child(&mut child, &entry.id).await;
                            stopped_by_command = true;
                            break 'wait started_at.elapsed()
                        }
                        Some(PluginCommand::Restart | PluginCommand::Reload | PluginCommand::RestartIfRunning) => {
                            info!(plugin_id = %entry.id, "Restarting {}, as asked (or its settings changed)", entry.id);
                            ended = "it was asked to restart".to_string();
                            asked = true;
                            kill_child(&mut child, &entry.id).await;
                            backoff_secs = MIN_BACKOFF;
                            break 'wait started_at.elapsed()
                        }
                        Some(PluginCommand::Start) => {
                            // Already running — ignore.
                            continue 'wait;
                        }
                        None => {
                            kill_child(&mut child, &entry.id).await;
                            return;
                        }
                    }
                }
                _ = wait_for_shutdown(&mut shutdown) => {
                    info!(plugin_id = %entry.id, "homeCore is shutting down; stopping {}", entry.id);
                    kill_child(&mut child, &entry.id).await;
                    set_status(&plugins, &event_bus, &entry.id, "stopped").await;
                    return;
                }
            }
        };

        if stopped_by_command {
            set_status(&plugins, &event_bus, &entry.id, "stopped").await;
            if !wait_while_stopped(&mut cmd_rx, &mut shutdown).await {
                return;
            }
            backoff_secs = MIN_BACKOFF;
            continue;
        }

        // Process exited on its own, or was stopped for going quiet — restart
        // with backoff. A quiet one keeps saying so until it is heard from.
        if !went_quiet {
            set_status(&plugins, &event_bus, &entry.id, "offline").await;
        }
        was_quiet = went_quiet;

        if uptime >= HEALTHY_UPTIME {
            backoff_secs = MIN_BACKOFF;
        } else {
            backoff_secs = (backoff_secs * 2).min(MAX_BACKOFF);
        }

        if asked {
            info!(plugin_id = %entry.id, backoff_secs, "Starting {} again in {backoff_secs} s", entry.id);
        } else {
            warn!(
                plugin_id = %entry.id,
                backoff_secs,
                reason = %ended,
                "Starting {} again in {backoff_secs} s: {ended}. A plugin that keeps stopping waits longer each time, up to {MAX_BACKOFF} s",
                entry.id
            );
        }
        match backoff_sleep(backoff_secs, &mut cmd_rx, &mut shutdown).await {
            Backoff::Over => {}
            Backoff::Stopped => {
                set_status(&plugins, &event_bus, &entry.id, "stopped").await;
                if !wait_while_stopped(&mut cmd_rx, &mut shutdown).await {
                    return;
                }
                backoff_secs = MIN_BACKOFF;
            }
            Backoff::Quit => break,
        }
    }
}

// ── Helpers ────────────────────────────────────────────────────────────────

/// Resolves only when a running plugin has gone quiet: no heartbeat within
/// [`CONNECT_GRACE`] of its launch, or none for [`SILENT_AFTER`] since its
/// last. Says which. Sets `heard` once one arrives.
async fn gone_quiet(
    plugins: &Arc<RwLock<HashMap<String, PluginRecord>>>,
    plugin_id: &str,
    launched: chrono::DateTime<Utc>,
    heard: &AtomicBool,
) -> &'static str {
    loop {
        tokio::time::sleep(QUIET_CHECK).await;
        let beat = plugins
            .read()
            .await
            .get(plugin_id)
            .and_then(|r| r.last_heartbeat)
            .filter(|t| *t >= launched);
        if let Some(why) = quiet(launched, beat, Utc::now()) {
            return why;
        }
        if beat.is_some() {
            heard.store(true, Ordering::Relaxed);
        }
    }
}

/// "45 s", "3 min", "2 h": how long, for a log line.
fn ago(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=119 => format!("{s} s"),
        120..=7199 => format!("{} min", s / 60),
        _ => format!("{} h", s / 3600),
    }
}

/// Whether a plugin launched at `launched`, last heard at `beat`, is quiet
/// `now`, and why.
fn quiet(
    launched: chrono::DateTime<Utc>,
    beat: Option<chrono::DateTime<Utc>>,
    now: chrono::DateTime<Utc>,
) -> Option<&'static str> {
    let past =
        |since: chrono::DateTime<Utc>, d: Duration| (now - since).to_std().is_ok_and(|e| e > d);
    match beat {
        None if past(launched, CONNECT_GRACE) => {
            Some("hasn't connected to homeCore's broker since it started")
        }
        Some(t) if past(t, SILENT_AFTER) => Some("has stopped answering homeCore's checks"),
        _ => None,
    }
}

/// Stop a plugin: ask first (SIGTERM), so it can leave what it controls
/// safe — hc-thermostat turns off the heaters it was running — and only kill
/// it (SIGKILL) if it hasn't gone within [`SHUTDOWN_GRACE`].
async fn kill_child(child: &mut tokio::process::Child, plugin_id: &str) {
    if ask_to_stop(child) {
        if let Ok(r) = tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await {
            if let Err(e) = r {
                warn!(
                    plugin_id,
                    error = %e,
                    "Asked {plugin_id} to stop, but could not wait for its process to end ({e}); \
                     it is taken as stopped"
                );
            }
            return;
        }
        warn!(
            plugin_id,
            "{plugin_id} did not stop within {} s of being asked (SIGTERM); killing it",
            SHUTDOWN_GRACE.as_secs()
        );
    }
    if let Err(e) = child.start_kill() {
        warn!(
            plugin_id,
            error = %e,
            "Could not kill {plugin_id}'s process ({e}); it may still be running. Check for a \
             leftover {plugin_id} process"
        );
    }
    match tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => warn!(
            plugin_id,
            error = %e,
            "Killed {plugin_id}, but could not wait for its process to end ({e}); it is taken \
             as stopped"
        ),
        Err(_) => warn!(
            plugin_id,
            "{plugin_id} did not end within {} s of being killed (SIGKILL); it may still be \
             running. Check for a leftover {plugin_id} process",
            SHUTDOWN_GRACE.as_secs()
        ),
    }
}

/// SIGTERM to a running child. False when there is no way to ask (not unix,
/// or it has already gone).
#[cfg(unix)]
fn ask_to_stop(child: &tokio::process::Child) -> bool {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    match child.id() {
        Some(pid) => kill(Pid::from_raw(pid as i32), Signal::SIGTERM).is_ok(),
        None => false,
    }
}

#[cfg(not(unix))]
fn ask_to_stop(_child: &tokio::process::Child) -> bool {
    false
}

/// Sleep for `secs`, but wake early on command or shutdown.
/// Returns `true` if the supervisor should continue, `false` to exit.
/// How a wait before relaunching a plugin ended.
#[derive(Debug, PartialEq)]
enum Backoff {
    /// The wait is over, or a Start, Restart or Reload cut it short: launch.
    Over,
    /// Stop arrived while waiting: the plugin stays stopped.
    Stopped,
    /// Core is shutting down, or the plugin was removed.
    Quit,
}

async fn backoff_sleep(
    secs: u64,
    cmd_rx: &mut mpsc::Receiver<PluginCommand>,
    shutdown: &mut watch::Receiver<bool>,
) -> Backoff {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(secs)) => Backoff::Over,
        cmd = cmd_rx.recv() => {
            match cmd {
                Some(PluginCommand::Start | PluginCommand::Restart | PluginCommand::Reload | PluginCommand::RestartIfRunning) => Backoff::Over,
                // A crash-looping plugin stopped by hand (or uninstalled, which
                // stops it first) used to be relaunched here regardless.
                Some(PluginCommand::Stop) => Backoff::Stopped,
                None => Backoff::Quit,
            }
        }
        _ = wait_for_shutdown(shutdown) => Backoff::Quit,
    }
}

/// Waits, stopped, for a Start or Restart. False when core is shutting down
/// or the plugin was removed, so the supervisor should end.
async fn wait_while_stopped(
    cmd_rx: &mut mpsc::Receiver<PluginCommand>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(PluginCommand::Start | PluginCommand::Restart) => return true,
                    Some(PluginCommand::Stop) => {} // already stopped
                    // Settings changed while stopped: it reads them when it starts.
                    Some(PluginCommand::Reload | PluginCommand::RestartIfRunning) => {}
                    None => return false,
                }
            }
            _ = wait_for_shutdown(shutdown) => return false,
        }
    }
}

async fn set_status(
    plugins: &Arc<RwLock<HashMap<String, PluginRecord>>>,
    event_bus: &EventBus,
    plugin_id: &str,
    new_status: &str,
) {
    let previous_status;
    {
        let mut map = plugins.write().await;
        if let Some(rec) = map.get_mut(plugin_id) {
            previous_status = rec.status.clone();
            if previous_status == new_status {
                return;
            }
            rec.status = new_status.to_string();
        } else {
            return;
        }
    }
    let now = Utc::now();
    let _ = event_bus.publish(Event::PluginStatusChanged {
        timestamp: now,
        plugin_id: plugin_id.to_string(),
        status: new_status.to_string(),
        previous_status,
    });
    // `plugin_offline` is its own event too, for whoever waits for just that.
    if new_status == "offline" {
        let _ = event_bus.publish(Event::PluginOffline {
            timestamp: now,
            plugin_id: plugin_id.to_string(),
        });
    }
}

async fn record_restart(plugins: &Arc<RwLock<HashMap<String, PluginRecord>>>, plugin_id: &str) {
    let mut map = plugins.write().await;
    if let Some(rec) = map.get_mut(plugin_id) {
        rec.restart_count += 1;
        rec.last_restart = Some(Utc::now());
    }
}

fn shutdown_requested(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow()
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if shutdown_requested(shutdown) {
        return;
    }
    loop {
        if shutdown.changed().await.is_err() {
            return;
        }
        if shutdown_requested(shutdown) {
            return;
        }
    }
}

#[cfg(test)]
mod output_capture_tests {
    use super::*;

    #[test]
    fn strips_colour_from_a_captured_line() {
        // A real hc-zwave line: tracing colours the level and the target even
        // when its stdout is a pipe.
        let raw = "\x1b[2m2026-08-06T21:21:12Z\x1b[0m \x1b[31mERROR\x1b[0m \
                   \x1b[2mhc_zwave\x1b[0m: Failed to load config";
        let clean = strip_ansi(raw);
        assert!(clean.contains("ERROR"));
        assert!(clean.contains("Failed to load config"));
        assert!(
            !clean.contains('\x1b'),
            "escape codes reached the log field"
        );
    }

    #[test]
    fn plain_text_survives_untouched() {
        let line = "missing field `homecore`";
        assert_eq!(strip_ansi(line), line);
    }

    #[test]
    fn the_tail_keeps_the_last_lines_not_the_first() {
        // A plugin that fails on startup prints its reason last, right before
        // it exits — so a buffer that filled up and stopped listening would
        // keep the banner and throw away the diagnosis.
        let mut tail: VecDeque<String> = VecDeque::new();
        for i in 0..EXIT_CONTEXT_LINES + 5 {
            if tail.len() == EXIT_CONTEXT_LINES {
                tail.pop_front();
            }
            tail.push_back(format!("line {i}"));
        }
        assert_eq!(tail.len(), EXIT_CONTEXT_LINES);
        assert_eq!(
            tail.back().map(String::as_str),
            Some(format!("line {}", EXIT_CONTEXT_LINES + 4).as_str())
        );
        assert_eq!(tail.front().map(String::as_str), Some("line 5"));
    }
}

#[cfg(all(test, unix))]
mod stop_tests {
    use super::*;

    /// A plugin is asked to stop before it is killed, so it can leave what it
    /// controls safe: one that traps SIGTERM gets to run its handler.
    #[tokio::test]
    async fn a_plugin_is_asked_to_stop_before_it_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("stopped");
        let script = format!(
            "trap 'echo asked > {}; exit 0' TERM; echo up; while true; do sleep 0.1; done",
            mark.display()
        );
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Wait for the trap to be set (the script says "up" after it).
        let mut out = child.stdout.take().unwrap();
        let mut buf = [0u8; 3];
        tokio::io::AsyncReadExt::read_exact(&mut out, &mut buf)
            .await
            .unwrap();
        kill_child(&mut child, "test").await;
        assert_eq!(std::fs::read_to_string(&mark).unwrap().trim(), "asked");
    }

    /// …and one that ignores it is killed after the grace period all the same.
    #[tokio::test]
    async fn one_that_ignores_it_is_killed() {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("trap '' TERM; echo up; while true; do sleep 0.1; done")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut buf = [0u8; 3];
        tokio::io::AsyncReadExt::read_exact(&mut out, &mut buf)
            .await
            .unwrap();
        let t = std::time::Instant::now();
        kill_child(&mut child, "test").await;
        assert!(child.try_wait().unwrap().is_some(), "still running");
        assert!(t.elapsed() >= SHUTDOWN_GRACE);
    }
}

#[cfg(test)]
mod quiet_tests {
    use super::*;
    use chrono::{Duration as Span, TimeZone};

    #[test]
    fn a_plugin_that_never_beats_is_quiet_after_the_grace() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 10, 19, 0, 0).unwrap();
        assert_eq!(quiet(t0, None, t0 + Span::seconds(60)), None);
        assert_eq!(
            quiet(t0, None, t0 + Span::seconds(121)),
            Some("hasn't connected to homeCore's broker since it started")
        );
    }

    #[test]
    fn a_plugin_that_beat_is_quiet_only_once_it_stops() {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 10, 19, 0, 0).unwrap();
        let beat = t0 + Span::seconds(1);
        assert_eq!(quiet(t0, Some(beat), t0 + Span::seconds(200)), None);
        assert_eq!(
            quiet(t0, Some(beat), beat + Span::seconds(301)),
            Some("has stopped answering homeCore's checks")
        );
    }
}

#[cfg(all(test, unix))]
mod reload_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in plugin that leaves a mark each time it is launched.
    fn fake_plugin(dir: &std::path::Path) -> (PathBuf, PathBuf) {
        let bin = dir.join("plugin.sh");
        std::fs::write(&bin, "#!/bin/sh\ntouch \"$1.ran\"\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir.join("plugin.toml");
        std::fs::write(&config, "").unwrap();
        (bin, config)
    }

    async fn launched(mark: &std::path::Path, within: Duration) -> bool {
        let t = Instant::now();
        while t.elapsed() < within {
            if mark.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// Saving a stopped plugin's settings sends a reload. It must stay
    /// stopped, whether it was turned off at startup or stopped by hand,
    /// and still start when asked.
    #[tokio::test]
    async fn a_reload_never_starts_a_stopped_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let (binary, config) = fake_plugin(dir.path());
        let mark = PathBuf::from(format!("{}.ran", config.display()));
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let entry = PluginProcess {
            id: "plugin.test".into(),
            binary,
            config,
            enabled: false,
        };
        let task = tokio::spawn(supervise(
            entry,
            cmd_rx,
            Arc::new(RwLock::new(HashMap::new())),
            EventBus::new(16),
            shutdown_rx,
        ));

        // Turned off at startup.
        cmd_tx.send(PluginCommand::Reload).await.unwrap();
        // Nor core's own knocked-off restart.
        cmd_tx.send(PluginCommand::RestartIfRunning).await.unwrap();
        assert!(
            !launched(&mark, Duration::from_millis(600)).await,
            "a reload or a restart-if-running started a turned-off plugin"
        );

        cmd_tx.send(PluginCommand::Start).await.unwrap();
        assert!(
            launched(&mark, Duration::from_secs(5)).await,
            "start did not launch it"
        );

        // Running, a restart-if-running relaunches it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        std::fs::remove_file(&mark).unwrap();
        cmd_tx.send(PluginCommand::RestartIfRunning).await.unwrap();
        assert!(
            launched(&mark, Duration::from_secs(10)).await,
            "restart-if-running did not relaunch a running plugin"
        );

        // Stopped by hand.
        cmd_tx.send(PluginCommand::Stop).await.unwrap();
        tokio::time::sleep(SHUTDOWN_GRACE + Duration::from_millis(500)).await;
        std::fs::remove_file(&mark).unwrap();
        cmd_tx.send(PluginCommand::Reload).await.unwrap();
        cmd_tx.send(PluginCommand::RestartIfRunning).await.unwrap();
        assert!(
            !launched(&mark, Duration::from_millis(600)).await,
            "a reload or a restart-if-running started a stopped plugin"
        );

        cmd_tx.send(PluginCommand::Start).await.unwrap();
        assert!(
            launched(&mark, Duration::from_secs(5)).await,
            "start after stop did not launch it"
        );

        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }
}

#[cfg(all(test, unix))]
mod start_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A Start for a plugin already running is ignored. It used to leave
    /// the wait and launch a second copy beside the first, which was never
    /// stopped: two plugins under one client id knocking each other off.
    #[tokio::test]
    async fn a_start_while_running_launches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("plugin.sh");
        std::fs::write(&bin, "#!/bin/sh\necho $$ >> \"$1.runs\"\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir.path().join("plugin.toml");
        std::fs::write(&config, "").unwrap();
        let runs = PathBuf::from(format!("{}.runs", config.display()));
        let count = || {
            std::fs::read_to_string(&runs)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let entry = PluginProcess {
            id: "plugin.test".into(),
            binary: bin,
            config: config.clone(),
            enabled: true,
        };
        let task = tokio::spawn(supervise(
            entry,
            cmd_rx,
            Arc::new(RwLock::new(HashMap::new())),
            EventBus::new(16),
            shutdown_rx,
        ));
        let t = Instant::now();
        while count() == 0 && t.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(count(), 1, "launched once");

        cmd_tx.send(PluginCommand::Start).await.unwrap();
        cmd_tx.send(PluginCommand::Start).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        let pids = std::fs::read_to_string(&runs).unwrap();
        // Whatever happened, leave nothing running.
        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        for pid in pids.lines().skip(1) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
        assert_eq!(
            pids.lines().count(),
            1,
            "a Start while running launched another copy"
        );
    }
}

#[cfg(all(test, unix))]
mod shutdown_tests {
    use super::*;

    /// Shutdown waits for a plugin that takes a moment to stop when asked:
    /// core exiting first left it unasked, or unkilled.
    #[tokio::test]
    async fn shutdown_waits_for_plugins_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("stopped");
        let up = dir.path().join("up");
        // Run by `sh`, the "config" being the script: nothing written here
        // is exec'd, so no "text file busy" from a fork elsewhere.
        let config = dir.path().join("plugin.sh");
        std::fs::write(
            &config,
            format!(
                "trap 'sleep 1; echo done > {}; exit 0' TERM\ntouch {}\nwhile true; do sleep 0.1; done\n",
                mark.display(),
                up.display()
            ),
        )
        .unwrap();
        let bin = PathBuf::from("/bin/sh");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // Held: dropping its sender would tell the supervisor to end.
        let commands: hc_api::PluginCommandChannels = Default::default();
        spawn_one(
            PluginProcess {
                id: "plugin.test".into(),
                binary: bin,
                config,
                enabled: true,
            },
            Arc::new(RwLock::new(HashMap::new())),
            commands.clone(),
            EventBus::new(16),
            shutdown_rx,
        )
        .await;
        let t = Instant::now();
        while !up.exists() && t.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(up.exists(), "the plugin started");

        shutdown_tx.send(true).unwrap();
        assert!(wait_for_supervisors(STOP_ALL_WITHIN).await);
        assert!(mark.exists(), "the plugin finished stopping first");
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_while_waiting_to_relaunch_keeps_the_plugin_stopped() {
        let (tx, mut rx) = mpsc::channel(4);
        let (_keep, mut shutdown) = watch::channel(false);
        tx.send(PluginCommand::Stop).await.unwrap();
        assert_eq!(
            backoff_sleep(60, &mut rx, &mut shutdown).await,
            Backoff::Stopped
        );

        // Stopped, it waits through another Stop and a Reload for a Start.
        tx.send(PluginCommand::Stop).await.unwrap();
        tx.send(PluginCommand::Reload).await.unwrap();
        tx.send(PluginCommand::Start).await.unwrap();
        assert!(wait_while_stopped(&mut rx, &mut shutdown).await);
    }

    #[tokio::test]
    async fn a_start_or_the_end_of_the_wait_relaunches() {
        let (tx, mut rx) = mpsc::channel(4);
        let (_keep, mut shutdown) = watch::channel(false);
        tx.send(PluginCommand::Restart).await.unwrap();
        assert_eq!(
            backoff_sleep(60, &mut rx, &mut shutdown).await,
            Backoff::Over
        );
        assert_eq!(
            backoff_sleep(0, &mut rx, &mut shutdown).await,
            Backoff::Over
        );
        drop(tx);
        assert_eq!(
            backoff_sleep(60, &mut rx, &mut shutdown).await,
            Backoff::Quit
        );
    }
}
