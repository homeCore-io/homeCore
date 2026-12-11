//! SQLite time-series history via rusqlite.
//!
//! Schema:
//! ```sql
//! CREATE TABLE IF NOT EXISTS state_history (
//!     id          INTEGER PRIMARY KEY AUTOINCREMENT,
//!     device_id   TEXT NOT NULL,
//!     attribute   TEXT NOT NULL,
//!     value       TEXT NOT NULL,   -- JSON-encoded value
//!     recorded_at TEXT NOT NULL    -- ISO-8601 UTC
//! );
//! CREATE INDEX IF NOT EXISTS idx_history_device_time
//!     ON state_history (device_id, recorded_at);
//! CREATE INDEX IF NOT EXISTS idx_history_time
//!     ON state_history (recorded_at);   -- for the retention prune
//! ```

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Maximum rule firing entries kept per rule in the database.
const DB_FIRE_HISTORY_MAX: i64 = 500;

/// Rows deleted per transaction when pruning device history. A first prune
/// of a database that was never pruned can be millions of rows; in batches,
/// reads and writes get the connection between them.
pub const HISTORY_PRUNE_BATCH: usize = 10_000;

/// The oldest moment device history is kept from, for a retention of `days`.
/// `None` means keep everything: `0`, or a retention so long the date would
/// be before the calendar `chrono` can represent.
pub fn history_cutoff(now: DateTime<Utc>, days: u32) -> Option<DateTime<Utc>> {
    if days == 0 {
        return None;
    }
    now.checked_sub_signed(chrono::Duration::try_days(i64::from(days))?)
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub device_id: String,
    pub attribute: String,
    pub value: JsonValue,
    pub recorded_at: DateTime<Utc>,
}

pub struct HistoryStore {
    conn: Arc<Mutex<Connection>>,
    /// TRANSITION(plugin-identity): ids renamed while running, each to the
    /// device's newest id. A report taken in before a rename can be written
    /// after its history moved: written under the old id, it would be left
    /// where nothing reads it. See [`note_rename`](Self::note_rename).
    renamed: Mutex<HashMap<String, String>>,
}

/// Reduce a series to at most `target` points, keeping its shape.
///
/// **Largest-Triangle-Three-Buckets.** Every-Nth sampling drops exactly the
/// points a chart exists to show: this house has a sensor that read 119.5°F
/// once in a day, and a naive thin makes that afternoon look ordinary. LTTB
/// walks the series in buckets and keeps, from each, the point forming the
/// largest triangle with its neighbours — which is the point that most
/// changes the line's shape, so spikes survive and flat stretches collapse.
///
/// The first and last points are always kept, so the window's edges stay put.
/// Input must be oldest-first; output preserves that order.
///
/// Non-numeric values have no shape to preserve — a series of `"playing"` and
/// `"paused"` is transitions, and every one of them matters — so a series that
/// is not entirely numeric is returned untouched and the caller decides.
pub fn downsample(points: Vec<HistoryEntry>, target: usize) -> Vec<HistoryEntry> {
    if target < 3 || points.len() <= target {
        return points;
    }
    let numeric: Option<Vec<f64>> = points.iter().map(|p| p.value.as_f64()).collect();
    let Some(ys) = numeric else {
        return points;
    };
    let xs: Vec<f64> = points
        .iter()
        .map(|p| p.recorded_at.timestamp_millis() as f64)
        .collect();

    let mut out = Vec::with_capacity(target);
    out.push(points[0].clone());

    // Buckets span everything between the fixed first and last points.
    let bucket = (points.len() - 2) as f64 / (target - 2) as f64;
    let mut a = 0usize;

    for i in 0..target - 2 {
        let start = ((i as f64 * bucket).floor() as usize) + 1;
        let end = (((i + 1) as f64 * bucket).floor() as usize + 1).min(points.len() - 1);
        let next_start = end;
        let next_end = ((((i + 2) as f64) * bucket).floor() as usize + 1).min(points.len());

        // The next bucket's average is the third corner of every triangle.
        let (mut avg_x, mut avg_y, mut n) = (0.0, 0.0, 0.0);
        for j in next_start..next_end {
            avg_x += xs[j];
            avg_y += ys[j];
            n += 1.0;
        }
        if n == 0.0 {
            continue;
        }
        avg_x /= n;
        avg_y /= n;

        let (mut best, mut best_area) = (start, -1.0);
        for j in start..end {
            let area =
                ((xs[a] - avg_x) * (ys[j] - ys[a]) - (xs[a] - xs[j]) * (avg_y - ys[a])).abs();
            if area > best_area {
                best_area = area;
                best = j;
            }
        }
        out.push(points[best].clone());
        a = best;
    }

    out.push(points[points.len() - 1].clone());
    out
}

/// Compact the history file at start when at least this much of it is empty.
const COMPACT_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

/// **SQLite never gives deleted space back.** When retention first ran on the
/// house it removed months of history, leaving a 3.1 GB file holding about
/// 150 MB — read in full by every backup. Space freed by the hourly prune is
/// reused by new rows, so this only finds work after a big deletion: at the
/// start after one, when the file is more than half empty and the empty part
/// is at least `min_free_bytes`. It holds the database while it runs, before
/// anything else uses it, and needs free disk about the size of what is kept.
/// A failure is logged and the file is used as it is.
fn compact_if_mostly_empty(conn: &Connection, min_free_bytes: u64) -> bool {
    let pragma = |name: &str| conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0));
    let (Ok(pages), Ok(free), Ok(page_size)) = (
        pragma("page_count"),
        pragma("freelist_count"),
        pragma("page_size"),
    ) else {
        return false;
    };
    let free_bytes = free.max(0) as u64 * page_size.max(0) as u64;
    if free_bytes < min_free_bytes || free * 2 < pages {
        return false;
    }
    let before = pages.max(0) as u64 * page_size.max(0) as u64;
    tracing::info!(
        file_bytes = before,
        empty_bytes = free_bytes,
        "Compacting the history database (mostly empty space)…"
    );
    let started = std::time::Instant::now();
    match conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);") {
        Ok(()) => {
            let after = pragma("page_count").unwrap_or(0).max(0) as u64 * page_size.max(0) as u64;
            tracing::info!(
                before_bytes = before,
                after_bytes = after,
                secs = started.elapsed().as_secs(),
                "History database compacted"
            );
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "Could not compact the history database; using it as it is");
            false
        }
    }
}

/// A consistent copy of the history database at `dest`, compacted — for a
/// backup. Copying the file itself would miss what is still in its WAL, and
/// could catch a write half done.
pub fn snapshot(src: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    let _ = std::fs::remove_file(dest);
    let conn = Connection::open_with_flags(src, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .context("history snapshot: could not open the database")?;
    conn.execute("VACUUM INTO ?1", params![dest.to_string_lossy()])
        .context("history snapshot failed")?;
    Ok(())
}

/// What one state report changed, recorded at `at` (when it arrived).
#[derive(Debug, Clone)]
pub struct HistoryReport {
    pub device_id: String,
    pub entries: Vec<(String, JsonValue)>,
    pub at: DateTime<Utc>,
}

/// Reports a [`HistoryWriter`] holds at most; past that, new ones are
/// dropped (and said so) rather than held in memory without end.
pub const HISTORY_QUEUE: usize = 8192;
/// Reports written in one transaction at most.
const HISTORY_WRITE_BATCH: usize = 512;

enum WriterJob {
    Report(HistoryReport),
    /// Answered once every report queued before it is written.
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// Writes state history on a thread of its own, from a bounded queue.
///
/// **Not a blocking-pool task per report.** Each report used to be its own
/// `spawn_blocking`, waiting on the one SQLite connection. While SQLite was
/// held — a renamed device's history moving, a slow disk — reports kept
/// arriving, each holding a pool thread; past tokio's 512 the pool was full
/// and every other blocking task queued behind them, redb's device writes
/// included. One thread, in arrival order, and whatever has queued up is
/// written in one transaction. The thread ends when the writer is dropped.
pub struct HistoryWriter {
    tx: std::sync::mpsc::SyncSender<WriterJob>,
    dropped: std::sync::atomic::AtomicU64,
}

impl HistoryWriter {
    pub fn start(store: Arc<HistoryStore>, capacity: usize) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(capacity);
        std::thread::Builder::new()
            .name("hc-history".into())
            .spawn(move || Self::run(&store, &rx))
            .context("could not start the history writer")?;
        Ok(Self {
            tx,
            dropped: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn run(store: &HistoryStore, rx: &std::sync::mpsc::Receiver<WriterJob>) {
        while let Ok(first) = rx.recv() {
            let mut reports = Vec::new();
            let mut flushes = Vec::new();
            let mut job = Some(first);
            while let Some(j) = job.take() {
                match j {
                    WriterJob::Report(r) => reports.push(r),
                    WriterJob::Flush(done) => flushes.push(done),
                }
                if reports.len() < HISTORY_WRITE_BATCH {
                    job = rx.try_recv().ok();
                }
            }
            if let Err(error) = store.append_reports(&reports) {
                tracing::warn!(count = reports.len(), %error, "Failed to append state history");
            }
            for done in flushes {
                let _ = done.send(());
            }
        }
    }

    /// Queue a report without waiting. Dropped, with a warning, when the
    /// queue is full: history falls behind before device state does.
    pub fn queue(&self, report: HistoryReport) {
        use std::sync::mpsc::TrySendError;
        match self.tx.try_send(WriterJob::Report(report)) {
            Ok(()) => {}
            Err(TrySendError::Full(WriterJob::Report(r))) => {
                let n = self
                    .dropped
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n.is_multiple_of(1000) {
                    tracing::warn!(
                        device_id = %r.device_id,
                        dropped = n + 1,
                        "State history is behind; reports dropped from it"
                    );
                }
            }
            Err(_) => tracing::warn!("The history writer has stopped; report not recorded"),
        }
    }

    /// Wait until every report queued so far is written.
    pub async fn flush(&self) {
        let (done, wait) = tokio::sync::oneshot::channel();
        let tx = self.tx.clone();
        // `send` waits for room in the queue: not on a runtime thread.
        let sent = tokio::task::spawn_blocking(move || tx.send(WriterJob::Flush(done)).is_ok())
            .await
            .unwrap_or(false);
        if sent {
            let _ = wait.await;
        }
    }
}

impl HistoryStore {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path).context("failed to open history DB")?;
        // **WAL, synced at checkpoints.** The default rollback journal wrote
        // each report's few rows three times over — a journal file made,
        // synced and deleted around every commit — about 52 KB a report.
        // WAL appends to one file: about 19 KB. NORMAL may lose the last
        // commits in a power cut, never the database; for history that is
        // the right trade, and it is what the audit log already does.
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("history DB: could not switch to WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS state_history (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                device_id   TEXT NOT NULL,
                attribute   TEXT NOT NULL,
                value       TEXT NOT NULL,
                recorded_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_history_device_time
                ON state_history (device_id, recorded_at);
            CREATE INDEX IF NOT EXISTS idx_history_time
                ON state_history (recorded_at);
            CREATE TABLE IF NOT EXISTS rule_fire_history (
                id       INTEGER PRIMARY KEY AUTOINCREMENT,
                rule_id  TEXT    NOT NULL,
                fired_at TEXT    NOT NULL,
                record   TEXT    NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_rfh_rule_fired
                ON rule_fire_history (rule_id, fired_at);",
        )
        .context("history DB migration failed")?;
        compact_if_mostly_empty(&conn, COMPACT_MIN_FREE_BYTES);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            renamed: Mutex::new(HashMap::new()),
        })
    }

    /// TRANSITION(plugin-identity): from now on, history written for `from`
    /// is written for `to`. Called when the device is renamed, before its
    /// history is moved ([`rename_device`](Self::rename_device)).
    pub fn note_rename(&self, from: &str, to: &str) {
        let mut renamed = self.renamed.lock().unwrap();
        // `to` is a device again, not an old name of one.
        renamed.remove(to);
        for newest in renamed.values_mut() {
            if newest == from {
                *newest = to.to_string();
            }
        }
        renamed.insert(from.to_string(), to.to_string());
    }

    /// Test hook: hold the connection, as a long move or a slow disk does.
    #[cfg(test)]
    pub(crate) fn hold(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap()
    }

    /// TRANSITION(plugin-identity): `device_id` is a device again (added
    /// anew after it was renamed away), and its history is its own.
    pub fn forget_rename(&self, device_id: &str) {
        self.renamed.lock().unwrap().remove(device_id);
    }

    /// The id history for `device_id` is written under: its newest, if it
    /// was renamed while running.
    fn current_id(&self, device_id: &str) -> String {
        self.renamed
            .lock()
            .unwrap()
            .get(device_id)
            .cloned()
            .unwrap_or_else(|| device_id.to_string())
    }

    /// TRANSITION(plugin-identity): the history of `from`, renamed with
    /// [`note_rename`](Self::note_rename), moved to the device's newest id —
    /// where it went then, or after: the moves run as tasks of their own and
    /// a later one can run first. Returns the rows moved.
    pub fn move_renamed(&self, from: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        // Not renamed any more: moved back, and its history with it.
        let Some(newest) = self.renamed.lock().unwrap().get(from).cloned() else {
            return Ok(0);
        };
        Ok(conn.execute(
            "UPDATE state_history SET device_id = ?2 WHERE device_id = ?1",
            params![from, newest],
        )?)
    }

    /// Append a single attribute update, recorded now.
    pub fn append(&self, device_id: &str, attribute: &str, value: &JsonValue) -> Result<()> {
        self.append_batch(
            device_id,
            &[(attribute.to_string(), value.clone())],
            Utc::now(),
        )
    }

    /// Append what one report changed, recorded at `at` — when the report
    /// arrived, not when the write got its turn — in one transaction.
    ///
    /// Each report's write is its own task, and two for one device can run in
    /// either order: stamped at write time, the older reading could land with
    /// the newer time and read as the device's latest. One transaction also
    /// costs one sync to disk per report rather than one per attribute.
    pub fn append_batch(
        &self,
        device_id: &str,
        entries: &[(String, JsonValue)],
        at: DateTime<Utc>,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().context("history transaction failed")?;
        self.insert_report(&tx, device_id, entries, at)?;
        tx.commit().context("history commit failed")?;
        Ok(())
    }

    /// Several reports, each as [`append_batch`](Self::append_batch) would
    /// write it, in one transaction: what the [`HistoryWriter`] found
    /// waiting.
    pub fn append_reports(&self, reports: &[HistoryReport]) -> Result<()> {
        if reports.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().context("history transaction failed")?;
        for r in reports {
            self.insert_report(&tx, &r.device_id, &r.entries, r.at)?;
        }
        tx.commit().context("history commit failed")?;
        Ok(())
    }

    /// One report's rows, in the caller's transaction (which holds the
    /// connection).
    fn insert_report(
        &self,
        tx: &rusqlite::Transaction<'_>,
        device_id: &str,
        entries: &[(String, JsonValue)],
        at: DateTime<Utc>,
    ) -> Result<()> {
        let at = at.to_rfc3339();
        // Looked up holding the connection, so a rename's move either ran
        // before this (and the id is the new one) or runs after it.
        let device_id = self.current_id(device_id);
        let mut stmt = tx.prepare_cached(
            "INSERT INTO state_history (device_id, attribute, value, recorded_at) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (attribute, value) in entries {
            let json = serde_json::to_string(value)?;
            stmt.execute(params![device_id, attribute, json, at])
                .context("history insert failed")?;
        }
        Ok(())
    }

    /// Query history for a device in a time range.
    ///
    /// `attribute` — when `Some`, restricts results to that attribute only.
    /// `limit`     — max rows returned; caller should cap this (e.g. 5 000).
    pub fn query(
        &self,
        device_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        attribute: Option<&str>,
        limit: u32,
    ) -> Result<Vec<HistoryEntry>> {
        let conn = self.conn.lock().unwrap();

        let mut out = Vec::new();

        macro_rules! push_rows {
            ($stmt:expr, $params:expr) => {
                for row in $stmt.query_map($params, |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })? {
                    let (did, attr, val_str, ts_str) = row?;
                    let value: JsonValue =
                        serde_json::from_str(&val_str).unwrap_or(JsonValue::Null);
                    let recorded_at = DateTime::parse_from_rfc3339(&ts_str)
                        .map(|dt| dt.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now());
                    out.push(HistoryEntry {
                        device_id: did,
                        attribute: attr,
                        value,
                        recorded_at,
                    });
                }
            };
        }

        // Use two distinct prepared statements so each branch uses the index cleanly.
        if let Some(attr) = attribute {
            let mut stmt = conn.prepare(
                "SELECT device_id, attribute, value, recorded_at
                 FROM state_history
                 WHERE device_id = ?1 AND attribute = ?2
                       AND recorded_at >= ?3 AND recorded_at <= ?4
                 ORDER BY recorded_at DESC
                 LIMIT ?5",
            )?;
            push_rows!(
                stmt,
                params![device_id, attr, from.to_rfc3339(), to.to_rfc3339(), limit]
            );
        } else {
            let mut stmt = conn.prepare(
                "SELECT device_id, attribute, value, recorded_at
                 FROM state_history
                 WHERE device_id = ?1 AND recorded_at >= ?2 AND recorded_at <= ?3
                 ORDER BY recorded_at DESC
                 LIMIT ?4",
            )?;
            push_rows!(
                stmt,
                params![device_id, from.to_rfc3339(), to.to_rfc3339(), limit]
            );
        }

        Ok(out)
    }

    /// Delete device state history recorded before `cutoff`, `batch` rows at
    /// a time. Each batch is its own short transaction and the connection is
    /// released between them, so a large prune never holds the database for
    /// long. Returns how many rows went. Rule-firing history is untouched.
    pub fn prune_before(&self, cutoff: DateTime<Utc>, batch: usize) -> Result<usize> {
        let cutoff = cutoff.to_rfc3339();
        let batch = batch.max(1) as i64;
        let mut total = 0usize;
        loop {
            let n = {
                let conn = self.conn.lock().unwrap();
                conn.execute(
                    "DELETE FROM state_history WHERE id IN (
                         SELECT id FROM state_history WHERE recorded_at < ?1 LIMIT ?2
                     )",
                    params![cutoff, batch],
                )
                .context("history prune failed")?
            };
            total += n;
            if (n as i64) < batch {
                return Ok(total);
            }
            std::thread::yield_now();
        }
    }

    /// Persist a rule firing record to the database.
    ///
    /// Automatically trims the per-rule row count to `DB_FIRE_HISTORY_MAX`
    /// after each insert so the table stays bounded.
    pub fn append_rule_firing(
        &self,
        rule_id: &str,
        fired_at: &str,
        record_json: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO rule_fire_history (rule_id, fired_at, record) VALUES (?1, ?2, ?3)",
            params![rule_id, fired_at, record_json],
        )
        .context("rule_fire_history insert failed")?;
        // Keep only the most recent DB_FIRE_HISTORY_MAX entries per rule.
        conn.execute(
            "DELETE FROM rule_fire_history
             WHERE rule_id = ?1
               AND id NOT IN (
                   SELECT id FROM rule_fire_history
                   WHERE rule_id = ?1
                   ORDER BY id DESC LIMIT ?2
               )",
            params![rule_id, DB_FIRE_HISTORY_MAX],
        )
        .context("rule_fire_history trim failed")?;
        Ok(())
    }

    /// Replace the record of a firing already stored (its commands settled
    /// after it was saved). Whether there was one to replace.
    pub fn update_rule_firing(
        &self,
        rule_id: &str,
        fired_at: &str,
        record_json: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE rule_fire_history SET record = ?3
                  WHERE id = (SELECT id FROM rule_fire_history
                               WHERE rule_id = ?1 AND fired_at = ?2
                               ORDER BY id DESC LIMIT 1)",
                params![rule_id, fired_at, record_json],
            )
            .context("rule_fire_history update failed")?;
        Ok(n > 0)
    }

    /// Load the most recent `limit_per_rule` firing records for every rule
    /// that has history, returned as raw JSON strings ordered oldest-first.
    ///
    /// The caller (rule engine) deserializes these back into `RuleFiring` to
    /// pre-populate the in-memory ring buffer on startup.
    pub fn load_recent_per_rule(
        &self,
        limit_per_rule: i64,
    ) -> Result<HashMap<String, Vec<String>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT rule_id, record FROM (
                 SELECT rule_id, record, fired_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY rule_id ORDER BY fired_at DESC
                        ) AS rn
                 FROM rule_fire_history
             )
             WHERE rn <= ?1
             ORDER BY rule_id, fired_at ASC",
        )?;
        let mut result: HashMap<String, Vec<String>> = HashMap::new();
        for row in stmt.query_map(params![limit_per_rule], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (rid, record) = row?;
            result.entry(rid).or_default().push(record);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn series(values: &[f64]) -> Vec<HistoryEntry> {
        let base = DateTime::parse_from_rfc3339("2026-09-09T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        values
            .iter()
            .enumerate()
            .map(|(i, v)| HistoryEntry {
                device_id: "dev".into(),
                attribute: "temperature".into(),
                value: json!(v),
                recorded_at: base + chrono::Duration::minutes(i as i64),
            })
            .collect()
    }

    /// Two reports' writes can run in either order. The history must still
    /// end on the later report's reading.
    #[test]
    fn a_report_is_recorded_when_it_arrived_not_when_it_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path().join("h.db").to_str().unwrap()).unwrap();
        let first = Utc::now() - chrono::Duration::seconds(2);
        let second = first + chrono::Duration::seconds(1);
        // The later report's write gets there first.
        store
            .append_batch(
                "t",
                &[
                    ("temperature".into(), json!(21)),
                    ("humidity".into(), json!(40)),
                ],
                second,
            )
            .unwrap();
        store
            .append_batch("t", &[("temperature".into(), json!(20))], first)
            .unwrap();

        let window = (first - chrono::Duration::seconds(1), Utc::now());
        let rows = store
            .query("t", window.0, window.1, Some("temperature"), 10)
            .unwrap();
        assert_eq!(rows[0].value, json!(21), "newest first is the later report");
        assert_eq!(rows[0].recorded_at, second);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            store
                .query("t", window.0, window.1, None, 10)
                .unwrap()
                .len(),
            3
        );
    }

    fn ids(store: &HistoryStore) -> Vec<String> {
        let conn = store.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT DISTINCT device_id FROM state_history ORDER BY device_id")
            .unwrap();
        let ids = stmt.query_map([], |r| r.get(0)).unwrap();
        ids.map(Result::unwrap).collect()
    }

    /// Renames' moves run as tasks of their own and can run in either order.
    /// `a` → `b` → `c` ends with everything at `c` whichever moves first, and
    /// a device moved back (`a` → `b` → `a`) ends where it started.
    #[test]
    fn renamed_history_ends_at_the_newest_id_whatever_order_the_moves_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path().join("h.db").to_str().unwrap()).unwrap();
        let on = [("on".to_string(), json!(true))];
        store.append_batch("a", &on, Utc::now()).unwrap();
        store.note_rename("a", "b");
        store.append_batch("b", &on, Utc::now()).unwrap();
        store.note_rename("b", "c");
        store.move_renamed("b").unwrap();
        store.move_renamed("a").unwrap();
        assert_eq!(ids(&store), ["c"]);
        // Late writes for either old id go to the newest.
        store.append_batch("a", &on, Utc::now()).unwrap();
        assert_eq!(ids(&store), ["c"]);

        store.note_rename("c", "a");
        store.move_renamed("c").unwrap();
        store.append_batch("c", &on, Utc::now()).unwrap();
        store.append_batch("a", &on, Utc::now()).unwrap();
        assert_eq!(ids(&store), ["a"], "moved back, a is itself again");

        // A device added again under an old id keeps its own history.
        store.forget_rename("c");
        store.append_batch("c", &on, Utc::now()).unwrap();
        assert_eq!(ids(&store), ["a", "c"]);
    }

    fn store_with(old: usize, recent: usize) -> (tempfile::TempDir, HistoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path().join("h.db").to_str().unwrap()).unwrap();
        let now = Utc::now();
        for i in 0..old {
            let at = now - chrono::Duration::days(40) - chrono::Duration::minutes(i as i64);
            store
                .append_batch("t", &[("temperature".into(), json!(i))], at)
                .unwrap();
        }
        for i in 0..recent {
            let at = now - chrono::Duration::days(1) - chrono::Duration::minutes(i as i64);
            store
                .append_batch("t", &[("temperature".into(), json!(i))], at)
                .unwrap();
        }
        (dir, store)
    }

    fn row_count(store: &HistoryStore) -> i64 {
        store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM state_history", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn pruning_removes_old_history_and_keeps_recent() {
        let (_d, store) = store_with(5, 4);
        store
            .append_rule_firing("r", "2000-01-01T00:00:00+00:00", "{}")
            .unwrap();
        let cutoff = history_cutoff(Utc::now(), 30).unwrap();
        assert_eq!(store.prune_before(cutoff, HISTORY_PRUNE_BATCH).unwrap(), 5);
        assert_eq!(row_count(&store), 4);
        // Nothing left to remove the second time.
        assert_eq!(store.prune_before(cutoff, HISTORY_PRUNE_BATCH).unwrap(), 0);
        // Rule-firing history is not device history.
        assert_eq!(store.load_recent_per_rule(10).unwrap()["r"].len(), 1);
    }

    #[test]
    fn zero_retention_keeps_everything() {
        assert_eq!(history_cutoff(Utc::now(), 0), None);
        // Too far back to be a date: also keep everything, rather than panic.
        assert_eq!(history_cutoff(Utc::now(), u32::MAX), None);
        assert!(history_cutoff(Utc::now(), 36_500).is_some());
    }

    /// Batches that divide the old rows exactly, leave a remainder, and are
    /// larger than all of them each remove every old row and nothing else.
    #[test]
    fn pruning_in_batches_crosses_the_boundary() {
        for (old, batch) in [(6, 3), (7, 3), (2, 3), (3, 1)] {
            let (_d, store) = store_with(old, 2);
            let cutoff = history_cutoff(Utc::now(), 30).unwrap();
            assert_eq!(
                store.prune_before(cutoff, batch).unwrap(),
                old,
                "{old} old rows in batches of {batch}"
            );
            assert_eq!(row_count(&store), 2);
        }
    }

    /// **The spike is the reason for the chart.** This house has a sensor
    /// that read 119.5°F once in a day; every-Nth sampling drops exactly that
    /// point and the afternoon looks ordinary.
    #[test]
    fn the_outlier_survives_the_thinning() {
        let mut values: Vec<f64> = (0..200).map(|i| 70.0 + (i % 3) as f64 * 0.1).collect();
        values[137] = 119.5;

        let kept = downsample(series(&values), 20);
        assert_eq!(kept.len(), 20);
        assert!(
            kept.iter().any(|p| p.value.as_f64() == Some(119.5)),
            "the one reading anybody would look for was dropped"
        );
    }

    /// The window's edges are what a chart's axis is drawn from.
    #[test]
    fn the_first_and_last_points_are_kept() {
        let points = series(&(0..100).map(|i| i as f64).collect::<Vec<_>>());
        let (first, last) = (points[0].clone(), points[99].clone());
        let kept = downsample(points, 10);
        assert_eq!(kept.first().unwrap().recorded_at, first.recorded_at);
        assert_eq!(kept.last().unwrap().recorded_at, last.recorded_at);
        assert_eq!(kept.len(), 10);
    }

    /// Asking for more points than exist is not a reason to invent any.
    #[test]
    fn a_short_series_is_returned_whole() {
        let points = series(&[1.0, 2.0, 3.0]);
        assert_eq!(downsample(points.clone(), 50).len(), 3);
        assert_eq!(
            downsample(points, 2).len(),
            3,
            "a target below 3 thins nothing"
        );
    }

    /// A run of `"playing"` and `"paused"` is transitions, and every one of
    /// them matters — there is no shape to preserve, so nothing is dropped.
    #[test]
    fn a_series_that_is_not_numeric_comes_back_untouched() {
        let mut points = series(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        for (i, p) in points.iter_mut().enumerate() {
            p.value = json!(if i % 2 == 0 { "playing" } else { "paused" });
        }
        assert_eq!(downsample(points, 3).len(), 6);
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;
    use serde_json::json;

    fn fill(store: &HistoryStore, rows: usize, at: DateTime<Utc>) {
        let entries: Vec<(String, JsonValue)> = (0..rows)
            .map(|i| (format!("attr_{i}"), json!("x".repeat(200))))
            .collect();
        store.append_batch("dev", &entries, at).unwrap();
    }

    #[test]
    fn history_is_kept_in_wal_mode() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path().join("h.db").to_str().unwrap()).unwrap();
        let mode: String = store
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn a_mostly_empty_file_is_compacted_and_a_full_one_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        let old = Utc::now() - chrono::Duration::days(400);
        {
            let store = HistoryStore::open(path.to_str().unwrap()).unwrap();
            fill(&store, 20_000, old);
            fill(&store, 100, Utc::now());
            store
                .prune_before(Utc::now() - chrono::Duration::days(30), 10_000)
                .unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        let pages = |c: &Connection| {
            c.query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = pages(&conn);
        assert!(
            !compact_if_mostly_empty(&conn, u64::MAX),
            "under the size floor"
        );
        assert!(compact_if_mostly_empty(&conn, 0));
        let after = pages(&conn);
        assert!(after * 10 < before, "{before} pages → {after}");
        assert!(
            !compact_if_mostly_empty(&conn, 0),
            "nothing more to give back"
        );

        drop(conn);
        let store = HistoryStore::open(path.to_str().unwrap()).unwrap();
        let kept = store
            .query(
                "dev",
                Utc::now() - chrono::Duration::days(1),
                Utc::now(),
                None,
                5000,
            )
            .unwrap();
        assert_eq!(kept.len(), 100, "what was kept survives");
    }

    #[test]
    fn a_snapshot_holds_what_is_still_in_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        let store = HistoryStore::open(path.to_str().unwrap()).unwrap();
        fill(&store, 3, Utc::now());
        let snap = dir.path().join("snap.db");
        snapshot(&path, &snap).unwrap();
        let copy = Connection::open(&snap).unwrap();
        let n: i64 = copy
            .query_row("SELECT COUNT(*) FROM state_history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
    }
}
