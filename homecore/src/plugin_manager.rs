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

/// Read failures in a row after which a plugin's output is given up on.
const OUTPUT_READ_ATTEMPTS: u32 = 10;

/// Read a plugin's output to its end: echo each line, log it until the
/// plugin is heard from over MQTT, and keep the last few for explaining an
/// exit.
///
/// Lines are read as bytes and decoded leniently. They used to be read as
/// UTF-8 text, and the first line that wasn't (a device name in another
/// encoding, binary noise from a library) ended the reader as if the output
/// had: the pipe closed, the plugin's next write failed or killed it, and
/// nothing it said afterwards was seen. A read that really fails is logged
/// and tried again, so the pipe stays drained.
async fn drain_output<R: tokio::io::AsyncBufRead + Unpin>(
    mut reader: R,
    which: &str,
    plugin_id: &str,
    heard: &AtomicBool,
    tail: &std::sync::Mutex<VecDeque<String>>,
) {
    let mut buf = Vec::new();
    let mut failures = 0u32;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => failures = 0,
            Err(e) => {
                failures += 1;
                if failures >= OUTPUT_READ_ATTEMPTS {
                    error!(
                        plugin_id = %plugin_id,
                        error = %e,
                        "Reading the {which} of {plugin_id} failed {failures} times in a row \
                         ({e}); no longer reading it, so what it prints there from now on is \
                         lost and its writes there may fail. Restart the plugin to get it back"
                    );
                    break;
                }
                warn!(
                    plugin_id = %plugin_id,
                    error = %e,
                    "Reading the {which} of {plugin_id} failed ({e}); some of its output may be \
                     missing. Trying again"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
                // Whatever was read before the failure is still a line's start.
                if buf.is_empty() {
                    continue;
                }
            }
        }
        while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            buf.pop();
        }
        let line = String::from_utf8_lossy(&buf);
        println!("{line}");
        let line = strip_ansi(&line);
        if !heard.load(Ordering::Relaxed) && !line.trim().is_empty() {
            info!(plugin_id = %plugin_id, "{line}");
        }
        // Only ever held to push or read a line: still good after a panic.
        let mut t = tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if t.len() == EXIT_CONTEXT_LINES {
            t.pop_front();
        }
        t.push_back(line);
    }
}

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
use tracing::{debug, error, info, warn};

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
    /// The plugin's private folder (`plugins/<id>/data`): all a contained
    /// plugin may write in besides its settings file.
    pub data_dir: PathBuf,
    /// Asks whether this machine can contain a process. `hc_sandbox::probe`,
    /// except in tests of a machine that cannot.
    pub probe: fn() -> hc_sandbox::Support,
}

impl Default for PluginProcess {
    fn default() -> Self {
        Self {
            id: String::new(),
            binary: PathBuf::new(),
            config: PathBuf::new(),
            enabled: false,
            data_dir: PathBuf::new(),
            probe: hc_sandbox::probe,
        }
    }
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

/// Long enough for a supervisor to ask its plugin to stop, kill it if it
/// stays, and end whatever the plugin left running ([`end_leftovers`]).
pub const STOP_ALL_WITHIN: Duration = Duration::from_secs(SHUTDOWN_GRACE.as_secs() * 3 + 1);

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
        // A turned-off plugin is never launched, so this is the only look at
        // whether it could be.
        note_missing_program(&plugins, &entry.id, &entry.binary).await;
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
    // The first launch is a start, not a restart: a plugin installed a moment
    // ago read "Restarts 1" with nothing having restarted it.
    let mut launched = false;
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
        if std::mem::replace(&mut launched, true) {
            record_restart(&plugins, &entry.id).await;
        }

        // Read binary/config from the plugin's record so an upgrade (which
        // rewrites the record + sends Restart) launches the NEW binary without
        // having to replace this supervisor. Falls back to the spawn-time entry.
        let (binary, config, contained, asks) = {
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
                    r.contained,
                    r.asks.clone(),
                ),
                None => (
                    entry.binary.clone(),
                    entry.config.clone(),
                    false,
                    hc_api::PluginAsks::default(),
                ),
            }
        };

        // A contained plugin starts under its rules or not at all. The rules
        // are made here, before anything is launched: if this machine cannot
        // contain it, it is said on the plugin and nothing runs until an
        // admin changes that. It is never started uncontained by itself.
        let sandbox = if contained {
            match contain(&entry, &binary, &config, &asks) {
                Ok(sandbox) => Some(sandbox),
                Err(why) => {
                    note_cannot_contain(&plugins, &entry.id, Some(&why)).await;
                    set_status(&plugins, &event_bus, &entry.id, "offline").await;
                    // No timer: trying again by itself would fail the same
                    // way. It waits for a start, a restart or a change of
                    // its settings (turning containment off sends one).
                    match wait_for_a_word(&mut cmd_rx, &mut shutdown).await {
                        Backoff::Over => {}
                        Backoff::Stopped => {
                            set_status(&plugins, &event_bus, &entry.id, "stopped").await;
                            if !wait_while_stopped(&mut cmd_rx, &mut shutdown).await {
                                return;
                            }
                        }
                        Backoff::Quit => break,
                    }
                    backoff_secs = MIN_BACKOFF;
                    continue;
                }
            }
        } else {
            None
        };
        note_cannot_contain(&plugins, &entry.id, None).await;
        if let Some(sandbox) = &sandbox {
            let on = sandbox.applied();
            info!(
                plugin_id = %entry.id,
                landlock_abi = on.abi,
                files = on.files,
                listening = on.listening,
                "{} runs contained: it can change only its own folder {} and its settings \
                 file{}",
                entry.id,
                entry.data_dir.display(),
                if on.listening {
                    ", and listen only on the ports its package asks for"
                } else {
                    "; this machine's kernel cannot limit which ports it listens on (that \
                     needs Linux 6.7)"
                }
            );
            for note in &on.notes {
                debug!(plugin_id = %entry.id, "Containing {}: {note}", entry.id);
            }
        }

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
        let mut command = Command::new(&binary);
        if sandbox.is_some() {
            // A contained plugin starts with a short list of homeCore's
            // environment, not all of it (which can hold homeCore's
            // secrets), a temporary folder of its own, and where its
            // private folder is. One that is not contained starts with
            // homeCore's environment, as it always has.
            hc_sandbox::scrub_env(command.as_std_mut(), &entry.data_dir);
        }
        let command = command
            .arg(&config)
            // Core's own id: a plugin started this way stops if core is gone
            // without stopping it first, rather than running beside the next
            // core's copy (plugin-sdk-rs `SUPERVISED_ENV`).
            .env("HOMECORE_SUPERVISED", std::process::id().to_string())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Its own process group, so that what it starts can be found and
        // ended with it: a plugin started through a wrapper script, or one
        // that runs a helper, used to leave those running when it was stopped.
        #[cfg(unix)]
        let command = command.process_group(0);
        if let Some(sandbox) = &sandbox {
            sandbox.confine(command.as_std_mut());
        }
        let spawned = command.spawn();
        // What is in force is said once a run has started under it, and not
        // before: a plugin whose program is missing, or that could not be
        // started, has nothing in force. (It used to be said from the rules
        // made above, so a plugin that never ran read as contained.)
        {
            let mut map = plugins.write().await;
            if let Some(rec) = map.get_mut(&entry.id) {
                rec.containment = match (&spawned, &sandbox) {
                    (Ok(_), Some(s)) => Some(hc_api::Containment {
                        files: s.applied().files,
                        listening: s.applied().listening,
                    }),
                    _ => None,
                };
            }
        }
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                // A program that is not there is its own case, said on the
                // plugin itself and logged there once ([`note_missing_program`]).
                if !note_missing_program(&plugins, &entry.id, &binary).await {
                    error!(
                        plugin_id = %entry.id,
                        binary    = %entry.binary.display(),
                        error     = %e,
                        "Could not start {}: running {} failed ({e}). Trying again in \
                         {backoff_secs} s; check the file is there and may be run",
                        entry.id,
                        binary.display()
                    );
                }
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

        // It launched, so its program is there: reinstalled, or put back.
        note_missing_program(&plugins, &entry.id, &binary).await;

        // The plugin's process group is its own pid (`process_group(0)` above);
        // kept now, because the pid is gone from `child` once it has ended.
        let group = child.id();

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
        // The heartbeat on record from the run before this one, so that it is
        // not taken for this run's first.
        let on_record = plugins
            .read()
            .await
            .get(&entry.id)
            .and_then(|r| r.last_heartbeat);
        let mut silence = Silence::since(Instant::now(), on_record);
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
                let (reader, which) = match stream {
                    OutputStream::Out(o) => {
                        (Box::pin(o) as Pin<Box<dyn AsyncRead + Send>>, "stdout")
                    }
                    OutputStream::Err(e) => {
                        (Box::pin(e) as Pin<Box<dyn AsyncRead + Send>>, "stderr")
                    }
                };
                drain_output(BufReader::new(reader), which, &plugin_id, &heard, &tail).await;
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
                    // Whatever it started must not outlive it into the next
                    // launch, where there would then be two.
                    end_leftovers(group, &entry.id, false).await;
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
                why = gone_quiet(&plugins, &entry.id, &heard, &mut silence) => {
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
                    kill_child(&mut child, group, &entry.id).await;
                    went_quiet = true;
                    break 'wait started_at.elapsed()
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(PluginCommand::Stop) => {
                            info!(plugin_id = %entry.id, "Stopping {}, as asked", entry.id);
                            kill_child(&mut child, group, &entry.id).await;
                            stopped_by_command = true;
                            break 'wait started_at.elapsed()
                        }
                        Some(PluginCommand::Restart | PluginCommand::Reload | PluginCommand::RestartIfRunning) => {
                            info!(plugin_id = %entry.id, "Restarting {}, as asked (or its settings changed)", entry.id);
                            ended = "it was asked to restart".to_string();
                            asked = true;
                            kill_child(&mut child, group, &entry.id).await;
                            backoff_secs = MIN_BACKOFF;
                            break 'wait started_at.elapsed()
                        }
                        Some(PluginCommand::Start) => {
                            // Already running — ignore.
                            continue 'wait;
                        }
                        None => {
                            kill_child(&mut child, group, &entry.id).await;
                            return;
                        }
                    }
                }
                _ = wait_for_shutdown(&mut shutdown) => {
                    info!(plugin_id = %entry.id, "homeCore is shutting down; stopping {}", entry.id);
                    kill_child(&mut child, group, &entry.id).await;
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

/// Whether core is on its broker, as [`follow_core_link`] was told. `true`
/// until it is told anything.
static CORE_LINK: std::sync::OnceLock<watch::Receiver<bool>> = std::sync::OnceLock::new();

/// Give the supervisors core's own broker connection to follow, so they do
/// not take a plugin as hung while core itself can hear no one. Call once,
/// before any plugin is started.
pub fn follow_core_link(link: watch::Receiver<bool>) {
    if CORE_LINK.set(link).is_err() {
        warn!(
            "The plugin supervisors were given homeCore's broker connection to follow a second \
             time; they keep following the first"
        );
    }
}

fn core_linked() -> bool {
    CORE_LINK.get().is_none_or(|link| *link.borrow())
}

/// Resolves only when a running plugin has gone quiet: no heartbeat within
/// [`CONNECT_GRACE`] of its launch, or none for [`SILENT_AFTER`] since its
/// last. Says which. Sets `heard` once one arrives. `silence` is kept by the
/// caller for the whole run, since this future is made again on every pass
/// of the supervisor's loop.
async fn gone_quiet(
    plugins: &Arc<RwLock<HashMap<String, PluginRecord>>>,
    plugin_id: &str,
    heard: &AtomicBool,
    silence: &mut Silence,
) -> &'static str {
    loop {
        tokio::time::sleep(QUIET_CHECK).await;
        let on_record = plugins
            .read()
            .await
            .get(plugin_id)
            .and_then(|r| r.last_heartbeat);
        if let Some(why) = silence.look(on_record, core_linked(), Instant::now()) {
            return why;
        }
        if silence.heard() {
            heard.store(true, Ordering::Relaxed);
        }
    }
}

/// How long a running plugin has said nothing, counted on a clock that only
/// runs forward at one pace.
///
/// The heartbeat's time of day used to be compared with the time of day now.
/// When the system clock was set forward by more than [`SILENT_AFTER`] (the
/// first time sync on a machine with no clock of its own, a resume from
/// sleep), every plugin's last heartbeat was at once "five minutes old", and
/// every plugin was stopped and started again. The same happened when core
/// lost its own broker connection for that long: it heard no heartbeat
/// because it heard nothing, and restarted plugins that were fine.
///
/// Which heartbeats belong to this run was also told by the time of day: only
/// one stamped at or after the launch counted. A system clock set backward
/// after the launch (a time sync correcting a fast clock) stamped every
/// heartbeat "before the launch", so a plugin that was beating looked as if
/// it had never connected and was restarted every two minutes until the
/// clock passed the launch time again. A heartbeat is this run's when it is
/// not the one that was on record at the launch, whatever its stamp.
struct Silence {
    /// The heartbeat on record when the plugin was launched: the run
    /// before's, never this run's.
    before_launch: Option<chrono::DateTime<Utc>>,
    /// The last heartbeat of this run seen, to tell a new one by.
    last: Option<chrono::DateTime<Utc>>,
    /// When a new heartbeat was last seen; the launch, until the first.
    since: Instant,
}

impl Silence {
    /// `on_record` is the plugin's last heartbeat on record at the launch.
    fn since(launch: Instant, on_record: Option<chrono::DateTime<Utc>>) -> Self {
        Self {
            before_launch: on_record,
            last: None,
            since: launch,
        }
    }

    /// Whether a heartbeat of this run has been seen.
    fn heard(&self) -> bool {
        self.last.is_some()
    }

    /// Take one look: `on_record` is the plugin's last heartbeat on record,
    /// `core_linked` whether core is on its broker. Whether the plugin has
    /// gone quiet as of `now`, and why.
    fn look(
        &mut self,
        on_record: Option<chrono::DateTime<Utc>>,
        core_linked: bool,
        now: Instant,
    ) -> Option<&'static str> {
        // Until this run's first, the one from the run before is no beat.
        let beat = on_record.filter(|_| self.last.is_some() || on_record != self.before_launch);
        if beat.is_some() && beat != self.last {
            self.last = beat;
            self.since = now;
        }
        if !core_linked {
            // Core can hear no plugin now: none of this time counts against
            // one, and each gets a full wait once core is back.
            self.since = now;
            return None;
        }
        let silent = now.saturating_duration_since(self.since);
        match self.last {
            None if silent > CONNECT_GRACE => {
                Some("hasn't connected to homeCore's broker since it started")
            }
            Some(_) if silent > SILENT_AFTER => Some("has stopped answering homeCore's checks"),
            _ => None,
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

/// Stop a plugin: ask first (SIGTERM), so it can leave what it controls
/// safe — hc-thermostat turns off the heaters it was running — and only kill
/// it (SIGKILL) if it hasn't gone within [`SHUTDOWN_GRACE`]. Then end
/// anything it started that is still running ([`end_leftovers`]). `group` is
/// its process group, as taken when it was started.
async fn kill_child(child: &mut tokio::process::Child, group: Option<u32>, plugin_id: &str) {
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
            end_leftovers(group, plugin_id, false).await;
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
    // It had its chance to stop and was killed: what it started is not asked
    // a second time.
    end_leftovers(group, plugin_id, true).await;
}

/// How often [`end_leftovers`] looks again while it waits.
const LEFTOVER_POLL: Duration = Duration::from_millis(50);

/// End what a plugin left running after it ended itself: the real program
/// behind a wrapper script that did not `exec` it, or a helper the plugin
/// started. Nothing else stops these — a wrapper dies at SIGTERM without
/// passing it on — and the next launch would run beside them.
///
/// The leftovers are asked first (SIGTERM) and get [`SHUTDOWN_GRACE`], unless
/// `kill_now`: the plugin itself had to be killed, so they are killed too.
#[cfg(unix)]
async fn end_leftovers(group: Option<u32>, plugin_id: &str, kill_now: bool) {
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;
    let Some(group) = group else { return };
    let left = group_members(group);
    if left.is_empty() {
        return;
    }
    let pg = Pid::from_raw(group as i32);
    if !kill_now {
        warn!(
            plugin_id,
            pids = ?left,
            "{plugin_id} has ended, but {} it started {} still running (pids in `pids`): it was \
             started through a wrapper script, or left a helper behind. Asking {} to stop \
             (SIGTERM), so the next start does not run beside {}",
            count(left.len()),
            if left.len() == 1 { "is" } else { "are" },
            them(left.len()),
            them(left.len()),
        );
        let _ = killpg(pg, Signal::SIGTERM);
        let asked = std::time::Instant::now();
        while asked.elapsed() < SHUTDOWN_GRACE {
            tokio::time::sleep(LEFTOVER_POLL).await;
            if group_members(group).is_empty() {
                return;
            }
        }
    }
    let left = group_members(group);
    if left.is_empty() {
        return;
    }
    warn!(
        plugin_id,
        pids = ?left,
        "Killing {} {plugin_id} started (pids in `pids`): {}",
        count(left.len()),
        if kill_now {
            format!("{plugin_id} itself had to be killed, so what it started is not asked first")
        } else {
            format!(
                "still running {} s after being asked to stop (SIGTERM)",
                SHUTDOWN_GRACE.as_secs()
            )
        }
    );
    let _ = killpg(pg, Signal::SIGKILL);
    let killed = std::time::Instant::now();
    while killed.elapsed() < Duration::from_secs(1) {
        tokio::time::sleep(LEFTOVER_POLL).await;
        if group_members(group).is_empty() {
            return;
        }
    }
    warn!(
        plugin_id,
        pids = ?group_members(group),
        "Processes {plugin_id} started were still there 1 s after being killed (SIGKILL; pids in \
         `pids`); they may still be running. Check for them and end them by hand"
    );
}

#[cfg(not(unix))]
async fn end_leftovers(_group: Option<u32>, _plugin_id: &str, _kill_now: bool) {}

#[cfg(unix)]
fn count(n: usize) -> String {
    if n == 1 {
        "one process".to_string()
    } else {
        format!("{n} processes")
    }
}

#[cfg(unix)]
fn them(n: usize) -> &'static str {
    if n == 1 {
        "it"
    } else {
        "them"
    }
}

/// The processes still running in a process group. Ended ones nobody has
/// collected yet (zombies) are not counted: homeCore is process 1 in its
/// container and inherits every orphan, so a plain "does the group exist"
/// would say yes for ever.
#[cfg(target_os = "linux")]
fn group_members(group: u32) -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat_state_and_group(&stat))
                .is_some_and(|(state, pg)| pg == group && state != 'Z' && state != 'X')
        })
        .collect()
}

/// State and process group from a `/proc/<pid>/stat` line. The command name
/// sits in brackets and may itself hold spaces and brackets, so the fields
/// are counted from the last `)`.
#[cfg(target_os = "linux")]
fn stat_state_and_group(stat: &str) -> Option<(char, u32)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _parent = fields.next()?;
    let group = fields.next()?.parse().ok()?;
    Some((state, group))
}

/// Elsewhere there is no cheap list of a group's members: ask whether the
/// group can still be signalled, and name the group itself.
#[cfg(all(unix, not(target_os = "linux")))]
fn group_members(group: u32) -> Vec<u32> {
    use nix::sys::signal::killpg;
    use nix::unistd::Pid;
    if killpg(Pid::from_raw(group as i32), None).is_ok() {
        vec![group]
    } else {
        Vec::new()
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

/// Waits, with no timer, for someone to ask for the plugin again: a start,
/// a restart, or a change of its settings. For a plugin that cannot start
/// as it is, where trying again by itself would only fail the same way.
async fn wait_for_a_word(
    cmd_rx: &mut mpsc::Receiver<PluginCommand>,
    shutdown: &mut watch::Receiver<bool>,
) -> Backoff {
    tokio::select! {
        cmd = cmd_rx.recv() => match cmd {
            Some(
                PluginCommand::Start
                | PluginCommand::Restart
                | PluginCommand::Reload
                | PluginCommand::RestartIfRunning,
            ) => Backoff::Over,
            Some(PluginCommand::Stop) => Backoff::Stopped,
            None => Backoff::Quit,
        },
        _ = wait_for_shutdown(shutdown) => Backoff::Quit,
    }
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

/// The notice homeCore puts on a plugin whose program is not on this machine.
pub const NEEDS_REINSTALL: &str = "needs_reinstall";

/// Say on the plugin itself whether its program is missing, and return
/// whether it is. The notice is raised when `binary` is not there and taken
/// away when it is.
///
/// The list of installed plugins can name a program this machine does not
/// have: a backup restored from another machine, or one taken before an
/// update whose old version folder has since been removed. Such a plugin was
/// "offline", relaunched forever, with only a log line every minute to say
/// why. Its record, its settings and its devices are all kept; what it needs
/// is its program, which installing it again brings back.
async fn note_missing_program(
    plugins: &Arc<RwLock<HashMap<String, PluginRecord>>>,
    plugin_id: &str,
    binary: &std::path::Path,
) -> bool {
    // Only a clear "not there": a folder that can't be looked into is some
    // other trouble, and reinstalling would not be the cure.
    let missing = matches!(binary.try_exists(), Ok(false));
    let mut map = plugins.write().await;
    let Some(rec) = map.get_mut(plugin_id) else {
        return missing;
    };
    let noted = rec.notices.iter().any(|n| n.code == NEEDS_REINSTALL);
    if !missing {
        if noted {
            rec.notices.retain(|n| n.code != NEEDS_REINSTALL);
            info!(
                plugin_id,
                binary = %binary.display(),
                "{plugin_id}'s program {} is there again, so it no longer needs installing again",
                binary.display()
            );
        }
        return false;
    }
    if noted {
        return true;
    }
    let version = rec
        .installed_version
        .as_deref()
        .map(|v| format!(" {v}"))
        .unwrap_or_default();
    error!(
        plugin_id,
        binary = %binary.display(),
        "{plugin_id} cannot run: its program {} is not on this machine, though the plugin is \
         on the list of installed ones (as after restoring a backup made on another machine, \
         or before an update). Its settings and devices are kept. Install {plugin_id}{version} \
         again to bring the program back; homeCore keeps looking for it meanwhile",
        binary.display()
    );
    rec.notices.push(
        hc_types::PluginNotice::error(
            NEEDS_REINSTALL,
            format!(
                "This plugin needs to be installed again: its program is not on this machine \
                 ({}). That happens after restoring a backup made on another machine, or one \
                 from before an update. Its settings and devices are kept.",
                binary.display()
            ),
        )
        .with_remedy(format!(
            "Install{version} again from the Catalog. It starts by itself once its program is \
             back."
        )),
    );
    true
}

/// Where a plugin's own things are, from what homeCore knows of it: the
/// settings file it is started with, its program, its private folder and
/// what its package asks for. Nothing of homeCore's or another plugin's.
///
/// An installed plugin's program is in a folder of its own
/// (`plugins/<id>/<version>/`, beside its private folder) and gets the whole
/// folder, which also holds its screens. A program anywhere else shares its
/// folder with who knows what, so only the file is opened.
pub fn plugin_places(
    binary: &std::path::Path,
    config: &std::path::Path,
    data_dir: &std::path::Path,
    asks: &hc_api::PluginAsks,
) -> hc_sandbox::PluginPlaces {
    let version_dir = binary.parent().filter(|dir| {
        !data_dir.as_os_str().is_empty()
            && dir.parent().is_some()
            && dir.parent() == data_dir.parent()
            && *dir != data_dir
    });
    hc_sandbox::PluginPlaces {
        config: config.to_path_buf(),
        program: match version_dir {
            Some(_) => None,
            None => Some(binary.to_path_buf()),
        },
        program_dirs: version_dir.map(PathBuf::from).into_iter().collect(),
        runtime_dirs: Vec::new(),
        data_dir: data_dir.to_path_buf(),
        listen: asks.listen.clone(),
        devices: asks.devices.iter().map(PathBuf::from).collect(),
    }
}

/// Make the rules a contained plugin starts under, and its private folder
/// with an empty temporary folder in it. The reason, when it cannot be done.
fn contain(
    entry: &PluginProcess,
    binary: &std::path::Path,
    config: &std::path::Path,
    asks: &hc_api::PluginAsks,
) -> Result<hc_sandbox::Sandbox, String> {
    let support = (entry.probe)();
    if let hc_sandbox::Support::Unsupported(why) = &support {
        return Err(why.to_string());
    }
    if entry.data_dir.as_os_str().is_empty() {
        return Err("homeCore has no private folder for it".to_string());
    }
    // Contained, a plugin has its own folder and nothing else: its settings
    // must be in there, with the device list and logs it writes beside them.
    // One still on the shared settings folder (its move at start failed)
    // would need that folder, which holds every other plugin's passwords.
    if !config.starts_with(&entry.data_dir) {
        return Err(format!(
            "its settings file {} is not in its own folder {}; homeCore moves it there when \
             it starts, and says on this plugin why when it cannot",
            config.display(),
            entry.data_dir.display()
        ));
    }
    let tmp = hc_sandbox::tmp_dir(&entry.data_dir);
    // What the last run left in its temporary folder is of no use to this one.
    match std::fs::remove_dir_all(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!(
            plugin_id = %entry.id,
            path = %tmp.display(),
            error = %e,
            "Could not empty {}'s temporary folder {} before starting it ({e}); it starts \
             with what the last run left there",
            entry.id,
            tmp.display()
        ),
    }
    std::fs::create_dir_all(&tmp).map_err(|e| {
        format!(
            "its private folder {} could not be made ({e})",
            tmp.display()
        )
    })?;
    // Its logs folder too: contained, it cannot make it itself. A restored
    // or moved plugin may not have one yet.
    hc_api::plugin_layout::ensure_logs_dir(Some(&entry.data_dir), &entry.id);
    hc_sandbox::plugin_policy(&plugin_places(binary, config, &entry.data_dir, asks))
        .prepare_on(&support)
        .map_err(|e| e.to_string())
}

/// Say on the plugin itself that it was not started because it could not be
/// contained (`why`), or take that away (`None`) now that it can be or need
/// not be. Logged once when raised, like [`note_missing_program`].
async fn note_cannot_contain(
    plugins: &Arc<RwLock<HashMap<String, PluginRecord>>>,
    plugin_id: &str,
    why: Option<&str>,
) {
    let mut map = plugins.write().await;
    let Some(rec) = map.get_mut(plugin_id) else {
        if let Some(why) = why {
            error!(
                plugin_id,
                "{plugin_id} was not started: it is to run contained and could not be \
                 ({why}). It stays stopped until an admin turns its containment off or \
                 the cause is fixed"
            );
        }
        return;
    };
    let noted = rec.notices.iter().any(|n| n.code == hc_api::CANNOT_CONTAIN);
    let Some(why) = why else {
        if noted {
            rec.notices.retain(|n| n.code != hc_api::CANNOT_CONTAIN);
        }
        return;
    };
    rec.containment = None;
    rec.notices.retain(|n| n.code != hc_api::CANNOT_CONTAIN);
    rec.notices.push(
        hc_types::PluginNotice::error(
            hc_api::CANNOT_CONTAIN,
            format!(
                "This plugin was not started. It is set to run contained (kept to its own \
                 folder), and that could not be done here: {why}."
            ),
        )
        .with_remedy(
            "An admin can run it without containment from the plugin's page. It could then \
             read everything homeCore can, including homeCore's settings. Or run homeCore on \
             Linux 5.13 or later, then restart the plugin."
                .to_string(),
        ),
    );
    if !noted {
        error!(
            plugin_id,
            "{plugin_id} was not started: it is to run contained (kept to its own folder) and \
             that could not be done ({why}). It stays stopped, and is not tried again by \
             itself; an admin can turn its containment off (PATCH /plugins/{plugin_id} with \
             contained=false), or fix the cause and restart it"
        );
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

    /// A line that isn't UTF-8 ended the reader as if the plugin's output
    /// had ended: nothing after it was seen and the plugin's pipe closed.
    /// It is kept, with the bad bytes marked, and so is everything after it.
    #[tokio::test]
    async fn a_line_that_is_not_utf8_does_not_end_the_reading() {
        let output: &[u8] = b"starting\ncaf\xe9 \xff\xfe lamp\r\nstill here\nno newline at the end";
        let tail = std::sync::Mutex::new(VecDeque::new());
        let heard = AtomicBool::new(true);
        drain_output(
            BufReader::new(output),
            "stdout",
            "plugin.demo",
            &heard,
            &tail,
        )
        .await;
        let lines: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        assert_eq!(
            lines,
            vec![
                "starting",
                "caf\u{fffd} \u{fffd}\u{fffd} lamp",
                "still here",
                "no newline at the end"
            ]
        );
    }

    /// A read that fails is not the end of the output either: it is tried
    /// again, and what comes after is read.
    #[tokio::test]
    async fn a_read_that_fails_is_tried_again() {
        struct FailsOnce {
            failed: bool,
            rest: &'static [u8],
        }
        impl AsyncRead for FailsOnce {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if !self.failed {
                    self.failed = true;
                    return std::task::Poll::Ready(Err(std::io::Error::other("pipe hiccup")));
                }
                let rest = self.rest;
                buf.put_slice(rest);
                self.rest = &[];
                std::task::Poll::Ready(Ok(()))
            }
        }
        let tail = std::sync::Mutex::new(VecDeque::new());
        let heard = AtomicBool::new(true);
        let reader = BufReader::new(FailsOnce {
            failed: false,
            rest: b"after the failure\n",
        });
        drain_output(reader, "stderr", "plugin.demo", &heard, &tail).await;
        let lines: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        assert_eq!(lines, vec!["after the failure"]);
    }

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
        kill_child(&mut child, None, "test").await;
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
        kill_child(&mut child, None, "test").await;
        assert!(child.try_wait().unwrap().is_some(), "still running");
        assert!(t.elapsed() >= SHUTDOWN_GRACE);
    }

    /// A wrapper script that does not `exec` its plugin, started as homeCore
    /// starts one: in a process group of its own. Says "up" once the real
    /// program behind it is running, and writes that program's pid to `pid`.
    #[cfg(target_os = "linux")]
    async fn wrapped(inner: &str, pid: &std::path::Path) -> (tokio::process::Child, u32) {
        let script = format!(
            "sh -c '{inner} echo $$ > {}; echo up; while true; do sleep 0.1; done' & wait",
            pid.display()
        );
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut buf = [0u8; 3];
        tokio::io::AsyncReadExt::read_exact(&mut out, &mut buf)
            .await
            .unwrap();
        let inner_pid = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        (child, inner_pid)
    }

    #[cfg(target_os = "linux")]
    fn running(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| stat_state_and_group(&s))
            .is_some_and(|(state, _)| state != 'Z' && state != 'X')
    }

    /// The wrapper dies at SIGTERM without passing it on. The program behind
    /// it used to run on, beside the next launch; it is now asked to stop too.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn what_a_wrapper_started_is_stopped_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut child, inner) = wrapped("", &dir.path().join("pid")).await;
        let group = child.id();
        assert!(running(inner));
        let t = std::time::Instant::now();
        kill_child(&mut child, group, "test").await;
        assert!(!running(inner), "the wrapped program is still running");
        assert!(group_members(group.unwrap()).is_empty());
        assert!(
            t.elapsed() < SHUTDOWN_GRACE,
            "one that stops when asked is not waited for: {:?}",
            t.elapsed()
        );
    }

    /// …and killed if it ignores the asking, within the time shutdown allows
    /// each plugin.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn what_a_wrapper_started_is_killed_if_it_ignores_the_asking() {
        let dir = tempfile::tempdir().unwrap();
        let (mut child, inner) = wrapped("trap \"\" TERM;", &dir.path().join("pid")).await;
        let group = child.id();
        let t = std::time::Instant::now();
        kill_child(&mut child, group, "test").await;
        assert!(!running(inner), "the wrapped program is still running");
        assert!(t.elapsed() >= SHUTDOWN_GRACE);
        assert!(t.elapsed() < STOP_ALL_WITHIN, "{:?}", t.elapsed());
    }

    /// A plugin that ends by itself and leaves a helper behind: the helper is
    /// ended before the plugin is started again.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn what_a_plugin_left_behind_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let (mut child, inner) = wrapped("", &dir.path().join("pid")).await;
        let group = child.id();
        child.start_kill().unwrap();
        child.wait().await.unwrap();
        assert!(running(inner), "the helper outlives the plugin, as before");
        end_leftovers(group, "test", false).await;
        assert!(!running(inner));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stat_line_is_read_past_a_name_with_spaces_and_brackets() {
        assert_eq!(
            stat_state_and_group("4242 (my (odd) name) S 1 4200 4200 0 -1 4194560"),
            Some(('S', 4200))
        );
        assert_eq!(stat_state_and_group("7 (sh) Z 1 7 7 0 -1"), Some(('Z', 7)));
        assert_eq!(stat_state_and_group("nonsense"), None);
    }

    /// Stopping every plugin must fit in what shutdown waits for: asked, killed,
    /// and its leftovers ended.
    #[test]
    fn shutdown_allows_for_every_step_of_stopping_a_plugin() {
        assert!(STOP_ALL_WITHIN > SHUTDOWN_GRACE * 3);
    }
}

#[cfg(test)]
mod quiet_tests {
    use super::*;
    use chrono::{Duration as Span, TimeZone};

    #[test]
    fn a_plugin_that_never_beats_is_quiet_after_the_grace() {
        let t0 = Instant::now();
        let mut s = Silence::since(t0, None);
        assert_eq!(s.look(None, true, t0 + Duration::from_secs(60)), None);
        assert_eq!(
            s.look(None, true, t0 + Duration::from_secs(121)),
            Some("hasn't connected to homeCore's broker since it started")
        );
    }

    #[test]
    fn a_plugin_that_beat_is_quiet_only_once_it_stops() {
        let t0 = Instant::now();
        let wall = Utc.with_ymd_and_hms(2026, 11, 10, 19, 0, 0).unwrap();
        let mut s = Silence::since(t0, None);
        let beat = Some(wall + Span::seconds(1));
        assert_eq!(s.look(beat, true, t0 + Duration::from_secs(1)), None);
        assert_eq!(s.look(beat, true, t0 + Duration::from_secs(200)), None);
        // A new beat starts the wait again.
        let next = Some(wall + Span::seconds(260));
        assert_eq!(s.look(next, true, t0 + Duration::from_secs(260)), None);
        assert_eq!(s.look(next, true, t0 + Duration::from_secs(500)), None);
        assert_eq!(
            s.look(next, true, t0 + Duration::from_secs(561)),
            Some("has stopped answering homeCore's checks")
        );
    }

    /// The heartbeat's time of day was compared with the time of day now, so
    /// a system clock set forward (a first time sync, a resume from sleep)
    /// made every plugin look silent and restarted all of them. Only time
    /// that passed here counts now, whatever the heartbeat's stamp says.
    #[test]
    fn a_clock_set_forward_does_not_make_a_plugin_quiet() {
        let t0 = Instant::now();
        let wall = Utc.with_ymd_and_hms(2026, 11, 10, 19, 0, 0).unwrap();
        let mut s = Silence::since(t0, None);
        // Stamped a day before "now" by the clock on the wall, heard a
        // moment ago by ours.
        let beat = Some(wall - Span::days(1));
        assert_eq!(s.look(beat, true, t0 + Duration::from_secs(10)), None);
        assert_eq!(s.look(beat, true, t0 + Duration::from_secs(15)), None);
    }

    /// Only a heartbeat stamped at or after the launch counted as this
    /// run's. A system clock set backward after the launch stamped every one
    /// earlier than that, so a plugin that was beating was restarted as
    /// "hasn't connected". The stamp is not asked now.
    #[test]
    fn a_clock_set_backward_after_launch_does_not_hide_the_heartbeats() {
        let t0 = Instant::now();
        let launch = Utc.with_ymd_and_hms(2026, 11, 10, 19, 0, 0).unwrap();
        let mut s = Silence::since(t0, Some(launch - Span::minutes(3)));
        // The clock went back an hour: each beat is stamped before the launch.
        let first = Some(launch - Span::minutes(59));
        assert_eq!(s.look(first, true, t0 + Duration::from_secs(60)), None);
        assert!(s.heard());
        let second = Some(launch - Span::minutes(58));
        assert_eq!(s.look(second, true, t0 + Duration::from_secs(120)), None);
        assert_eq!(s.look(second, true, t0 + Duration::from_secs(400)), None);
        assert_eq!(
            s.look(second, true, t0 + Duration::from_secs(421)),
            Some("has stopped answering homeCore's checks")
        );
    }

    /// The heartbeat left on record by the run before is not this run's: a
    /// plugin that never connects after a restart is still caught.
    #[test]
    fn the_heartbeat_of_the_run_before_is_not_this_runs() {
        let t0 = Instant::now();
        let wall = Utc.with_ymd_and_hms(2026, 11, 10, 19, 0, 0).unwrap();
        let old = Some(wall);
        let mut s = Silence::since(t0, old);
        assert_eq!(s.look(old, true, t0 + Duration::from_secs(60)), None);
        assert!(!s.heard());
        assert_eq!(
            s.look(old, true, t0 + Duration::from_secs(121)),
            Some("hasn't connected to homeCore's broker since it started")
        );
    }

    /// While core is off its own broker it hears no heartbeat from anyone:
    /// after five minutes of that it restarted every plugin, though each
    /// would have carried on once the broker was back.
    #[test]
    fn time_core_is_off_its_broker_does_not_count_against_a_plugin() {
        let t0 = Instant::now();
        let wall = Utc.with_ymd_and_hms(2026, 11, 10, 19, 0, 0).unwrap();
        let mut s = Silence::since(t0, None);
        let beat = Some(wall);
        assert_eq!(s.look(beat, true, t0 + Duration::from_secs(5)), None);
        for at in [100, 400, 900] {
            assert_eq!(s.look(beat, false, t0 + Duration::from_secs(at)), None);
        }
        // Back on the broker: a full wait from here, then it is quiet.
        assert_eq!(s.look(beat, true, t0 + Duration::from_secs(1100)), None);
        assert_eq!(
            s.look(beat, true, t0 + Duration::from_secs(1201)),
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
            ..PluginProcess::default()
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

    /// A plugin on the list of installed ones whose program is not on this
    /// machine (a restored backup from another machine, or from before an
    /// update) was only "offline", relaunched forever with nothing on it to
    /// say why. It now says it needs installing again, keeps its record, and
    /// starts by itself, the notice gone, once the program is there.
    #[tokio::test]
    async fn a_plugin_whose_program_is_missing_says_it_needs_installing_again() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("0.2.1").join("plugin.sh");
        let config = dir.path().join("plugin.toml");
        std::fs::write(&config, "").unwrap();
        let mark = PathBuf::from(format!("{}.ran", config.display()));
        let plugins = Arc::new(RwLock::new(HashMap::from([(
            "plugin.test".to_string(),
            PluginRecord::managed_seed(
                "plugin.test".into(),
                Some(config.display().to_string()),
                Some(bin.display().to_string()),
                true,
                Some("0.2.1".into()),
            ),
        )])));
        let notice = || async {
            plugins.read().await["plugin.test"]
                .notices
                .iter()
                .find(|n| n.code == NEEDS_REINSTALL)
                .cloned()
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            PluginProcess {
                id: "plugin.test".into(),
                binary: bin.clone(),
                config: config.clone(),
                enabled: true,
                ..PluginProcess::default()
            },
            cmd_rx,
            Arc::clone(&plugins),
            EventBus::new(16),
            shutdown_rx,
        ));

        let t = Instant::now();
        let raised = loop {
            if let Some(n) = notice().await {
                break n;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "no notice was raised");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(raised.level, hc_types::NoticeLevel::Error);
        assert!(raised.message.contains("installed again"), "{raised:?}");
        assert!(raised.remedy.as_deref().unwrap().contains("0.2.1"));
        // The record is kept as it was: nothing of the plugin is dropped.
        {
            let map = plugins.read().await;
            let rec = &map["plugin.test"];
            assert_eq!(
                rec.binary_path.as_deref(),
                Some(&*bin.display().to_string())
            );
            assert_eq!(rec.installed_version.as_deref(), Some("0.2.1"));
            assert!(rec.enabled);
        }

        // Installed again: the program is back and the plugin is restarted.
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "#!/bin/sh\ntouch \"$1.ran\"\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        cmd_tx.send(PluginCommand::Restart).await.unwrap();
        let t = Instant::now();
        while !mark.exists() || notice().await.is_some() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "it did not start, or still says it needs installing again"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }

    /// A turned-off plugin is never launched, so nothing found out that its
    /// program was missing until someone turned it on.
    #[tokio::test]
    async fn a_turned_off_plugin_whose_program_is_missing_says_so_too() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("gone");
        let plugins = Arc::new(RwLock::new(HashMap::from([(
            "plugin.test".to_string(),
            PluginRecord::managed_seed("plugin.test".into(), None, None, false, None),
        )])));
        let (_cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            PluginProcess {
                id: "plugin.test".into(),
                binary: bin,
                config: dir.path().join("plugin.toml"),
                enabled: false,
                ..PluginProcess::default()
            },
            cmd_rx,
            Arc::clone(&plugins),
            EventBus::new(16),
            shutdown_rx,
        ));
        let t = Instant::now();
        loop {
            let map = plugins.read().await;
            let rec = &map["plugin.test"];
            if rec.notices.iter().any(|n| n.code == NEEDS_REINSTALL) {
                assert_eq!(rec.status, "stopped");
                break;
            }
            drop(map);
            assert!(t.elapsed() < Duration::from_secs(5), "no notice was raised");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }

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
            ..PluginProcess::default()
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
                ..PluginProcess::default()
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

#[cfg(all(test, unix))]
mod contain_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn no_landlock() -> hc_sandbox::Support {
        hc_sandbox::Support::Unsupported(hc_sandbox::Unsupported::NoLandlock)
    }

    /// A stand-in plugin that marks its private folder when it runs, and
    /// tries to leave a file beside its settings, where it must not.
    fn fake_plugin(dir: &std::path::Path) -> (PathBuf, PathBuf, PathBuf) {
        let bin = dir.join("plugin.sh");
        std::fs::write(
            &bin,
            "#!/bin/sh\n\
             touch \"$0.escaped\" 2>/dev/null\n\
             touch \"$TMPDIR/scratch\" && touch \"$HOMECORE_PLUGIN_DATA/ran\"\n\
             env > \"$1.env\" 2>/dev/null\n\
             touch \"$1.ran\" 2>/dev/null\n\
             exec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Its settings are in its own folder, as an installed plugin's are.
        let plugins_dir = dir.join("plugins");
        let config = hc_api::plugin_config_store::own_config_path(&plugins_dir, "plugin.test");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "").unwrap();
        (
            bin,
            config,
            hc_api::plugin_install::plugin_data_dir(&plugins_dir, "plugin.test"),
        )
    }

    fn contained_record(bin: &std::path::Path, config: &std::path::Path) -> PluginRecord {
        let mut rec = PluginRecord::managed_seed(
            "plugin.test".into(),
            Some(config.display().to_string()),
            Some(bin.display().to_string()),
            true,
            Some("0.1.0".into()),
        );
        rec.contained = true;
        rec
    }

    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let t = Instant::now();
        while !done() {
            assert!(t.elapsed() < Duration::from_secs(10), "{what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// On a machine that cannot contain it, a contained plugin is not
    /// started, says why on itself, and is not tried again by itself. Once
    /// an admin turns containment off it starts and the notice goes.
    #[tokio::test]
    async fn a_plugin_that_cannot_be_contained_is_not_started() {
        std::env::set_var("HC_TEST_API_TOKEN", "not-for-plugins");
        let dir = tempfile::tempdir().unwrap();
        let (binary, config, data_dir) = fake_plugin(dir.path());
        let ran = PathBuf::from(format!("{}.ran", config.display()));
        let plugins = Arc::new(RwLock::new(HashMap::from([(
            "plugin.test".to_string(),
            contained_record(&binary, &config),
        )])));
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            PluginProcess {
                id: "plugin.test".into(),
                binary,
                config: config.clone(),
                enabled: true,
                data_dir: data_dir.clone(),
                probe: no_landlock,
            },
            cmd_rx,
            Arc::clone(&plugins),
            EventBus::new(16),
            shutdown_rx,
        ));

        let t = Instant::now();
        let notice = loop {
            let found = plugins.read().await["plugin.test"]
                .notices
                .iter()
                .find(|n| n.code == hc_api::CANNOT_CONTAIN)
                .cloned();
            if let Some(n) = found {
                break n;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "no notice was raised");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(notice.level, hc_types::NoticeLevel::Error);
        assert!(notice.message.contains("not started"), "{notice:?}");
        assert!(notice.message.contains("Landlock"), "{notice:?}");
        assert!(
            notice
                .remedy
                .as_deref()
                .unwrap()
                .contains("without containment"),
            "{notice:?}"
        );

        // Not started, and not tried again by itself.
        tokio::time::sleep(Duration::from_millis(800)).await;
        {
            let map = plugins.read().await;
            let rec = &map["plugin.test"];
            assert_eq!(rec.status, "offline");
            assert_eq!(rec.restart_count, 0, "it was tried again by itself");
            assert_eq!(rec.containment, None);
            assert_eq!(
                rec.notices
                    .iter()
                    .filter(|n| n.code == hc_api::CANNOT_CONTAIN)
                    .count(),
                1
            );
        }
        assert!(!ran.exists(), "it was started uncontained");
        assert!(!data_dir.join("ran").exists(), "it was started");

        // A restart while nothing has changed fails the same way, and still
        // starts nothing.
        cmd_tx.send(PluginCommand::Restart).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!ran.exists(), "a restart started it uncontained");

        // An admin turns containment off (what PATCH does), and it runs.
        plugins
            .write()
            .await
            .get_mut("plugin.test")
            .unwrap()
            .contained = false;
        cmd_tx.send(PluginCommand::RestartIfRunning).await.unwrap();
        wait_until("it did not start once uncontained", || ran.exists()).await;
        // Not contained, it has homeCore's whole environment, as before.
        let env = std::fs::read_to_string(format!("{}.env", config.display())).unwrap();
        assert!(env.contains("HC_TEST_API_TOKEN=not-for-plugins"), "{env}");
        assert!(env.contains("HOMECORE_SUPERVISED="), "{env}");
        assert!(!env.contains("HOMECORE_PLUGIN_DATA="), "{env}");
        assert_eq!(
            env.lines()
                .find(|l| l.starts_with("HOME="))
                .map(str::to_string),
            std::env::var("HOME").ok().map(|h| format!("HOME={h}")),
        );
        let t = Instant::now();
        while plugins.read().await["plugin.test"]
            .notices
            .iter()
            .any(|n| n.code == hc_api::CANNOT_CONTAIN)
        {
            assert!(t.elapsed() < Duration::from_secs(5), "the notice stayed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }

    /// A contained plugin that could not be started (its program may not be
    /// run) has nothing in force: its record says so. It used to say
    /// `files: true, listening: true` from the rules made before the start,
    /// for a plugin that never ran. Its logs folder is made for it.
    #[tokio::test]
    async fn a_contained_plugin_that_never_started_reports_no_containment() {
        if let hc_sandbox::Support::Unsupported(why) = hc_sandbox::probe() {
            eprintln!("SKIPPED: this machine cannot contain a process: {why}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (binary, config, data_dir) = fake_plugin(dir.path());
        // There, but not a program anyone may run.
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644)).unwrap();
        let plugins = Arc::new(RwLock::new(HashMap::from([(
            "plugin.test".to_string(),
            contained_record(&binary, &config),
        )])));
        let (_cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            PluginProcess {
                id: "plugin.test".into(),
                binary,
                config: config.clone(),
                enabled: true,
                data_dir: data_dir.clone(),
                ..PluginProcess::default()
            },
            cmd_rx,
            Arc::clone(&plugins),
            EventBus::new(16),
            shutdown_rx,
        ));
        let t = Instant::now();
        loop {
            {
                let map = plugins.read().await;
                let rec = &map["plugin.test"];
                // Its first launch is not a restart; the second try is the first.
                if rec.status == "offline" && rec.restart_count >= 1 {
                    assert!(rec.contained);
                    assert_eq!(rec.containment, None, "it never ran");
                    assert!(
                        !rec.notices.iter().any(|n| n.code == hc_api::CANNOT_CONTAIN),
                        "{:?}",
                        rec.notices
                    );
                    break;
                }
            }
            assert!(t.elapsed() < Duration::from_secs(10), "it was never tried");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(data_dir.join("logs").is_dir());
        assert!(!PathBuf::from(format!("{}.ran", config.display())).exists());

        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }

    /// A plugin's first start is not a restart; being started again is.
    #[tokio::test]
    async fn a_first_start_is_not_counted_as_a_restart() {
        if let hc_sandbox::Support::Unsupported(why) = hc_sandbox::probe() {
            eprintln!("SKIPPED: this machine cannot contain a process: {why}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (binary, config, data_dir) = fake_plugin(dir.path());
        let plugins = Arc::new(RwLock::new(HashMap::from([(
            "plugin.test".to_string(),
            contained_record(&binary, &config),
        )])));
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            PluginProcess {
                id: "plugin.test".into(),
                binary,
                config: config.clone(),
                enabled: true,
                data_dir: data_dir.clone(),
                ..PluginProcess::default()
            },
            cmd_rx,
            Arc::clone(&plugins),
            EventBus::new(16),
            shutdown_rx,
        ));
        let ran = data_dir.join("ran");
        wait_until("the plugin did not run", || ran.exists()).await;
        {
            let map = plugins.read().await;
            assert_eq!(map["plugin.test"].restart_count, 0);
            assert_eq!(map["plugin.test"].last_restart, None);
        }

        std::fs::remove_file(&ran).unwrap();
        cmd_tx.send(PluginCommand::Restart).await.unwrap();
        wait_until("the plugin did not run again", || ran.exists()).await;
        {
            let map = plugins.read().await;
            assert_eq!(map["plugin.test"].restart_count, 1);
            assert!(map["plugin.test"].last_restart.is_some());
        }

        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }

    /// A contained plugin really starts under its rules: it writes in its
    /// private folder and temporary folder, not beside its settings, and
    /// its record says what is enforced.
    #[tokio::test]
    async fn a_contained_plugin_runs_kept_to_its_own_folder() {
        std::env::set_var("HC_TEST_API_TOKEN", "not-for-plugins");
        if let hc_sandbox::Support::Unsupported(why) = hc_sandbox::probe() {
            eprintln!("SKIPPED: this machine cannot contain a process: {why}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (binary, config, data_dir) = fake_plugin(dir.path());
        let plugins = Arc::new(RwLock::new(HashMap::from([(
            "plugin.test".to_string(),
            contained_record(&binary, &config),
        )])));
        let (_cmd_tx, cmd_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            PluginProcess {
                id: "plugin.test".into(),
                binary,
                config: config.clone(),
                enabled: true,
                data_dir: data_dir.clone(),
                ..PluginProcess::default()
            },
            cmd_rx,
            Arc::clone(&plugins),
            EventBus::new(16),
            shutdown_rx,
        ));

        wait_until("the contained plugin did not run", || {
            data_dir.join("ran").exists()
        })
        .await;
        assert!(data_dir.join("tmp").join("scratch").exists());
        // Give the lines after the mark time to have run.
        tokio::time::sleep(Duration::from_millis(300)).await;
        // It was given a short list of homeCore's environment, and none of
        // what else is in it.
        let env = std::fs::read_to_string(format!("{}.env", config.display())).unwrap();
        assert!(!env.contains("HC_TEST_API_TOKEN"), "{env}");
        assert!(!env.contains("not-for-plugins"), "{env}");
        let mut names: Vec<&str> = env
            .lines()
            .filter_map(|l| l.split_once('=').map(|(n, _)| n))
            // What the shell itself sets.
            .filter(|n| !matches!(*n, "PWD" | "SHLVL" | "_" | "OLDPWD"))
            .collect();
        names.sort();
        let mut expected = vec![
            "HOME",
            "HOMECORE_PLUGIN_DATA",
            "HOMECORE_SUPERVISED",
            "TMPDIR",
        ];
        expected.extend(
            hc_sandbox::PASSED_ENV
                .iter()
                .filter(|n| std::env::var_os(n).is_some()),
        );
        for (name, _) in std::env::vars().filter(|(n, _)| n.starts_with("LC_")) {
            expected.push(Box::leak(name.into_boxed_str()));
        }
        expected.sort();
        assert_eq!(names, expected, "{env}");
        assert!(
            env.contains(&format!("HOME={}", data_dir.display())),
            "{env}"
        );
        // Beside its settings is its own folder: the device list and the
        // settings' own atomic save go there.
        assert!(
            PathBuf::from(format!("{}.ran", config.display())).exists(),
            "it could not write beside its settings file"
        );
        assert!(
            !dir.path().join("plugin.sh.escaped").exists(),
            "it wrote outside its own folder"
        );
        let containment = plugins.read().await["plugin.test"].containment;
        assert!(containment.is_some_and(|c| c.files), "{containment:?}");

        shutdown_tx.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }

    /// An installed plugin gets its version folder; one placed by hand gets
    /// only its program file. Neither gets a sibling plugin's folder, the
    /// folder all settings share, or homeCore's own.
    #[test]
    fn a_plugin_s_places_are_its_own() {
        let home = std::path::Path::new("/srv/hc");
        let asks = hc_api::PluginAsks {
            listen: vec![8090],
            devices: vec!["/dev/ttyUSB0".into()],
        };
        let data = hc_api::plugin_install::plugin_data_dir(&home.join("plugins"), "plugin.a");
        let installed = plugin_places(
            &home.join("plugins/plugin.a/0.1.0/hc-a"),
            &home.join("plugins/plugin.a/data/config/plugin.a.toml"),
            &data,
            &asks,
        );
        assert_eq!(installed.program, None);
        assert_eq!(
            installed.program_dirs,
            vec![home.join("plugins/plugin.a/0.1.0")]
        );
        assert_eq!(installed.data_dir, home.join("plugins/plugin.a/data"));
        assert_eq!(installed.listen, vec![8090]);

        let policy = hc_sandbox::plugin_policy(&installed);
        let reachable = |p: &std::path::Path| {
            policy
                .read_write
                .iter()
                .chain(&policy.read_only)
                .chain(&policy.read_execute)
                .chain(&policy.devices)
                .any(|g| p.starts_with(g))
        };
        assert!(reachable(
            &home.join("plugins/plugin.a/data/config/plugin.a.toml")
        ));
        assert!(reachable(&home.join("plugins/plugin.a/data/logs/hc-a.log")));
        assert!(!reachable(&home.join("config/plugins/plugin.a.toml")));
        assert!(reachable(&home.join("plugins/plugin.a/data/kept.json")));
        assert!(reachable(&home.join("plugins/plugin.a/0.1.0/ui/index.js")));
        for out in [
            "config/plugins/plugin.b.toml",
            "config/plugins/managed.toml",
            "config/plugins",
            "config/homecore.toml",
            "config/logs",
            "data/state.redb",
            "plugins/plugin.b/0.2.0/hc-b",
            "plugins/plugin.b/data",
            "plugins",
            "",
        ] {
            assert!(!reachable(&home.join(out)), "{out} is reachable");
        }

        // A program in a folder that is not the plugin's alone.
        let by_hand = plugin_places(
            &home.join("target/debug/hc-a"),
            &home.join("config/plugins/plugin.a.toml"),
            &data,
            &hc_api::PluginAsks::default(),
        );
        assert_eq!(by_hand.program, Some(home.join("target/debug/hc-a")));
        assert!(by_hand.program_dirs.is_empty());
    }
}
