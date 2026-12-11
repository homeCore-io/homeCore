//! Configurable log rotation and compression, plus the plugin's tracing setup.
//!
//! Supports time-based rotation (hourly/daily/weekly/never), optional size-based
//! rotation, and gzip compression of rotated files.
//!
//! This lived as a private `logging.rs` copied into eleven plugins — ~377 lines
//! each, ~4,000 in total. The copies had drifted, but only in format-arg style
//! and the plugin name in doc comments: identical public API, identical
//! behaviour. Eleven copies of a rotation-and-retention implementation is
//! eleven places to fix a bug that deletes the wrong log file, so it lives here
//! now and the plugins call [`init_logging`].
//!
//! **Config:**
//! ```toml
//! [logging]
//! level       = "info"    # stderr filter; RUST_LOG overrides this
//! rotation    = "daily"   # daily | hourly | weekly | never
//! max_size_mb = 100       # 0 = time-only rotation (no size limit)
//! compress    = true      # gzip rotated files in a background thread
//! ```

// Re-exported so plugins need only this module: `LogLevelHandle` is what
// `main.rs` threads into the management protocol for dynamic level changes, and
// `with_noise_suppression` is used by `init_logging` below.
pub use hc_logging::{with_noise_suppression, LogLevelHandle};

use flate2::{write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

// ── Config ───────────────────────────────────────────────────────────────────

fn default_level() -> String {
    "info".into()
}
fn default_max_size_mb() -> u64 {
    100
}
fn default_compress() -> bool {
    true
}

/// Rotation strategy for the log file.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum RotationStrategy {
    #[default]
    Daily,
    Hourly,
    Weekly,
    Never,
}

/// `[logging]` section in `config/config.toml`.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LoggingConfig {
    /// Stderr log level when `RUST_LOG` is not set.
    /// Accepts any `tracing` filter directive, e.g. `"debug"` or `"hc_hue=debug,rumqttc=warn"`.
    #[serde(default = "default_level")]
    pub level: String,
    /// Time-based rotation strategy: `daily` (default), `hourly`, `weekly`, or `never`.
    #[serde(default)]
    pub rotation: RotationStrategy,
    /// Rotate the active log file when it exceeds this many megabytes.
    /// Combined with `rotation` as "whichever comes first".
    /// Set to `0` to disable size-based rotation.
    #[serde(default = "default_max_size_mb")]
    pub max_size_mb: u64,
    /// Gzip-compress rotated files in a background thread.
    #[serde(default = "default_compress")]
    pub compress: bool,
    /// Delete rotated log files older than this many days.  0 = never prune.
    #[serde(default)]
    pub prune_after_days: u32,
    /// Minimum log level forwarded to the homeCore broker over MQTT.
    /// Logs below this level are only written to the local file / stderr.
    /// "info" (default) | "warn" | "debug" | "error" | "off"
    #[serde(default = "default_level")]
    pub log_forward_level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_level(),
            rotation: RotationStrategy::Daily,
            max_size_mb: default_max_size_mb(),
            compress: default_compress(),
            prune_after_days: 0,
            log_forward_level: default_level(),
        }
    }
}

// ── RotatingWriter ────────────────────────────────────────────────────────────

/// File writer that rotates on a time schedule and/or when a size limit is hit.
/// Implements `std::io::Write`; pass to `tracing_appender::non_blocking`.
pub struct RotatingWriter {
    file: File,
    bytes_written: u64,
    max_bytes: u64,
    rotation: RotationStrategy,
    current_period: String,
    dir: PathBuf,
    prefix: String,
    compress: bool,
    period_counter: u32,
    prune_after_days: u32,
}

impl RotatingWriter {
    pub fn new(
        dir: PathBuf,
        prefix: String,
        rotation: RotationStrategy,
        max_bytes: u64,
        compress: bool,
        prune_after_days: u32,
    ) -> io::Result<Self> {
        let current_period = period_str(&rotation);
        let active = active_path(&dir, &prefix);
        let file = open_append(&active)?;
        let bytes_written = file.metadata().map(|m| m.len()).unwrap_or(0);
        let writer = Self {
            file,
            bytes_written,
            max_bytes,
            rotation,
            current_period,
            dir,
            prefix,
            compress,
            period_counter: 0,
            prune_after_days,
        };
        if prune_after_days > 0 {
            prune_old_logs(&writer.dir, &writer.prefix, prune_after_days);
        }
        Ok(writer)
    }

    fn maybe_rotate(&mut self) -> io::Result<()> {
        let new_period = period_str(&self.rotation);
        let period_changed = !new_period.is_empty() && new_period != self.current_period;
        let size_exceeded = self.max_bytes > 0 && self.bytes_written >= self.max_bytes;

        if !period_changed && !size_exceeded {
            return Ok(());
        }

        self.file.flush()?;

        if period_changed {
            self.period_counter = 0;
            self.current_period = new_period;
        }

        let rotated = self.next_rotated_path();
        let active = active_path(&self.dir, &self.prefix);

        // The active file may have been deleted out from under us (an
        // operator clearing logs): then there is nothing to rotate, only a
        // new file to open. Failing here would fail every write after it.
        match std::fs::rename(&active, &rotated) {
            Ok(()) => {
                if self.compress {
                    compress_in_background(rotated);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        self.file = open_append(&active)?;
        self.bytes_written = 0;
        self.period_counter += 1;

        if self.prune_after_days > 0 {
            prune_old_logs(&self.dir, &self.prefix, self.prune_after_days);
        }

        Ok(())
    }

    fn next_rotated_path(&self) -> PathBuf {
        let period = if self.current_period.is_empty() {
            chrono::Local::now().format("%Y-%m-%dT%H%M%S").to_string()
        } else {
            self.current_period.clone()
        };

        if self.period_counter == 0 {
            let candidate = self.dir.join(format!("{}.{period}.log", self.prefix));
            if !taken(&candidate) {
                return candidate;
            }
        }

        let start = if self.period_counter == 0 {
            1
        } else {
            self.period_counter
        };
        let mut n = start;
        loop {
            let candidate = self.dir.join(format!("{}.{period}.{n}.log", self.prefix));
            if !taken(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }
}

impl Write for RotatingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.maybe_rotate()?;
        let n = self.file.write(buf)?;
        self.bytes_written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Whether a rotated name is in use, as itself or compressed: after a restart
/// the counter starts again at 0, and `x.log` gone to `x.log.gz` must not be
/// reused, or its compression would overwrite the earlier `x.log.gz`.
fn taken(candidate: &Path) -> bool {
    let mut gz = candidate.as_os_str().to_owned();
    gz.push(".gz");
    candidate.exists() || Path::new(&gz).exists()
}

fn active_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!("{prefix}.log"))
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn period_str(rotation: &RotationStrategy) -> String {
    period_at(rotation, chrono::Local::now())
}

fn period_at<Tz: chrono::TimeZone>(rotation: &RotationStrategy, now: chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match rotation {
        RotationStrategy::Hourly => now.format("%Y-%m-%d_%H").to_string(),
        RotationStrategy::Daily => now.format("%Y-%m-%d").to_string(),
        // `%G`, the ISO week's own year: `%Y` split a week across New Year.
        RotationStrategy::Weekly => now.format("%G-W%V").to_string(),
        RotationStrategy::Never => String::new(),
    }
}

fn prune_old_logs(dir: &Path, prefix: &str, max_age_days: u32) {
    let cutoff = std::time::SystemTime::now()
        - std::time::Duration::from_secs(u64::from(max_age_days) * 86_400);

    let rotated_prefix = format!("{prefix}.");
    let active = format!("{prefix}.log");
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();

        // A rotated file of this prefix, never the active one.
        if !name.starts_with(&rotated_prefix) || *name == *active {
            continue;
        }
        if !name.ends_with(".log") && !name.ends_with(".log.gz") {
            continue;
        }

        let modified = match entry.metadata().and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(_) => continue,
        };

        if modified < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn compress_in_background(src: PathBuf) {
    std::thread::spawn(move || {
        let mut gz_os = src.as_os_str().to_owned();
        gz_os.push(".gz");
        let gz_path = PathBuf::from(gz_os);

        let result: io::Result<()> = (|| {
            let mut input = File::open(&src)?;
            let output = File::create(&gz_path)?;
            let mut encoder = GzEncoder::new(output, Compression::default());
            io::copy(&mut input, &mut encoder)?;
            encoder.finish()?;
            drop(input);
            std::fs::remove_file(&src)?;
            Ok(())
        })();

        if let Err(e) = result {
            eprintln!("log compression failed for {src:?}: {e}");
        }
    });
}

// ── Public init ───────────────────────────────────────────────────────────────

/// Initialise tracing: stderr layer + rotating compressed file layer.
///
/// - `config_path`: path to `config/config.toml`; derives the `logs/` dir.
/// - `prefix`: log file name prefix, e.g. `"hc-thermostat"` -> `logs/hc-thermostat.log`.
/// - `stderr_default`: filter used for stderr when `RUST_LOG` is unset and
///   `cfg.level` is the default `"info"`, e.g. `"hc_thermostat=info"`.
/// - `cfg`: `[logging]` config from the plugin config file.
///
/// **The returned `WorkerGuard` must be kept alive for the process lifetime.**
///
/// Also returns a [`crate::logging::LogLevelHandle`] for dynamic log level changes
/// via the plugin management protocol.
pub fn init_logging(
    config_path: &str,
    prefix: &str,
    stderr_default: &str,
    cfg: &LoggingConfig,
) -> (
    tracing_appender::non_blocking::WorkerGuard,
    crate::logging::LogLevelHandle,
    crate::mqtt_log_layer::MqttLogHandle,
) {
    let log_dir = Path::new(config_path)
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("logs"))
        .unwrap_or_else(|| PathBuf::from("logs"));
    std::fs::create_dir_all(&log_dir).ok();

    let max_bytes = cfg.max_size_mb.saturating_mul(1024 * 1024);
    let writer = RotatingWriter::new(
        log_dir,
        instance_log_prefix(config_path, prefix),
        cfg.rotation.clone(),
        max_bytes,
        cfg.compress,
        cfg.prune_after_days,
    )
    .expect("failed to open log file");

    let (non_blocking, guard) = tracing_appender::non_blocking(writer);

    // When RUST_LOG is not set: use cfg.level if the user changed it from the
    // default, otherwise fall back to the plugin-specific default filter string.
    let initial_directives = if std::env::var("RUST_LOG").is_ok() {
        std::env::var("RUST_LOG").unwrap_or_default()
    } else if cfg.level == "info" {
        stderr_default.to_string()
    } else {
        cfg.level.clone()
    };
    // Prepend noise-suppression defaults (rumqttc Pingreq spam etc.); user
    // directives layered after so they win on conflict.
    let initial_directives = crate::logging::with_noise_suppression(&initial_directives);

    let global_filter: EnvFilter = initial_directives
        .parse()
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let (reload_layer, reload_handle) = tracing_subscriber::reload::Layer::new(global_filter);

    let stderr_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_filter(EnvFilter::new("debug"));

    // MQTT log forwarding layer — starts inactive, activated after MQTT connects.
    let (mqtt_layer, mqtt_handle) = crate::mqtt_log_layer::MqttLogLayer::new();

    tracing_subscriber::registry()
        .with(reload_layer)
        .with(stderr_layer)
        .with(file_layer)
        .with(mqtt_layer)
        .init();

    let level_handle =
        crate::logging::LogLevelHandle::from_reload_handle(reload_handle, initial_directives);

    (guard, level_handle, mqtt_handle)
}

/// The log file name for this copy of the plugin: `prefix` (`hc-zwave`) for
/// the first, `hc-zwave-2` for a second copy, read from the config's
/// `[homecore] plugin_id`. Two copies writing and rotating one file would
/// lose each other's lines.
fn instance_log_prefix(config_path: &str, prefix: &str) -> String {
    #[derive(Deserialize, Default)]
    struct HomeCore {
        #[serde(default)]
        plugin_id: String,
    }
    #[derive(Deserialize, Default)]
    struct Config {
        #[serde(default)]
        homecore: HomeCore,
    }
    let id = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|s| toml::from_str::<Config>(&s).ok())
        .unwrap_or_default()
        .homecore
        .plugin_id;
    log_prefix_for(prefix, &id)
}

fn log_prefix_for(prefix: &str, plugin_id: &str) -> String {
    let instance = hc_types::device_id::instance_of(plugin_id);
    match prefix.strip_prefix("hc-") {
        Some(base) if instance != base && instance.starts_with(&format!("{base}-")) => {
            format!("hc-{instance}")
        }
        _ => prefix.to_string(),
    }
}

#[cfg(test)]
mod instance_prefix_tests {
    use super::log_prefix_for;

    #[test]
    fn a_copy_logs_to_its_own_file() {
        assert_eq!(log_prefix_for("hc-zwave", "plugin.zwave"), "hc-zwave");
        assert_eq!(log_prefix_for("hc-zwave", "plugin.zwave-2"), "hc-zwave-2");
        assert_eq!(log_prefix_for("hc-zwave", ""), "hc-zwave");
        assert_eq!(log_prefix_for("hc-hue", "plugin.zwave-2"), "hc-hue");
    }
}

#[cfg(test)]
mod rotation_tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "sdk-logging-rot-{name}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn age(path: &Path, days: u64) {
        let f = OpenOptions::new().append(true).open(path).unwrap();
        f.set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400),
        )
        .unwrap();
    }

    /// A plugin that was stopped longer than the prune age starts with an old
    /// active file. Pruning it would leave every line going to a deleted file.
    #[test]
    fn startup_prune_keeps_the_active_file() {
        let dir = temp_dir("prune");
        let active = dir.join("hc-x.log");
        let rotated = dir.join("hc-x.2026-01-01.log.gz");
        std::fs::write(&active, b"old\n").unwrap();
        std::fs::write(&rotated, b"x").unwrap();
        age(&active, 30);
        age(&rotated, 30);

        let mut w = RotatingWriter::new(
            dir.clone(),
            "hc-x".into(),
            RotationStrategy::Never,
            0,
            false,
            7,
        )
        .unwrap();
        w.write_all(b"new\n").unwrap();
        w.flush().unwrap();

        assert!(!rotated.exists(), "an old rotated file is pruned");
        assert_eq!(std::fs::read_to_string(&active).unwrap(), "old\nnew\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After a restart the counter is 0 again; a name already compressed
    /// earlier in the period must not be reused, or its compression would
    /// overwrite the earlier archive.
    #[test]
    fn rotation_after_restart_skips_a_compressed_name() {
        let dir = temp_dir("gz");
        let period = period_str(&RotationStrategy::Daily);
        let earlier = dir.join(format!("hc-x.{period}.log.gz"));
        std::fs::write(&earlier, b"earlier").unwrap();

        let mut w = RotatingWriter::new(
            dir.clone(),
            "hc-x".into(),
            RotationStrategy::Daily,
            4,
            false,
            0,
        )
        .unwrap();
        w.write_all(b"first\n").unwrap();
        w.write_all(b"second\n").unwrap();
        w.flush().unwrap();

        assert!(!dir.join(format!("hc-x.{period}.log")).exists());
        assert_eq!(
            std::fs::read_to_string(dir.join(format!("hc-x.{period}.1.log"))).unwrap(),
            "first\n"
        );
        assert_eq!(std::fs::read(&earlier).unwrap(), b"earlier");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An active file deleted from under the writer doesn't stop logging at
    /// the next rotation.
    #[test]
    fn a_deleted_active_file_does_not_stop_logging() {
        let dir = temp_dir("deleted");
        let mut w = RotatingWriter::new(
            dir.clone(),
            "hc-x".into(),
            RotationStrategy::Never,
            4,
            false,
            0,
        )
        .unwrap();
        w.write_all(b"first\n").unwrap();
        std::fs::remove_file(dir.join("hc-x.log")).unwrap();
        w.write_all(b"second\n").unwrap();
        w.write_all(b"third\n").unwrap();
        w.flush().unwrap();
        let active = std::fs::read_to_string(dir.join("hc-x.log")).unwrap();
        assert!(
            active.starts_with("second\n") || active == "third\n",
            "{active:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A week is the ISO week, of the ISO year: the days of one week across
    /// New Year are one period, not two.
    #[test]
    fn a_week_across_new_year_is_one_period() {
        use chrono::TimeZone;
        let at = |y, m, d| chrono::Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap();
        let week = |y, m, d| period_at(&RotationStrategy::Weekly, at(y, m, d));
        assert_eq!(week(2026, 12, 31), "2026-W53");
        assert_eq!(week(2027, 1, 1), "2026-W53");
        assert_eq!(week(2025, 12, 29), "2026-W01");
        assert_eq!(week(2026, 1, 1), "2026-W01");
    }
}
