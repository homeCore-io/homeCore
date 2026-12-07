//! Warnings and errors kept on disk, so the evidence of a problem survives a
//! restart (core 0.1.133). Read back by `GET /logs?persisted=true`.
//!
//! One JSON [`LogLine`] per line in `{dir}/warn.jsonl`. When the file would
//! pass its size cap (5 MB by default) it becomes `warn.jsonl.1`, replacing
//! the one before, and a fresh file starts: at most twice the cap on disk.
//!
//! Core's own lines arrive through [`WarnFile::layer`]; plugins' forwarded
//! lines are appended by whoever receives them ([`WarnFile::append`]), since
//! they never pass through core's tracing. Fields named like secrets
//! (password, token, key, …) are written as `<redacted>`, the same rule the
//! plugin SDK applies before it forwards a line.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hc_types::LogLine;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// The default size at which the file is rotated.
pub const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// The file's name in its directory.
pub const FILE_NAME: &str = "warn.jsonl";

/// Whether `level` ("WARN", "error", Python's "WARNING", …) is warn or above.
pub fn is_warn_or_above(level: &str) -> bool {
    matches!(
        level.trim().to_ascii_uppercase().as_str(),
        "WARN" | "WARNING" | "ERROR" | "CRITICAL" | "FATAL"
    )
}

struct Inner {
    path: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    size: u64,
}

/// The persisted warn-and-above log. Cheap to clone.
#[derive(Clone)]
pub struct WarnFile {
    inner: Arc<Mutex<Inner>>,
}

impl WarnFile {
    /// `{dir}/warn.jsonl`, rotated at `max_bytes`. Creates `dir`.
    pub fn open(dir: impl AsRef<Path>, max_bytes: u64) -> io::Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let path = dir.join(FILE_NAME);
        let file = open_append(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                path,
                max_bytes: max_bytes.max(1),
                file: Some(file),
                size,
            })),
        })
    }

    /// The active file.
    pub fn path(&self) -> PathBuf {
        self.inner
            .lock()
            .map(|i| i.path.clone())
            .unwrap_or_default()
    }

    /// The file the active one becomes when it is rotated.
    pub fn previous_path(&self) -> PathBuf {
        previous(&self.path())
    }

    /// Write `line` if it is warn or above. Errors are reported on stderr
    /// and otherwise ignored: logging must never fail what logged.
    pub fn append(&self, line: &LogLine) {
        if !is_warn_or_above(&line.level) {
            return;
        }
        let line = line.clone().redacted();
        let Ok(mut text) = serde_json::to_vec(&line) else {
            return;
        };
        text.push(b'\n');
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Err(e) = inner.write(&text) {
            eprintln!(
                "hc-logging: cannot write {}: {e}",
                inner.path.to_string_lossy()
            );
        }
    }

    /// Every line kept, oldest first: the previous file, then the active one.
    /// Lines that don't parse are skipped.
    pub fn read(&self) -> Vec<LogLine> {
        // Both opened under the writer's lock, so a rotation can't fall
        // between them; an open file keeps its contents through a rename.
        let (older, newer) = {
            let Ok(inner) = self.inner.lock() else {
                return Vec::new();
            };
            (
                File::open(previous(&inner.path)).ok(),
                File::open(&inner.path).ok(),
            )
        };
        let mut out = older.map(read_lines).unwrap_or_default();
        out.extend(newer.map(read_lines).unwrap_or_default());
        out
    }

    /// A tracing layer that writes core's own warn-and-above events here.
    pub fn layer(&self) -> WarnFileLayer {
        WarnFileLayer(self.clone())
    }
}

impl Inner {
    fn write(&mut self, text: &[u8]) -> io::Result<()> {
        if self.size > 0 && self.size + text.len() as u64 > self.max_bytes {
            if let Some(mut f) = self.file.take() {
                let _ = f.flush();
            }
            // Deleted from under us (logs cleared): nothing to keep, just
            // start again. Failing would fail every write from now on.
            match std::fs::rename(&self.path, previous(&self.path)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            self.file = Some(open_append(&self.path)?);
            self.size = 0;
        }
        if self.file.is_none() {
            self.file = Some(open_append(&self.path)?);
        }
        let f = self.file.as_mut().expect("opened above");
        f.write_all(text)?;
        self.size += text.len() as u64;
        Ok(())
    }
}

fn previous(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".1");
    PathBuf::from(os)
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Every line that parses. One that doesn't (cut off by a crash, even in the
/// middle of a character) is skipped, not the end of reading.
fn read_lines(f: File) -> Vec<LogLine> {
    BufReader::new(f)
        .split(b'\n')
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_slice(&l).ok())
        .collect()
}

/// See [`WarnFile::layer`].
pub struct WarnFileLayer(WarnFile);

impl<S: Subscriber> Layer<S> for WarnFileLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() > Level::WARN {
            return;
        }
        self.0
            .append(&crate::broadcast_layer::line_from_event(event));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::log_line::REDACTED;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "hc-logging-{name}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn line(level: &str, message: &str) -> LogLine {
        LogLine {
            timestamp: chrono::Utc::now(),
            level: level.into(),
            target: "hc_core::test".into(),
            message: message.into(),
            fields: serde_json::Value::Null,
        }
    }

    #[test]
    fn keeps_warnings_and_errors_only_and_reads_them_back() {
        let dir = temp_dir("keeps");
        let w = WarnFile::open(&dir, DEFAULT_MAX_BYTES).unwrap();
        w.append(&line("INFO", "fine"));
        w.append(&line("WARN", "careful"));
        w.append(&line("ERROR", "broken"));
        w.append(&line("DEBUG", "noise"));
        let got: Vec<_> = w.read().into_iter().map(|l| l.message).collect();
        assert_eq!(got, ["careful", "broken"]);
        // A new handle on the same file (a restart) sees them too.
        let again = WarnFile::open(&dir, DEFAULT_MAX_BYTES).unwrap();
        assert_eq!(again.read().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_at_the_cap_keeping_one_previous_file() {
        let dir = temp_dir("rotates");
        // Room for about three lines per file.
        let one = serde_json::to_vec(&line("WARN", "line 00")).unwrap().len() as u64 + 1;
        let w = WarnFile::open(&dir, one * 3).unwrap();
        for i in 0..10 {
            w.append(&line("WARN", &format!("line {i:02}")));
        }
        assert!(w.previous_path().exists());
        assert!(std::fs::metadata(w.path()).unwrap().len() <= one * 3);
        assert!(std::fs::metadata(w.previous_path()).unwrap().len() <= one * 3);
        let got: Vec<_> = w.read().into_iter().map(|l| l.message).collect();
        // The oldest went with the file before the previous one; order holds.
        assert_eq!(got, ["line 06", "line 07", "line 08", "line 09"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secrets_in_fields_are_redacted_and_bad_lines_skipped() {
        let dir = temp_dir("redact");
        let w = WarnFile::open(&dir, DEFAULT_MAX_BYTES).unwrap();
        let mut l = line("WARN", "login refused");
        l.fields = json!({"password": "hunter2", "api_key": "abc", "client_id": "plugin.hue"});
        w.append(&l);
        std::fs::OpenOptions::new()
            .append(true)
            .open(w.path())
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
        let got = w.read();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].fields["password"], REDACTED);
        assert_eq!(got[0].fields["api_key"], REDACTED);
        assert_eq!(got[0].fields["client_id"], "plugin.hue");
        let raw = std::fs::read_to_string(w.path()).unwrap();
        assert!(!raw.contains("hunter2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_layer_writes_core_warnings() {
        use tracing_subscriber::prelude::*;
        let dir = temp_dir("layer");
        let w = WarnFile::open(&dir, DEFAULT_MAX_BYTES).unwrap();
        let sub = tracing_subscriber::registry().with(w.layer());
        tracing::subscriber::with_default(sub, || {
            tracing::info!("not kept");
            tracing::warn!(device_id = "light_1", "kept");
        });
        let got = w.read();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].message, "kept");
        assert_eq!(got[0].fields["device_id"], "light_1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A warn.jsonl deleted from under the writer (logs cleared by hand)
    /// doesn't stop warnings being kept once the file is due to rotate.
    #[test]
    fn a_deleted_file_does_not_stop_the_warnings() {
        let dir = temp_dir("deleted");
        let one = serde_json::to_vec(&line("WARN", "line 00")).unwrap().len() as u64 + 1;
        let w = WarnFile::open(&dir, one * 3).unwrap();
        for i in 0..3 {
            w.append(&line("WARN", &format!("line {i:02}")));
        }
        std::fs::remove_file(w.path()).unwrap();
        w.append(&line("WARN", "line 03"));
        w.append(&line("WARN", "line 04"));
        let got: Vec<_> = w.read().into_iter().map(|l| l.message).collect();
        assert_eq!(got, ["line 03", "line 04"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A line cut off mid-character by a crash, with lines appended after
    /// it, hides nothing but itself; Python's level names are kept too.
    #[test]
    fn a_broken_line_hides_only_itself() {
        let dir = temp_dir("broken");
        let w = WarnFile::open(&dir, DEFAULT_MAX_BYTES).unwrap();
        w.append(&line("WARN", "before"));
        {
            let mut f = open_append(&w.path()).unwrap();
            // "°" is two bytes; the crash took the second.
            f.write_all(b"{\"message\":\"21.5\xC2").unwrap();
            f.write_all(b"\n").unwrap();
        }
        w.append(&line("WARNING", "after, from Python"));
        w.append(&line("CRITICAL", "worse"));
        let got: Vec<String> = w.read().into_iter().map(|l| l.message).collect();
        assert_eq!(got, vec!["before", "after, from Python", "worse"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
