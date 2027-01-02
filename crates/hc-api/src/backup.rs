//! Backup and restore handlers.
//!
//! ## Backup (`POST /system/backup`)
//!
//! Creates a zip archive of all persistent state and config:
//! - `state.redb`        — device registry, rules, scenes, areas, users (redb)
//! - `history.db`        — time-series state history (SQLite)
//! - `config/homecore.toml` — main config file (if present)
//! - `config/modes.toml`    — modes config (if present)
//! - `config/mode_definitions.json` — criteria-mode definitions (if present)
//! - `config/glue.toml`     — virtual devices (if present)
//! - `rules/*.ron`          — all rule files (if present)
//! - `rules/groups.json`    — the automation groups (if present)
//! - `config/plugins/*.toml` — every file in the central plugin config
//!   folder, read when the backup is made: each plugin's settings (installed
//!   from the registry, placed on a runtime or listed in homecore.toml) and
//!   `managed.toml`, the list of installed plugins.
//!   An installed plugin's settings are in its own folder
//!   (`plugins/<id>/data/config/<id>.toml`) and are carried under the same
//!   name, `config/plugins/<id>.toml`, so an archive reads the same whichever
//!   layout the house it came from had, and goes back to wherever the plugin
//!   keeps its settings on the house it is restored to.
//!   `config/plugins/containment.json` (which plugins run contained) too,
//!   and `config/plugins/sources.json` (the plugin sources an admin added, the
//!   key each is pinned to and how far its list had got).
//! - `plugin-data/<plugin_id>/…` — what an installed plugin keeps in its own
//!   data folder (`plugins/<id>/data/`): its device list and the files it
//!   saved, beside its settings or anywhere else there. Not its program, its
//!   logs (`logs/`), its temporary files (`tmp/`) or what its package named
//!   as a cache (`cache` in `plugin.toml`): it fetches those again.
//! - `plugin-beside/<plugin_id>/…` — the same for a plugin with no folder of
//!   its own, from beside its settings: one listed in homecore.toml by hand,
//!   and one installed before plugins had folders and not moved yet. Only
//!   the files that are that plugin's by name (`plugin_layout::files_beside`).
//! - `plugins/<plugin_id>/config.toml` — the config of a plugin listed in
//!   homecore.toml that still keeps it outside the central folder. Plugin
//!   IDs are used as the archive key so a backup taken on host A can restore
//!   correctly to host B even when the absolute config paths differ —
//!   destinations on restore come from the *running host's* `[[plugins]]`
//!   table. (Older backups hold every plugin's config this way.)
//! - `config/profiles/*.toml` — the ecosystem profiles and their device
//!   logins (if present)
//! - `calendars/*` — the calendars rules check (`.ics` and their `.meta.json`)
//!
//! Not included: the audit log (`audit.db`), which records what happened to
//! the house rather than what the house is.
//!
//! The archive is written to a file (never held in memory: the history can be
//! gigabytes) and streamed as `application/zip` with a timestamped filename.
//! Requires Admin role.
//!
//! ## Restore (`POST /system/restore`)
//!
//! Accepts the **raw ZIP bytes as the request body** — not JSON, and not
//! base64. Requires Admin role.
//!
//! - `?check=true` reads the archive and says what it would put back and what
//!   it would skip, changing nothing.
//! - Otherwise the archive is checked the same way and **staged** beside the
//!   state database as `restore-pending.zip`. Nothing live is touched: the
//!   databases are open, and writing over them under a running homeCore could
//!   leave a house half one and half the other. homeCore puts the backup in
//!   place at its next start, before it opens anything ([`apply_pending`]),
//!   so restart it (`POST /system/restart`) to finish. Every file is written
//!   beside its place first and moved in only once all of them are, each
//!   file it replaces kept beside it until the last is in, so a restore that
//!   fails is undone and leaves the house as it was; the archive is then set
//!   aside as `restore-failed.zip`. The moves are listed in
//!   `restore-journal.json`, beside `homecore.toml`, while they are made: a
//!   start that finds the list (homeCore stopped in the middle) puts every
//!   file back first.
//!
//! ```sh
//! curl -X POST --data-binary @backup.zip \
//!      -H "Authorization: Bearer $TOKEN" \
//!      http://localhost:8080/api/v1/system/restore
//! ```
//!
//! The upload is streamed to a file in the kept-backups folder (beside the
//! state database when there is none), never held in memory, and refused with
//! 413 past [`RESTORE_UPLOAD_LIMIT`]. A kept backup of any size can be restored
//! where it is (`POST /system/backups/{name}/restore`).

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use serde_json::json;
use std::io::{Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use zip::{write::SimpleFileOptions, ZipWriter};

use crate::{audit, auth_middleware::AuthUser, AppState};

/// Paths threaded from main.rs into AppState so the backup handler can find them.
#[derive(Clone)]
pub struct BackupPaths {
    pub state_db_path: PathBuf,
    /// The open state database, so a backup copies it as of one commit
    /// ([`hc_state::state_snapshot`]). `None` where nothing has it open: at
    /// start, when a staged restore is put in place.
    pub state_db: Option<hc_state::state_snapshot::StateDb>,
    pub history_db_path: PathBuf,
    /// Whether the archive holds the history. A backup made only to undo a
    /// change that leaves history alone (or changes it reversibly) skips it:
    /// on a large house copying it takes minutes.
    pub with_history: bool,
    pub config_path: PathBuf,
    /// The folder `modes.toml`, `mode_definitions.json` and `glue.toml` live
    /// in (`<base>/config`). Not `config_path`'s folder: `--config` can put
    /// homecore.toml somewhere else, and these stay where they were.
    pub config_dir: PathBuf,
    pub rules_dir: PathBuf,
    /// One entry per plugin listed in homecore.toml. On backup, an entry
    /// with no file in the central folder is archived under
    /// `plugins/<id>/config.toml`; on restore, the destination path is looked
    /// up by `id` against this same table — so cross-host restores work even
    /// when the absolute paths differ.
    pub plugin_configs: Vec<PluginConfigEntry>,
    /// The central plugin config folder (`config/plugins`). A backup carries
    /// every `*.toml` in it as it is when the backup is made, `managed.toml`
    /// included. A plugin in the backup that isn't in `plugin_configs`, one
    /// installed from the registry or any plugin on a fresh host, is restored
    /// here: it is where an installed plugin reads its settings from first.
    pub plugins_store: Option<crate::PluginConfigStore>,
    /// The ecosystem profiles folder (`config/profiles`), whose `*.toml` a
    /// backup carries: the profiles and the device logins made for them.
    pub profiles_dir: Option<PathBuf>,
    /// Where the calendars live, if anywhere.
    pub calendars_dir: Option<PathBuf>,
    /// Backups homeCore makes by itself (`[backup]`), and where it keeps them.
    pub kept: Option<KeptBackups>,
}

/// `[backup]`, resolved: how often, how many, and the folder.
#[derive(Clone)]
pub struct KeptBackups {
    pub dir: PathBuf,
    /// 0 makes none on a schedule.
    pub every_hours: u32,
    pub keep: u32,
}

const KEPT_PREFIX: &str = "homecore-backup-";

fn kept_name_ok(name: &str) -> bool {
    name.starts_with(KEPT_PREFIX)
        && name.ends_with(".zip")
        && !name.contains(['/', '\\'])
        && !name.contains("..")
}

/// The time in a kept backup's name (`…-20270101T030000Z.zip`), which sorts
/// as text.
fn kept_stamp(name: &str) -> Option<&str> {
    let (_, stamp) = name.strip_suffix(".zip")?.rsplit_once('-')?;
    let shape = |(i, c): (usize, char)| match i {
        8 => c == 'T',
        15 => c == 'Z',
        _ => c.is_ascii_digit(),
    };
    (stamp.len() == 16 && stamp.chars().enumerate().all(shape)).then_some(stamp)
}

/// The kept backups, newest first: (name, bytes, modified).
///
/// By the time in the name, which a copied folder keeps, else by the file's.
/// They were sorted by the whole name, so one called `…-before-plugin-folders-…`
/// came before every `…-2027…` and was "the newest" for good: see
/// [`until_next`] for what that did to the schedule.
fn kept_list(dir: &Path) -> Vec<(String, u64, chrono::DateTime<Utc>)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<_> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if !kept_name_ok(&name) {
                return None;
            }
            let md = e.metadata().ok()?;
            let at = md.modified().ok().map(chrono::DateTime::<Utc>::from)?;
            Some((name, md.len(), at))
        })
        .collect();
    out.sort_by_cached_key(|(name, _, at)| {
        let made = kept_stamp(name)
            .map_or_else(|| at.format("%Y%m%dT%H%M%SZ").to_string(), str::to_string);
        std::cmp::Reverse((made, name.clone()))
    });
    out
}

/// How long until the next scheduled backup, `every` after the newest kept.
///
/// The newest was taken to be the first of the list, which for a house whose
/// plugins had been moved to folders of their own was always the backup made
/// before that move. A day after the move the next backup was due at once,
/// and again as soon as it was made: homeCore made backups back to back for
/// as long as it ran, each pushing out an older one, until all that were kept
/// were minutes old.
///
/// One from the future (made while the clock was wrong) says nothing about
/// when the last one was made; counting from it, none was made until then.
fn until_next(
    kept: &[(String, u64, chrono::DateTime<Utc>)],
    every: chrono::Duration,
    now: chrono::DateTime<Utc>,
) -> std::time::Duration {
    kept.iter()
        .map(|(_, _, at)| *at)
        .filter(|at| *at <= now)
        .max()
        .and_then(|at| (at + every - now).to_std().ok())
        .unwrap_or_default()
}

/// Put what is kept in memory on disk first, so a backup has the house as it
/// is now, not as of the last flush.
async fn flush_for_backup(store: &hc_state::StateStore) {
    if let Err(e) = store.flush_devices().await {
        warn!(
            error = %e,
            "Could not save device state to disk before a backup ({e}); the backup has device \
             state as of the last save"
        );
    }
    if let Err(e) = store.flush_seen().await {
        warn!(
            error = %e,
            "Could not save when devices were last heard to disk before a backup ({e}); the \
             backup has those times as of the last save"
        );
    }
}

/// Write a backup to `dest`, streamed (nothing is held whole in memory), by
/// way of a `.part` file beside it that is renamed into place when complete
/// and removed if anything fails. Its size in bytes.
pub fn write_backup_file(paths: &BackupPaths, dest: &Path) -> anyhow::Result<u64> {
    let name = dest
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{} is not a file name", dest.display()))?;
    let mut part_name = std::ffi::OsString::from(".");
    part_name.push(name);
    part_name.push(".part");
    let tmp = dest.with_file_name(part_name);
    let written = (|| -> anyhow::Result<u64> {
        let file = std::fs::File::create(&tmp)
            .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", tmp.display()))?;
        let file = build_zip_to(paths, std::io::BufWriter::new(file))?
            .into_inner()
            .map_err(|e| anyhow::anyhow!("failed to write {}: {}", tmp.display(), e.error()))?;
        file.sync_all()?;
        let len = file.metadata()?.len();
        std::fs::rename(&tmp, dest)
            .map_err(|e| anyhow::anyhow!("failed to move {} into place: {e}", tmp.display()))?;
        Ok(len)
    })();
    if written.is_err() {
        // A half-written archive of a large history is gigabytes of disk.
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Make one backup into the folder and drop the oldest past `keep`.
fn make_kept(paths: &BackupPaths, kept: &KeptBackups) -> anyhow::Result<(String, u64)> {
    std::fs::create_dir_all(&kept.dir)?;
    let name = format!("{KEPT_PREFIX}{}.zip", Utc::now().format("%Y%m%dT%H%M%SZ"));
    let bytes = write_backup_file(paths, &kept.dir.join(&name))?;
    // The one just made is never the one to go, whatever the clock says.
    for (old, _, _) in kept_list(&kept.dir)
        .into_iter()
        .filter(|(other, _, _)| *other != name)
        .skip(kept.keep.max(1) as usize - 1)
    {
        if let Err(e) = std::fs::remove_file(kept.dir.join(&old)) {
            warn!(
                file = %old,
                error = %e,
                "Could not remove old backup {old} from {} ({e}); it is past the {} backups kept. \
                 Remove it by hand to free the space",
                kept.dir.display(),
                kept.keep.max(1)
            );
        }
    }
    Ok((name, bytes))
}

/// Make backups on the `[backup]` schedule, for as long as homeCore runs.
/// The first comes one interval after the newest one already kept, so a
/// restart doesn't make an extra.
pub fn spawn_schedule(state: AppState) {
    let Some(paths) = state.backup_paths.clone() else {
        return;
    };
    let Some(kept) = paths.kept.clone().filter(|k| k.every_hours > 0) else {
        return;
    };
    let store = state.store.clone();
    tokio::spawn(async move {
        let every = chrono::Duration::hours(i64::from(kept.every_hours));
        loop {
            let dir = kept.dir.clone();
            let wait = match tokio::task::spawn_blocking(move || kept_list(&dir)).await {
                Ok(list) => until_next(&list, every, Utc::now()),
                Err(e) => {
                    warn!(
                        error = %e,
                        "Looking for the latest backup in {} failed: its task panicked ({e}). \
                         Making the next one in {} hours",
                        kept.dir.display(),
                        kept.every_hours
                    );
                    every.to_std().unwrap_or_default()
                }
            };
            tokio::time::sleep(wait).await;
            flush_for_backup(&store).await;
            let (p, k) = (paths.clone(), kept.clone());
            match tokio::task::spawn_blocking(move || make_kept(&p, &k)).await {
                Ok(Ok((name, bytes))) => {
                    info!(
                        file = %name,
                        bytes,
                        "Made scheduled backup {name} ({bytes} bytes) in {}, as set to every {} \
                         hours",
                        kept.dir.display(),
                        kept.every_hours
                    );
                    let mut e = hc_state::AuditEntry::success(
                        hc_state::AuditActorType::System,
                        None,
                        "system",
                        "system.backup_created",
                    )
                    .with_target("system", "backup");
                    e.detail = json!({ "filename": name, "bytes": bytes, "scheduled": true });
                    audit::emit(&state, e).await;
                    // Whatever the files and the clock say: never one straight
                    // after another.
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                }
                Ok(Err(e)) => {
                    warn!(
                        error = %format!("{e:#}"),
                        "Scheduled backup into {} failed: {e:#}. Trying again in an hour",
                        kept.dir.display()
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "Scheduled backup into {} failed: its task panicked ({e}). Trying again \
                         in an hour",
                        kept.dir.display()
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                }
            }
        }
    });
}

/// `GET /system/backups` — the schedule and the backups kept on the house.
pub async fn list_kept_handler(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
) -> Response {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }
    let Some(kept) = state.backup_paths.as_ref().and_then(|p| p.kept.clone()) else {
        return Json(json!({ "every_hours": 0, "keep": 0, "dir": null, "backups": [] }))
            .into_response();
    };
    let dir = kept.dir.clone();
    let list = tokio::task::spawn_blocking(move || kept_list(&dir))
        .await
        .unwrap_or_default();
    Json(json!({
        "every_hours": kept.every_hours,
        "keep": kept.keep,
        "dir": kept.dir.display().to_string(),
        "backups": list
            .into_iter()
            .map(|(name, bytes, at)| json!({ "name": name, "bytes": bytes, "created_at": at }))
            .collect::<Vec<_>>(),
    }))
    .into_response()
}

/// `GET /system/backups/{name}` — one kept backup, as a download.
pub async fn download_kept_handler(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }
    let Some(kept) = state.backup_paths.as_ref().and_then(|p| p.kept.clone()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such backup" })),
        )
            .into_response();
    };
    if !kept_name_ok(&name) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such backup" })),
        )
            .into_response();
    }
    match std::fs::File::open(kept.dir.join(&name)).and_then(|f| {
        let len = f.metadata()?.len();
        Ok((f, len))
    }) {
        Ok((file, len)) => zip_download(file, len, &name),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such backup" })),
        )
            .into_response(),
        Err(e) => {
            warn!(
                file = %name,
                error = %e,
                "Could not open kept backup {name} in {} for download ({e}); the request got 500",
                kept.dir.display()
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("could not read {name}: {e}") })),
            )
                .into_response()
        }
    }
}

/// A zip file on disk as a download, read and sent a piece at a time.
fn zip_download(file: std::fs::File, len: u64, filename: &str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        file_body(file, filename.to_string()),
    )
        .into_response()
}

/// A file as a response body, read on a blocking thread in 256 KiB pieces.
/// A read error ends the body with that error (the client sees a cut-off
/// download, not a short "complete" one) and is logged.
fn file_body(mut file: std::fs::File, what: String) -> axum::body::Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .blocking_send(Ok(Bytes::copy_from_slice(&buf[..n])))
                        .is_err()
                    {
                        // The client went away.
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    warn!(
                        file = %what,
                        error = %e,
                        "Reading backup {what} failed partway through its download ({e}); the \
                         download was cut off, so the client should try again"
                    );
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });
    axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
}

impl BackupPaths {
    /// Where a staged restore waits for the next start.
    pub fn pending(&self) -> PathBuf {
        self.state_db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(PENDING)
    }
}

/// The staged restore's file name, beside the state database.
pub const PENDING: &str = "restore-pending.zip";
/// What a staged restore becomes once applied — kept, one deep, so the last
/// restore can be looked at afterwards.
pub const APPLIED: &str = "restore-applied.zip";
/// What a staged restore becomes when it could not be applied — kept, one
/// deep, under a name that says so. It is not tried again by itself.
pub const FAILED: &str = "restore-failed.zip";
/// The list of files a restore is moving, kept beside `homecore.toml`
/// ([`journal_place`]) from before the first move until after the last
/// ([`recover`]).
pub const JOURNAL: &str = "restore-journal.json";

/// Where a restore keeps its journal: beside `homecore.toml`, the one place a
/// start knows before it has read any config.
///
/// It was kept beside the staged archive, which is beside the state database,
/// which is wherever the config says. A restore whose `homecore.toml` names
/// another folder for the state database, stopped just after that config went
/// in, left its journal where the next start (reading the new config) never
/// looked: the files it had set aside and the journal stayed for good.
fn journal_place(paths: &BackupPaths) -> PathBuf {
    paths.config_path.with_file_name(JOURNAL)
}

/// A single plugin's config file location, threaded into `BackupPaths`.
#[derive(Clone)]
pub struct PluginConfigEntry {
    /// Plugin id, e.g. `"plugin.hue"`. Used as the archive key.
    pub id: String,
    /// Resolved absolute path on the running host.
    pub path: PathBuf,
}

pub async fn backup_handler(State(state): State<AppState>, AuthUser(claims): AuthUser) -> Response {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }

    let paths = match &state.backup_paths {
        Some(p) => p.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "backup paths not configured" })),
            )
                .into_response();
        }
    };

    let timestamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let filename = format!("homecore-backup-{timestamp}.zip");

    flush_for_backup(&state.store).await;
    let result = tokio::task::spawn_blocking(move || build_zip_file(&paths)).await;

    match result {
        Ok(Ok((file, len))) => {
            let mut audit_e = audit::entry_from_claims(&claims, "system.backup_created")
                .with_target("system", "backup");
            audit_e.detail = json!({
                "filename": filename,
                "bytes":    len,
            });
            audit::emit(&state, audit_e).await;
            zip_download(file, len, &filename)
        }
        Ok(Err(e)) => {
            warn!(
                error = %format!("{e:#}"),
                user = %claims.sub,
                "Backup {filename} asked for by {} failed: {e:#}. The request got 500",
                claims.sub
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("backup failed: {e}") })),
            )
                .into_response()
        }
        Err(e) => {
            warn!(
                error = %e,
                user = %claims.sub,
                "Backup {filename} asked for by {} failed: its task panicked ({e}). The \
                 request got 500",
                claims.sub
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "backup task panicked" })),
            )
                .into_response()
        }
    }
}

/// Build the archive into an unnamed temporary file (gone once closed) beside
/// the kept backups, or the state database when none are kept, and rewind it
/// for reading. The file and its length. Blocking.
fn build_zip_file(paths: &BackupPaths) -> anyhow::Result<(std::fs::File, u64)> {
    let dir = match &paths.kept {
        Some(k) => {
            std::fs::create_dir_all(&k.dir)
                .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", k.dir.display()))?;
            k.dir.clone()
        }
        None => paths
            .state_db_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let file = tempfile::tempfile_in(&dir)
        .map_err(|e| anyhow::anyhow!("failed to make a file in {}: {e}", dir.display()))?;
    let mut file = build_zip_to(paths, std::io::BufWriter::new(file))?
        .into_inner()
        .map_err(|e| anyhow::anyhow!("failed to write the backup: {}", e.error()))?;
    let len = file.metadata()?.len();
    file.seek(std::io::SeekFrom::Start(0))?;
    Ok((file, len))
}

/// The archive in memory, for tests.
#[cfg(test)]
fn build_zip(paths: &BackupPaths) -> anyhow::Result<Vec<u8>> {
    Ok(build_zip_to(paths, Cursor::new(Vec::new()))?.into_inner())
}

/// Write the zip archive to `out`, each file copied in as a stream. Blocking.
fn build_zip_to<W: Write + Seek>(paths: &BackupPaths, out: W) -> anyhow::Result<W> {
    let mut zip = ZipWriter::new(out);
    // Every entry carries when the backup was taken (UTC), so a restore can
    // say how old it is. Without it zip stamps 1980.
    let now = Utc::now();
    let taken = {
        use chrono::{Datelike, Timelike};
        zip::DateTime::from_date_and_time(
            now.year() as u16,
            now.month() as u8,
            now.day() as u8,
            now.hour() as u8,
            now.minute() as u8,
            now.second() as u8,
        )
        .unwrap_or_default()
    };
    let opts = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(taken);

    // ── Databases ──────────────────────────────────────────────────────────
    add_state_db(&mut zip, paths, opts)?;
    if paths.with_history {
        add_history(&mut zip, &paths.history_db_path, opts)?;
    }

    // ── Config files ───────────────────────────────────────────────────────
    add_file_opt(&mut zip, &paths.config_path, "config/homecore.toml", opts)?;
    for name in CONFIG_DIR_FILES {
        add_file_opt(
            &mut zip,
            &paths.config_dir.join(name),
            &format!("config/{name}"),
            opts,
        )?;
    }

    // ── Rule files ─────────────────────────────────────────────────────────
    if paths.rules_dir.is_dir() {
        let entries = std::fs::read_dir(&paths.rules_dir)?;
        let mut rule_files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                // The groups live beside the rules they bundle. A backup used
                // to leave them out, so a restored house had none.
                p.extension()
                    .is_some_and(|ext| ext == "ron" || ext == "toml")
                    || p.file_name().is_some_and(|n| n == GROUPS_FILE)
            })
            .collect();
        rule_files.sort();
        for path in rule_files {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let archive_name = format!("rules/{name}");
                add_file(&mut zip, &path, &archive_name, opts)?;
            }
        }
    }

    // ── Plugin configs ─────────────────────────────────────────────────────
    // The central folder is read now, not from a list made at start: that
    // list missed every plugin installed since, every plugin placed on a
    // runtime, and `managed.toml` (which plugins are installed at all).
    if let Some(store) = &paths.plugins_store {
        use crate::plugin_layout::{caches, files_beside, Who};
        // Which plugins are installed says whose files are whose, and what
        // each keeps as a cache.
        let records = crate::managed_plugins::read_records(store.dir()).unwrap_or_else(|e| {
            warn!(
                error = %e,
                "The list of installed plugins can't be used for this backup: {e}. Plugins' \
                 settings and their own folders are carried all the same, caches included; \
                 files of plugins still in the shared folder are told apart by name alone"
            );
            Vec::new()
        });
        let who_is = |id: &str| -> (Who, Vec<String>) {
            match records.iter().find(|r| r.id == id) {
                Some(rec) => {
                    let who = Who::of(rec);
                    let skip = caches(&rec.cache, &who);
                    (who, skip)
                }
                None => {
                    let who = Who::by_hand(id, "");
                    let skip = caches(&[], &who);
                    (who, skip)
                }
            }
        };
        // Each installed plugin's settings, from its own folder, and all it
        // keeps in its data folder but its logs, temporary files and caches.
        let mut own: Vec<String> = Vec::new();
        for (id, path) in store
            .all()
            .map_err(|e| anyhow::anyhow!("failed to list the plugins' folders: {e}"))?
        {
            if !store.in_own_folder(&id) || !toml_name_ok(&format!("{id}.toml")) {
                continue;
            }
            add_file_opt(
                &mut zip,
                &path,
                &format!("{CENTRAL_PLUGINS}{id}.toml"),
                opts,
            )?;
            if let Some(data) = path.parent().and_then(Path::parent) {
                let (_, skip) = who_is(&id);
                let mut kept = Vec::new();
                carried_under(
                    data,
                    Path::new(""),
                    &|rel, name| !data_entry_ok(&id, &skip, rel, name),
                    &mut kept,
                )?;
                kept.sort();
                for (file, rel) in kept {
                    add_file_opt(&mut zip, &file, &format!("{PLUGIN_DATA}{id}/{rel}"), opts)?;
                }
            }
            own.push(format!("{id}.toml"));
        }
        // The plugin sources an admin added, with the key each is pinned to
        // and how far its list had got.
        add_file_opt(
            &mut zip,
            &store.dir().join(crate::sources::SOURCES_FILE),
            &format!("{CENTRAL_PLUGINS}{}", crate::sources::SOURCES_FILE),
            opts,
        )?;
        // Which plugins run contained, kept apart from the list.
        add_file_opt(
            &mut zip,
            &store.dir().join(crate::managed_plugins::CONTAINMENT_FILE),
            &format!(
                "{CENTRAL_PLUGINS}{}",
                crate::managed_plugins::CONTAINMENT_FILE
            ),
            opts,
        )?;
        // What a plugin that is not in a folder of its own keeps beside its
        // settings, among other plugins' files: its device list, its files
        // folders. One installed before plugins had folders and not moved
        // yet (the backup before that move is this one), and one declared by
        // hand, in the shared folder or wherever its config is.
        let mut ids: Vec<String> = toml_files(store.dir())?
            .into_iter()
            .filter_map(|(_, name)| name.strip_suffix(".toml").map(str::to_string))
            .chain(paths.plugin_configs.iter().map(|p| p.id.clone()))
            .chain(records.iter().map(|r| r.id.clone()))
            .filter(|id| id != "managed")
            .collect();
        ids.sort();
        ids.dedup();
        let everyone: Vec<(Who, Vec<String>)> = ids.iter().map(|id| who_is(id)).collect();
        for (who, skip) in &everyone {
            let id = who.id.as_str();
            if store.in_own_folder(id) || !beside_id_ok(id) {
                continue;
            }
            let dir = if store.shared_path_for(id).is_file() {
                store.dir().to_path_buf()
            } else {
                match paths
                    .plugin_configs
                    .iter()
                    .find(|p| p.id == id && p.path.is_file())
                    .and_then(|p| p.path.parent())
                {
                    Some(dir) => dir.to_path_buf(),
                    None => continue,
                }
            };
            let others: Vec<Who> = everyone
                .iter()
                .filter(|(o, _)| o.id != id)
                .map(|(o, _)| o.clone())
                .collect();
            let names = files_beside(&dir, who, &others)
                .map_err(|e| anyhow::anyhow!("failed to list {}: {e}", dir.display()))?;
            for name in names {
                if skip.contains(&name) || !beside_name_ok(&name) {
                    continue;
                }
                let path = dir.join(&name);
                if path.is_dir() {
                    let mut kept = Vec::new();
                    carried_under(&path, Path::new(""), &|_, n| !data_name_ok(n), &mut kept)?;
                    kept.sort();
                    for (file, rel) in kept {
                        let as_name = format!("{PLUGIN_BESIDE}{id}/{name}/{rel}");
                        add_file_opt(&mut zip, &file, &as_name, opts)?;
                    }
                } else {
                    add_file_opt(
                        &mut zip,
                        &path,
                        &format!("{PLUGIN_BESIDE}{id}/{name}"),
                        opts,
                    )?;
                }
            }
        }
        for (path, name) in toml_files(store.dir())? {
            // One left behind by a plugin that has since moved to its own
            // folder is not the one it reads.
            if own.contains(&name) {
                continue;
            }
            add_file_opt(&mut zip, &path, &format!("{CENTRAL_PLUGINS}{name}"), opts)?;
        }
    }
    // A plugin listed in homecore.toml that still keeps its config elsewhere.
    // Optional per entry — a freshly-added plugin may not have written its
    // config file yet, in which case add_file_opt skips silently.
    for plugin in &paths.plugin_configs {
        if paths
            .plugins_store
            .as_ref()
            .is_some_and(|s| s.exists(&plugin.id))
        {
            // Carried above; the central file is the one the plugin reads.
            continue;
        }
        let archive_name = format!("plugins/{}/config.toml", plugin.id);
        add_file_opt(&mut zip, &plugin.path, &archive_name, opts)?;
    }

    // ── Ecosystem profiles and their device logins ─────────────────────────
    if let Some(dir) = &paths.profiles_dir {
        for (path, name) in toml_files(dir)? {
            add_file_opt(&mut zip, &path, &format!("{PROFILES}{name}"), opts)?;
        }
    }

    // ── Calendars ──────────────────────────────────────────────────────────
    if let Some(dir) = paths.calendars_dir.as_ref().filter(|d| d.is_dir()) {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        for path in files {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                add_file_opt(&mut zip, &path, &format!("calendars/{name}"), opts)?;
            }
        }
    }

    Ok(zip.finish()?)
}

/// The files kept in [`BackupPaths::config_dir`] that a backup carries, as
/// `config/<name>`.
const CONFIG_DIR_FILES: [&str; 3] = ["modes.toml", "mode_definitions.json", "glue.toml"];

/// The automation groups' file in the rules folder
/// ([`crate::group_store::groups_path`]).
const GROUPS_FILE: &str = "groups.json";
/// Archive folder of the central plugin config folder's files.
const CENTRAL_PLUGINS: &str = "config/plugins/";
/// Archive folder of what installed plugins keep in their own folders:
/// `plugin-data/<plugin_id>/<path under plugins/<plugin_id>/data>`.
const PLUGIN_DATA: &str = "plugin-data/";
/// Archive folder of what a plugin with no folder of its own keeps beside
/// its settings: `plugin-beside/<plugin_id>/<name beside the settings>…`.
const PLUGIN_BESIDE: &str = "plugin-beside/";

/// Whether a plugin id can name a folder of the archive and of the house.
fn beside_id_ok(id: &str) -> bool {
    toml_name_ok(&format!("{id}.toml"))
        && crate::plugin_config_store::slug(id) == id
        && id != "managed"
}

/// Whether `name`, beside a plugin's settings in a folder it shares, is
/// something a backup carries for it and a restore puts back: never a
/// settings file (each is carried under its own plugin), the list of
/// installed plugins or the containment choices.
fn beside_name_ok(name: &str) -> bool {
    data_name_ok(name)
        && !name.ends_with(".toml")
        && !name.starts_with("managed.toml")
        && name != crate::managed_plugins::CONTAINMENT_FILE
        && name != crate::sources::SOURCES_FILE
        && name != crate::plugin_layout::BACKED_UP
}

/// Whether the entry `name` in the folder `rel` of a plugin's data folder is
/// carried: not its logs, its temporary files, the marker of a move, its
/// settings file (carried under its own name) or what it named as a cache.
fn data_entry_ok(id: &str, caches: &[String], rel: &Path, name: &str) -> bool {
    let top = rel.as_os_str().is_empty();
    let beside_settings = rel == Path::new(crate::plugin_config_store::CONFIG_DIR_NAME);
    data_name_ok(name)
        && !(top && (name == "tmp" || name == "logs" || name == crate::plugin_layout::MARKER))
        && !(beside_settings && name == format!("{id}.toml"))
        && !((top || beside_settings) && caches.iter().any(|c| c == name))
}

/// One name of a path a backup carries from a plugin's folder: nothing that
/// could leave the folder on the way back.
fn data_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.contains(['/', '\\', '\0'])
}

/// The files under `dir` that a backup carries, as (path, name under the
/// folder with `/`): everything but what `skip` (given the folder within
/// `dir` and the name) leaves out, locks, and files being written. Links are
/// not followed.
fn carried_under(
    dir: &Path,
    rel: &Path,
    skip: &dyn Fn(&Path, &str) -> bool,
    out: &mut Vec<(PathBuf, String)>,
) -> anyhow::Result<()> {
    let here = dir.join(rel);
    let entries = std::fs::read_dir(&here)
        .map_err(|e| anyhow::anyhow!("failed to list {}: {e}", here.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| anyhow::anyhow!("failed to list {}: {e}", here.display()))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !data_name_ok(&name)
            || skip(rel, &name)
            || name.ends_with(".lock")
            || name.ends_with(".takeover")
            || name.ends_with(".moving")
            || name.contains(".tmp.")
        {
            continue;
        }
        let kind = entry
            .file_type()
            .map_err(|e| anyhow::anyhow!("failed to look at {}: {e}", entry.path().display()))?;
        let rel_here = rel.join(&name);
        if kind.is_dir() {
            carried_under(dir, &rel_here, skip, out)?;
        } else if kind.is_file() {
            let as_name = rel_here
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((entry.path(), as_name));
        }
    }
    Ok(())
}

/// Archive folder of the profiles folder's files.
const PROFILES: &str = "config/profiles/";

/// Whether `name` is a file a backup carries from a folder of TOML files: a
/// plain `*.toml` name, not hidden (a write in progress is a dot file).
fn toml_name_ok(name: &str) -> bool {
    name.ends_with(".toml")
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// The `*.toml` files in `dir` as (path, file name), sorted. A folder that
/// isn't there has none; one that can't be listed fails the backup, which
/// would otherwise be made without them and look complete.
fn toml_files(dir: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => anyhow::bail!("failed to list {}: {e}", dir.display()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| anyhow::anyhow!("failed to list {}: {e}", dir.display()))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        if toml_name_ok(&name) && path.is_file() {
            out.push((path, name));
        }
    }
    out.sort();
    Ok(out)
}

/// Where a history snapshot is written while a backup copies it in: beside
/// the database, under a name of this backup's own. Removed when dropped,
/// however the backup ends.
///
/// Every backup used to share one name. Two at once (a scheduled one and a
/// download, say) removed each other's snapshot: one archive got a
/// half-written history or fell back to the raw file, and the other's
/// snapshot could be left behind.
struct SnapshotFile(PathBuf);

impl SnapshotFile {
    fn beside(history: &Path) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut name = snapshot_prefix(history);
        name.push(format!("{}-{n}", std::process::id()));
        Self(history.with_file_name(name))
    }
}

impl Drop for SnapshotFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.0) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                path = %self.0.display(),
                error = %e,
                "Could not remove {}, the snapshot of a finished backup ({e}); remove it by hand to free the space",
                self.0.display()
            ),
        }
    }
}

/// What every snapshot of `history` is named, before its owner's process id
/// and number: `history.db.backup-snapshot-`.
fn snapshot_prefix(history: &Path) -> std::ffi::OsString {
    let mut name = history
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "history.db".into());
    name.push(".backup-snapshot-");
    name
}

/// Remove snapshots another homeCore process left beside `history`: one that
/// was killed mid-backup can't have cleaned up, and each is as large as the
/// history. This process's own are in use or already removed.
fn remove_stale_snapshots(history: &Path) {
    let Some(dir) = history.parent() else {
        return;
    };
    let prefix = snapshot_prefix(history).to_string_lossy().into_owned();
    let ours = format!("{}-", std::process::id());
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            warn!(
                path = %dir.display(),
                error = %e,
                "Could not list {} to look for snapshots left by an earlier backup ({e}); the backup goes on, and any left there stay until the next one",
                dir.display()
            );
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(owner) = name.strip_prefix(&prefix) else {
            continue;
        };
        if owner.starts_with(&ours) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => info!(
                path = %entry.path().display(),
                "Removed {}, a snapshot left behind by a backup that never finished",
                entry.path().display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                path = %entry.path().display(),
                error = %e,
                "Could not remove {}, a snapshot left behind by a backup that never finished ({e}); remove it by hand to free the space",
                entry.path().display()
            ),
        }
    }
}

/// The state database, as it stood after one commit.
///
/// It used to be read like any other file, while homeCore went on committing
/// to it. redb keeps the pages of one commit back and no more, so two commits
/// during the read (the device flush every second, a plugin registering its
/// devices) left an archive whose state database did not open, or opened
/// empty: a backup that could not be restored, found out at the restore.
///
/// With the database open here, it is copied beside itself with writes held
/// off, and the copy goes in the archive. Unlike the history, there is no
/// falling back to the raw file: a copy that can't be made fails the backup,
/// which is said, where a torn one is not.
fn add_state_db<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    paths: &BackupPaths,
    opts: SimpleFileOptions,
) -> anyhow::Result<()> {
    let Some(db) = &paths.state_db else {
        // Nothing has it open (a test, a tool): the file is at rest.
        return add_file(zip, &paths.state_db_path, "state.redb", opts);
    };
    remove_stale_snapshots(&paths.state_db_path);
    let snap = SnapshotFile::beside(&paths.state_db_path);
    db.copy_to(&snap.0).map_err(|e| {
        anyhow::anyhow!(
            "could not copy the state database {} for the backup: {e:#}",
            paths.state_db_path.display()
        )
    })?;
    add_file(zip, &snap.0, "state.redb", opts)
}

/// Refuse an archive whose state database does not open, or opens empty,
/// before it replaces a working one. `entry` is the archive's `state.redb`.
///
/// A backup made before the state database was copied safely
/// ([`add_state_db`]) can hold a torn one. Restoring it put a file homeCore
/// could not open in the live database's place, and the house did not start.
fn check_state_db<R: Read>(paths: &BackupPaths, entry: &mut R) -> anyhow::Result<()> {
    let dir = paths
        .state_db_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", dir.display()))?;
    // Written out to be opened, and gone when dropped.
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| {
        anyhow::anyhow!(
            "could not make a file in {} to check the backup's state database: {e}",
            dir.display()
        )
    })?;
    std::io::copy(entry, &mut tmp).map_err(|e| {
        anyhow::anyhow!("could not read the backup's state database to check it: {e}")
    })?;
    tmp.flush()?;
    hc_state::state_snapshot::check_opens(tmp.path()).map_err(|e| {
        anyhow::anyhow!(
            "this backup's state database is damaged ({e:#}), so it is not restored and \
             everything stays as it is. Restore another backup"
        )
    })
}

/// The history database, as a consistent, compacted snapshot: the file
/// itself can be mostly empty space and is missing what is still in its WAL.
/// A file that won't snapshot — not SQLite, say — is copied as it is.
fn add_history<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    path: &Path,
    opts: SimpleFileOptions,
) -> anyhow::Result<()> {
    remove_stale_snapshots(path);
    let snap = SnapshotFile::beside(path);
    let taken = hc_state::history::snapshot(path, &snap.0);
    match &taken {
        Ok(()) => add_file(zip, &snap.0, "history.db", opts),
        Err(e) => {
            warn!(
                error = %format!("{e:#}"),
                "Could not take a consistent snapshot of {} for the backup ({e:#}); copying the \
                 file as it is, so the backup's history may miss the latest writes",
                path.display()
            );
            add_file(zip, path, "history.db", opts)
        }
    }
}

fn add_file<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    path: &Path,
    archive_name: &str,
    opts: SimpleFileOptions,
) -> anyhow::Result<()> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", path.display()))?;
    copy_in(zip, &mut f, path, archive_name, opts)
}

/// Stream one open file into the archive. Large files (the history) go in
/// as ZIP64 so a backup past 4 GiB is still a valid archive.
fn copy_in<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    f: &mut std::fs::File,
    path: &Path,
    archive_name: &str,
    opts: SimpleFileOptions,
) -> anyhow::Result<()> {
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let large = len >= u64::from(u32::MAX);
    // Data that is compressed already (pictures, video, archives, anything
    // encrypted) goes in as it is: deflating it again saves nothing and is
    // the slowest thing a backup does, at a few tens of MB a second. A
    // 400 MB file of it beside a plugin's settings held a start for minutes.
    let opts = if already_compressed(f, len) {
        opts.compression_method(zip::CompressionMethod::Stored)
    } else {
        opts
    };
    zip.start_file(archive_name, opts.large_file(large))?;
    // A large buffer: the default 8 KiB makes a hundred thousand small
    // writes of a large file.
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => anyhow::bail!("failed to read {} for the backup: {e}", path.display()),
        };
        zip.write_all(&buf[..n]).map_err(|e| {
            anyhow::anyhow!("failed to copy {} into the backup: {e}", path.display())
        })?;
    }
    Ok(())
}

/// Files under this size are deflated without a look: it costs nothing.
const SAMPLE_FROM: u64 = 256 * 1024;

/// Whether a file's bytes are as good as random, so deflating them is work
/// for nothing: three samples of it (start, middle, end) each use nearly
/// all 8 bits a byte. Text, TOML, JSON, SQLite and redb files are far
/// below that. The file is left at its start. One that cannot be sampled
/// is deflated, as before.
fn already_compressed(f: &mut std::fs::File, len: u64) -> bool {
    use std::io::SeekFrom;
    const SAMPLE: usize = 64 * 1024;
    if len < SAMPLE_FROM {
        return false;
    }
    let mut dense = true;
    let mut buf = vec![0u8; SAMPLE];
    for at in [0, len / 2, len - SAMPLE as u64] {
        let read = f
            .seek(SeekFrom::Start(at))
            .and_then(|_| f.read_exact(&mut buf));
        if read.is_err() {
            dense = false;
            break;
        }
        let mut seen = [0u32; 256];
        for b in &buf {
            seen[*b as usize] += 1;
        }
        let bits: f64 = seen
            .iter()
            .filter(|n| **n > 0)
            .map(|n| {
                let p = f64::from(*n) / SAMPLE as f64;
                -p * p.log2()
            })
            .sum();
        if bits < 7.5 {
            dense = false;
            break;
        }
    }
    // Back to the start, whatever was found; a file that cannot be rewound
    // would be copied from the middle, so that fails the copy that follows.
    match f.seek(SeekFrom::Start(0)) {
        Ok(_) => dense,
        Err(_) => false,
    }
}

fn add_file_opt<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    path: &Path,
    archive_name: &str,
    opts: SimpleFileOptions,
) -> anyhow::Result<()> {
    match std::fs::File::open(path) {
        Ok(mut f) => copy_in(zip, &mut f, path, archive_name, opts)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Optional file absent — skip silently
        }
        Err(e) => {
            warn!(
                path = %path.display(),
                error = %e,
                "Could not read {} for the backup ({e}); the backup is made without it",
                path.display()
            );
        }
    }
    Ok(())
}

// ── Restore ──────────────────────────────────────────────────────────────────

/// `POST /system/restore` — check a backup (`?check=true`), or stage it to be
/// put in place when homeCore next starts.
#[derive(Debug, Default, serde::Deserialize)]
pub struct RestoreQuery {
    #[serde(default)]
    pub check: bool,
}

/// The largest archive `POST /system/restore` takes: 8 GiB. It is streamed
/// to disk, so this bounds the disk an upload can fill, not memory. (It was
/// 500 MiB while the upload was held in memory.)
pub const RESTORE_UPLOAD_LIMIT: u64 = 8 * 1024 * 1024 * 1024;

/// The upload's temporary file, removed when dropped (staging may have moved
/// it into place first).
#[derive(Debug)]
struct UploadFile(PathBuf);

impl Drop for UploadFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.0) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                path = %self.0.display(),
                error = %e,
                "Could not remove {}, the temporary file of an uploaded restore archive ({e}); \
                 remove it by hand to free the space",
                self.0.display()
            ),
        }
    }
}

/// Where an upload is written while it arrives: the kept-backups folder, else
/// beside the state database (where it is staged).
fn upload_dir(paths: &BackupPaths) -> PathBuf {
    match &paths.kept {
        Some(k) => k.dir.clone(),
        None => paths
            .state_db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
    }
}

/// Stream `body` into a new file in `dir`, a piece at a time, refusing it with
/// 413 once it passes `limit` bytes. Returns the file and its length.
async fn receive_upload(
    body: Body,
    dir: &Path,
    limit: u64,
) -> Result<(UploadFile, u64), Box<Response>> {
    use tokio::io::AsyncWriteExt;
    use tokio_stream::StreamExt;
    let fail = |code: StatusCode, msg: String| {
        Box::new((code, Json(json!({ "error": msg }))).into_response())
    };
    if let Err(e) = tokio::fs::create_dir_all(dir).await {
        warn!(
            path = %dir.display(),
            error = %e,
            "Could not make folder {} to receive an uploaded restore archive ({e}); the \
             upload was refused with 500",
            dir.display()
        );
        return Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not make {}: {e}", dir.display()),
        ));
    }
    let tmp = UploadFile(dir.join(format!(".restore-upload-{}.zip.part", uuid::Uuid::new_v4())));
    let mut file = match tokio::fs::File::create(&tmp.0).await {
        Ok(f) => f,
        Err(e) => {
            warn!(
                path = %tmp.0.display(),
                error = %e,
                "Could not create {} to receive an uploaded restore archive ({e}); the upload \
                 was refused with 500",
                tmp.0.display()
            );
            return Err(fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not write {}: {e}", tmp.0.display()),
            ));
        }
    };
    let mut len: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    error = %e,
                    "An uploaded restore archive was cut off after {len} bytes ({e}); it was \
                     dropped and the upload refused with 400. Upload it again"
                );
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    format!("the upload was cut off: {e}"),
                ));
            }
        };
        len += chunk.len() as u64;
        if len > limit {
            return Err(fail(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "the archive is larger than {} MiB; copy it into the backups folder and \
                     restore it from there",
                    limit / (1024 * 1024)
                ),
            ));
        }
        if let Err(e) = file.write_all(&chunk).await {
            warn!(
                path = %tmp.0.display(),
                error = %e,
                "Could not write an uploaded restore archive to {} ({e}); the upload was \
                 refused with 500. Check the disk has room",
                tmp.0.display()
            );
            return Err(fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not write {}: {e}", tmp.0.display()),
            ));
        }
    }
    if let Err(e) = file.sync_all().await {
        warn!(
            path = %tmp.0.display(),
            error = %e,
            "Could not save an uploaded restore archive to {} ({e}); the upload was refused \
             with 500. Check the disk",
            tmp.0.display()
        );
        return Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not write {}: {e}", tmp.0.display()),
        ));
    }
    Ok((tmp, len))
}

pub async fn restore_handler(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    axum::extract::Query(q): axum::extract::Query<RestoreQuery>,
    headers: axum::http::HeaderMap,
    body: Body,
) -> Response {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }

    let paths = match &state.backup_paths {
        Some(p) => p.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "backup paths not configured" })),
            )
                .into_response();
        }
    };

    // Said up front, before a byte is written, when the client says how much.
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > RESTORE_UPLOAD_LIMIT) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": format!(
                "the archive is larger than {} MiB; copy it into the backups folder and restore \
                 it from there",
                RESTORE_UPLOAD_LIMIT / (1024 * 1024)
            ) })),
        )
            .into_response();
    }

    let (file, len) = match receive_upload(body, &upload_dir(&paths), RESTORE_UPLOAD_LIMIT).await {
        Ok(f) => f,
        Err(r) => return *r,
    };
    if len == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "empty request body" })),
        )
            .into_response();
    }

    restore_from(
        &state,
        &claims,
        paths,
        Archive::Uploaded(file),
        q.check,
        None,
    )
    .await
}

/// Where the archive being restored is.
enum Archive {
    /// Uploaded with the request, streamed to a temporary file.
    Uploaded(UploadFile),
    /// A kept backup on disk, read from there: it can be gigabytes.
    Kept(PathBuf),
}

/// `POST /system/backups/{name}/restore` — check or stage one of the backups
/// kept on the house, as `POST /system/restore` does an uploaded one, without
/// the round trip through a browser.
pub async fn restore_kept_handler(
    State(state): State<AppState>,
    AuthUser(claims): AuthUser,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<RestoreQuery>,
) -> Response {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }
    let Some(paths) = state.backup_paths.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "backup paths not configured" })),
        )
            .into_response();
    };
    let Some(kept) = paths.kept.clone().filter(|_| kept_name_ok(&name)) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such backup" })),
        )
            .into_response();
    };
    let file = kept.dir.join(&name);
    if !file.is_file() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such backup" })),
        )
            .into_response();
    }
    restore_from(
        &state,
        &claims,
        paths,
        Archive::Kept(file),
        q.check,
        Some(name),
    )
    .await
}

/// Check an archive, and unless only checking, stage it for the next start.
async fn restore_from(
    state: &AppState,
    claims: &hc_auth::Claims,
    paths: std::sync::Arc<BackupPaths>,
    archive: Archive,
    check: bool,
    from: Option<String>,
) -> Response {
    let staged = tokio::task::spawn_blocking(move || -> anyhow::Result<(RestorePlan, u64)> {
        match archive {
            Archive::Uploaded(upload) => {
                let f = std::fs::File::open(&upload.0)
                    .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", upload.0.display()))?;
                let len = f.metadata()?.len();
                let plan = plan_restore_from(&paths, std::io::BufReader::new(f))?;
                if !check {
                    stage_upload(&paths, &upload.0)?;
                }
                Ok((plan, len))
            }
            Archive::Kept(file) => {
                let f = std::fs::File::open(&file)
                    .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", file.display()))?;
                let len = f.metadata()?.len();
                let plan = plan_restore_from(&paths, std::io::BufReader::new(f))?;
                if !check {
                    stage_file(&paths, &file)?;
                }
                Ok((plan, len))
            }
        }
    })
    .await;

    match staged {
        Ok(Ok((plan, zip_len))) => {
            if check {
                return (
                    StatusCode::OK,
                    Json(json!({
                        "restored": plan.restored,
                        "skipped": plan.skipped,
                        "taken_at": plan.taken_at,
                    })),
                )
                    .into_response();
            }
            let mut audit_e = audit::entry_from_claims(claims, "system.restore_staged")
                .with_target("system", "backup");
            audit_e.detail = json!({
                "bytes": zip_len,
                "restored": plan.restored.len(),
                "taken_at": plan.taken_at,
                "kept": from,
            });
            audit::emit(state, audit_e).await;
            (
                StatusCode::OK,
                Json(json!({
                    "staged": true,
                    "restored": plan.restored,
                    "skipped": plan.skipped,
                    "taken_at": plan.taken_at,
                    "message": "Staged. homeCore puts this backup in place when it next starts — restart it to finish.",
                })),
            )
                .into_response()
        }
        Ok(Err(e)) => {
            warn!(
                error = %format!("{e:#}"),
                user = %claims.sub,
                "Refused to {} restore {} for {}: {e:#}. Nothing was staged",
                if check { "check" } else { "stage" },
                from.as_deref().unwrap_or("from an uploaded archive"),
                claims.sub
            );
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response()
        }
        Err(e) => {
            warn!(
                error = %e,
                user = %claims.sub,
                "Restore {} for {} failed: its task panicked ({e}). Nothing was staged",
                from.as_deref().unwrap_or("from an uploaded archive"),
                claims.sub
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "restore task panicked" })),
            )
                .into_response()
        }
    }
}

/// What a backup would put back, and what it would skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub restored: Vec<String>,
    pub skipped: Vec<String>,
    /// When the backup was taken, as the archive's state database says.
    pub taken_at: Option<String>,
}

/// Where an archive entry goes on this host, or `None` to skip it.
fn destination(paths: &BackupPaths, name: &Path) -> Option<PathBuf> {
    let name_str = name.display().to_string();
    match name_str.as_str() {
        "state.redb" => Some(paths.state_db_path.clone()),
        "history.db" => Some(paths.history_db_path.clone()),
        "config/homecore.toml" => Some(paths.config_path.clone()),
        _ if CONFIG_DIR_FILES
            .iter()
            .any(|f| name_str.strip_prefix("config/") == Some(f)) =>
        {
            name.file_name().map(|n| paths.config_dir.join(n))
        }
        // e.g. "rules/my_rule.ron" → rules_dir/my_rule.ron
        _ if name_str.starts_with("rules/") => name.file_name().map(|n| paths.rules_dir.join(n)),
        _ if name_str.starts_with("calendars/") => {
            let dir = paths.calendars_dir.as_ref()?;
            name.file_name().map(|n| dir.join(n))
        }
        // A file of the central plugin config folder, `managed.toml` included,
        // goes back there under its own name.
        _ if name_str.starts_with(CENTRAL_PLUGINS) => {
            let file = name_str.strip_prefix(CENTRAL_PLUGINS)?;
            let store = paths.plugins_store.as_ref()?;
            if file == crate::managed_plugins::CONTAINMENT_FILE
                || file == crate::sources::SOURCES_FILE
            {
                return Some(store.dir().join(file));
            }
            if !toml_name_ok(file) {
                return None;
            }
            // A plugin that keeps its settings in its own folder here gets
            // them back there. Any other file goes to the shared folder, as
            // it always did: a start then moves an installed plugin's into
            // its own folder (`plugin_layout`).
            match file.strip_suffix(".toml") {
                Some(id) if id != "managed" && store.in_own_folder(id) => Some(store.path_for(id)),
                _ => Some(store.dir().join(file)),
            }
        }
        // What an installed plugin kept in its data folder goes back into
        // it. Every name is checked: nothing leaves that folder, and nothing
        // lands on its settings, its logs or its temporary files.
        _ if name_str.starts_with(PLUGIN_DATA) => {
            let rest = name_str.strip_prefix(PLUGIN_DATA)?;
            let (id, rel) = rest.split_once('/')?;
            let store = paths.plugins_store.as_ref()?;
            let dir = store.own_path_for(id)?.parent()?.parent()?.to_path_buf();
            let mut at = PathBuf::new();
            let ok = beside_id_ok(id)
                && rel.split('/').all(|part| {
                    let ok = data_entry_ok(id, &[], &at, part);
                    at.push(part);
                    ok
                });
            ok.then(|| rel.split('/').fold(dir, |p, part| p.join(part)))
        }
        // What a plugin with no folder of its own kept beside its settings
        // goes back beside them, wherever they are on this host: its own
        // folder if it has one here, the folder of the config homecore.toml
        // names for it, else the shared folder.
        _ if name_str.starts_with(PLUGIN_BESIDE) => {
            let rest = name_str.strip_prefix(PLUGIN_BESIDE)?;
            let (id, rel) = rest.split_once('/')?;
            let store = paths.plugins_store.as_ref()?;
            let top = rel.split('/').next()?;
            if !beside_id_ok(id) || !beside_name_ok(top) || !rel.split('/').all(data_name_ok) {
                return None;
            }
            let dir = if store.in_own_folder(id) {
                store.path_for(id).parent()?.to_path_buf()
            } else if store.shared_path_for(id).is_file() {
                store.dir().to_path_buf()
            } else {
                paths
                    .plugin_configs
                    .iter()
                    .find(|p| p.id == id)
                    .and_then(|p| p.path.parent())
                    .unwrap_or(store.dir())
                    .to_path_buf()
            };
            Some(rel.split('/').fold(dir, |p, part| p.join(part)))
        }
        _ if name_str.starts_with(PROFILES) => {
            let file = name_str.strip_prefix(PROFILES)?;
            let dir = paths.profiles_dir.as_ref()?;
            toml_name_ok(file).then(|| dir.join(file))
        }
        // Archive shape: "plugins/<plugin_id>/config.toml". The destination
        // comes from the running host's plugin table (ids match across hosts,
        // paths don't), else the central folder. Only `plugin.*` ids go to the
        // central folder, so an entry of this shape can't land on its
        // managed.toml.
        _ if name_str.starts_with("plugins/") => {
            let id = name_str
                .strip_prefix("plugins/")
                .and_then(|s| s.strip_suffix("/config.toml"))
                .unwrap_or("");
            paths
                .plugin_configs
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.path.clone())
                .or_else(|| {
                    let store = paths.plugins_store.as_ref()?;
                    (id.starts_with("plugin.") && !id.contains('/')).then(|| store.path_for(id))
                })
        }
        _ => None,
    }
}

/// Read an archive and say what it would do, changing nothing. Refuses one
/// that isn't a homeCore backup.
pub fn plan_restore(paths: &BackupPaths, zip_bytes: &[u8]) -> anyhow::Result<RestorePlan> {
    plan_restore_from(paths, Cursor::new(zip_bytes))
}

/// [`plan_restore`], reading the archive from anywhere it can seek.
fn plan_restore_from<R: Read + Seek>(
    paths: &BackupPaths,
    reader: R,
) -> anyhow::Result<RestorePlan> {
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|e| anyhow::anyhow!("invalid ZIP archive: {e}"))?;
    let mut plan = RestorePlan {
        restored: Vec::new(),
        skipped: Vec::new(),
        taken_at: None,
    };
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let Some(name) = file.enclosed_name().map(|p| p.to_path_buf()) else {
            plan.skipped.push(format!("unsafe path at index {i}"));
            continue;
        };
        let name_str = name.display().to_string();
        if name_str == "state.redb" {
            check_state_db(paths, &mut file)?;
            // Backups from before entries were stamped say 1980: unknown.
            plan.taken_at = file
                .last_modified()
                .filter(|t| t.year() > 1980)
                .and_then(|t| {
                    chrono::NaiveDate::from_ymd_opt(
                        t.year().into(),
                        t.month().into(),
                        t.day().into(),
                    )?
                    .and_hms_opt(
                        t.hour().into(),
                        t.minute().into(),
                        t.second().into(),
                    )
                })
                .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        }
        match destination(paths, &name) {
            Some(_) => plan.restored.push(name_str),
            None => plan.skipped.push(name_str),
        }
    }
    if !plan.restored.iter().any(|n| n == "state.redb") {
        anyhow::bail!("this isn't a homeCore backup: it has no state.redb");
    }
    Ok(plan)
}

/// Stage an uploaded archive: moved into place when the kept-backups folder
/// is on the state database's filesystem, else copied ([`stage_file`]). The
/// upload's own file is removed either way, when it is dropped.
fn stage_upload(paths: &BackupPaths, upload: &Path) -> anyhow::Result<()> {
    let dest = paths.pending();
    match std::fs::rename(upload, &dest) {
        Ok(()) => {
            info!(
                path = %dest.display(),
                "Staged an uploaded restore archive at {}; homeCore puts it in place when it \
                 next starts",
                dest.display()
            );
            Ok(())
        }
        Err(_) => stage_file(paths, upload),
    }
}

/// [`stage`] a kept backup, copied file to file.
fn stage_file(paths: &BackupPaths, src: &Path) -> anyhow::Result<()> {
    let dest = paths.pending();
    let tmp = dest.with_extension("zip.tmp");
    let copied = std::fs::copy(src, &tmp)
        .map_err(|e| anyhow::anyhow!("failed to stage {}: {e}", tmp.display()))
        .and_then(|_| {
            std::fs::rename(&tmp, &dest)
                .map_err(|e| anyhow::anyhow!("failed to stage {}: {e}", dest.display()))
        });
    if copied.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    copied?;
    info!(
        path = %dest.display(),
        from = %src.display(),
        "Staged restore {} at {}; homeCore puts it in place when it next starts",
        src.display(),
        dest.display()
    );
    Ok(())
}

/// At start, before anything is opened: put a staged restore in place.
/// Returns what it did, or `None` when nothing was staged. The staged archive
/// is kept as `restore-applied.zip`, so it isn't applied twice — or, when it
/// could not be applied, as `restore-failed.zip`: not tried again either (a
/// start must never loop on a bad archive), but not named as if it had worked.
pub fn apply_pending(paths: &BackupPaths) -> Option<anyhow::Result<serde_json::Value>> {
    apply_pending_at(paths, &paths.pending())
}

/// The `homecore.toml` a staged restore carries, if one is staged and has
/// one: the paths in it are where this start will look for the databases and
/// rules once it is restored, so they are where the restore must put them
/// ([`apply_pending_at`]).
pub fn pending_config(paths: &BackupPaths) -> Option<String> {
    let file = std::fs::File::open(paths.pending()).ok()?;
    // An archive that can't be read is said by `apply_pending`, which fails on it.
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).ok()?;
    let mut text = String::new();
    archive
        .by_name("config/homecore.toml")
        .ok()?
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// [`apply_pending`], with the staged archive's own place given: `pending` is
/// where it was staged (beside the state database of the config in use when
/// it was uploaded), `paths` where its files go.
///
/// The two were one. A backup whose `homecore.toml` names other places for
/// the databases or the rules (one from another machine, or from before they
/// were moved) was put where the old config said; the start then went on
/// with the restored config, opened whatever was at its paths, an old or
/// empty database, and called the restore applied.
pub fn apply_pending_at(
    paths: &BackupPaths,
    pending: &Path,
) -> Option<anyhow::Result<serde_json::Value>> {
    let pending = pending.to_path_buf();
    let journal = journal_place(paths);
    // A restore that an earlier start left unfinished comes first: its files
    // are put back (or its leftovers removed) before anything else is read.
    // Its journal is beside homecore.toml; one beside the staged archive was
    // written by a homeCore from before the journal moved, and is honored too.
    let mut places = vec![journal.clone()];
    let old_place = pending.with_file_name(JOURNAL);
    if old_place != journal {
        places.push(old_place);
    }
    for place in &places {
        let mut staged_at = None;
        let found = recover(place, &mut staged_at);
        // The archive that restore came from: where its journal says. The
        // config now in use may be the restored one, or the one just put
        // back, and either may name another folder than the one it was
        // staged in. A journal from before it said so was beside the archive.
        let archive = staged_at.unwrap_or_else(|| pending.clone());
        match found {
            Recovered::Nothing => {}
            Recovered::Finished(done) => {
                // The archive is still staged only when homeCore stopped
                // between putting the last file in place and setting the
                // archive aside.
                match archive.try_exists() {
                    Ok(false) => {}
                    _ => {
                        set_staged_aside(&archive, true);
                        return Some(Ok(done));
                    }
                }
            }
            Recovered::Undone(why) => {
                // Not tried again by itself: whatever stopped homeCore in the
                // middle of it may do so at every start.
                if !matches!(archive.try_exists(), Ok(false)) {
                    set_staged_aside(&archive, false);
                }
                return Some(Err(why));
            }
        }
    }
    let file = match std::fs::File::open(&pending) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(anyhow::anyhow!("reading {}: {e}", pending.display()))),
    };
    // Read from the file, not into memory: with the history it can be gigabytes.
    let mut reader = std::io::BufReader::new(file);
    let result = plan_restore_from(paths, &mut reader).and_then(|_| {
        reader.seek(std::io::SeekFrom::Start(0))?;
        extract_restore_from(paths, &mut reader, &journal, Some(&pending))
    });
    drop(reader);
    // Applied or not, it mustn't be tried again on every start.
    set_staged_aside(&pending, result.is_ok());
    Some(result)
}

/// Rename the staged archive to `restore-applied.zip` or `restore-failed.zip`
/// once it has been used, so no later start applies it again.
fn set_staged_aside(pending: &Path, applied: bool) {
    let aside = pending.with_file_name(if applied { APPLIED } else { FAILED });
    if let Err(e) = std::fs::rename(pending, &aside) {
        if e.kind() == std::io::ErrorKind::NotFound {
            return;
        }
        warn!(
            error = %e,
            "Could not rename the staged restore {} to {} after using it ({e}); removing it \
             instead so it is not applied again at the next start",
            pending.display(),
            aside.display()
        );
        if let Err(e) = std::fs::remove_file(pending) {
            // Logging may not be up this early in a start: say it there too.
            let msg = format!(
                "Could not remove the staged restore {} either ({e}); homeCore will try to apply \
                 it again at its next start. Remove it by hand",
                pending.display()
            );
            eprintln!("Warning: {msg}");
            warn!(error = %e, "{msg}");
        }
    }
}

#[cfg(test)]
fn extract_restore(paths: &BackupPaths, zip_bytes: &[u8]) -> anyhow::Result<serde_json::Value> {
    extract_restore_from(paths, Cursor::new(zip_bytes), &journal_place(paths), None)
}

/// One archive entry written out beside its place, waiting to be moved in.
struct StagedEntry {
    name: String,
    tmp: PathBuf,
    dest: PathBuf,
    /// Where the file now at `dest` waits while this restore is not final.
    aside: PathBuf,
}

/// Remove the temporaries of a restore that is not going ahead.
fn remove_staged(entries: &[StagedEntry]) {
    for entry in entries {
        match std::fs::remove_file(&entry.tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let msg = format!(
                    "Could not remove {}, a temporary file of a restore that failed ({e}); \
                     remove it by hand to free the space",
                    entry.tmp.display()
                );
                // Logging may not be up this early in a start: say it there too.
                eprintln!("Warning: {msg}");
                warn!(path = %entry.tmp.display(), error = %e, "{msg}");
            }
        }
    }
}

/// Write one archive entry to a temporary beside `dest`, streamed and synced.
fn write_staged<R: Read>(file: &mut R, name: &str, tmp: &Path, dest: &Path) -> anyhow::Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", parent.display()))?;
    }
    let failed = |e: std::io::Error| anyhow::anyhow!("failed to write {}: {e}", tmp.display());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    let existing = std::fs::metadata(dest).ok();
    // Config files carry secrets (a plugin's broker password, a cloud
    // account's, the device logins): a new one is the owner's only, as it is
    // when homeCore writes it. A restore used to create them readable by all.
    #[cfg(unix)]
    if existing.is_none()
        && (name.starts_with("config/")
            || name.starts_with("plugins/")
            || name.starts_with(PLUGIN_DATA)
            || name.starts_with(PLUGIN_BESIDE))
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut out = opts.open(tmp).map_err(failed)?;
    // One that exists keeps the permissions it was given.
    if let Some(meta) = existing {
        out.set_permissions(meta.permissions()).map_err(failed)?;
    }
    std::io::copy(file, &mut out).map_err(failed)?;
    out.sync_all().map_err(failed)?;
    Ok(())
}

/// One move of a restore's second half: the file at `dest` is kept as
/// `aside`, then `tmp` takes its place.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MoveStep {
    /// The archive entry, or the file's own name for one only set aside.
    name: String,
    /// The restored file waiting beside its place. `None` for a file that is
    /// only set aside: the WAL of the history being replaced.
    tmp: Option<PathBuf>,
    dest: PathBuf,
    aside: PathBuf,
    /// Whether anything was at `dest` before the restore moved a file. When
    /// nothing was, undoing the step removes what was put there.
    had_live: bool,
}

/// What a restore is about to move, written beside `homecore.toml` before
/// the first file is moved and removed after the last: a start that finds it
/// knows an earlier one stopped in between, and what to put back.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RestoreJournal {
    /// The staged archive this restore reads, so the start that finishes or
    /// undoes it can set that archive aside whatever folder the config then
    /// in use names. Absent in a journal from before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staged: Option<PathBuf>,
    /// Set once every file is in place: from then on what is left to do is
    /// remove the files set aside, never put them back.
    committed: bool,
    steps: Vec<MoveStep>,
    restored: Vec<String>,
    skipped: Vec<String>,
}

/// Whether anything is at `path`, a failure to look being an error.
fn there(path: &Path) -> anyhow::Result<bool> {
    path.try_exists()
        .map_err(|e| anyhow::anyhow!("could not look for {}: {e}", path.display()))
}

/// Remove `path`; one that is already gone is as good.
fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Write the journal whole, and to the disk: through a temporary, synced,
/// renamed in, with the folder synced, so no start ever reads half of one.
fn write_journal(path: &Path, journal: &RestoreJournal) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let written = (|| -> anyhow::Result<()> {
        // The config folder may not be there yet on a house with no config.
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = std::fs::File::create(&tmp)?;
        out.write_all(&serde_json::to_vec_pretty(journal)?)?;
        out.sync_all()?;
        std::fs::rename(&tmp, path)?;
        #[cfg(unix)]
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    })();
    written.map_err(|e| {
        if let Err(gone) = remove_if_there(&tmp) {
            warn!(
                path = %tmp.display(),
                error = %gone,
                "Could not remove {}, a temporary file of a restore ({gone}); it is small and \
                 is written over by the next restore",
                tmp.display()
            );
        }
        anyhow::anyhow!(
            "could not write {}, the record of what this restore moves: {e:#}",
            path.display()
        )
    })
}

/// What a test does before a step of moving a restore in.
#[cfg(test)]
type StepHook = Box<dyn Fn(&MoveStep) -> anyhow::Result<()>>;

#[cfg(test)]
thread_local! {
    /// Called before each step of moving a restore in: a test makes one fail,
    /// or stops there as a power cut would.
    static BEFORE_STEP: std::cell::RefCell<Option<StepHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Do one step: keep the live file as `aside`, put the restored one in.
fn take_step(step: &MoveStep) -> anyhow::Result<()> {
    #[cfg(test)]
    BEFORE_STEP.with(|hook| match hook.borrow().as_ref() {
        Some(hook) => hook(step),
        None => Ok(()),
    })?;
    if step.had_live {
        // A second name for the live file where the filesystem has them, so
        // the restored one replaces it in a single move and there is never a
        // moment without, say, a homecore.toml. Else it is moved.
        // A file that is only set aside (no restored one follows) is moved.
        let linked = step.tmp.is_some() && std::fs::hard_link(&step.dest, &step.aside).is_ok();
        let kept = if linked {
            Ok(())
        } else {
            std::fs::rename(&step.dest, &step.aside)
        };
        kept.map_err(|e| {
            anyhow::anyhow!(
                "failed to set {} aside as {} before replacing it: {e}",
                step.dest.display(),
                step.aside.display()
            )
        })?;
    }
    if let Some(tmp) = &step.tmp {
        std::fs::rename(tmp, &step.dest).map_err(|e| {
            anyhow::anyhow!(
                "failed to move {} into place at {}: {e}",
                step.name,
                step.dest.display()
            )
        })?;
    }
    Ok(())
}

/// Undo every step, last first, whether or not it was taken: put back what
/// was set aside, remove what was put where nothing had been, remove the
/// restored files still waiting. Safe to run again after stopping partway.
/// Returns what could not be undone, one sentence a file.
fn roll_back(steps: &[MoveStep]) -> Vec<String> {
    let mut failed = Vec::new();
    for step in steps.iter().rev() {
        let undone = (|| -> anyhow::Result<()> {
            if there(&step.aside)? {
                std::fs::rename(&step.aside, &step.dest).map_err(|e| {
                    anyhow::anyhow!(
                        "{} is not the file from before the restore: that one could not be \
                         moved back from {} ({e}); move it back by hand",
                        step.dest.display(),
                        step.aside.display()
                    )
                })?;
                // Moving one name of a file onto its other name does nothing
                // and leaves both: the step had not replaced the file yet.
                remove_if_there(&step.aside).map_err(|e| {
                    anyhow::anyhow!(
                        "{}, a second name of {} made by the restore, could not be removed \
                         ({e}); remove it by hand",
                        step.aside.display(),
                        step.dest.display()
                    )
                })?;
            } else if let (false, Some(tmp)) = (step.had_live, &step.tmp) {
                // Nothing was here before. The restored file is here if it is
                // no longer waiting beside.
                if !there(tmp)? {
                    remove_if_there(&step.dest).map_err(|e| {
                        anyhow::anyhow!(
                            "{} was put there by the restore and could not be removed ({e}); \
                             nothing was there before, so remove it by hand",
                            step.dest.display()
                        )
                    })?;
                }
            }
            Ok(())
        })();
        if let Err(e) = undone {
            failed.push(format!("{e:#}"));
            // The restored file still waiting stays too: which of the two
            // homeCore has is then plain from what is on disk.
            continue;
        }
        if let Some(tmp) = &step.tmp {
            if let Err(e) = remove_if_there(tmp) {
                failed.push(format!(
                    "{}, a temporary file of the restore, could not be removed ({e}); remove \
                     it by hand to free the space",
                    tmp.display()
                ));
            }
        }
    }
    failed
}

/// Remove the files a finished restore set aside, and its journal. A file
/// that cannot be removed does not make the restore fail: it is said.
fn clean_up(journal_path: &Path, journal: &RestoreJournal) {
    let mut left: Vec<(PathBuf, std::io::Error)> = Vec::new();
    for step in &journal.steps {
        if let Err(e) = remove_if_there(&step.aside) {
            left.push((step.aside.clone(), e));
        }
    }
    if let Err(e) = remove_if_there(journal_path) {
        left.push((journal_path.to_path_buf(), e));
    }
    for (path, e) in left {
        let msg = format!(
            "The restore is in place, but {} could not be removed afterwards ({e}). It is a \
             file from before the restore, or the restore's own record, and is not used; \
             remove it by hand to free the space",
            path.display()
        );
        // Logging may not be up this early in a start: say it there too.
        eprintln!("Warning: {msg}");
        warn!(path = %path.display(), error = %e, "{msg}");
    }
}

/// What a start found of an earlier, unfinished restore.
enum Recovered {
    /// No journal: no restore was stopped while moving files.
    Nothing,
    /// Every file was already in place; the files set aside are removed.
    Finished(serde_json::Value),
    /// It stopped partway and was undone, or could not be: the error says
    /// which, file by file.
    Undone(anyhow::Error),
}

/// Finish what a restore left when homeCore stopped while it moved files in.
///
/// A restore that was cut short there (power, a kill, a crash) used to leave
/// the house part old and part restored with nothing to say so: the next
/// start opened whatever it found. Now the journal written before the first
/// move says which files were being replaced, and this puts every one back.
///
/// Every path it works on is the one the journal recorded, never one worked
/// out from the config in use: that config may be the one being undone.
/// `staged_at` is set to the staged archive the journal names, if it names one.
fn recover(journal_path: &Path, staged_at: &mut Option<PathBuf>) -> Recovered {
    let text = match std::fs::read_to_string(journal_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Recovered::Nothing,
        Err(e) => {
            return Recovered::Undone(anyhow::anyhow!(
                "a restore was stopped while it moved files into place, and its record {} \
                 cannot be read ({e}), so homeCore cannot put the files back and tries again \
                 at its next start. Until then the house may be part old and part restored",
                journal_path.display()
            ))
        }
    };
    let journal: RestoreJournal = match serde_json::from_str(&text) {
        Ok(journal) => journal,
        Err(e) => {
            // Kept under another name, so a start does not stop on it forever.
            let kept = journal_path.with_extension("json.unreadable");
            let kept_as = match std::fs::rename(journal_path, &kept) {
                Ok(()) => format!("It is kept as {}", kept.display()),
                Err(e) => format!(
                    "It could not be renamed to {} either ({e}), so this is said again at \
                     every start until it is removed",
                    kept.display()
                ),
            };
            return Recovered::Undone(anyhow::anyhow!(
                "a restore was stopped while it moved files into place, and its record {} \
                 does not parse ({e}), so homeCore cannot put the files back. {kept_as}. The \
                 house may be part old and part restored: files named `.<name>.restore-<n>.old` \
                 beside the databases, config and rules are the ones from before the restore",
                journal_path.display()
            ));
        }
    };
    staged_at.clone_from(&journal.staged);
    if journal.committed {
        clean_up(journal_path, &journal);
        info!(
            journal = %journal_path.display(),
            "A restore had put every file in place when homeCore stopped; removed the files \
             it had set aside and its record {}",
            journal_path.display()
        );
        return Recovered::Finished(json!({
            "restored": journal.restored,
            "skipped": journal.skipped,
        }));
    }
    let failed = roll_back(&journal.steps);
    if failed.is_empty() {
        if let Err(e) = remove_if_there(journal_path) {
            return Recovered::Undone(anyhow::anyhow!(
                "homeCore stopped while a restore was being put in place. It has been undone: \
                 every file is as it was before the restore. Its record {} could not be \
                 removed ({e}), so this is checked and said again at the next start; remove \
                 it by hand, then restore the backup again",
                journal_path.display()
            ));
        }
        return Recovered::Undone(anyhow::anyhow!(
            "homeCore stopped while a restore was being put in place. It has been undone: \
             every file is as it was before the restore. Restore the backup again"
        ));
    }
    Recovered::Undone(anyhow::anyhow!(
        "homeCore stopped while a restore was being put in place, and undoing it did not \
         finish: {}. The house is part old and part restored until that is put right; \
         homeCore tries to undo the rest again at its next start",
        failed.join("; ")
    ))
}

/// Copy a backup's files to their places on this host, each streamed.
///
/// All or nothing: every entry is first written to a temporary beside its
/// place; only when all of them are on disk is each moved in, the file it
/// replaces kept beside it until the last one is in. It used to write each
/// file straight over the live one, in archive order, so a failure midway (a
/// full disk, a folder that can't be written) left the new state database
/// beside the old rules and config, with the history cut short. Later, a
/// move that failed midway was only reported, the files already moved in
/// staying: now every one of them is put back, and what cannot be is named.
///
/// `journal_path` is where the list of moves is kept while they are made, for
/// a start after a stop in the middle ([`recover`]); `staged_at` is the staged
/// archive being read, written in that list so that start can set it aside.
fn extract_restore_from<R: Read + Seek>(
    paths: &BackupPaths,
    reader: R,
    journal_path: &Path,
    staged_at: Option<&Path>,
) -> anyhow::Result<serde_json::Value> {
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|e| anyhow::anyhow!("invalid ZIP archive: {e}"))?;

    let mut staged: Vec<StagedEntry> = Vec::new();
    let mut skipped = Vec::new();

    // ── Write everything beside its place ──────────────────────────────────
    let written = (|| -> anyhow::Result<()> {
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let Some(name) = file.enclosed_name().map(|p| p.to_path_buf()) else {
                skipped.push(format!("unsafe path at index {i}"));
                continue;
            };
            let name_str = name.display().to_string();
            let Some(dest) = destination(paths, &name) else {
                skipped.push(name_str);
                continue;
            };
            let Some(file_name) = dest.file_name() else {
                anyhow::bail!("{} is not a file's path", dest.display());
            };
            // Numbered, so two entries bound for one place don't share one.
            let beside = |ending: &str| {
                let mut hidden = std::ffi::OsString::from(".");
                hidden.push(file_name);
                hidden.push(format!(".restore-{i}.{ending}"));
                dest.with_file_name(hidden)
            };
            let (tmp, aside) = (beside("tmp"), beside("old"));
            // Listed before it is written, so a half-written one is removed.
            staged.push(StagedEntry {
                name: name_str,
                tmp,
                dest,
                aside,
            });
            let entry = &staged[staged.len() - 1];
            write_staged(&mut file, &entry.name, &entry.tmp, &entry.dest)?;
        }
        Ok(())
    })();
    let untouched = |e: anyhow::Error| {
        anyhow::anyhow!(
            "{e:#}. The restore was stopped before anything was put in place: every file is as \
             it was"
        )
    };
    if let Err(e) = written {
        remove_staged(&staged);
        return Err(untouched(e));
    }

    // ── List the moves, and write the list down ────────────────────────────
    let listed = (|| -> anyhow::Result<Vec<MoveStep>> {
        let mut steps = Vec::new();
        for entry in &staged {
            if entry.name == "history.db" {
                // A WAL left by the database being replaced belongs to it, not
                // to this one: SQLite would replay it over the restored file.
                // Set aside first, so there is never a new database beside an
                // old WAL, and kept, so undoing the restore brings it back.
                for suffix in ["-wal", "-shm"] {
                    let side = |of: &Path| {
                        let mut side = of.to_path_buf().into_os_string();
                        side.push(suffix);
                        PathBuf::from(side)
                    };
                    let dest = side(&entry.dest);
                    if there(&dest)? {
                        steps.push(MoveStep {
                            name: format!("history.db{suffix}"),
                            tmp: None,
                            dest,
                            aside: side(&entry.aside),
                            had_live: true,
                        });
                    }
                }
            }
            steps.push(MoveStep {
                name: entry.name.clone(),
                tmp: Some(entry.tmp.clone()),
                dest: entry.dest.clone(),
                aside: entry.aside.clone(),
                had_live: there(&entry.dest)?,
            });
        }
        // homecore.toml goes last. It says where the databases are, and so
        // where a start looks for the staged archive: with it still the old
        // one, a start after a stop in the middle finds the archive where it
        // was staged. (The journal no longer depends on it: it is beside
        // homecore.toml and names the archive itself.)
        steps.sort_by_key(|s| s.name == "config/homecore.toml");
        for step in &steps {
            // Left by a restore long ago; in the way of this one's own.
            remove_if_there(&step.aside).map_err(|e| {
                anyhow::anyhow!(
                    "failed to remove {}, left by an earlier restore: {e}",
                    step.aside.display()
                )
            })?;
        }
        Ok(steps)
    })();
    let mut journal = match listed {
        Ok(steps) => RestoreJournal {
            staged: staged_at.map(Path::to_path_buf),
            committed: false,
            steps,
            restored: staged.iter().map(|s| s.name.clone()).collect(),
            skipped,
        },
        Err(e) => {
            remove_staged(&staged);
            return Err(untouched(e));
        }
    };
    if let Err(e) = write_journal(journal_path, &journal) {
        remove_staged(&staged);
        return Err(untouched(e));
    }

    // ── Move everything in, then say so in the journal ─────────────────────
    let moved = journal.steps.iter().try_for_each(take_step).and_then(|()| {
        journal.committed = true;
        write_journal(journal_path, &journal)
    });
    if let Err(e) = moved {
        let failed = roll_back(&journal.steps);
        if !failed.is_empty() {
            // The journal stays: the next start tries the rest again.
            return Err(anyhow::anyhow!(
                "{e:#}. The restore was undone, except: {}. The house is part old and part \
                 restored until that is put right; homeCore tries to undo the rest again at \
                 its next start",
                failed.join("; ")
            ));
        }
        return Err(match remove_if_there(journal_path) {
            Ok(()) => anyhow::anyhow!(
                "{e:#}. The restore was undone: every file is as it was. Fix the cause and \
                 restore the backup again"
            ),
            Err(gone) => anyhow::anyhow!(
                "{e:#}. The restore was undone: every file is as it was. Its record {} could \
                 not be removed ({gone}), so the next start checks the files again; fix the \
                 cause and restore the backup again",
                journal_path.display()
            ),
        });
    }
    for step in journal.steps.iter().filter(|s| s.tmp.is_some()) {
        info!(
            file = %step.name,
            dest = %step.dest.display(),
            "Restored {} from the staged backup to {}",
            step.name,
            step.dest.display()
        );
    }
    clean_up(journal_path, &journal);
    // A plugin whose folder this restore filled has a logs folder too: no
    // backup carries one, and a contained plugin cannot make it.
    if let Some(dir) = paths.plugins_store.as_ref().and_then(|s| s.plugins_dir()) {
        let mut ids: Vec<&str> = journal
            .restored
            .iter()
            .filter_map(|name| {
                let id = match name.strip_prefix(PLUGIN_DATA) {
                    Some(rest) => rest.split_once('/')?.0,
                    None => name.strip_prefix(CENTRAL_PLUGINS)?.strip_suffix(".toml")?,
                };
                dir.join(id)
                    .join(crate::plugin_config_store::DATA_DIR_NAME)
                    .is_dir()
                    .then_some(id)
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            crate::plugin_layout::ensure_logs_dir(
                Some(&crate::plugin_config_store::plugin_data_dir(dir, id)),
                id,
            );
        }
    }

    Ok(json!({
        "restored": journal.restored,
        "skipped": journal.skipped,
    }))
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Build a `BackupPaths` rooted at `dir`, with the per-file destinations
    /// already created under `dir`. `plugin_configs` is provided by the caller
    /// because each test wants different shapes.
    fn make_paths(dir: &Path, plugin_configs: Vec<PluginConfigEntry>) -> BackupPaths {
        let state_db = dir.join("state.redb");
        let history_db = dir.join("history.db");
        let config_path = dir.join("config/homecore.toml");
        let rules_dir = dir.join("rules");
        fs::create_dir_all(rules_dir.parent().unwrap()).unwrap();
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::create_dir_all(&rules_dir).unwrap();
        write_state_db(&state_db, "redb-bytes");
        fs::write(&history_db, b"sqlite-bytes").unwrap();
        fs::write(&config_path, b"# core config\n").unwrap();
        BackupPaths {
            state_db_path: state_db,
            state_db: None,
            history_db_path: history_db,
            with_history: true,
            config_path,
            config_dir: dir.join("config"),
            rules_dir,
            plugin_configs,
            plugins_store: None,
            profiles_dir: Some(dir.join("config/profiles")),
            calendars_dir: Some(dir.join("config/calendars")),
            kept: None,
        }
    }

    const MARK: redb::TableDefinition<&str, &str> = redb::TableDefinition::new("mark");

    /// A real state database at `path` (a restore opens the one it is given
    /// before putting it in place), holding `mark` to tell it by.
    fn write_state_db(path: &Path, mark: &str) {
        let _ = fs::remove_file(path);
        let db = redb::Database::create(path).unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(MARK).unwrap().insert("mark", mark).unwrap();
        w.commit().unwrap();
    }

    /// The mark of the state database at `path`; what a file that is no
    /// database holds instead, as text.
    fn state_mark(path: &Path) -> String {
        use redb::ReadableDatabase;
        let Ok(db) = redb::Database::open(path) else {
            return String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned();
        };
        let r = db.begin_read().unwrap();
        let t = r.open_table(MARK).unwrap();
        let mark = t.get("mark").unwrap().unwrap().value().to_string();
        mark
    }

    /// Every file under `dir`, by path relative to it, sorted.
    fn files_under(dir: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    out.push(p.strip_prefix(root).unwrap().display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    /// A restore wrote each file straight over the live one, in archive
    /// order: when one could not be written, the state database was already
    /// the backup's while the rules and config were still the house's, and
    /// the archive was renamed `restore-applied.zip` as if it had worked.
    /// Now nothing live changes unless every file was written, and the
    /// archive is set aside under a name that says it failed.
    #[test]
    fn a_restore_that_cannot_write_one_file_changes_none_and_says_it_failed() {
        let src = tempdir().unwrap();
        let src_paths = make_paths(src.path(), vec![]);
        fs::write(src.path().join("rules/porch.ron"), b"(name: \"porch\")").unwrap();
        fs::write(src.path().join("config/glue.toml"), b"# backup's glue\n").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        let dst = tempdir().unwrap();
        let mut paths = make_paths(dst.path(), vec![]);
        fs::write(&paths.state_db_path, b"live-redb").unwrap();
        fs::write(&paths.history_db_path, b"live-history").unwrap();
        fs::write(dst.path().join("config/glue.toml"), b"# live glue\n").unwrap();
        // The rules folder's parent is a file: nothing can be written there.
        fs::write(dst.path().join("blocked"), b"a file").unwrap();
        paths.rules_dir = dst.path().join("blocked/rules");
        let before = files_under(dst.path());

        let err = extract_restore(&paths, &bytes).unwrap_err().to_string();
        assert!(err.contains("every file is as it was"), "{err}");
        assert_eq!(fs::read(&paths.state_db_path).unwrap(), b"live-redb");
        assert_eq!(fs::read(&paths.history_db_path).unwrap(), b"live-history");
        assert_eq!(
            fs::read(dst.path().join("config/glue.toml")).unwrap(),
            b"# live glue\n"
        );
        assert_eq!(files_under(dst.path()), before, "no temporaries left");

        // Staged, it is tried once and set aside as failed, not as applied.
        fs::write(paths.pending(), &bytes).unwrap();
        assert!(apply_pending(&paths).expect("staged").is_err());
        assert!(!paths.pending().exists());
        assert!(dst.path().join(FAILED).exists());
        assert!(!dst.path().join(APPLIED).exists());
        assert_eq!(fs::read(&paths.state_db_path).unwrap(), b"live-redb");
        assert!(apply_pending(&paths).is_none(), "not tried again");
    }

    /// Files by their path, with what each holds.
    type Files = Vec<(String, Vec<u8>)>;

    /// A backup and a live house that differs from it in every file, with a
    /// rule the house does not have and a WAL beside the live history.
    /// Returns the archive, the house's paths and its files as they are.
    fn a_house_to_restore_over(dst: &Path) -> (Vec<u8>, BackupPaths, Files) {
        let src = tempdir().unwrap();
        let src_paths = make_paths(src.path(), vec![]);
        fs::write(src.path().join("rules/porch.ron"), b"(name: \"porch\")").unwrap();
        fs::write(src.path().join("config/glue.toml"), b"# backup's glue\n").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        let paths = make_paths(dst, vec![]);
        write_state_db(&paths.state_db_path, "live");
        fs::write(&paths.history_db_path, b"live-history").unwrap();
        fs::write(dst.join("history.db-wal"), b"live-wal").unwrap();
        fs::write(dst.join("config/glue.toml"), b"# live glue\n").unwrap();
        fs::write(dst.join("config/homecore.toml"), b"# live config\n").unwrap();
        let before = contents_under(dst);
        (bytes, paths, before)
    }

    /// Every file under `dir` with what it holds; the state database by its
    /// mark, since opening one to read it rewrites some of its bytes.
    fn contents_under(dir: &Path) -> Files {
        files_under(dir)
            .into_iter()
            .map(|f| {
                let bytes = if f == "state.redb" {
                    state_mark(&dir.join(&f)).into_bytes()
                } else {
                    fs::read(dir.join(&f)).unwrap()
                };
                (f, bytes)
            })
            .collect()
    }

    /// `before`, plus the staged archive under the name it has once used.
    fn with_archive(before: &Files, name: &str, bytes: &[u8]) -> Files {
        let mut all = before.clone();
        all.push((name.to_string(), bytes.to_vec()));
        all.sort();
        all
    }

    fn before_step(hook: Option<StepHook>) {
        BEFORE_STEP.with(|h| *h.borrow_mut() = hook);
    }

    /// Once every file was written beside its place they were renamed in one
    /// by one, and a rename that failed midway was only reported: the state
    /// database was the backup's, the rules still the house's. Now the files
    /// already moved in are taken out again and the ones they replaced put
    /// back, a file with nothing before it removed, the old WAL returned.
    #[test]
    fn a_move_that_fails_midway_puts_every_file_back() {
        let dst = tempdir().unwrap();
        let (bytes, paths, before) = a_house_to_restore_over(dst.path());
        fs::write(paths.pending(), &bytes).unwrap();

        // The state database and the history go in first; then this fails.
        before_step(Some(Box::new(|step| {
            if step.name == "rules/porch.ron" {
                anyhow::bail!("the disk went away");
            }
            Ok(())
        })));
        let err = apply_pending(&paths).expect("staged").unwrap_err();
        before_step(None);
        let err = format!("{err:#}");
        assert!(err.contains("the disk went away"), "{err}");
        assert!(err.contains("undone: every file is as it was"), "{err}");

        assert_eq!(state_mark(&paths.state_db_path), "live");
        assert_eq!(
            contents_under(dst.path()),
            with_archive(&before, FAILED, &bytes),
            "every file as it was, nothing of the restore left but its archive"
        );
        assert!(apply_pending(&paths).is_none(), "not tried again");
    }

    /// homeCore stopping (power, a kill) while a restore moved its files in
    /// left the house part restored, and the next start opened it as it was.
    /// Now the list of moves is on disk before the first one, and the next
    /// start puts every file back before it reads anything.
    #[test]
    fn a_restore_cut_short_by_a_stop_is_undone_at_the_next_start() {
        let dst = tempdir().unwrap();
        let (bytes, paths, before) = a_house_to_restore_over(dst.path());
        fs::write(paths.pending(), &bytes).unwrap();

        before_step(Some(Box::new(|step| {
            if step.name == "rules/porch.ron" {
                panic!("homeCore stops here");
            }
            Ok(())
        })));
        let stopped =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply_pending(&paths)));
        before_step(None);
        assert!(stopped.is_err(), "the restore was cut short");
        // Part restored, with the record of it and the archive still staged.
        assert_eq!(state_mark(&paths.state_db_path), "redb-bytes");
        assert!(journal_place(&paths).exists());
        assert!(paths.pending().exists());

        let err = apply_pending(&paths).expect("found").unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("homeCore stopped while a restore"), "{err}");
        assert!(err.contains("every file is as it was"), "{err}");
        assert_eq!(state_mark(&paths.state_db_path), "live");
        assert_eq!(
            contents_under(dst.path()),
            with_archive(&before, FAILED, &bytes),
            "every file as it was; the archive set aside, not applied again"
        );
        assert!(apply_pending(&paths).is_none(), "nothing left to do");
    }

    /// A file that cannot be put back is named, with why, and the record of
    /// the restore stays so the next start tries again: nothing is called
    /// undone that isn't.
    #[test]
    fn what_cannot_be_put_back_is_named_and_tried_again_at_the_next_start() {
        let dst = tempdir().unwrap();
        let (bytes, paths, before) = a_house_to_restore_over(dst.path());
        fs::write(paths.pending(), &bytes).unwrap();

        // When the move fails, something is in the way of putting the state
        // database back: a folder, with a file in it, where it goes.
        let state_db = paths.state_db_path.clone();
        before_step(Some(Box::new(move |step| {
            if step.name == "rules/porch.ron" {
                fs::remove_file(&state_db).unwrap();
                fs::create_dir(&state_db).unwrap();
                fs::write(state_db.join("in-the-way"), b"x").unwrap();
                anyhow::bail!("the disk went away");
            }
            Ok(())
        })));
        let err = apply_pending(&paths).expect("staged").unwrap_err();
        before_step(None);
        let err = format!("{err:#}");
        assert!(err.contains("The restore was undone, except"), "{err}");
        assert!(
            err.contains(&paths.state_db_path.display().to_string()),
            "{err}"
        );
        assert!(!err.contains("history.db"), "only what failed: {err}");
        assert!(journal_place(&paths).exists(), "kept for the next start");
        // The rest is back.
        assert_eq!(fs::read(&paths.history_db_path).unwrap(), b"live-history");
        assert_eq!(
            fs::read(dst.path().join("config/glue.toml")).unwrap(),
            b"# live glue\n"
        );

        // With the way cleared, the next start finishes it.
        fs::remove_dir_all(&paths.state_db_path).unwrap();
        let err = apply_pending(&paths).expect("found").unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("every file is as it was"), "{err}");
        assert_eq!(state_mark(&paths.state_db_path), "live");
        assert_eq!(
            contents_under(dst.path()),
            with_archive(&before, FAILED, &bytes)
        );
    }

    /// A stop after the last file went in, before the files set aside were
    /// removed, is a restore that worked: the next start removes them and
    /// says it was applied, and puts nothing back.
    ///
    /// The journal here is where a homeCore from before it moved beside
    /// homecore.toml wrote it, beside the staged archive, and does not name
    /// the archive: a restore that version left unfinished is still finished.
    #[test]
    fn a_restore_stopped_after_its_last_move_is_finished_not_undone() {
        let dst = tempdir().unwrap();
        let (bytes, paths, _) = a_house_to_restore_over(dst.path());
        fs::write(paths.pending(), &bytes).unwrap();
        let aside = dst.path().join(".history.db.restore-1.old");
        fs::write(&aside, b"the history from before").unwrap();
        let journal = RestoreJournal {
            staged: None,
            committed: true,
            steps: vec![MoveStep {
                name: "history.db".into(),
                tmp: Some(dst.path().join(".history.db.restore-1.tmp")),
                dest: paths.history_db_path.clone(),
                aside: aside.clone(),
                had_live: true,
            }],
            restored: vec!["history.db".into()],
            skipped: vec![],
        };
        write_journal(&dst.path().join(JOURNAL), &journal).unwrap();

        let done = apply_pending(&paths).expect("found").unwrap();
        assert_eq!(done["restored"], json!(["history.db"]));
        assert_eq!(fs::read(&paths.history_db_path).unwrap(), b"live-history");
        assert!(!aside.exists());
        assert!(!dst.path().join(JOURNAL).exists());
        assert!(dst.path().join(APPLIED).exists());
        assert!(apply_pending(&paths).is_none(), "applied only once");
    }

    /// A house whose restore is stopped once its own `homecore.toml` is in
    /// place: that config keeps the databases in `elsewhere/`. Returns the
    /// archive, the paths by the config in use before, the paths by the
    /// restored one, and the house's files as they were.
    fn a_restore_stopped_with_its_config_just_in(
        dst: &Path,
    ) -> (Vec<u8>, BackupPaths, BackupPaths, Files) {
        let (bytes, host, before) = a_house_to_restore_over(dst);
        fs::write(host.pending(), &bytes).unwrap();
        let mut by_backup = host.clone();
        by_backup.state_db_path = dst.join("elsewhere/state.redb");
        by_backup.history_db_path = dst.join("elsewhere/history.db");
        by_backup.rules_dir = dst.join("elsewhere/rules");

        // homeCore stops as it reaches the config, the last file to go in...
        before_step(Some(Box::new(|step| {
            if step.name == "config/homecore.toml" {
                panic!("homeCore stops here");
            }
            Ok(())
        })));
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            apply_pending_at(&by_backup, &host.pending())
        }));
        before_step(None);
        assert!(stopped.is_err(), "the restore was cut short");
        // ...or rather just after it: the config goes in, and nothing more.
        let journal: RestoreJournal =
            serde_json::from_slice(&fs::read(journal_place(&host)).unwrap()).unwrap();
        let config = journal.steps.last().unwrap();
        assert_eq!(config.name, "config/homecore.toml");
        take_step(config).unwrap();
        assert_ne!(fs::read(&host.config_path).unwrap(), b"# live config\n");
        assert!(!journal.committed);
        (bytes, host, by_backup, before)
    }

    /// A restore whose `homecore.toml` keeps the state database in another
    /// folder, stopped just after that config went in, was never finished or
    /// undone: its journal was beside the staged archive, in the old folder,
    /// and the next start (reading the restored config) looked for it in the
    /// new one. The files set aside, the journal and the staged archive
    /// stayed for good. Now the journal is beside `homecore.toml` and names
    /// the archive, so the next start undoes the restore whatever it reads.
    #[test]
    fn a_restore_stopped_after_its_config_moved_the_state_folder_is_still_undone() {
        let dst = tempdir().unwrap();
        let (bytes, host, by_backup, before) =
            a_restore_stopped_with_its_config_just_in(dst.path());

        // The next start reads the restored config: everything by its paths,
        // the staged archive included, and none is staged there.
        assert!(!by_backup.pending().exists());
        let err = apply_pending_at(&by_backup, &by_backup.pending())
            .expect("the unfinished restore is found")
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("every file is as it was"), "{err}");
        assert_eq!(state_mark(&host.state_db_path), "live");
        assert_eq!(
            contents_under(dst.path()),
            with_archive(&before, FAILED, &bytes),
            "every file as it was, the config too; the archive set aside where it was staged"
        );
        // The config is the old one again, and a start by it finds nothing.
        assert!(apply_pending(&host).is_none(), "not applied again");
    }

    /// The same stop, a moment later: the journal says every file is in. The
    /// next start, by the restored config, removes what was set aside in the
    /// old folders and the journal, and sets the archive aside as applied.
    #[test]
    fn a_finished_restore_that_moved_the_state_folder_is_cleaned_up_at_the_next_start() {
        let dst = tempdir().unwrap();
        let (_, host, by_backup, _) = a_restore_stopped_with_its_config_just_in(dst.path());
        let place = journal_place(&host);
        let mut journal: RestoreJournal =
            serde_json::from_slice(&fs::read(&place).unwrap()).unwrap();
        journal.committed = true;
        write_journal(&place, &journal).unwrap();

        let done = apply_pending_at(&by_backup, &by_backup.pending())
            .expect("the finished restore is found")
            .unwrap();
        assert!(done["restored"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "config/homecore.toml"));
        assert_eq!(state_mark(&by_backup.state_db_path), "redb-bytes");
        let left = files_under(dst.path());
        assert!(
            !left
                .iter()
                .any(|f| f.contains(".restore-") || f.ends_with(JOURNAL)),
            "nothing of the restore left behind: {left:?}"
        );
        assert!(!host.pending().exists());
        assert!(dst.path().join(APPLIED).exists());
        assert!(apply_pending_at(&by_backup, &by_backup.pending()).is_none());
    }

    /// A restore that goes through leaves none of its own files: no journal,
    /// nothing set aside, and no WAL of the history it replaced.
    #[test]
    fn a_restore_that_works_leaves_only_the_restored_files() {
        let dst = tempdir().unwrap();
        let (bytes, paths, before) = a_house_to_restore_over(dst.path());
        fs::write(paths.pending(), &bytes).unwrap();

        apply_pending(&paths).expect("staged").unwrap();
        assert_eq!(state_mark(&paths.state_db_path), "redb-bytes");
        assert_eq!(fs::read(&paths.history_db_path).unwrap(), b"sqlite-bytes");
        let mut expected: Vec<String> = before
            .iter()
            .map(|(f, _)| f.clone())
            .filter(|f| f != "history.db-wal")
            .chain([APPLIED.to_string(), "rules/porch.ron".to_string()])
            .collect();
        expected.sort();
        assert_eq!(files_under(dst.path()), expected);
    }

    /// A backup took its plugin configs from a list made when homeCore
    /// started, so it missed every plugin installed since and every plugin on
    /// a runtime, and it never held `managed.toml` (which plugins are
    /// installed), the automation groups or the profiles folder. A house
    /// restored from it had lost them.
    #[test]
    fn a_backup_carries_the_plugin_folder_as_it_is_now_the_groups_and_the_profiles() {
        let src = tempdir().unwrap();
        let mut src_paths = make_paths(src.path(), vec![]);
        let store = crate::PluginConfigStore::new(src.path().join("config/plugins"));
        src_paths.plugins_store = Some(store.clone());
        // Listed at start with a config of its own, moved to the central
        // folder since: carried once, from there.
        let legacy = write_plugin_config(src.path(), "plugin.hue", "# legacy hue\n");
        src_paths.plugin_configs = vec![
            legacy,
            write_plugin_config(src.path(), "plugin.yolink", "# legacy yolink\n"),
        ];
        // Everything below appears after the paths were built.
        store.write("plugin.hue", "# central hue\n").unwrap();
        store.write("plugin.zigbee", "# installed later\n").unwrap();
        fs::write(store.dir().join("managed.toml"), b"# managed\n").unwrap();
        fs::write(store.dir().join(".plugin.x.toml"), b"half written").unwrap();
        fs::write(src.path().join("rules/groups.json"), b"[]").unwrap();
        fs::create_dir_all(src.path().join("config/profiles")).unwrap();
        fs::write(src.path().join("config/profiles/tasmota.toml"), b"# p\n").unwrap();
        fs::write(src.path().join("config/profiles/logins.toml"), b"# l\n").unwrap();
        fs::write(src.path().join("config/profiles/notes.txt"), b"no").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        let dst = tempdir().unwrap();
        let mut paths = make_paths(dst.path(), vec![]);
        let dst_store = crate::PluginConfigStore::new(dst.path().join("config/plugins"));
        paths.plugins_store = Some(dst_store.clone());
        let plan = plan_restore(&paths, &bytes).unwrap();
        for name in [
            "config/plugins/plugin.hue.toml",
            "config/plugins/plugin.zigbee.toml",
            "config/plugins/managed.toml",
            "plugins/plugin.yolink/config.toml",
            "rules/groups.json",
            "config/profiles/tasmota.toml",
            "config/profiles/logins.toml",
        ] {
            assert!(
                plan.restored.contains(&name.to_string()),
                "{name}: {plan:?}"
            );
        }
        let all: Vec<&String> = plan.restored.iter().chain(&plan.skipped).collect();
        assert!(
            !all.iter().any(|n| n.contains("plugin.hue/")
                || n.contains(".plugin.x")
                || n.contains("notes.txt")),
            "{all:?}"
        );

        extract_restore(&paths, &bytes).unwrap();
        assert_eq!(dst_store.read("plugin.hue").unwrap(), "# central hue\n");
        assert_eq!(
            dst_store.read("plugin.zigbee").unwrap(),
            "# installed later\n"
        );
        assert_eq!(
            dst_store.read("plugin.yolink").unwrap(),
            "# legacy yolink\n"
        );
        assert_eq!(
            fs::read(dst_store.dir().join("managed.toml")).unwrap(),
            b"# managed\n"
        );
        assert_eq!(
            fs::read(dst.path().join("rules/groups.json")).unwrap(),
            b"[]"
        );
        assert_eq!(
            fs::read(dst.path().join("config/profiles/logins.toml")).unwrap(),
            b"# l\n"
        );
        assert!(
            !files_under(dst.path())
                .iter()
                .any(|f| f.contains(".restore-")),
            "no temporaries left"
        );

        // A name that would leave the folder, or isn't a TOML file, is skipped.
        for bad in [
            "config/plugins/a/b.toml",
            "config/plugins/x.sh",
            "config/profiles/.h.toml",
        ] {
            assert!(destination(&paths, Path::new(bad)).is_none(), "{bad}");
        }
    }

    /// A restore created plugin configs readable by everyone on the host;
    /// they hold the plugin's broker password and its cloud account's. A new
    /// one is the owner's only, and one that exists keeps what it was given.
    #[cfg(unix)]
    #[test]
    fn a_restored_config_is_the_owners_only_and_an_existing_one_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let src = tempdir().unwrap();
        let mut src_paths = make_paths(src.path(), vec![]);
        let store = crate::PluginConfigStore::new(src.path().join("config/plugins"));
        src_paths.plugins_store = Some(store.clone());
        store
            .write("plugin.hue", "[homecore]\npassword = \"s\"\n")
            .unwrap();
        fs::write(src.path().join("config/glue.toml"), b"# glue\n").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        let dst = tempdir().unwrap();
        let mut paths = make_paths(dst.path(), vec![]);
        let dst_store = crate::PluginConfigStore::new(dst.path().join("config/plugins"));
        paths.plugins_store = Some(dst_store.clone());
        let glue = dst.path().join("config/glue.toml");
        fs::write(&glue, b"# old\n").unwrap();
        fs::set_permissions(&glue, fs::Permissions::from_mode(0o640)).unwrap();
        extract_restore(&paths, &bytes).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dst_store.path_for("plugin.hue")), 0o600);
        assert_eq!(mode(&glue), 0o640);
        assert_eq!(fs::read(&glue).unwrap(), b"# glue\n");
    }

    /// The backup made once before plugins got folders of their own sorts after
    /// every dated name, so it was "the newest" for good. A day later each
    /// scheduled backup was due the moment the last was done, and the backups of
    /// the days before were pushed out by ones minutes old.
    #[test]
    fn a_backup_made_before_a_change_does_not_hold_up_the_schedule() {
        let tmp = tempdir().unwrap();
        let paths = make_paths(tmp.path(), Vec::new());
        let dir = tmp.path().join("backups");
        fs::create_dir_all(&dir).unwrap();
        let put = |name: &str, age_hours: u64| {
            let path = dir.join(name);
            fs::write(&path, b"old").unwrap();
            let at =
                std::time::SystemTime::now() - std::time::Duration::from_secs(age_hours * 3600);
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(at).unwrap();
        };
        let before = "homecore-backup-before-plugin-folders-20200104T000000Z.zip";
        put("homecore-backup-20200103T000000Z.zip", 72);
        put(before, 48);
        put("homecore-backup-20200105T000000Z.zip", 24);
        let kept = KeptBackups {
            dir: dir.clone(),
            every_hours: 24,
            keep: 3,
        };
        let (name, _) = make_kept(&paths, &kept).unwrap();

        let list = kept_list(&dir);
        let names: Vec<&str> = list.iter().map(|k| k.0.as_str()).collect();
        assert_eq!(
            names,
            [&name, "homecore-backup-20200105T000000Z.zip", before],
            "newest first by when each was made, and the oldest gone"
        );
        let every = chrono::Duration::hours(24);
        let wait = until_next(&list, every, Utc::now());
        assert!(wait > std::time::Duration::from_secs(23 * 3600), "{wait:?}");
    }

    /// A backup made while the clock was years ahead held off every later one
    /// until then; and one made while it was behind was the oldest, and was
    /// removed the moment it was made.
    #[test]
    fn a_wrong_clock_neither_stops_the_schedule_nor_costs_the_new_backup() {
        let now = Utc::now();
        let every = chrono::Duration::hours(24);
        let hour = chrono::Duration::hours(1);
        let kept = |ats: &[chrono::DateTime<Utc>]| -> Vec<_> {
            ats.iter().map(|at| (String::new(), 0, *at)).collect()
        };
        let far = now + chrono::Duration::days(3650);
        let wait = until_next(&kept(&[far, now - hour]), every, now);
        assert_eq!(wait, std::time::Duration::from_secs(23 * 3600));
        assert!(until_next(&kept(&[far]), every, now).is_zero());

        let tmp = tempdir().unwrap();
        let paths = make_paths(tmp.path(), Vec::new());
        let dir = tmp.path().join("backups");
        fs::create_dir_all(&dir).unwrap();
        for day in ["99990101T000000Z", "99990102T000000Z"] {
            fs::write(dir.join(format!("homecore-backup-{day}.zip")), b"old").unwrap();
        }
        let kept = KeptBackups {
            dir: dir.clone(),
            every_hours: 24,
            keep: 2,
        };
        let (name, _) = make_kept(&paths, &kept).unwrap();
        assert!(dir.join(name).exists());
        assert_eq!(kept_list(&dir).len(), 2);
    }

    /// Every backup snapshotted the history to the same file. Two at once
    /// removed each other's: one archive got a half-written history or fell
    /// back to the raw file. Each has its own now, gone when the backup is,
    /// and one left by a homeCore that was killed mid-backup is cleared.
    #[test]
    fn each_backup_snapshots_the_history_to_a_file_of_its_own_and_leaves_none() {
        let dir = tempdir().unwrap();
        let paths = make_paths(dir.path(), Vec::new());
        fs::remove_file(&paths.history_db_path).unwrap();
        let history =
            hc_state::history::HistoryStore::open(paths.history_db_path.to_str().unwrap()).unwrap();
        history.append("lamp", "on", &json!(true)).unwrap();

        let (a, b) = (
            SnapshotFile::beside(&paths.history_db_path),
            SnapshotFile::beside(&paths.history_db_path),
        );
        assert_ne!(a.0, b.0);
        fs::write(&a.0, b"another backup's, still being copied").unwrap();
        // Left by a process that is gone (no process has id 0).
        let stale = dir.path().join("history.db.backup-snapshot-0-7");
        fs::write(&stale, b"left behind").unwrap();

        let zip_bytes = build_zip(&paths).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(&zip_bytes)).unwrap();
        let mut db = Vec::new();
        archive
            .by_name("history.db")
            .unwrap()
            .read_to_end(&mut db)
            .unwrap();
        assert!(db.starts_with(b"SQLite format 3"), "a real database");
        assert!(a.0.exists(), "a running backup's snapshot is left alone");
        assert!(!stale.exists(), "a dead process's snapshot is cleared");
        drop((a, b));
        drop(history);
        let left: Vec<String> = files_under(dir.path())
            .into_iter()
            .filter(|f| f.contains("backup-snapshot"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn kept_backups_are_pruned_to_keep_and_only_ours_are_served() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_paths(tmp.path(), Vec::new());
        let dir = tmp.path().join("backups");
        fs::create_dir_all(&dir).unwrap();
        for n in ["20200101T000000Z", "20200102T000000Z", "20200103T000000Z"] {
            fs::write(dir.join(format!("homecore-backup-{n}.zip")), b"old").unwrap();
        }
        fs::write(dir.join("notes.txt"), b"mine").unwrap();
        let kept = KeptBackups {
            dir: dir.clone(),
            every_hours: 24,
            keep: 2,
        };
        let (name, _) = make_kept(&paths, &kept).unwrap();
        let left: Vec<String> = kept_list(&dir).into_iter().map(|k| k.0).collect();
        assert_eq!(
            left,
            vec![name, "homecore-backup-20200103T000000Z.zip".to_string()]
        );
        assert!(dir.join("notes.txt").exists());
        assert!(!kept_name_ok("homecore-backup-../../etc.zip"));
        assert!(!kept_name_ok("state.redb"));
    }

    /// The history goes in as a snapshot that holds what is still in its
    /// WAL, and a restore drops the WAL the replaced database left behind.
    /// A backup made only to undo a change that leaves history alone skips
    /// it (copying a large history takes minutes), and keeps everything else.
    #[test]
    fn a_backup_without_history_has_everything_else() {
        let dir = tempdir().unwrap();
        let mut paths = make_paths(dir.path(), Vec::new());
        paths.with_history = false;
        let zip_bytes = build_zip(&paths).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(&zip_bytes)).unwrap();
        assert!(archive.by_name("history.db").is_err());
        assert!(archive.by_name("state.redb").is_ok());
        assert!(archive.by_name("config/homecore.toml").is_ok());
    }

    #[test]
    fn history_is_snapshotted_and_a_stale_wal_is_dropped_on_restore() {
        let dir = tempdir().unwrap();
        let paths = make_paths(dir.path(), Vec::new());
        fs::remove_file(&paths.history_db_path).unwrap();
        let history =
            hc_state::history::HistoryStore::open(paths.history_db_path.to_str().unwrap()).unwrap();
        history.append("lamp", "on", &json!(true)).unwrap();

        let zip_bytes = build_zip(&paths).unwrap();
        drop(history);
        let mut archive = zip::ZipArchive::new(Cursor::new(&zip_bytes)).unwrap();
        let mut db = Vec::new();
        archive
            .by_name("history.db")
            .unwrap()
            .read_to_end(&mut db)
            .unwrap();
        assert!(db.starts_with(b"SQLite format 3"), "a real database");
        assert!(
            !dir.path().join("history.db.backup-snapshot").exists(),
            "tidied up"
        );

        let wal = dir.path().join("history.db-wal");
        fs::write(&wal, b"from the old database").unwrap();
        extract_restore(&paths, &zip_bytes).unwrap();
        assert!(!wal.exists());
        let restored =
            hc_state::history::HistoryStore::open(paths.history_db_path.to_str().unwrap()).unwrap();
        let rows = restored
            .query(
                "lamp",
                Utc::now() - chrono::Duration::hours(1),
                Utc::now() + chrono::Duration::hours(1),
                None,
                10,
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    fn write_plugin_config(dir: &Path, id: &str, contents: &str) -> PluginConfigEntry {
        let p = dir.join(format!("plugins/{id}/config.toml"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, contents).unwrap();
        PluginConfigEntry {
            id: id.to_string(),
            path: p,
        }
    }

    /// An archive written by the previous zip major must still restore.
    ///
    /// A backup is the thing an operator reaches for when something has
    /// already gone wrong, and it may be months old — so "can this build read
    /// what the last one wrote" is the property, not "can it read its own
    /// output". The fixture was produced by the zip 2 build this repo shipped
    /// through 0.1.26; regenerate it only when adding a *new* old-format case,
    /// never to make a failure pass.
    #[test]
    fn an_archive_written_by_the_previous_zip_major_still_restores() {
        let bytes = include_bytes!("../tests/fixtures/backup-written-by-zip2.zip");
        let dir = tempdir().unwrap();
        let paths = make_paths(dir.path(), Vec::new());

        let report = extract_restore(&paths, bytes).expect("a zip-2 archive must restore");

        let restored = report["restored"]
            .as_array()
            .expect("restored list")
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(",");
        assert!(restored.contains("state.redb"), "{restored}");
        assert!(restored.contains("history.db"), "{restored}");

        // Contents, not just names — a restore that writes empty files would
        // otherwise look like a success.
        assert_eq!(
            fs::read(&paths.state_db_path).unwrap(),
            b"not-really-redb-but-bytes\x00\x01\x02".to_vec(),
            "state.redb did not come back byte for byte"
        );
    }

    #[test]
    fn backup_archive_includes_plugin_configs() {
        let dir = tempdir().unwrap();
        let hue = write_plugin_config(dir.path(), "plugin.hue", "bridge_ip = \"10.0.0.5\"\n");
        let yolink = write_plugin_config(dir.path(), "plugin.yolink", "uaid = \"abc\"\n");
        let paths = make_paths(dir.path(), vec![hue, yolink]);

        let bytes = build_zip(&paths).expect("build_zip");

        // Inspect the archive to confirm the plugin entries are present
        // with the right contents.
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        assert!(names.contains(&"plugins/plugin.hue/config.toml".to_string()));
        assert!(names.contains(&"plugins/plugin.yolink/config.toml".to_string()));

        let mut hue_file = zip.by_name("plugins/plugin.hue/config.toml").unwrap();
        let mut hue_buf = String::new();
        hue_file.read_to_string(&mut hue_buf).unwrap();
        assert!(hue_buf.contains("10.0.0.5"));
    }

    #[test]
    fn restore_writes_plugin_configs_translating_paths_across_hosts() {
        // Simulate a cross-host restore: source plugin paths live under
        // `src_dir`, destination paths under `dst_dir`. Same plugin ids on
        // both sides so the path translation should land each file at its
        // dest-host location.
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();

        let src_hue =
            write_plugin_config(src_dir.path(), "plugin.hue", "bridge_ip = \"10.0.0.5\"\n");
        let src_paths = make_paths(src_dir.path(), vec![src_hue]);
        let bytes = build_zip(&src_paths).expect("build_zip");

        // Dest host has a *different* path for the same plugin id.
        let dst_hue_path = dst_dir
            .path()
            .join("opt/homecore/plugins/hc-hue/config.toml");
        let dst_hue = PluginConfigEntry {
            id: "plugin.hue".to_string(),
            path: dst_hue_path.clone(),
        };
        let dst_paths = make_paths(dst_dir.path(), vec![dst_hue]);

        let summary = extract_restore(&dst_paths, &bytes).expect("extract_restore");
        assert!(summary["restored"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("plugins/plugin.hue/config.toml")));

        // File landed at the dest-host path with source-host contents.
        let written = fs::read_to_string(&dst_hue_path).unwrap();
        assert!(written.contains("10.0.0.5"));
    }

    #[test]
    fn restore_skips_plugin_id_not_registered_on_dest_host() {
        // Source has plugin.hue; dest host's [[plugins]] does NOT include it.
        // Expected: file is listed in `skipped`, not written.
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();

        let src_hue =
            write_plugin_config(src_dir.path(), "plugin.hue", "bridge_ip = \"10.0.0.5\"\n");
        let src_paths = make_paths(src_dir.path(), vec![src_hue]);
        let bytes = build_zip(&src_paths).expect("build_zip");

        // Dest has no plugins registered.
        let dst_paths = make_paths(dst_dir.path(), vec![]);
        let summary = extract_restore(&dst_paths, &bytes).expect("extract_restore");

        assert!(
            summary["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some("plugins/plugin.hue/config.toml")),
            "plugin entry should be skipped when not registered on dest host: {summary}"
        );
        assert!(!summary["restored"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("plugins/plugin.hue/config.toml")));
    }

    /// A plugin the destination host doesn't list (installed from the
    /// registry, or any plugin on a fresh host) goes to the central folder,
    /// where an installed plugin reads its settings first. The check says
    /// the same as the restore does.
    #[test]
    fn restore_puts_an_unlisted_plugin_in_the_central_folder() {
        let src_dir = tempdir().unwrap();
        let dst_dir = tempdir().unwrap();
        let src_hue =
            write_plugin_config(src_dir.path(), "plugin.hue", "bridge_ip = \"10.0.0.5\"\n");
        let src_odd = write_plugin_config(src_dir.path(), "managed", "[[managed]]\n");
        let bytes = build_zip(&make_paths(src_dir.path(), vec![src_hue, src_odd])).unwrap();

        let store = crate::PluginConfigStore::new(dst_dir.path().join("config/plugins"));
        let mut dst_paths = make_paths(dst_dir.path(), vec![]);
        dst_paths.plugins_store = Some(store.clone());

        let plan = plan_restore(&dst_paths, &bytes).unwrap();
        assert!(plan
            .restored
            .iter()
            .any(|n| n == "plugins/plugin.hue/config.toml"));
        // Not a plugin id: it would land on managed.toml.
        assert!(plan
            .skipped
            .iter()
            .any(|n| n == "plugins/managed/config.toml"));

        extract_restore(&dst_paths, &bytes).unwrap();
        assert!(store.read("plugin.hue").unwrap().contains("10.0.0.5"));
        assert!(!dst_dir.path().join("config/plugins/managed.toml").exists());
    }

    #[test]
    fn backup_with_no_plugins_omits_plugin_section() {
        let dir = tempdir().unwrap();
        let paths = make_paths(dir.path(), vec![]);
        let bytes = build_zip(&paths).expect("build_zip");
        let zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.clone().by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        assert!(!names.iter().any(|n| n.starts_with("plugins/")));
    }

    #[test]
    fn a_restore_is_checked_then_staged_and_applied_at_the_next_start() {
        let src = tempdir().unwrap();
        let src_paths = make_paths(src.path(), vec![]);
        let cal = src.path().join("config/calendars");
        fs::create_dir_all(&cal).unwrap();
        fs::write(cal.join("bins.ics"), b"BEGIN:VCALENDAR\nEND:VCALENDAR\n").unwrap();
        fs::write(src.path().join("rules/porch.ron"), b"(name: \"porch\")").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        let dst = tempdir().unwrap();
        let paths = make_paths(dst.path(), vec![]);
        fs::write(&paths.state_db_path, b"live-redb").unwrap();

        // Checking says what would happen, and when it was taken, and changes nothing.
        let plan = plan_restore(&paths, &bytes).unwrap();
        let taken = plan
            .taken_at
            .clone()
            .expect("a backup says when it was taken");
        let year: i32 = taken[..4].parse().unwrap();
        assert!(year >= 2026, "{taken}");
        assert!(plan.restored.contains(&"state.redb".to_string()));
        assert!(plan.restored.contains(&"calendars/bins.ics".to_string()));
        assert!(plan.restored.contains(&"rules/porch.ron".to_string()));
        assert_eq!(fs::read(&paths.state_db_path).unwrap(), b"live-redb");

        // Staging leaves the live files alone too.
        let upload = dst.path().join("upload.zip");
        fs::write(&upload, &bytes).unwrap();
        stage_upload(&paths, &upload).unwrap();
        assert!(!upload.exists(), "moved, not copied");
        assert_eq!(fs::read(&paths.state_db_path).unwrap(), b"live-redb");
        assert!(paths.pending().exists());

        // The next start puts it in place, once.
        let done = apply_pending(&paths)
            .expect("something was staged")
            .unwrap();
        assert!(done["restored"].as_array().unwrap().len() >= 4, "{done}");
        assert_eq!(state_mark(&paths.state_db_path), "redb-bytes");
        assert!(dst.path().join("config/calendars/bins.ics").exists());
        assert!(!paths.pending().exists());
        assert!(dst.path().join(APPLIED).exists());
        assert!(apply_pending(&paths).is_none(), "applied only once");
    }

    /// The virtual devices (`glue.toml`) are part of the house: a backup
    /// carries them, with the modes, from the config folder — not from
    /// homecore.toml's folder, which `--config` can move — and a restore
    /// puts them back there.
    #[test]
    fn glue_and_modes_come_from_the_config_folder_and_go_back_there() {
        let src = tempdir().unwrap();
        let mut src_paths = make_paths(src.path(), vec![]);
        let elsewhere = src.path().join("etc/homecore.toml");
        fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        fs::write(&elsewhere, b"# moved\n").unwrap();
        src_paths.config_path = elsewhere;
        fs::write(
            src.path().join("config/glue.toml"),
            b"[[timers]]\nid = \"t\"\n",
        )
        .unwrap();
        fs::write(src.path().join("config/modes.toml"), b"[[modes]]\n").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        let dst = tempdir().unwrap();
        let paths = make_paths(dst.path(), vec![]);
        let plan = plan_restore(&paths, &bytes).unwrap();
        assert!(
            plan.restored.contains(&"config/glue.toml".to_string()),
            "{plan:?}"
        );
        assert!(
            plan.restored.contains(&"config/modes.toml".to_string()),
            "{plan:?}"
        );
        extract_restore(&paths, &bytes).unwrap();
        assert_eq!(
            fs::read(dst.path().join("config/glue.toml")).unwrap(),
            b"[[timers]]\nid = \"t\"\n"
        );
        assert!(dst.path().join("config/modes.toml").exists());
    }

    /// The state database was read like any other file while homeCore went
    /// on committing to it, and a copy torn that way did not open. With the
    /// database open, the archive holds a copy made with writes held off, and
    /// the copy made beside the database is gone afterwards.
    #[tokio::test]
    async fn a_backup_of_the_open_state_database_holds_a_copy_that_opens() {
        let dir = tempdir().unwrap();
        let mut paths = make_paths(dir.path(), vec![]);
        fs::remove_file(&paths.state_db_path).unwrap();
        let store = hc_state::StateStore::open(
            &paths.state_db_path.to_string_lossy(),
            &dir.path().join("h/history.db").to_string_lossy(),
        )
        .await
        .unwrap();
        paths.state_db = Some(store.state_db());
        paths.with_history = false;

        let bytes = build_zip(&paths).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
        check_state_db(&paths, &mut archive.by_name("state.redb").unwrap())
            .expect("the archived state database opens");
        let left: Vec<String> = files_under(dir.path())
            .into_iter()
            .filter(|f| f.contains("backup-snapshot"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A backup whose state database is torn (any made while homeCore was
    /// busy, before backups copied it safely) was staged and put in place:
    /// the house then had a state database it could not open.
    #[test]
    fn a_backup_whose_state_database_does_not_open_is_refused_and_nothing_changes() {
        let src = tempdir().unwrap();
        let src_paths = make_paths(src.path(), vec![]);
        fs::write(&src_paths.state_db_path, b"torn").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        let dst = tempdir().unwrap();
        let paths = make_paths(dst.path(), vec![]);
        write_state_db(&paths.state_db_path, "live");
        let e = format!("{:#}", plan_restore(&paths, &bytes).unwrap_err());
        assert!(e.contains("state database is damaged"), "{e}");

        // One staged all the same (by an older homeCore, say) is not applied.
        fs::write(paths.pending(), &bytes).unwrap();
        let e = apply_pending(&paths).expect("something was staged");
        assert!(e.is_err(), "{e:?}");
        assert_eq!(state_mark(&paths.state_db_path), "live");
        assert_eq!(
            fs::read(&paths.config_path).unwrap(),
            b"# core config\n",
            "nothing else was put in place either"
        );
        assert!(dst.path().join(FAILED).exists());
        let left: Vec<String> = files_under(dst.path())
            .into_iter()
            .filter(|f| f.contains(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A backup whose homecore.toml keeps the databases somewhere else was
    /// put where the config in use said, and the start then ran with the
    /// restored config: on whatever was at its paths, not on what was restored.
    #[test]
    fn a_staged_restore_goes_where_its_own_config_says() {
        let src = tempdir().unwrap();
        let src_paths = make_paths(src.path(), vec![]);
        fs::write(&src_paths.config_path, b"# from the backup\n").unwrap();
        fs::write(src.path().join("rules/porch.ron"), b"(name: \"porch\")").unwrap();
        let bytes = build_zip(&src_paths).unwrap();

        // Staged beside the state database of the config in use.
        let dst = tempdir().unwrap();
        let host = make_paths(dst.path(), vec![]);
        write_state_db(&host.state_db_path, "live");
        fs::write(host.pending(), &bytes).unwrap();
        assert_eq!(
            pending_config(&host).as_deref(),
            Some("# from the backup\n")
        );

        // The backup's config names other places.
        let mut by_backup = host.clone();
        by_backup.state_db_path = dst.path().join("elsewhere/state.redb");
        by_backup.history_db_path = dst.path().join("elsewhere/history.db");
        by_backup.rules_dir = dst.path().join("elsewhere/rules");
        apply_pending_at(&by_backup, &host.pending())
            .expect("something was staged")
            .unwrap();
        assert_eq!(state_mark(&by_backup.state_db_path), "redb-bytes");
        assert!(by_backup.history_db_path.exists());
        assert!(by_backup.rules_dir.join("porch.ron").exists());
        assert_eq!(state_mark(&host.state_db_path), "live");
        assert_eq!(fs::read(&host.config_path).unwrap(), b"# from the backup\n");
        // Used up where it was staged, so it is not applied again.
        assert!(!host.pending().exists());
        assert!(dst.path().join(APPLIED).exists());
        assert!(pending_config(&host).is_none());
    }

    /// A backup that fails part way leaves no half-written file behind.
    #[test]
    fn a_failed_kept_backup_leaves_nothing_behind() {
        let dir = tempdir().unwrap();
        let paths = make_paths(dir.path(), vec![]);
        fs::remove_file(&paths.state_db_path).unwrap();
        let out = dir.path().join("backups");
        fs::create_dir_all(&out).unwrap();
        assert!(write_backup_file(&paths, &out.join("homecore-backup-x.zip")).is_err());
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
    }

    /// A kept backup restores from its file, and the download is the file.
    #[tokio::test]
    async fn a_kept_backup_is_staged_and_downloaded_from_its_file() {
        let dir = tempdir().unwrap();
        let paths = make_paths(dir.path(), vec![]);
        let kept = dir.path().join("backups/homecore-backup-1.zip");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        let len = write_backup_file(&paths, &kept).unwrap();
        assert_eq!(len, fs::metadata(&kept).unwrap().len());

        let plan = plan_restore_from(&paths, fs::File::open(&kept).unwrap()).unwrap();
        assert!(plan.restored.contains(&"state.redb".to_string()));
        stage_file(&paths, &kept).unwrap();
        assert_eq!(fs::read(paths.pending()).unwrap(), fs::read(&kept).unwrap());

        let resp = zip_download(fs::File::open(&kept).unwrap(), len, "homecore-backup-1.zip");
        assert_eq!(
            resp.headers()[header::CONTENT_LENGTH].to_str().unwrap(),
            len.to_string()
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), fs::read(&kept).unwrap().as_slice());
    }

    #[test]
    fn something_that_isnt_a_backup_is_refused() {
        let dir = tempdir().unwrap();
        let paths = make_paths(dir.path(), vec![]);
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("holiday.jpg", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"jpeg").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let err = plan_restore(&paths, &bytes).unwrap_err().to_string();
        assert!(err.contains("isn't a homeCore backup"), "{err}");
        assert!(plan_restore(&paths, b"not a zip").is_err());
    }

    fn chunks(parts: Vec<Vec<u8>>) -> Body {
        Body::from_stream(tokio_stream::iter(
            parts
                .into_iter()
                .map(|p| Ok::<_, std::io::Error>(Bytes::from(p))),
        ))
    }

    /// An upload arrives in a file, a piece at a time; one past the limit is
    /// 413 and leaves nothing behind.
    #[tokio::test]
    async fn an_upload_is_streamed_to_a_file_and_refused_past_the_limit() {
        let dir = tempdir().unwrap();
        let (file, len) = receive_upload(chunks(vec![vec![1; 10], vec![2; 10]]), dir.path(), 20)
            .await
            .unwrap();
        assert_eq!(len, 20);
        assert_eq!(fs::read(&file.0).unwrap(), [[1u8; 10], [2u8; 10]].concat());
        let path = file.0.clone();
        drop(file);
        assert!(!path.exists(), "the temporary file is removed");

        let r = receive_upload(chunks(vec![vec![1; 10], vec![2; 11]]), dir.path(), 20)
            .await
            .unwrap_err();
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0, "left a file");

        let cut = Body::from_stream(tokio_stream::iter(vec![
            Ok(Bytes::from_static(b"abc")),
            Err(std::io::Error::other("connection reset")),
        ]));
        let r = receive_upload(cut, dir.path(), 20).await.unwrap_err();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0, "left a file");
    }

    /// `POST /system/restore` checks and stages an upload streamed into the
    /// kept-backups folder, and leaves no temporary file there.
    #[tokio::test]
    async fn an_uploaded_restore_is_checked_and_staged_from_a_file() {
        let src = tempdir().unwrap();
        let bytes = build_zip(&make_paths(src.path(), vec![])).unwrap();

        let dir = tempdir().unwrap();
        let mut paths = make_paths(dir.path(), vec![]);
        let kept = dir.path().join("backups");
        paths.kept = Some(KeptBackups {
            dir: kept.clone(),
            every_hours: 0,
            keep: 3,
        });
        let store = hc_state::StateStore::open(
            &dir.path().join("live.redb").to_string_lossy(),
            &dir.path().join("live-history.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let state = AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(b"unit-test-secret-32-bytes-minimum!", 24),
        ))
        .with_backup_paths(paths.clone());
        let uid = uuid::Uuid::new_v4();
        let admin = hc_auth::Claims {
            sub: "kim".into(),
            uid: uid.to_string(),
            exp: u64::MAX,
            role: hc_auth::Role::Admin,
            scopes: hc_auth::Role::Admin.scopes(),
            actor: Some(hc_auth::Actor::User {
                uid,
                username: "kim".into(),
            }),
            tv: 0,
            sid: None,
        };
        let halves = || {
            let (a, b) = bytes.split_at(bytes.len() / 2);
            chunks(vec![a.to_vec(), b.to_vec()])
        };
        let call = |check: bool, body: Body| {
            restore_handler(
                State(state.clone()),
                AuthUser(admin.clone()),
                axum::extract::Query(RestoreQuery { check }),
                axum::http::HeaderMap::new(),
                body,
            )
        };

        let r = call(true, halves()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!paths.pending().exists(), "a check stages nothing");
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 0, "left a file");

        let r = call(false, halves()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(fs::read(paths.pending()).unwrap(), bytes);
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 0, "left a file");

        // Not a backup: refused, and nothing left behind either.
        let r = call(false, chunks(vec![b"not a zip".to_vec()])).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 0, "left a file");

        // Said too large up front: refused before a byte is read.
        let mut big = axum::http::HeaderMap::new();
        big.insert(
            header::CONTENT_LENGTH,
            (RESTORE_UPLOAD_LIMIT + 1).to_string().parse().unwrap(),
        );
        let r = restore_handler(
            State(state.clone()),
            AuthUser(admin.clone()),
            axum::extract::Query(RestoreQuery { check: true }),
            big,
            halves(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    fn zip_names(bytes: &[u8]) -> Vec<String> {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().unwrap().to_string())
            .collect()
    }

    /// The files of `house` whose names start with `prefix`, without it.
    fn under(
        files: &std::collections::BTreeMap<String, Vec<u8>>,
        prefix: &str,
    ) -> std::collections::BTreeMap<String, Vec<u8>> {
        files
            .iter()
            .filter_map(|(n, b)| Some((n.strip_prefix(prefix)?.to_string(), b.clone())))
            .collect()
    }

    /// A backup made before plugins had their own folders, restored onto a
    /// fresh host: the settings land in the shared folder as that backup
    /// knew them, and the start that follows moves each installed plugin's
    /// into its own folder.
    #[test]
    fn an_old_layout_backup_is_restored_then_moved() {
        use crate::plugin_layout::{self, tests as layout};
        let old = layout::old_house();
        let mut src = make_paths(&old.home, vec![]);
        src.plugins_store = Some(old.store());
        let bytes = build_zip(&src).unwrap();
        // It is what an older homeCore wrote: settings by their shared names
        // and nothing else of the plugins'.
        let names = zip_names(&bytes);
        assert!(names.contains(&"config/plugins/plugin.hue.toml".to_string()));
        assert!(names.contains(&"config/plugins/managed.toml".to_string()));
        assert!(
            !names.iter().any(|n| n.starts_with(PLUGIN_DATA)),
            "{names:?}"
        );

        let dst = tempdir().unwrap();
        let home = dst.path().canonicalize().unwrap();
        let mut paths = make_paths(&home, vec![]);
        paths.plugins_store = Some(crate::PluginConfigStore::for_home(&home));
        extract_restore(&paths, &bytes).unwrap();
        let shared = home.join("config/plugins");
        assert!(shared.join("plugin.hue.toml").is_file());

        let managed = crate::ManagedPluginStore::load(shared.clone());
        let to = plugin_layout::Layout::of_home(&home);
        assert!(plugin_layout::needed(&to, &managed));
        let summary = plugin_layout::migrate_all(&to, &managed);
        assert!(summary.failed.is_empty(), "{summary:?}");
        assert_eq!(summary.moved.len(), layout::HOUSE.len());
        let store = crate::PluginConfigStore::for_home(&home);
        let was = old.files();
        for (id, _, _) in layout::HOUSE {
            assert!(store.in_own_folder(id), "{id}");
            assert_eq!(
                fs::read(store.path_for(id)).unwrap(),
                was[&format!("config/plugins/{id}.toml")],
                "{id}"
            );
            assert!(!shared.join(format!("{id}.toml")).exists(), "{id}");
        }
        // Not installed plugins' settings stay in the shared folder.
        assert!(shared.join("plugin.byhand.toml").is_file());
        assert!(shared.join("plugin.matter.toml").is_file());
    }

    /// The same old backup restored onto a house already on the new layout:
    /// each installed plugin's settings go back into its own folder, where
    /// it reads them, and nothing is left to move.
    #[test]
    fn an_old_layout_backup_restores_onto_a_house_with_plugin_folders() {
        use crate::plugin_layout::{self, tests as layout};
        let old = layout::old_house();
        let mut src = make_paths(&old.home, vec![]);
        src.plugins_store = Some(old.store());
        let bytes = build_zip(&src).unwrap();
        let was = old.files();

        // The house moves on, and its settings change.
        let summary = plugin_layout::migrate_all(&old.layout, &old.managed());
        assert!(summary.failed.is_empty(), "{summary:?}");
        let store = old.store();
        fs::write(store.path_for("plugin.hue"), "changed since\n").unwrap();
        let mut paths = make_paths(&old.home, vec![]);
        paths.plugins_store = Some(store.clone());
        extract_restore(&paths, &bytes).unwrap();

        assert_eq!(
            fs::read(store.path_for("plugin.hue")).unwrap(),
            was["config/plugins/plugin.hue.toml"]
        );
        assert!(store.in_own_folder("plugin.hue"));
        assert!(!old.home.join("config/plugins/plugin.hue.toml").exists());
        // The restored record list says the old paths; the files' places are
        // what homeCore goes by, and the next start corrects the records.
        let managed = old.managed();
        assert!(!plugin_layout::needed(&old.layout, &managed));
        let again = plugin_layout::migrate_all(&old.layout, &managed);
        assert_eq!(again.already_there.len(), layout::HOUSE.len(), "{again:?}");
        assert_eq!(
            managed.record("plugin.hue").unwrap().config,
            store.path_for("plugin.hue").display().to_string()
        );
    }

    /// A backup of a house on the new layout carries each installed plugin's
    /// settings under the name they always had, and all it keeps in its
    /// data folder, beside its settings or not; not its program, logs,
    /// locks, temporary files or caches. Restored on a fresh host and moved,
    /// the plugin has all of it again. (Files written straight into the data
    /// folder used to be in no backup, and caches in every one.)
    #[test]
    fn a_backup_carries_each_plugin_s_folder_and_brings_it_back() {
        use crate::plugin_layout::{self, tests as layout};
        let house = layout::old_house();
        let summary = plugin_layout::migrate_all(&house.layout, &house.managed());
        assert!(summary.failed.is_empty(), "{summary:?}");
        let weather = house.home.join("plugins/plugin.weather/data");
        fs::write(weather.join("config/.plugin.weather.toml.lock"), b"").unwrap();
        fs::write(weather.join("config/.plugin.weather.toml.tmp.1.2"), b"half").unwrap();
        fs::create_dir_all(weather.join("tmp")).unwrap();
        fs::write(weather.join("tmp/scratch"), b"tmp").unwrap();
        // Written where `HOMECORE_PLUGIN_DATA` points, not beside the settings.
        fs::create_dir_all(weather.join("saved/deep")).unwrap();
        fs::write(weather.join("saved/deep/thing.bin"), b"kept").unwrap();
        fs::write(weather.join("notes.json"), b"{}").unwrap();
        // A cache its package named, there and beside its settings; and one
        // the built-in list knows (`.weather-files`, `.roku-files`).
        let managed = house.managed();
        let mut hue = managed.record("plugin.hue").unwrap();
        hue.cache = vec!["thumbs".into()];
        managed.install(hue).unwrap();
        let hue_data = house.home.join("plugins/plugin.hue/data");
        fs::create_dir_all(hue_data.join("thumbs")).unwrap();
        fs::write(hue_data.join("thumbs/1.png"), b"cache").unwrap();
        fs::create_dir_all(hue_data.join("config/thumbs")).unwrap();
        fs::write(hue_data.join("config/thumbs/2.png"), b"cache").unwrap();
        fs::create_dir_all(hue_data.join("scenes/thumbs")).unwrap();
        fs::write(hue_data.join("scenes/thumbs/3.png"), b"not a cache there").unwrap();
        // The plugin sources an admin added, and the key each is pinned to.
        let sources = br#"{"sources":[{"id":"community","url":"https://source.example.net/index.json","key":"a2V5"}]}"#;
        fs::write(
            house.store().dir().join(crate::sources::SOURCES_FILE),
            sources,
        )
        .unwrap();
        let mut src = make_paths(&house.home, vec![]);
        src.plugins_store = Some(house.store());
        let bytes = build_zip(&src).unwrap();
        let names = zip_names(&bytes);
        for name in [
            "config/plugins/plugin.weather.toml",
            "config/plugins/plugin.zwave-2.toml",
            "config/plugins/plugin.byhand.toml",
            "config/plugins/managed.toml",
            "config/plugins/containment.json",
            "config/plugins/sources.json",
            "plugin-data/plugin.weather/config/.weather-places.json",
            "plugin-data/plugin.weather/config/.published-device-ids.plugin.weather.json",
            "plugin-data/plugin.weather/saved/deep/thing.bin",
            "plugin-data/plugin.weather/notes.json",
            "plugin-data/plugin.zwave-2/config/.zwave-code-names.zwave-2.json",
            "plugin-data/plugin.wled/config/backups/strip.json",
            "plugin-data/plugin.reolink/config/reolink-files/porch.jpg",
            "plugin-data/plugin.hue/scenes/thumbs/3.png",
            // One listed by hand keeps its files beside its settings.
            "plugin-beside/plugin.byhand/.published-device-ids.plugin.byhand.json",
        ] {
            assert!(names.contains(&name.to_string()), "{name}: {names:?}");
        }
        assert!(
            !names.iter().any(|n| n.contains("hc-weather")
                || n.contains(".lock")
                || n.contains(".tmp.")
                || n.contains("scratch")
                || n.contains("index.js")
                || n.contains("/logs/")
                || n.contains("/tmp/")
                || n.contains(".weather-files")
                || n.contains(".roku-files")
                || n.contains("thumbs/1.png")
                || n.contains("thumbs/2.png")
                || n.contains(crate::plugin_layout::MARKER)
                || n == "plugin-data/plugin.weather/config/plugin.weather.toml"),
            "{names:?}"
        );
        assert_eq!(
            names
                .iter()
                .filter(|n| n.ends_with("plugin.weather.toml"))
                .count(),
            1
        );

        let dst = tempdir().unwrap();
        let home = dst.path().canonicalize().unwrap();
        let mut paths = make_paths(&home, vec![]);
        paths.plugins_store = Some(crate::PluginConfigStore::for_home(&home));
        let plan = plan_restore(&paths, &bytes).unwrap();
        assert!(
            !plan.skipped.iter().any(|n| n.starts_with(PLUGIN_DATA)),
            "{:?}",
            plan.skipped
        );
        extract_restore(&paths, &bytes).unwrap();
        let managed = crate::ManagedPluginStore::load(home.join("config/plugins"));
        let to = plugin_layout::Layout::of_home(&home);
        let summary = plugin_layout::migrate_all(&to, &managed);
        assert!(summary.failed.is_empty(), "{summary:?}");

        // Each plugin's settings folder is as it was, byte for byte.
        let was = house.files();
        let mut now = std::collections::BTreeMap::new();
        for (id, _, _) in layout::HOUSE {
            let prefix = format!("plugins/{id}/data/config/");
            let dir = home.join(&prefix);
            for name in files_under(&dir) {
                now.insert(
                    format!("{prefix}{name}"),
                    fs::read(dir.join(&name)).unwrap(),
                );
            }
            let mut expected = under(&was, &prefix);
            expected.retain(|n, _| {
                !n.contains(".lock")
                    && !n.contains(".tmp.")
                    && !n.starts_with(".weather-files")
                    && !n.starts_with(".roku-files")
                    && !n.starts_with("thumbs")
            });
            assert_eq!(under(&now, &prefix), expected, "{id}");
        }
        let weather = home.join("plugins/plugin.weather/data");
        assert_eq!(
            fs::read(weather.join("saved/deep/thing.bin")).unwrap(),
            b"kept"
        );
        assert_eq!(fs::read(weather.join("notes.json")).unwrap(), b"{}");
        assert!(home.join("config/plugins/containment.json").is_file());
        assert_eq!(
            fs::read(home.join("config/plugins/sources.json")).unwrap(),
            sources
        );
        assert!(home
            .join("config/plugins/.published-device-ids.plugin.byhand.json")
            .is_file());
    }

    /// The backup made before plugins are moved into their own folders
    /// carries what that move moves: each plugin's device list and its own
    /// files and folders from the shared folder, not only its settings (it
    /// held the settings alone, yet was the way back). Caches stay out.
    /// Restored, the house is as it was, and moves again.
    #[test]
    fn the_backup_before_the_move_carries_what_the_move_moves() {
        use crate::plugin_layout::{self, tests as layout};
        let old = layout::old_house();
        let was = old.files();
        let mut src = make_paths(&old.home, vec![]);
        src.plugins_store = Some(old.store());
        let bytes = build_zip(&src).unwrap();
        let names = zip_names(&bytes);
        for name in [
            "config/plugins/plugin.weather.toml",
            "plugin-beside/plugin.weather/.weather-places.json",
            "plugin-beside/plugin.weather/.published-device-ids.plugin.weather.json",
            "plugin-beside/plugin.wled/backups/strip.json",
            "plugin-beside/plugin.reolink/reolink-files/porch.jpg",
            "plugin-beside/plugin.zwave/.zwave-code-names.json",
            "plugin-beside/plugin.zwave-2/.zwave-code-names.zwave-2.json",
            "plugin-beside/plugin.sonos/.sonos-speakers.plugin.sonos.json",
            "plugin-beside/plugin.byhand/.published-device-ids.plugin.byhand.json",
        ] {
            assert!(names.contains(&name.to_string()), "{name}: {names:?}");
        }
        assert!(
            !names.iter().any(|n| n.contains(".weather-files")
                || n.contains(".roku-files")
                || n.contains(".lock")
                || n.contains("notes.txt")
                || n.starts_with(PLUGIN_DATA)),
            "{names:?}"
        );
        // Each file is carried for one plugin only.
        let mut seen = std::collections::BTreeSet::new();
        for n in names.iter().filter(|n| n.starts_with(PLUGIN_BESIDE)) {
            let file = n.splitn(3, '/').nth(2).unwrap().to_string();
            assert!(seen.insert(file), "{n} is carried twice");
        }

        // Put back on an empty host, every one of those files is where it
        // was, with the same bytes.
        let dst = tempdir().unwrap();
        let home = dst.path().canonicalize().unwrap();
        let mut paths = make_paths(&home, vec![]);
        paths.plugins_store = Some(crate::PluginConfigStore::for_home(&home));
        let plan = plan_restore(&paths, &bytes).unwrap();
        assert!(
            !plan.skipped.iter().any(|n| n.starts_with(PLUGIN_BESIDE)),
            "{:?}",
            plan.skipped
        );
        extract_restore(&paths, &bytes).unwrap();
        for (name, bytes) in under(&was, "config/plugins/") {
            if name.contains(".lock")
                || name.starts_with(".weather-files")
                || name.starts_with(".roku-files")
                || name == "notes.txt"
            {
                continue;
            }
            assert_eq!(
                fs::read(home.join("config/plugins").join(&name)).ok(),
                Some(bytes),
                "{name}"
            );
        }
        let managed = crate::ManagedPluginStore::load(home.join("config/plugins"));
        let summary = plugin_layout::migrate_all(&plugin_layout::Layout::of_home(&home), &managed);
        assert!(summary.failed.is_empty(), "{summary:?}");
        assert_eq!(
            fs::read(home.join("plugins/plugin.wled/data/config/backups/strip.json")).unwrap(),
            b"wled"
        );
    }

    /// A plugin declared by hand whose config is somewhere of its own: the
    /// device list beside that config is carried, and put back beside the
    /// config this host names for it. It was in no backup.
    #[test]
    fn the_files_beside_a_hand_declared_plugin_s_config_are_carried() {
        let src_dir = tempdir().unwrap();
        let theirs = src_dir.path().join("opt/hc-own");
        fs::create_dir_all(&theirs).unwrap();
        fs::write(theirs.join("config.toml"), "by hand").unwrap();
        fs::write(
            theirs.join(".published-device-ids.plugin.own.json"),
            "[\"a\"]",
        )
        .unwrap();
        fs::write(theirs.join(".published-device-ids.plugin.other.json"), "x").unwrap();
        fs::write(theirs.join("README.md"), "not the plugin's").unwrap();
        let entry = |dir: &Path| PluginConfigEntry {
            id: "plugin.own".into(),
            path: dir.join("config.toml"),
        };
        let mut src = make_paths(src_dir.path(), vec![entry(&theirs)]);
        src.plugins_store = Some(crate::PluginConfigStore::for_home(src_dir.path()));
        let bytes = build_zip(&src).unwrap();
        let names = zip_names(&bytes);
        assert!(names.contains(&"plugins/plugin.own/config.toml".to_string()));
        assert_eq!(
            names
                .iter()
                .filter(|n| n.starts_with(PLUGIN_BESIDE))
                .collect::<Vec<_>>(),
            vec!["plugin-beside/plugin.own/.published-device-ids.plugin.own.json"],
        );

        let dst = tempdir().unwrap();
        let there = dst.path().join("elsewhere");
        let mut paths = make_paths(dst.path(), vec![entry(&there)]);
        paths.plugins_store = Some(crate::PluginConfigStore::for_home(dst.path()));
        extract_restore(&paths, &bytes).unwrap();
        assert_eq!(fs::read(there.join("config.toml")).unwrap(), b"by hand");
        assert_eq!(
            fs::read(there.join(".published-device-ids.plugin.own.json")).unwrap(),
            b"[\"a\"]"
        );

        // Nothing in such an entry can land on a settings file, the list of
        // installed plugins, or outside the folder.
        for bad in [
            "plugin-beside/plugin.own/config.toml",
            "plugin-beside/plugin.own/plugin.hue.toml",
            "plugin-beside/plugin.own/managed.toml",
            "plugin-beside/plugin.own/containment.json",
            "plugin-beside/plugin.own/../x",
            "plugin-beside/plugin.own/a/../../x",
            "plugin-beside/managed/x",
            "plugin-beside/../x/y",
            "plugin-beside/plugin.own/",
            "plugin-beside/plugin.own",
        ] {
            assert_eq!(destination(&paths, Path::new(bad)), None, "{bad}");
        }
    }

    /// An archive cannot use a plugin's data entries to write anywhere but
    /// inside that plugin's settings folder.
    #[test]
    fn plugin_data_entries_stay_in_the_plugin_s_folder() {
        let dir = tempdir().unwrap();
        let mut paths = make_paths(dir.path(), vec![]);
        paths.plugins_store = Some(crate::PluginConfigStore::for_home(dir.path()));
        let inside = dir.path().join("plugins/plugin.a/data");
        assert_eq!(
            destination(
                &paths,
                Path::new("plugin-data/plugin.a/config/.files/x.png")
            ),
            Some(inside.join("config/.files/x.png"))
        );
        assert_eq!(
            destination(&paths, Path::new("plugin-data/plugin.a/saved/x.bin")),
            Some(inside.join("saved/x.bin"))
        );
        for bad in [
            "plugin-data/plugin.a/config/plugin.a.toml",
            "plugin-data/plugin.a/logs/hc-a.log",
            "plugin-data/plugin.a/tmp/x",
            "plugin-data/plugin.a/.moving-in.json",
            "plugin-data/plugin.a/../x",
            "plugin-data/plugin.a/a/../../../x",
            "plugin-data/../x/y",
            "plugin-data/.hidden/y",
            "plugin-data/managed/y",
            "plugin-data/plugin a/y",
            "plugin-data/plugin.a/",
            "plugin-data/plugin.a",
            "plugin-data/plugin.a/a//b",
        ] {
            assert_eq!(destination(&paths, Path::new(bad)), None, "{bad}");
        }
        // Without plugin folders there is nowhere to put them.
        paths.plugins_store = Some(crate::PluginConfigStore::new(
            dir.path().join("config/plugins"),
        ));
        assert_eq!(
            destination(&paths, Path::new("plugin-data/plugin.a/x.json")),
            None
        );
    }

    /// A backup made on the new layout, restored onto a house still on the
    /// old one: the plugins' data lands in their folders while their
    /// settings stay in the shared one. The start that follows used to
    /// refuse every such plugin for good ("is already there, and would be
    /// written over"). Now it merges the two and moves them.
    #[test]
    fn a_new_layout_backup_restored_onto_an_old_layout_house_is_moved() {
        use crate::plugin_layout::{self, tests as layout};
        let newer = layout::old_house();
        let summary = plugin_layout::migrate_all(&newer.layout, &newer.managed());
        assert!(summary.failed.is_empty(), "{summary:?}");
        let mut src = make_paths(&newer.home, vec![]);
        src.plugins_store = Some(newer.store());
        let bytes = build_zip(&src).unwrap();

        // The house it is restored onto: the old layout, one file changed.
        let old = layout::old_house();
        let shared = old.home.join("config/plugins");
        fs::write(shared.join(".weather-places.json"), "[\"as it was here\"]").unwrap();
        let mut paths = make_paths(&old.home, vec![]);
        paths.plugins_store = Some(old.store());
        extract_restore(&paths, &bytes).unwrap();
        let weather = old.home.join("plugins/plugin.weather/data");
        assert!(shared.join("plugin.weather.toml").is_file());
        assert!(!weather.join("config/plugin.weather.toml").exists());
        assert!(weather.join("config/.weather-places.json").is_file());
        assert!(shared.join(".weather-places.json").is_file());

        let managed = old.managed();
        let summary = plugin_layout::migrate_all(&old.layout, &managed);
        assert!(summary.failed.is_empty(), "{summary:?}");
        assert_eq!(summary.moved.len(), layout::HOUSE.len(), "{summary:?}");
        assert!(!plugin_layout::needed(&old.layout, &managed));
        // The restored file (written last) is in use; the house's own copy
        // is kept beside it, not dropped.
        assert_eq!(
            fs::read(weather.join("config/.weather-places.json")).unwrap(),
            b"[]"
        );
        assert_eq!(
            fs::read(weather.join("config/.weather-places.json.from-shared-folder")).unwrap(),
            b"[\"as it was here\"]"
        );
        // A file that was the same on both sides is there once.
        let ids = weather.join("config/.published-device-ids.plugin.weather.json");
        assert_eq!(fs::read(&ids).unwrap(), b"[\"plugin.weather\"]");
        assert!(!weather
            .join("config/.published-device-ids.plugin.weather.json.from-shared-folder")
            .exists());
        assert!(!shared.join(".weather-places.json").exists());
        assert!(!shared.join("plugin.weather.toml").exists());
        let again = plugin_layout::migrate_all(&old.layout, &managed);
        assert_eq!(again.already_there.len(), layout::HOUSE.len(), "{again:?}");
    }

    /// A restore makes each restored plugin's logs folder: no backup
    /// carries one, and a contained plugin cannot make it. A restored
    /// plugin had none until it was installed again.
    #[test]
    fn a_restored_plugin_has_its_logs_folder() {
        use crate::plugin_layout::{self, tests as layout};
        let house = layout::old_house();
        let summary = plugin_layout::migrate_all(&house.layout, &house.managed());
        assert!(summary.failed.is_empty(), "{summary:?}");
        let mut src = make_paths(&house.home, vec![]);
        src.plugins_store = Some(house.store());
        let bytes = build_zip(&src).unwrap();
        assert!(!zip_names(&bytes).iter().any(|n| n.contains("/logs/")));

        // Onto an empty host, and onto the house itself with the folder gone.
        let dst = tempdir().unwrap();
        let home = dst.path().canonicalize().unwrap();
        let mut paths = make_paths(&home, vec![]);
        paths.plugins_store = Some(crate::PluginConfigStore::for_home(&home));
        extract_restore(&paths, &bytes).unwrap();
        fs::remove_dir_all(house.home.join("plugins/plugin.hue/data/logs")).unwrap();
        let mut same_house = make_paths(&house.home, vec![]);
        same_house.plugins_store = Some(house.store());
        extract_restore(&same_house, &bytes).unwrap();
        for logs in [
            home.join("plugins/plugin.weather/data/logs"),
            home.join("plugins/plugin.zwave-2/data/logs"),
            house.home.join("plugins/plugin.hue/data/logs"),
        ] {
            assert!(logs.is_dir(), "{}", logs.display());
        }
        // Not for a plugin that has no folder here.
        assert!(!home.join("plugins/plugin.byhand").exists());
    }

    /// Bytes with no pattern to them, the same every run.
    fn noise(len: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    /// A large file that is compressed already (a video, an archive, a
    /// picture) goes into the backup as it is; deflating it again was the
    /// slowest thing a backup did, and saved nothing. Text and databases
    /// are deflated as before, and small files without a look.
    #[test]
    fn data_that_is_compressed_already_is_stored_as_it_is() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("plugins/plugin.a/data");
        fs::create_dir_all(data.join("config")).unwrap();
        fs::write(data.join("config/plugin.a.toml"), "x = 1\n").unwrap();
        let video = noise(1 << 20);
        let text = "{\"reading\": 21.5, \"room\": \"kitchen\"}\n".repeat(30_000);
        // Compressed in the middle only: still worth deflating.
        let mut mixed = text.clone().into_bytes();
        mixed[..100_000].copy_from_slice(&video[..100_000]);
        fs::write(data.join("clip.mp4"), &video).unwrap();
        fs::write(data.join("readings.json"), &text).unwrap();
        fs::write(data.join("mixed.bin"), &mixed).unwrap();
        fs::write(data.join("small.bin"), &video[..1000]).unwrap();
        let mut paths = make_paths(dir.path(), vec![]);
        paths.plugins_store = Some(crate::PluginConfigStore::for_home(dir.path()));
        let bytes = build_zip(&paths).unwrap();

        let mut archive = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let mut entry = |name: &str| {
            let mut file = archive
                .by_name(&format!("plugin-data/plugin.a/{name}"))
                .unwrap();
            let mut content = Vec::new();
            file.read_to_end(&mut content).unwrap();
            (file.compression(), content)
        };
        let (how, content) = entry("clip.mp4");
        assert_eq!(how, zip::CompressionMethod::Stored);
        assert_eq!(content, video);
        let (how, content) = entry("readings.json");
        assert_eq!(how, zip::CompressionMethod::Deflated);
        assert_eq!(content, text.as_bytes());
        let (how, content) = entry("mixed.bin");
        assert_eq!(how, zip::CompressionMethod::Deflated);
        assert_eq!(content, mixed);
        assert_eq!(entry("small.bin").0, zip::CompressionMethod::Deflated);
        // The whole archive is hardly larger than the one file in it that
        // does not shrink.
        assert!(bytes.len() < video.len() + 300_000, "{}", bytes.len());
    }
}
