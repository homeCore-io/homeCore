//! `hc-logging` — config-driven multi-output logging for homeCore.
//!
//! Initializes the global `tracing` subscriber from the `[logging]` section of
//! `homecore.toml`.  Three simultaneous outputs are supported, each with its
//! own format and level filter:
//!
//! - **stderr** — human-readable (pretty/compact/json) with optional ANSI color
//! - **file** — rolling log file (daily/hourly) in JSON or text format
//! - **syslog** — UDP or TCP to a remote syslog server (RFC 3164 or RFC 5424)
//!
//! # Usage (in `main.rs`)
//!
//! ```rust,ignore
//! // Load config first (no logging yet — use eprintln! for parse errors)
//! let config: AppConfig = /* toml parse */;
//!
//! // Initialize — keep the handle alive for the lifetime of the process.
//! let _logging = hc_logging::init(&config.logging)?;
//!
//! tracing::info!("homeCore starting");
//! ```

pub mod broadcast_layer;
pub mod config;
pub mod filter;
mod redact;
mod rotating_writer;
pub mod syslog_layer;
pub mod warn_file;

pub use broadcast_layer::{BroadcastLayer, LogRing, LogSender};
pub use config::LoggingConfig;
pub use filter::{
    noise_suppression_directives, with_noise_suppression, NOISE_SUPPRESSION_DEFAULTS,
};
pub use warn_file::WarnFile;

impl LoggingConfig {
    /// Resolve any empty or relative path fields against `base_dir`.
    ///
    /// Call this after deserialising from TOML and before calling [`init`].
    /// Absolute paths in the config are left unchanged.
    pub fn resolve_paths(&mut self, base_dir: &std::path::Path) {
        // Main file log dir.
        let dir = &mut self.file.dir;
        if dir.is_empty() {
            *dir = base_dir.join("logs").to_string_lossy().into_owned();
        } else if !std::path::Path::new(dir.as_str()).is_absolute() {
            *dir = base_dir.join(dir.as_str()).to_string_lossy().into_owned();
        }
        // Rules file dir — defaults to the same dir as the main file log.
        let rules_dir = &mut self.rules_file.dir;
        if rules_dir.is_empty() {
            *rules_dir = self.file.dir.clone();
        } else if !std::path::Path::new(rules_dir.as_str()).is_absolute() {
            *rules_dir = base_dir
                .join(rules_dir.as_str())
                .to_string_lossy()
                .into_owned();
        }
    }
}

use anyhow::Result;
use config::{FileConfig, OutputFormat, StderrConfig, TimeDisplay};
use filter::{build_filter, build_filter_string};
use syslog_layer::SyslogLayer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::{prelude::*, Registry};

// ── timestamp formatter ────────────────────────────────────────────────────

/// Timestamp formatter for tracing layers.
///
/// `Local` → `2026-03-25T09:32:00.123-05:00`
/// `Utc`   → `2026-03-25T14:32:00.123Z`
#[derive(Clone, Debug)]
struct HcTimer {
    utc: bool,
}

impl HcTimer {
    fn from_display(display: &TimeDisplay) -> Self {
        Self {
            utc: matches!(display, TimeDisplay::Utc),
        }
    }
}

impl FormatTime for HcTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        // Route through hc-time so "local" honors the configured
        // [location].timezone, not the process's TZ env / /etc/localtime.
        // Plain chrono::Local::now() reads the latter and shows UTC
        // inside containers regardless of where the operator lives.
        if self.utc {
            hc_time::UtcTime.format_time(w)
        } else {
            hc_time::ConfiguredTzTime.format_time(w)
        }
    }
}

/// Returned by [`init`].  Must be kept alive for the entire process lifetime.
/// Dropping it flushes and closes the background file-writer threads.
pub struct LoggingHandle {
    _file_guard: Option<tracing_appender::non_blocking::WorkerGuard>,
    _rules_file_guard: Option<tracing_appender::non_blocking::WorkerGuard>,
}

pub type DynLayer = Box<dyn tracing_subscriber::Layer<Registry> + Send + Sync>;

/// Type-erased trait for reloading an EnvFilter at runtime.
trait FilterReloader: Send + Sync {
    fn reload(&self, filter: tracing_subscriber::EnvFilter) -> Result<(), String>;
}

impl<S> FilterReloader for tracing_subscriber::reload::Handle<tracing_subscriber::EnvFilter, S>
where
    S: 'static,
{
    fn reload(&self, filter: tracing_subscriber::EnvFilter) -> Result<(), String> {
        tracing_subscriber::reload::Handle::reload(self, filter)
            .map_err(|e| format!("failed to reload log filter: {e}"))
    }
}

/// Handle for changing the global log level at runtime.
///
/// Internally wraps a type-erased `tracing_subscriber::reload::Handle` that
/// controls a top-level `EnvFilter` on the subscriber registry.  All per-layer
/// filters still apply — this acts as a global minimum-level gate.
///
/// Clone-safe (all state is `Arc`-wrapped).
#[derive(Clone)]
pub struct LogLevelHandle {
    inner: std::sync::Arc<dyn FilterReloader>,
    current: std::sync::Arc<std::sync::Mutex<String>>,
}

impl LogLevelHandle {
    /// Create a `LogLevelHandle` from a `tracing_subscriber::reload::Handle`.
    ///
    /// This is the public constructor for plugins that manage their own
    /// `tracing` subscriber setup but want to integrate with the SDK's
    /// `set_log_level` management command.
    ///
    /// `initial_directives` should be the filter string used when the
    /// subscriber was created (e.g. `"info"` or `"hc_wled=debug,warn"`).
    pub fn from_reload_handle<S: 'static>(
        handle: tracing_subscriber::reload::Handle<tracing_subscriber::EnvFilter, S>,
        initial_directives: impl Into<String>,
    ) -> Self {
        Self {
            inner: std::sync::Arc::new(handle),
            current: std::sync::Arc::new(std::sync::Mutex::new(initial_directives.into())),
        }
    }

    /// Change the global log level.
    ///
    /// Accepts any valid `EnvFilter` directive string:
    /// - Simple: `"debug"`, `"info"`, `"warn"`
    /// - Targeted: `"hc_core=debug,info"`, `"hc_api=trace,warn"`
    /// - Same syntax as `RUST_LOG`
    pub fn set_level(&self, directives: &str) -> Result<(), String> {
        let new_filter: tracing_subscriber::EnvFilter = directives
            .parse()
            .map_err(|e| format!("invalid log filter directive: {e}"))?;
        self.inner.reload(new_filter)?;
        *self.current.lock().unwrap() = directives.to_string();
        Ok(())
    }

    /// Return the current directive string.
    pub fn current_level(&self) -> String {
        self.current.lock().unwrap().clone()
    }
}

/// Initialize the global `tracing` subscriber from a [`LoggingConfig`],
/// also wiring in a [`BroadcastLayer`] for the log-streaming WebSocket.
///
/// Returns the logging handle (keep alive for process lifetime), the
/// broadcast sender and ring buffer for the API layer, and a
/// [`LogLevelHandle`] for runtime log level changes.
pub fn init_with_broadcast(
    config: &LoggingConfig,
    ring_capacity: usize,
) -> Result<(LoggingHandle, LogSender, LogRing, LogLevelHandle)> {
    init_with_broadcast_and(config, ring_capacity, Vec::new(), None)
}

/// [`init_with_broadcast`], plus layers that read the log rather than show
/// it, which the log level doesn't reach: `broker_watchers` see rumqttd's
/// connection lines (see [`WATCHED`]) and `warn_file` gets every warning and
/// error. Set the level to `error` and the warnings are still kept on disk;
/// set it to `off` and the broker is still watched.
pub fn init_with_broadcast_and(
    config: &LoggingConfig,
    ring_capacity: usize,
    broker_watchers: Vec<DynLayer>,
    warn_file: Option<&WarnFile>,
) -> Result<(LoggingHandle, LogSender, LogRing, LogLevelHandle)> {
    use tracing_subscriber::filter::LevelFilter;
    let mut readers: Vec<DynLayer> = broker_watchers
        .into_iter()
        .map(|w| w.with_filter(watched()).boxed())
        .collect();
    if let Some(w) = warn_file {
        readers.push(w.layer().with_filter(LevelFilter::WARN).boxed());
    }
    let (broadcast_layer, tx, ring) = BroadcastLayer::new(ring_capacity);
    let (handle, level_handle) = init_inner(config, Some(broadcast_layer), readers)?;
    Ok((handle, tx, ring, level_handle))
}

/// Initialize the global `tracing` subscriber from a [`LoggingConfig`].
///
/// Call this exactly once, early in `main()`, before spawning any tasks.
/// If the global subscriber is already set this returns an error.
pub fn init(config: &LoggingConfig) -> Result<LoggingHandle> {
    let (handle, _level_handle) = init_inner(config, None, Vec::new())?;
    Ok(handle)
}

fn init_inner(
    config: &LoggingConfig,
    broadcast: Option<BroadcastLayer>,
    extra: Vec<DynLayer>,
) -> Result<(LoggingHandle, LogLevelHandle)> {
    let mut layers: Vec<DynLayer> = Vec::new();
    let mut file_guard: Option<tracing_appender::non_blocking::WorkerGuard> = None;
    let mut rules_file_guard: Option<tracing_appender::non_blocking::WorkerGuard> = None;

    let timer = HcTimer::from_display(&config.time_display);
    let use_local_time = matches!(config.time_display, TimeDisplay::Local);

    // ── Level filter ──────────────────────────────────────────────────────
    // An EnvFilter in a reload::Layer, so the level can be changed at
    // runtime via the returned LogLevelHandle. It sits over every output
    // (stderr, files, syslog, the live stream) as a minimum-level gate, with
    // each output's own filter on top. The `extra` layers sit beside it, not
    // under it, and bring their own filters.
    let initial_directives = build_filter_string(config, None);
    let global_filter: tracing_subscriber::EnvFilter = initial_directives
        .parse()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let (reload_layer, reload_handle) = tracing_subscriber::reload::Layer::new(global_filter);

    // ── stderr ────────────────────────────────────────────────────────────
    if config.stderr.enabled {
        let filter = build_filter(config, None);
        layers.push(build_stderr_layer(&config.stderr, filter, timer.clone()));
    }

    // ── rolling file ──────────────────────────────────────────────────────
    if config.file.enabled {
        std::fs::create_dir_all(&config.file.dir).unwrap_or_else(|e| {
            eprintln!("hc-logging: cannot create log dir {}: {e}", config.file.dir);
        });
        let filter = build_filter(config, None);
        match build_file_layer(&config.file, filter, timer.clone()) {
            Ok((layer, guard)) => {
                file_guard = Some(guard);
                layers.push(layer);
            }
            Err(e) => eprintln!("hc-logging: cannot open log file: {e}"),
        }
    }

    // ── rules file ────────────────────────────────────────────────────────
    // Dedicated file capturing only hc_core (engine, executor, scheduler)
    // at debug level — provides a clean, noise-free rule audit trail.
    if config.rules_file.enabled {
        std::fs::create_dir_all(&config.rules_file.dir).unwrap_or_else(|e| {
            eprintln!(
                "hc-logging: cannot create rules log dir {}: {e}",
                config.rules_file.dir
            );
        });
        // Hard-wired filter: only hc_core at debug, everything else OFF.
        let filter = tracing_subscriber::EnvFilter::new("hc_core=debug");
        let cfg = config::FileConfig {
            enabled: true,
            dir: config.rules_file.dir.clone(),
            prefix: config.rules_file.prefix.clone(),
            rotation: config.rules_file.rotation.clone(),
            max_size_mb: config.rules_file.max_size_mb,
            compress: config.rules_file.compress,
            prune_after_days: config.rules_file.prune_after_days,
            format: config.rules_file.format.clone(),
        };
        match build_file_layer(&cfg, filter, timer.clone()) {
            Ok((layer, guard)) => {
                rules_file_guard = Some(guard);
                layers.push(layer);
            }
            Err(e) => eprintln!("hc-logging: cannot open rules log file: {e}"),
        }
    }

    // ── syslog ────────────────────────────────────────────────────────────
    if config.syslog.enabled {
        let filter = build_filter(config, config.syslog.level.as_deref());
        match SyslogLayer::new(&config.syslog, use_local_time) {
            Ok(layer) => layers.push(layer.with_filter(filter).boxed()),
            Err(e) => eprintln!("hc-logging: syslog init failed ({e}); skipping syslog output"),
        }
    }

    // If everything is disabled, fall back to a basic stderr subscriber so
    // there is always at least one output.
    if layers.is_empty() {
        let filter = build_filter(config, None);
        layers.push(build_stderr_layer(
            &StderrConfig::default(),
            filter,
            timer.clone(),
        ));
    }

    // ── broadcast layer (optional, for WS log streaming) ──────────────────
    if let Some(bl) = broadcast {
        layers.push(bl.boxed());
    }

    // Compose: Registry → [outputs under the level filter] + extra readers.
    use tracing_subscriber::util::SubscriberInitExt;
    let mut all: Vec<DynLayer> = vec![layers.with_filter(reload_layer).boxed()];
    all.extend(extra);
    let subscriber = Registry::default().with(all);
    subscriber
        .try_init()
        .map_err(|e| anyhow::anyhow!("Failed to install global tracing subscriber: {e}"))?;

    let level_handle = LogLevelHandle {
        inner: std::sync::Arc::new(reload_handle),
        current: std::sync::Arc::new(std::sync::Mutex::new(initial_directives)),
    };

    Ok((
        LoggingHandle {
            _file_guard: file_guard,
            _rules_file_guard: rules_file_guard,
        },
        level_handle,
    ))
}

// ── layer builders ─────────────────────────────────────────────────────────

fn build_stderr_layer(
    cfg: &StderrConfig,
    filter: tracing_subscriber::EnvFilter,
    timer: HcTimer,
) -> DynLayer {
    stderr_layer_to(cfg, filter, timer, std::io::stderr)
}

/// [`build_stderr_layer`] writing to `writer`, so a test can read it.
fn stderr_layer_to<W>(
    cfg: &StderrConfig,
    filter: tracing_subscriber::EnvFilter,
    timer: HcTimer,
    writer: W,
) -> DynLayer
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    let ansi = cfg.ansi;
    match cfg.format {
        OutputFormat::Json => tracing_subscriber::fmt::layer()
            .with_timer(timer)
            .json()
            .map_event_format(redact::Redacting)
            .map_fmt_fields(redact::Masking)
            .with_writer(writer)
            .with_ansi(ansi)
            .with_filter(filter)
            .boxed(),
        OutputFormat::Compact => tracing_subscriber::fmt::layer()
            .with_timer(timer)
            .compact()
            .map_event_format(redact::Redacting)
            .map_fmt_fields(redact::Masking)
            .with_writer(writer)
            .with_ansi(ansi)
            .with_filter(filter)
            .boxed(),
        OutputFormat::Pretty => tracing_subscriber::fmt::layer()
            .with_timer(timer)
            .pretty()
            .map_event_format(redact::Redacting)
            .map_fmt_fields(redact::Masking)
            .with_writer(writer)
            .with_ansi(ansi)
            .with_filter(filter)
            .boxed(),
    }
}

fn build_file_layer(
    cfg: &FileConfig,
    filter: tracing_subscriber::EnvFilter,
    timer: HcTimer,
) -> anyhow::Result<(DynLayer, tracing_appender::non_blocking::WorkerGuard)> {
    use rotating_writer::RotatingWriter;

    let writer = RotatingWriter::new(
        std::path::PathBuf::from(&cfg.dir),
        cfg.prefix.clone(),
        cfg.rotation.clone(),
        cfg.max_size_mb.saturating_mul(1024 * 1024),
        cfg.compress,
        cfg.prune_after_days,
    )?;
    let (non_blocking, guard) = tracing_appender::non_blocking(writer);

    let layer: DynLayer = match cfg.format {
        OutputFormat::Json => tracing_subscriber::fmt::layer()
            .with_timer(timer)
            .json()
            .map_event_format(redact::Redacting)
            .map_fmt_fields(redact::Masking)
            .with_writer(non_blocking)
            .with_ansi(false)
            .with_filter(filter)
            .boxed(),
        OutputFormat::Compact => tracing_subscriber::fmt::layer()
            .with_timer(timer)
            .compact()
            .map_event_format(redact::Redacting)
            .map_fmt_fields(redact::Masking)
            .with_writer(non_blocking)
            .with_ansi(false)
            .with_filter(filter)
            .boxed(),
        OutputFormat::Pretty => tracing_subscriber::fmt::layer()
            .with_timer(timer)
            .pretty()
            .map_event_format(redact::Redacting)
            .map_fmt_fields(redact::Masking)
            .with_writer(non_blocking)
            .with_ansi(false)
            .with_filter(filter)
            .boxed(),
    };

    Ok((layer, guard))
}

/// What the broker's watchers need: rumqttd's connect span (info) and its
/// "Duplicate client_id" line (error), from its router, for who is knocked
/// off; its listener's `accept` line (debug, with the peer address) and the
/// connection span and last words that follow, for who is connected.
// The broker's `accept` line is DEBUG (it is bookkeeping in the log), so its
// listener is watched at debug.
const WATCHED: &str = "rumqttd::router::routing=info,rumqttd::server::broker=debug";

/// The filter for the broker's watchers: [`WATCHED`] and nothing else.
fn watched() -> tracing_subscriber::filter::Targets {
    WATCHED.parse().expect("WATCHED is a valid list of targets")
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, Layer};

    /// Records the message of every event it is given.
    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<String>>>);

    impl<S: Subscriber> Layer<S> for Seen {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let line = broadcast_layer::line_from_event(event);
            self.0.lock().unwrap().push(line.message);
        }
    }

    impl Seen {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    /// The level reaches what the log shows, not what reads it: at `error`
    /// a warning still reaches the warn file and rumqttd's connection lines
    /// still reach the broker's watchers, and turning the level back up
    /// shows warnings again.
    #[test]
    fn the_level_does_not_blind_the_readers() {
        use tracing_subscriber::filter::LevelFilter;
        let dir = std::env::temp_dir().join(format!(
            "hc-logging-readers-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let warn_file = WarnFile::open(&dir, warn_file::DEFAULT_MAX_BYTES).unwrap();
        let shown = Seen::default();
        let watcher = Seen::default();

        let (reload_layer, handle) =
            tracing_subscriber::reload::Layer::new(tracing_subscriber::EnvFilter::new("error"));
        let level = LogLevelHandle::from_reload_handle(handle, "error");
        let outputs: Vec<DynLayer> = vec![shown.clone().boxed()];
        let all: Vec<DynLayer> = vec![
            outputs.with_filter(reload_layer).boxed(),
            watcher.clone().with_filter(watched()).boxed(),
            warn_file.layer().with_filter(LevelFilter::WARN).boxed(),
        ];
        let sub = Registry::default().with(all);

        tracing::subscriber::with_default(sub, || {
            tracing::warn!("a warning");
            tracing::info!(target: "rumqttd::server::broker", "accept");
            tracing::info!(target: "rumqttd::other", "not watched");
            assert!(shown.take().is_empty(), "error level shows no warning");
            assert_eq!(watcher.take(), vec!["accept"]);

            level.set_level("warn").unwrap();
            tracing::warn!("shown now");
            assert_eq!(shown.take(), vec!["shown now"]);
        });

        let kept: Vec<String> = warn_file.read().into_iter().map(|l| l.message).collect();
        assert_eq!(kept, vec!["a warning", "shown now"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;
    use crate::redact::tests::{assert_masked, log_two_secrets, Buf};

    pub(super) const FORMATS: [OutputFormat; 3] = [
        OutputFormat::Json,
        OutputFormat::Compact,
        OutputFormat::Pretty,
    ];

    /// The console masks a secret-named field and a bearer token, in every
    /// format.
    #[test]
    fn stderr_masks_secrets_in_every_format() {
        for format in FORMATS {
            let buf = Buf::default();
            let cfg = StderrConfig {
                enabled: true,
                format: format.clone(),
                ansi: false,
            };
            let layer = stderr_layer_to(
                &cfg,
                tracing_subscriber::EnvFilter::new("info"),
                HcTimer { utc: true },
                buf.clone(),
            );
            tracing::subscriber::with_default(Registry::default().with(layer), log_two_secrets);
            assert_masked(&buf.text());
        }
    }

    /// The log file masks them too, in every format.
    #[test]
    fn the_log_file_masks_secrets_in_every_format() {
        for format in FORMATS {
            let dir = std::env::temp_dir().join(format!(
                "hc-logging-redact-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = FileConfig {
                dir: dir.to_string_lossy().into_owned(),
                format: format.clone(),
                ..FileConfig::default()
            };
            let (layer, guard) = build_file_layer(
                &cfg,
                tracing_subscriber::EnvFilter::new("info"),
                HcTimer { utc: true },
            )
            .unwrap();
            tracing::subscriber::with_default(Registry::default().with(layer), log_two_secrets);
            drop(guard); // flushes the writer thread

            let mut out = String::new();
            for entry in std::fs::read_dir(&dir).unwrap() {
                out.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
            }
            let _ = std::fs::remove_dir_all(&dir);
            assert_masked(&out);
        }
    }
}

#[cfg(test)]
mod span_and_error_redaction_tests {
    use super::*;
    use crate::redact::tests::{assert_masked, Buf};
    use crate::redact::{Masking, Redacting};
    use std::error::Error;
    use std::fmt;

    /// Secrets recorded on a span, when it is made and later, and a line
    /// logged inside it.
    fn log_in_secret_span() {
        let span = tracing::info_span!(
            "login",
            password = "hunter2",
            user = "ann",
            token = tracing::field::Empty,
            note = tracing::field::Empty,
        );
        let _in = span.enter();
        span.record("token", "abc123");
        span.record("note", "sent Authorization: Bearer abc123");
        tracing::info!("signing in");
    }

    /// Every line of JSON output is one valid JSON object.
    fn assert_json_lines(out: &str) {
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
        }
    }

    #[test]
    fn span_fields_are_masked_on_stderr_in_every_format() {
        for format in super::redaction_tests::FORMATS {
            let buf = Buf::default();
            let cfg = StderrConfig {
                enabled: true,
                format: format.clone(),
                ansi: false,
            };
            let layer = stderr_layer_to(
                &cfg,
                tracing_subscriber::EnvFilter::new("info"),
                HcTimer { utc: true },
                buf.clone(),
            );
            tracing::subscriber::with_default(Registry::default().with(layer), log_in_secret_span);
            let out = buf.text();
            assert_masked(&out);
            if matches!(format, OutputFormat::Json) {
                assert_json_lines(&out);
            }
        }
    }

    #[test]
    fn span_fields_are_masked_in_the_log_file_in_every_format() {
        for format in super::redaction_tests::FORMATS {
            let dir = std::env::temp_dir().join(format!(
                "hc-logging-span-redact-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = FileConfig {
                dir: dir.to_string_lossy().into_owned(),
                format: format.clone(),
                ..FileConfig::default()
            };
            let (layer, guard) = build_file_layer(
                &cfg,
                tracing_subscriber::EnvFilter::new("info"),
                HcTimer { utc: true },
            )
            .unwrap();
            tracing::subscriber::with_default(Registry::default().with(layer), log_in_secret_span);
            drop(guard);
            let mut out = String::new();
            for entry in std::fs::read_dir(&dir).unwrap() {
                out.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
            }
            let _ = std::fs::remove_dir_all(&dir);
            assert_masked(&out);
            if matches!(format, OutputFormat::Json) {
                assert_json_lines(&out);
            }
        }
    }

    /// An error with a source.
    #[derive(Debug)]
    struct Failed {
        text: &'static str,
        source: Option<Box<Failed>>,
    }

    impl fmt::Display for Failed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.text)
        }
    }

    impl Error for Failed {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.source.as_deref().map(|s| s as _)
        }
    }

    fn chain(outer: &'static str, inner: &'static str) -> Failed {
        Failed {
            text: outer,
            source: Some(Box::new(Failed {
                text: inner,
                source: None,
            })),
        }
    }

    /// The four formats, with and without masking, no time, to `buf`.
    fn layer_for(format: &str, masked: bool, buf: Buf) -> DynLayer {
        let base = tracing_subscriber::fmt::layer()
            .without_time()
            .with_ansi(false)
            .with_writer(buf);
        macro_rules! pick {
            ($l:expr) => {
                if masked {
                    $l.map_event_format(Redacting)
                        .map_fmt_fields(Masking)
                        .boxed()
                } else {
                    $l.boxed()
                }
            };
        }
        match format {
            "full" => pick!(base),
            "compact" => pick!(base.compact()),
            "pretty" => pick!(base.pretty()),
            _ => pick!(base.json()),
        }
    }

    fn render(format: &str, masked: bool, log: fn()) -> String {
        let buf = Buf::default();
        let layer = layer_for(format, masked, buf.clone());
        tracing::subscriber::with_default(Registry::default().with(layer), log);
        buf.text()
    }

    /// A masked line keeps its error's chain of sources, with the error's
    /// own text, and each source's, masked.
    #[test]
    fn a_masked_line_keeps_the_error_sources() {
        fn log() {
            let e = chain("request failed: token=abc123", "refused, Bearer abc123");
            tracing::warn!(error = &e as &dyn Error, password = "hunter2", "failed");
            let e = chain("request failed", "connection refused");
            tracing::warn!(error = &e as &dyn Error, password = "hunter2", "failed");
        }
        for format in ["compact", "full"] {
            let out = render(format, true, log);
            assert!(!out.contains("abc123") && !out.contains("hunter2"), "{out}");
            assert!(
                out.contains("error=request failed: token=<redacted> error.sources=[refused, Bearer <redacted>]"),
                "{format}: {out}"
            );
            assert!(
                out.contains("error=request failed error.sources=[connection refused]"),
                "{format}: {out}"
            );
        }
    }

    /// Nothing to mask, nothing changed: spans (made, and recorded on
    /// later) and an error with a source read exactly as without masking.
    #[test]
    fn output_with_nothing_to_mask_is_unchanged() {
        fn log() {
            let span = tracing::info_span!(
                "poll",
                device = "lamp",
                n = 3,
                state = tracing::field::Empty
            );
            let _in = span.enter();
            span.record("state", "on");
            let e = chain("poll failed", "timed out");
            tracing::warn!(error = &e as &dyn Error, "giving up on {}", "lamp");
            tracing::info!(attempt = 2, "retrying");
        }
        for format in ["full", "compact", "pretty", "json"] {
            assert_eq!(
                render(format, false, log),
                render(format, true, log),
                "{format}"
            );
        }
    }

    /// A line already masked by the event formatter isn't masked twice.
    #[test]
    fn masked_text_is_not_masked_again() {
        fn log() {
            tracing::warn!(note = "Bearer abc123", "token=abc123 sent");
        }
        for format in ["full", "compact"] {
            let out = render(format, true, log);
            assert!(out.contains("token=<redacted> sent"), "{out}");
            assert!(out.contains("note=\"Bearer <redacted>\""), "{out}");
        }
    }
}
