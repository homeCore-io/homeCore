//! Custom rotating log file writer for hc-logging.
//!
//! Replaces `tracing_appender::rolling::RollingFileAppender` with a writer
//! that supports:
//!
//! - **Time-based rotation**: hourly, daily, weekly, or never
//! - **Size-based rotation**: rotate when the active file exceeds `max_bytes`
//! - **Combined**: "daily OR 100 MB, whichever comes first"
//! - **Compression**: rotated files are gzip-compressed in a background thread
//!
//! # File naming
//!
//! | File | Path |
//! |---|---|
//! | Active (currently written) | `{dir}/{prefix}.log` |
//! | First rotation in a period | `{dir}/{prefix}.{period}.log[.gz]` |
//! | Nth size rotation same period | `{dir}/{prefix}.{period}.N.log[.gz]` |
//!
//! Period format: `2026-03-27` (daily), `2026-03-27_14` (hourly),
//! `2026-W13` (weekly).  `Never` strategy uses a full timestamp
//! (`2026-03-27T142501`) so each size-triggered rotation gets a unique name.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::config::RotationStrategy;

// ---------------------------------------------------------------------------
// Public writer
// ---------------------------------------------------------------------------

/// A file writer that rotates based on time, size, or both.
///
/// Implements `std::io::Write`; pass to `tracing_appender::non_blocking` for
/// async, non-blocking log dispatch.
pub struct RotatingWriter {
    file: File,
    /// Bytes written to the current active file.
    bytes_written: u64,
    /// Rotate when `bytes_written >= max_bytes`.  `0` = no size limit.
    max_bytes: u64,
    rotation: RotationStrategy,
    /// The period string that was current when `file` was opened.
    /// Used to detect when the period rolls over.  Empty for `Never`.
    current_period: String,
    dir: PathBuf,
    prefix: String,
    /// When `true`, spawn a background thread to gzip each rotated file.
    compress: bool,
    /// How many size-triggered rotations have happened in `current_period`.
    /// Used to generate unique suffixes (`.1`, `.2`, …).
    period_counter: u32,
    /// Delete rotated files older than this many days.  `0` = never prune.
    prune_after_days: u32,
}

impl RotatingWriter {
    /// Open (or create) the active log file and return a ready writer.
    ///
    /// If the active file already exists (e.g. after a restart), its current
    /// size is used as the initial `bytes_written` so that a file already near
    /// the size limit will rotate promptly.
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

        // Run an initial prune at startup.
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

        // Named for the period the file holds, which is the one ending:
        // taken after the period moved on, Monday's lines were filed as
        // Tuesday's, and the last day of every log looked a day late.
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
        if period_changed {
            self.period_counter = 0;
            self.current_period = new_period;
        } else {
            self.period_counter += 1;
        }

        if self.prune_after_days > 0 {
            prune_old_logs(&self.dir, &self.prefix, self.prune_after_days);
        }

        Ok(())
    }

    /// Return the next available path for the file being rotated out.
    fn next_rotated_path(&self) -> PathBuf {
        // For `Never` strategy, use a full timestamp so every rotation is unique.
        let period = if self.current_period.is_empty() {
            hc_time::now_local().format("%Y-%m-%dT%H%M%S").to_string()
        } else {
            self.current_period.clone()
        };

        // First rotation in this period: try without a numeric suffix.
        if self.period_counter == 0 {
            let candidate = self.dir.join(format!("{}.{}.log", self.prefix, period));
            if !taken(&candidate) {
                return candidate;
            }
        }

        // Find the first unused numeric suffix.
        let start = if self.period_counter == 0 {
            1
        } else {
            self.period_counter
        };
        let mut n = start;
        loop {
            let candidate = self
                .dir
                .join(format!("{}.{}.{}.log", self.prefix, period, n));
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

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Whether a rotated name is in use, as itself or compressed: after a restart
/// the counter starts again at 0, and `x.log` gone to `x.log.gz` must not be
/// reused, or its compression would overwrite the earlier `x.log.gz`.
fn taken(candidate: &Path) -> bool {
    let mut gz = candidate.as_os_str().to_owned();
    gz.push(".gz");
    candidate.exists() || Path::new(&gz).exists()
}

fn active_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!("{}.log", prefix))
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Compute the current time-period string for the given rotation strategy.
/// Returns an empty string for `Never` (time-based rotation disabled).
fn period_str(rotation: &RotationStrategy) -> String {
    period_at(rotation, hc_time::now_local())
}

fn period_at<Tz: chrono::TimeZone>(rotation: &RotationStrategy, now: chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match rotation {
        RotationStrategy::Hourly => now.format("%Y-%m-%d_%H").to_string(),
        RotationStrategy::Daily => now.format("%Y-%m-%d").to_string(),
        RotationStrategy::Weekly => now.format("%G-W%V").to_string(),
        RotationStrategy::Never => String::new(),
    }
}

/// Delete rotated log files for `prefix` in `dir` that are older than
/// `max_age_days`.  Matches files like `prefix.*.log`, `prefix.*.log.gz`.
/// The active file (`prefix.log`) is never deleted.
fn prune_old_logs(dir: &Path, prefix: &str, max_age_days: u32) {
    let cutoff = std::time::SystemTime::now()
        - std::time::Duration::from_secs(u64::from(max_age_days) * 86_400);

    let rotated_prefix = format!("{}.", prefix);
    let active = format!("{}.log", prefix);
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();

        // Must be a rotated file for this prefix (not the active file).
        if !name.starts_with(&rotated_prefix) || *name == *active {
            continue;
        }
        // A rotated file's name goes on with when it was rotated, which
        // starts with a digit. Anything else after the dot is another
        // writer's file: with prefixes `homecore` and `homecore.rules`,
        // the first writer deleted the second's rotated files by its own
        // age limit, and its active file out from under it.
        if !name[rotated_prefix.len()..].starts_with(|c: char| c.is_ascii_digit()) {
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

/// Gzip `src` → `src.gz` in a background thread, then delete `src` on success.
fn compress_in_background(src: PathBuf) {
    std::thread::spawn(move || {
        let mut gz_os = src.as_os_str().to_owned();
        gz_os.push(".gz");
        let gz_path = PathBuf::from(gz_os);

        let result: io::Result<()> = (|| {
            use flate2::{write::GzEncoder, Compression};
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
            eprintln!("hc-logging: compression failed for {:?}: {e}", src);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "hc-logging-rot-{name}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&d);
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

    /// A server that was down longer than the prune age starts with an old
    /// active file. Pruning it would leave every line going to a deleted file.
    #[test]
    fn startup_prune_keeps_the_active_file() {
        let dir = temp_dir("prune");
        let active = dir.join("hc.log");
        let rotated = dir.join("hc.2026-01-01.log.gz");
        std::fs::write(&active, b"old\n").unwrap();
        std::fs::write(&rotated, b"x").unwrap();
        age(&active, 30);
        age(&rotated, 30);

        let mut w = RotatingWriter::new(
            dir.clone(),
            "hc".into(),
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

    /// Two writers in one folder, one's prefix beginning the other's
    /// (`hc` and `hc.rules`): the first pruned the second's files, its
    /// active one included, by its own age limit.
    #[test]
    fn pruning_leaves_another_writers_files_alone() {
        let dir = temp_dir("prune-other");
        let mine = dir.join("hc.2026-01-01.log");
        let theirs_active = dir.join("hc.rules.log");
        let theirs_rotated = dir.join("hc.rules.2026-01-01.log.gz");
        for f in [&mine, &theirs_active, &theirs_rotated] {
            std::fs::write(f, b"x").unwrap();
            age(f, 30);
        }

        prune_old_logs(&dir, "hc", 7);

        assert!(!mine.exists(), "its own old rotated file goes");
        assert!(
            theirs_active.exists(),
            "the other writer's active file stays"
        );
        assert!(theirs_rotated.exists(), "and so does its rotated one");
        // The other writer still prunes its own.
        prune_old_logs(&dir, "hc.rules", 7);
        assert!(!theirs_rotated.exists());
        assert!(theirs_active.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After a restart the counter is 0 again; a name already compressed
    /// earlier in the period must not be reused.
    #[test]
    fn rotation_after_restart_skips_a_compressed_name() {
        let dir = temp_dir("gz");
        let period = period_str(&RotationStrategy::Daily);
        let earlier = dir.join(format!("hc.{period}.log.gz"));
        std::fs::write(&earlier, b"earlier").unwrap();

        let mut w = RotatingWriter::new(
            dir.clone(),
            "hc".into(),
            RotationStrategy::Daily,
            4,
            false,
            0,
        )
        .unwrap();
        w.write_all(b"first\n").unwrap();
        w.write_all(b"second\n").unwrap();
        w.flush().unwrap();

        assert!(!dir.join(format!("hc.{period}.log")).exists());
        assert_eq!(
            std::fs::read_to_string(dir.join(format!("hc.{period}.1.log"))).unwrap(),
            "first\n"
        );
        assert_eq!(std::fs::read(&earlier).unwrap(), b"earlier");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A week is the ISO week, of the ISO year: the days of one week across
    /// New Year are one period, not two (`%Y` split them and named the
    /// first days of January after the year before's last week).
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

    /// An active file deleted from under the writer doesn't stop logging
    /// at the next rotation.
    #[test]
    fn a_deleted_active_file_does_not_stop_logging() {
        let dir = temp_dir("deleted");
        let mut w = RotatingWriter::new(
            dir.clone(),
            "hc".into(),
            RotationStrategy::Never,
            4,
            false,
            0,
        )
        .unwrap();
        w.write_all(b"first\n").unwrap();
        std::fs::remove_file(dir.join("hc.log")).unwrap();
        w.write_all(b"second\n").unwrap();
        w.write_all(b"third\n").unwrap();
        w.flush().unwrap();
        let active = std::fs::read_to_string(dir.join("hc.log")).unwrap();
        assert!(
            active.starts_with("second\n") || active == "third\n",
            "{active:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file put away when a day ends holds that day's lines, and is
    /// named for it.
    #[test]
    fn a_rotated_file_is_named_for_the_period_it_holds() {
        let dir = temp_dir("period-name");
        let mut w = RotatingWriter::new(
            dir.clone(),
            "hc".into(),
            RotationStrategy::Daily,
            0,
            false,
            0,
        )
        .unwrap();
        w.write_all(b"yesterday's line\n").unwrap();
        w.flush().unwrap();
        // As if that was written yesterday.
        w.current_period = "2026-01-01".into();
        w.write_all(b"today's line\n").unwrap();
        w.flush().unwrap();
        let put_away = std::fs::read_to_string(dir.join("hc.2026-01-01.log")).unwrap();
        assert_eq!(put_away, "yesterday's line\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("hc.log")).unwrap(),
            "today's line\n"
        );
        assert_eq!(w.current_period, period_str(&RotationStrategy::Daily));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
