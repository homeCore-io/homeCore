//! Targeted edits to homecore.toml from runtime API handlers.
//!
//! Uses `toml_edit` so the operator's comments, ordering, and
//! formatting are preserved across writes — we only touch the exact
//! field being changed. Writes go through a temp-file + rename to
//! avoid leaving a half-written config on a crash.

use std::path::Path;

use anyhow::{anyhow, Context, Result};

/// Persist the `enabled` flag for a single `[[plugins]]` entry,
/// matched by `id`. Fails if the file can't be parsed, no matching
/// entry is found, or the write fails. The matching entry's other
/// fields and surrounding TOML structure (other entries, comments,
/// section ordering) are left untouched.
/// Held from reading homecore.toml to writing it back. Each edit (a save in
/// Configuration, the temperature unit, a plugin turned on or off, the broker
/// opened) read the file, changed it and wrote it whole, so two at once kept
/// only the last one's change.
///
/// A std guard, not tokio's: it can't be held across an `.await` in a
/// handler, which is the point, since nothing between the read and the write
/// should wait on anything.
pub fn core_config_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held from reading a plugin's config file to writing it back, as
/// [`core_config_lock`] is for homecore.toml.
///
/// A save of a plugin's settings and a change of its log level each read the
/// file, changed it and wrote it whole, with nothing between them: two at
/// once (two saves, or a save and a log level) kept only the last one's
/// change. One lock for every plugin's file: each is held for a read and a
/// write, never across a wait.
pub fn plugin_config_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held by an install or update of a plugin for all of it, and by an
/// uninstall: one of them at a time, so an uninstall can't remove a plugin
/// from under the update that is putting it in place. A tokio lock, since
/// both wait (on a download, on the broker) while holding it.
pub fn plugin_install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

/// The lock on a plugin's config file that homeCore and the plugin share.
mod file_lock {
    use std::fs::File;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant, SystemTime};
    use tracing::warn;

    /// How long [`lock_plugin_config_file`] waits for the plugin. An edit holds
    /// the lock for one read and one write; longer means a holder that is stuck,
    /// and a save must not hang on it.
    pub(super) const WAIT: Duration = Duration::from_secs(2);

    /// How long a waiter pauses between tries: from this up to
    /// [`RETRY_SPREAD_MS`] more, picked anew each time. Waiters that all paused
    /// the same 10 ms fell in step with the holders, and one of them could
    /// find the lock taken at every try for the whole wait.
    const RETRY_MS: u64 = 5;

    /// See [`RETRY_MS`]: tries are 5 to 15 ms apart, 10 ms on average.
    const RETRY_SPREAD_MS: u64 = 10;

    /// A lock file not changed for this long was left by a holder that died:
    /// far above the milliseconds an edit takes, even on a slow disk.
    const STALE: Duration = Duration::from_secs(10);

    /// The lock file for the plugin config at `config`: `.<file name>.lock`
    /// beside it. The plugin SDKs use the same name (`config_file.rs` in the Rust
    /// SDK); change them together.
    pub fn plugin_config_lock_path(config: &Path) -> PathBuf {
        let name = config
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config".to_string());
        config.with_file_name(format!(".{name}.lock"))
    }

    /// Held with [`plugin_config_lock`](super::plugin_config_lock) from reading a
    /// plugin's config file to writing it back; dropping it lets the plugin in.
    #[must_use = "the lock is let go when this is dropped: keep it until the file is written"]
    #[derive(Debug)]
    pub struct PluginConfigFileLock {
        /// The lock file and the line this holder wrote in it, when the lock was
        /// taken.
        held: Option<(PathBuf, String)>,
    }

    impl PluginConfigFileLock {
        /// Whether the lock was taken. `false` after the logged fallback: the
        /// edit goes ahead unguarded.
        pub fn held(&self) -> bool {
            self.held.is_some()
        }

        /// Say the holder is still at work, by setting the lock file's time to
        /// now. An edit needs none of this; call it at least every 5 s from work
        /// that could hold the lock for seconds, or a waiter takes the lock for
        /// one left by a dead process. `false` (logged) when the lock is not
        /// held any more.
        pub fn refresh(&self) -> bool {
            let Some((at, line)) = &self.held else {
                return false;
            };
            if !still_own(at, line, "refreshed") {
                return false;
            }
            let touched = std::fs::OpenOptions::new()
                .write(true)
                .open(at)
                .and_then(|f| f.set_modified(SystemTime::now()));
            match touched {
                Ok(()) => true,
                Err(e) => {
                    warn!(
                        lock = %at.display(),
                        error = %e,
                        "Could not refresh the config lock file {} ({e}). If this edit runs for more than {} s in all, another writer takes the lock as left behind and one of the two changes can be lost",
                        at.display(),
                        STALE.as_secs()
                    );
                    false
                }
            }
        }
    }

    impl Drop for PluginConfigFileLock {
        fn drop(&mut self) {
            let Some((at, line)) = self.held.take() else {
                return;
            };
            if !still_own(&at, &line, "released") {
                return;
            }
            // On Windows a file someone has open (a waiter looking at it) can't
            // be deleted for that moment.
            let mut tries = 0;
            loop {
                match std::fs::remove_file(&at) {
                    Ok(()) => return,
                    Err(e) if e.kind() == ErrorKind::NotFound => return,
                    Err(e)
                        if cfg!(windows)
                            && e.kind() == ErrorKind::PermissionDenied
                            && tries < 5 =>
                    {
                        tries += 1;
                        pause();
                    }
                    Err(e) => {
                        warn!(
                            lock = %at.display(),
                            error = %e,
                            "Could not delete the config lock file {} ({e}). Other writers wait {} s and go ahead without the lock until it is {} s old, then take it over; it can be deleted by hand",
                            at.display(),
                            WAIT.as_secs(),
                            STALE.as_secs()
                        );
                        return;
                    }
                }
            }
        }
    }

    /// Whether the lock file at `at` still holds `line`, this holder's own. It
    /// does not after a waiter took the lock over as stale: the file is then
    /// someone else's (or gone) and must be left alone. Logged when not.
    fn still_own(at: &Path, line: &str, doing: &str) -> bool {
        match std::fs::read(at) {
            Ok(found) if found == line.as_bytes() => true,
            Ok(_) => {
                warn!(
                    lock = %at.display(),
                    "The config lock file {} is another writer's now: this one held it for over {} s and it was taken over as left behind. It is not {doing}; if both wrote the config, one of the two changes was lost",
                    at.display(),
                    STALE.as_secs()
                );
                false
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                warn!(
                    lock = %at.display(),
                    "The config lock file {} is gone before it was {doing}: it was taken over as left behind (this holder had it for over {} s) or deleted by hand. If another writer changed the config meanwhile, one of the two changes was lost",
                    at.display(),
                    STALE.as_secs()
                );
                false
            }
            Err(e) => {
                warn!(
                    lock = %at.display(),
                    error = %e,
                    "Could not read the config lock file {} to check it is still this writer's ({e}), so it is not {doing}. Other writers take it over once it is {} s old",
                    at.display(),
                    STALE.as_secs()
                );
                false
            }
        }
    }

    /// A number picked at random.
    fn random() -> u64 {
        use std::hash::{BuildHasher, Hasher};
        // Keyed at random per call; the standard library's only source of it.
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    }

    /// Sixteen hex digits no other holder has: what tells one lock from the
    /// next.
    fn unique() -> String {
        format!("{:016x}", random())
    }

    /// Pause before the next try at the lock.
    fn pause() {
        let ms = RETRY_MS + random() % (RETRY_SPREAD_MS + 1);
        std::thread::sleep(Duration::from_millis(ms));
    }

    /// The line a holder writes in its lock file.
    fn owner_line() -> String {
        let at_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("pid={} at_ms={at_ms} id={}\n", std::process::id(), unique())
    }

    /// Create the lock file, failing when it exists, and write `line` in it.
    fn create(at: &Path, line: &str) -> std::io::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file: File = opts.open(at)?;
        if let Err(e) = file.write_all(line.as_bytes()) {
            // Ours, and no use half-written: don't leave it in everyone's way.
            drop(file);
            if let Err(gone) = std::fs::remove_file(at) {
                warn!(
                    lock = %at.display(),
                    error = %gone,
                    "Could not delete the config lock file {} after failing to write it ({gone}); writers take it over once it is {} s old",
                    at.display(),
                    STALE.as_secs()
                );
            }
            return Err(e);
        }
        Ok(())
    }

    /// Whether a lock file last changed at `changed` was left behind. A time
    /// far ahead counts too: after the clock is set back, a dead holder's lock
    /// would otherwise stand until the clock caught up.
    fn is_stale(changed: SystemTime) -> bool {
        let apart = match SystemTime::now().duration_since(changed) {
            Ok(age) => age,
            Err(ahead) => ahead.duration(),
        };
        apart > STALE
    }

    /// Take the lock file at `at` out of the way if a dead holder left it.
    /// `true` when the lock may be free now and is worth trying at once.
    ///
    /// Deleting a lock that looks stale is not enough: of two waiters that both
    /// saw it stale, the second would delete the lock the first had made in its
    /// place a moment before. So the look and the delete are done by one waiter
    /// at a time, the one that could create the takeover file beside the lock,
    /// and it looks again once it has that.
    fn clear_if_stale(at: &Path) -> bool {
        match std::fs::metadata(at).and_then(|m| m.modified()) {
            Ok(changed) if is_stale(changed) => {}
            Ok(_) => return false,
            // Released since the try that found it.
            Err(e) if e.kind() == ErrorKind::NotFound => return true,
            // Can't tell its age: wait it out.
            Err(_) => return false,
        }
        let name = at
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let takeover = at.with_file_name(format!("{name}.takeover"));
        match create(&takeover, &owner_line()) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                // Another waiter is at it. Unless it died there: its takeover
                // file is then as old as a dead lock, and goes.
                let dead = std::fs::metadata(&takeover)
                    .and_then(|m| m.modified())
                    .map(is_stale)
                    .unwrap_or(false);
                if dead {
                    match std::fs::remove_file(&takeover) {
                        Ok(()) => warn!(
                            path = %takeover.display(),
                            "The file {} was over {} s old: a writer stopped in the middle of taking over a dead config lock. It is deleted",
                            takeover.display(),
                            STALE.as_secs()
                        ),
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) => warn!(
                            path = %takeover.display(),
                            error = %e,
                            "Could not delete {}, left by a writer that stopped in the middle of taking over a dead config lock ({e}). Until it is deleted the dead lock stands, and writers go ahead without the lock after waiting {} s",
                            takeover.display(),
                            WAIT.as_secs()
                        ),
                    }
                }
                return false;
            }
            // The lock's own folder, where creating the lock just found a file:
            // not expected, and the wait running out says what follows.
            Err(e) => {
                tracing::debug!(
                    path = %takeover.display(),
                    error = %e,
                    "Could not create {} to take over a dead config lock ({e}); trying again",
                    takeover.display()
                );
                return false;
            }
        }
        // The second look, now that no other waiter can be between its own look
        // and its delete.
        let cleared = match std::fs::metadata(at).and_then(|m| m.modified()) {
            Ok(changed) if is_stale(changed) => {
                let owner: String = std::fs::read(at)
                    .map(|b| {
                        String::from_utf8_lossy(&b)
                            .trim()
                            .chars()
                            .take(80)
                            .collect()
                    })
                    .unwrap_or_default();
                match std::fs::remove_file(at) {
                    Ok(()) => {
                        warn!(
                            lock = %at.display(),
                            owner = %owner,
                            "The config lock file {} was over {} s old: its holder ({owner}) stopped without releasing it. It is taken over",
                            at.display(),
                            STALE.as_secs()
                        );
                        true
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => true,
                    // Windows refuses while someone has it open; the next try
                    // sees.
                    Err(e) => {
                        tracing::debug!(
                            lock = %at.display(),
                            error = %e,
                            "Could not delete the dead config lock file {} ({e}); trying again",
                            at.display()
                        );
                        false
                    }
                }
            }
            // Another waiter took it over and holds it now.
            Ok(_) => false,
            Err(e) if e.kind() == ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if let Err(e) = std::fs::remove_file(&takeover) {
            if e.kind() != ErrorKind::NotFound {
                warn!(
                    path = %takeover.display(),
                    error = %e,
                    "Could not delete {} after taking over a dead config lock ({e}). Other writers delete it once it is {} s old; until then a dead lock is not taken over",
                    takeover.display(),
                    STALE.as_secs()
                );
            }
        }
        cleared
    }

    /// Take the lock a plugin takes when it rewrites its own config file.
    ///
    /// [`plugin_config_lock`](super::plugin_config_lock) keeps homeCore's own
    /// edits apart, but it is in this process only. A plugin that saves to its
    /// own file (hc-thermostat keeps each setpoint there) read it and wrote it
    /// whole in another process: at the same moment as a save here, whichever
    /// wrote last put back the other's old values. Both sides now hold a lock
    /// file beside the config from the read to the write. Take it after
    /// [`plugin_config_lock`](super::plugin_config_lock), never before, and never
    /// hold it across a wait.
    ///
    /// The lock is a file created exclusively, so that a plugin in any language
    /// can take it with its standard library (it was an advisory `flock` first,
    /// which Node.js does not have). The rules are in
    /// `docs/plugin-development.md` §6 and are the same in every SDK: one line
    /// in the file (`pid=<pid> at_ms=<unix ms> id=<16 hex digits>`), deleted to
    /// release, tried every 5 to 15 ms for 2 s, and a file not changed for 10 s is a
    /// dead holder's, deleted by one waiter at a time (the one that could
    /// create `.<name>.lock.takeover`) after a second look.
    ///
    /// Never fails: when the lock file can't be made, or the plugin holds it for
    /// more than two seconds, that is logged and the edit goes ahead without it,
    /// as it did before there was a lock.
    pub fn lock_plugin_config_file(config: &Path) -> PluginConfigFileLock {
        let at = plugin_config_lock_path(config);
        let line = owner_line();
        let started = Instant::now();
        loop {
            match create(&at, &line) {
                Ok(()) => {
                    return PluginConfigFileLock {
                        held: Some((at, line)),
                    }
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                // Windows says this of a file that is being deleted.
                Err(e) if cfg!(windows) && e.kind() == ErrorKind::PermissionDenied => {}
                Err(e) => {
                    warn!(
                        path = %config.display(),
                        lock = %at.display(),
                        error = %e,
                        "Could not create the lock file {} for the plugin config {} ({e}). The config is saved without it; if the plugin saves to the same file at this moment, one of the two changes can be lost. Check that the folder exists and can be written",
                        at.display(),
                        config.display()
                    );
                    return PluginConfigFileLock { held: None };
                }
            }
            if started.elapsed() >= WAIT {
                warn!(
                    path = %config.display(),
                    lock = %at.display(),
                    waited_ms = started.elapsed().as_millis() as u64,
                    "The plugin config {} has been locked by its plugin for over {} s, far longer than an edit takes. It is saved without the lock; if the plugin is still writing it, one of the two changes can be lost. A lock left by a plugin that died is taken over once it is {} s old",
                    config.display(),
                    WAIT.as_secs(),
                    STALE.as_secs()
                );
                return PluginConfigFileLock { held: None };
            }
            if !clear_if_stale(&at) {
                pause();
            }
        }
    }
}
pub use file_lock::{lock_plugin_config_file, plugin_config_lock_path, PluginConfigFileLock};

/// Read a plugin's config at `path`, lay `patch` over it by section, and
/// write it back, as one step no other edit of a plugin's config can land
/// in the middle of.
pub fn patch_plugin_config_file(path: &Path, patch: &serde_json::Value) -> Result<()> {
    let _edit = plugin_config_lock();
    let _file = lock_plugin_config_file(path);
    let current =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let next = apply_section_patch(&current, patch)?;
    write_atomic(path, next.as_bytes()).with_context(|| format!("write {}", path.display()))
}

pub fn persist_plugin_enabled(config_path: &Path, plugin_id: &str, enabled: bool) -> Result<()> {
    let _edit = core_config_lock();
    let content = std::fs::read_to_string(config_path)
        .with_context(|| format!("read {}", config_path.display()))?;

    let mut doc: toml_edit::DocumentMut = content
        .parse()
        .with_context(|| format!("parse {}", config_path.display()))?;

    // [[plugins]] is an array of tables. toml_edit exposes them as
    // ArrayOfTables under the top-level "plugins" key.
    let entries = doc
        .get_mut("plugins")
        .and_then(|v| v.as_array_of_tables_mut())
        .ok_or_else(|| anyhow!("[[plugins]] section not found in homecore.toml"))?;

    let mut matched = false;
    for table in entries.iter_mut() {
        let id_match = table
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s == plugin_id)
            .unwrap_or(false);

        if id_match {
            table["enabled"] = toml_edit::value(enabled);
            matched = true;
            break;
        }
    }

    if !matched {
        return Err(anyhow!(
            "plugin id {plugin_id:?} not found in [[plugins]] entries"
        ));
    }

    write_atomic(config_path, doc.to_string().as_bytes())
        .with_context(|| format!("write {}", config_path.display()))
}

/// Apply a structured per-section patch to a TOML document and
/// return the resulting text. The patch shape matches what the
/// admin UI's per-section Save buttons emit:
///
/// ```json
/// {
///   "server":   { "port": 8090 },
///   "battery":  { "threshold_pct": 25.0 },
///   "auth.admin_uds": { "enabled": true, "path": "/run/foo.sock" }
/// }
/// ```
///
/// Section names are top-level TOML table keys, with dotted keys
/// for nested tables (e.g. `auth.admin_uds`). For each section in
/// the patch, every field/value pair surgically replaces the
/// matching entry in the section, leaving comments + ordering +
/// other sections untouched. New fields are appended at the end of
/// the section.
///
/// Returns the new TOML string ready to write atomically.
pub fn apply_section_patch(current: &str, patch: &serde_json::Value) -> Result<String> {
    patch_sections(current, patch, true)
}

/// The same for a plugin's config, except that a section the file already
/// had stays when a patch empties it. homeCore's own sections all default
/// when absent; a plugin's may not (a section struct with no `#[serde(default)]`
/// parses from a bare header and fails without one), and comments above a
/// removed header went with it. A section the patch only made to hold a
/// `null` is still left out.
pub fn apply_plugin_patch(current: &str, patch: &serde_json::Value) -> Result<String> {
    patch_sections(current, patch, false)
}

fn patch_sections(current: &str, patch: &serde_json::Value, drop_emptied: bool) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = current
        .parse()
        .with_context(|| "parse current homecore.toml")?;

    let patch_obj = patch
        .as_object()
        .ok_or_else(|| anyhow!("patch must be a JSON object keyed by section name"))?;

    for (section_path, section_patch) in patch_obj {
        let fields = section_patch.as_object().ok_or_else(|| {
            anyhow!("patch[{section_path:?}] must be an object of field=value pairs")
        })?;

        let existed = section_exists(&doc, section_path);
        // Walk the dotted section path (e.g. "auth.admin_uds") to
        // get a mutable Table handle.
        let table = walk_to_table_mut(&mut doc, section_path)?;

        for (key, value) in fields {
            // `null` takes the key out — the only way a patch can say "back to
            // the default", or drop one entry of a name → value table such as
            // `[logging.targets]`. Absent already is the same thing.
            if value.is_null() {
                table.remove(key.as_str());
                continue;
            }
            let item = json_to_toml_item(value).with_context(|| {
                format!("section [{section_path}] field {key:?}: unsupported value type")
            })?;
            table[key.as_str()] = item;
        }
        // A section a patch leaves empty goes, rather than staying as a bare
        // header: it means what no section means, every field its default,
        // except where an empty one doesn't parse at all. `[location]` needs
        // its latitude and longitude, so clearing `temperature_unit` from a
        // file with no `[location]` used to leave one that stopped the next
        // start.
        if table.is_empty() && (drop_emptied || !existed) {
            remove_section(&mut doc, section_path);
        }
    }

    Ok(doc.to_string())
}

/// Replace an entire `[[section.name]]` array-of-tables with the
/// provided items.  `section_path` is a dotted parent path plus a
/// trailing leaf key (e.g. `"notify.channels"` → parent `notify`,
/// leaf `channels`), or a bare leaf for a top-level array
/// (`"thermostat"` → `[[thermostat]]`).  Each item must be a JSON
/// object whose values are primitives or arrays of primitives; nested
/// objects are rejected so callers don't accidentally smuggle an inline
/// table where an array-of-tables row is expected.
///
/// Existing rows are edited **in place**, matched by position: a value
/// that changes keeps its key's place, alignment and comments, and a
/// float stays a float when the new value is a whole number; keys an
/// item no longer has are removed. Rows beyond the existing ones are
/// appended, rows beyond the items are dropped. Comments and ordering of
/// *other* sections are untouched.
pub fn replace_array_of_tables(
    current: &str,
    section_path: &str,
    items: &[serde_json::Value],
) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = current
        .parse()
        .with_context(|| "parse current homecore.toml")?;

    let (parent, leaf) = match section_path.rsplit_once('.') {
        Some((parent_path, leaf)) => (walk_to_table_mut(&mut doc, parent_path)?, leaf),
        None => (doc.as_table_mut(), section_path),
    };
    if leaf.is_empty() {
        return Err(anyhow!("section path is empty"));
    }

    let objects = items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            item.as_object()
                .ok_or_else(|| anyhow!("items[{idx}] must be a JSON object (TOML table)"))
        })
        .collect::<Result<Vec<_>>>()?;

    if let Some(aot) = parent
        .get_mut(leaf)
        .and_then(|i| i.as_array_of_tables_mut())
    {
        for (idx, obj) in objects.iter().enumerate() {
            match aot.get_mut(idx) {
                Some(tbl) => update_row(tbl, obj).with_context(|| format!("items[{idx}]"))?,
                None => {
                    aot.push(new_row(obj).with_context(|| format!("items[{idx}]"))?);
                }
            }
        }
        while aot.len() > objects.len() {
            aot.remove(aot.len() - 1);
        }
        return Ok(doc.to_string());
    }

    let mut aot = toml_edit::ArrayOfTables::new();
    for (idx, obj) in objects.iter().enumerate() {
        aot.push(new_row(obj).with_context(|| format!("items[{idx}]"))?);
    }
    parent.remove(leaf);
    parent.insert(leaf, toml_edit::Item::ArrayOfTables(aot));
    Ok(doc.to_string())
}

/// The keys a row is read by, written first — as a hand-written file has
/// them — and the rest after, in order. JSON objects here keep no order of
/// their own, so a new row came out alphabetical: `api_token` before `name`.
const LEADING_KEYS: [&str; 3] = ["name", "id", "type"];

fn new_row(obj: &serde_json::Map<String, serde_json::Value>) -> Result<toml_edit::Table> {
    let mut tbl = toml_edit::Table::new();
    let leading = LEADING_KEYS.iter().filter_map(|k| obj.get_key_value(*k));
    let rest = obj
        .iter()
        .filter(|(k, _)| !LEADING_KEYS.contains(&k.as_str()));
    for (k, v) in leading.chain(rest) {
        let item =
            json_to_toml_item(v).with_context(|| format!("field {k:?}: unsupported value type"))?;
        tbl[k.as_str()] = item;
    }
    Ok(tbl)
}

/// One existing row made to say `obj`, keeping how it was written.
fn update_row(
    tbl: &mut toml_edit::Table,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let gone: Vec<String> = tbl
        .iter()
        .filter(|(k, item)| item.is_value() && !obj.contains_key(*k))
        .map(|(k, _)| k.to_string())
        .collect();
    for k in gone {
        tbl.remove(&k);
    }
    for (k, v) in obj {
        let item =
            json_to_toml_item(v).with_context(|| format!("field {k:?}: unsupported value type"))?;
        let toml_edit::Item::Value(mut value) = item else {
            continue;
        };
        match tbl.get_mut(k).and_then(|i| i.as_value_mut()) {
            Some(old) => {
                // 70.0 edited to 71 is 71.0: a float setting may refuse an integer.
                if let (toml_edit::Value::Float(_), toml_edit::Value::Integer(i)) = (&*old, &value)
                {
                    value = (*i.value() as f64).into();
                }
                if same_value(old, &value) {
                    continue;
                }
                *value.decor_mut() = old.decor().clone();
                *old = value;
            }
            None => {
                tbl[k.as_str()] = toml_edit::Item::Value(value);
            }
        }
    }
    Ok(())
}

fn same_value(a: &toml_edit::Value, b: &toml_edit::Value) -> bool {
    a.to_string().trim() == b.to_string().trim()
}

/// Walk a dotted section path (e.g. "auth.admin_uds") and return a
/// mutable handle to the table at the leaf. Creates intermediate
/// tables if missing.
/// Take the table at `section_path` out of its parent, if it is there.
fn section_exists(doc: &toml_edit::DocumentMut, section_path: &str) -> bool {
    let mut current: &toml_edit::Item = doc.as_item();
    for seg in section_path.split('.') {
        match current.get(seg) {
            Some(next) => current = next,
            None => return false,
        }
    }
    current.is_table_like()
}

fn remove_section(doc: &mut toml_edit::DocumentMut, section_path: &str) {
    let (parent, leaf) = match section_path.rsplit_once('.') {
        Some((p, l)) => (Some(p), l),
        None => (None, section_path),
    };
    let mut current: &mut toml_edit::Table = doc.as_table_mut();
    if let Some(p) = parent {
        for seg in p.split('.') {
            match current.get_mut(seg) {
                Some(toml_edit::Item::Table(t)) => current = t,
                _ => return,
            }
        }
    }
    current.remove(leaf);
}

fn walk_to_table_mut<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    section_path: &str,
) -> Result<&'a mut toml_edit::Table> {
    let segments: Vec<&str> = section_path.split('.').collect();

    let mut current: &mut toml_edit::Table = doc.as_table_mut();
    for seg in segments {
        // A table made only to hold what's beneath it is implicit, so a
        // `[notify]` with nothing of its own isn't written out as one.
        let item = current.entry(seg).or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        });
        match item {
            toml_edit::Item::Table(t) => current = t,
            other => {
                return Err(anyhow!(
                    "section path {section_path:?} crosses non-table at {seg:?}: {other:?}"
                ))
            }
        }
    }
    Ok(current)
}

/// Translate a JSON value into a toml_edit Item suitable for direct
/// assignment. Supports strings, booleans, numbers (integer +
/// floating), and arrays-of-the-same. Objects (nested tables in
/// the patch) aren't supported here — use a dotted section path
/// instead.
fn json_to_toml_item(v: &serde_json::Value) -> Result<toml_edit::Item> {
    use serde_json::Value as J;
    let value: toml_edit::Value = match v {
        J::Null => return Err(anyhow!("null is not a valid TOML value")),
        J::Bool(b) => (*b).into(),
        J::String(s) => s.as_str().into(),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into()
            } else if let Some(f) = n.as_f64() {
                f.into()
            } else {
                return Err(anyhow!("unrepresentable JSON number: {n}"));
            }
        }
        J::Array(arr) => {
            let mut a = toml_edit::Array::new();
            for elem in arr {
                let item = json_to_toml_item(elem)?;
                if let toml_edit::Item::Value(v) = item {
                    a.push(v);
                } else {
                    return Err(anyhow!("array elements must be primitives"));
                }
            }
            a.into()
        }
        J::Object(_) => {
            return Err(anyhow!(
                "nested objects in patch values not supported — use dotted section path"
            ))
        }
    };
    Ok(toml_edit::Item::Value(value))
}

/// Write `bytes` to `path` via a sibling tmp file + rename, so a crash
/// mid-write can never leave the destination half-populated.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    // Use a deterministic-ish suffix (process pid + nanos) rather than
    // a random crate dep — this is just for atomic-write, not security.
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{}.tmp.{pid}.{nanos}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("homecore.toml")
    ));

    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        // Config files carry secrets (a plugin's minted broker password, a
        // cloud account's): a new one is the owner's only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        // One that exists keeps the permissions it was given.
        if let Ok(meta) = std::fs::metadata(path) {
            f.set_permissions(meta.permissions())?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
    }

    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod plugin_config_lock_tests {
    use super::*;

    /// A save of a plugin's settings and a change of its log level each read
    /// the file and wrote it whole: at once, one of the changes was lost.
    #[test]
    fn edits_of_a_plugin_config_made_at_once_all_land() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.toml");
        std::fs::write(&path, "[logging]\nlevel = \"info\"\n").unwrap();
        std::thread::scope(|s| {
            for n in 0..16 {
                let path = &path;
                s.spawn(move || {
                    let patch = serde_json::json!({ format!("s{n}"): { "set": true } });
                    patch_plugin_config_file(path, &patch).unwrap();
                });
            }
        });
        let doc: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for n in 0..16 {
            assert_eq!(
                doc.get(format!("s{n}")).and_then(|s| s.get("set")),
                Some(&toml::Value::Boolean(true)),
                "edit {n} was lost"
            );
        }
        assert_eq!(doc["logging"]["level"].as_str(), Some("info"));
    }

    /// The Rust SDK pins the same name in `config_file.rs`: a plugin and
    /// homeCore that lock different files lock nothing.
    #[test]
    fn the_lock_file_is_the_one_the_plugin_sdk_uses() {
        assert_eq!(
            plugin_config_lock_path(Path::new("/srv/hc/config/plugins/thermostat.toml")),
            Path::new("/srv/hc/config/plugins/.thermostat.toml.lock")
        );
    }

    /// Take the lock as a plugin's SDK does: by the steps every
    /// implementation shares, with none of this module's code.
    fn take_by_hand(config: &Path, line: &str) {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(plugin_config_lock_path(config))
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
    }

    /// Make the lock file look last changed `secs` ago.
    fn age_lock(config: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(plugin_config_lock_path(config))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
            .unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A plugin rewriting its own config (a thermostat's setpoint) while a
    /// save here was under way: each read the file and wrote it whole, and
    /// the lock here was in this process only, so one change was lost. Here
    /// the "plugin" holds the lock file as an SDK does across its read and
    /// write; the save waits for it and is laid over what the plugin wrote.
    #[test]
    fn a_save_waits_for_the_plugin_rewriting_its_own_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.toml");
        std::fs::write(
            &path,
            "[logging]\nlevel = \"info\"\n\n[heat]\nsetpoint = 18\n",
        )
        .unwrap();

        take_by_hand(&path, "pid=1 at_ms=1 id=00000000000000aa\n");
        let plugin_read = std::fs::read_to_string(&path).unwrap();

        let save = {
            let path = path.clone();
            std::thread::spawn(move || {
                let patch = serde_json::json!({ "logging": { "level": "debug" } });
                patch_plugin_config_file(&path, &patch).unwrap();
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!save.is_finished(), "the save did not wait for the plugin");
        std::fs::write(&path, plugin_read.replace("setpoint = 18", "setpoint = 21")).unwrap();
        std::fs::remove_file(plugin_config_lock_path(&path)).unwrap();
        save.join().unwrap();

        let doc: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["logging"]["level"].as_str(), Some("debug"));
        assert_eq!(doc["heat"]["setpoint"].as_integer(), Some(21));
        assert_eq!(names(dir.path()), vec!["plugin.toml".to_string()]);
    }

    /// The lock was an advisory `flock`, which a Node.js plugin has no way
    /// to take. It is a file made exclusively now, holding one line; this
    /// pins that line, which the SDKs pin in tests of their own, and that
    /// letting go deletes the file.
    #[test]
    fn the_lock_is_a_file_with_the_holders_line_deleted_on_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.toml");
        let held = lock_plugin_config_file(&path);
        assert!(held.held());
        let line = std::fs::read_to_string(plugin_config_lock_path(&path)).unwrap();
        let rest = line
            .strip_prefix(&format!("pid={} at_ms=", std::process::id()))
            .unwrap_or_else(|| panic!("the line: {line:?}"));
        let (at_ms, id) = rest.split_once(" id=").expect("an id");
        assert!(at_ms.parse::<u64>().unwrap() > 1_700_000_000_000);
        let id = id.strip_suffix('\n').expect("one line");
        assert_eq!(id.len(), 16);
        assert!(id
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(plugin_config_lock_path(&path))
                .unwrap()
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
        drop(held);
        assert_eq!(names(dir.path()), Vec::<String>::new());
    }

    /// A plugin that holds its lock too long does not hang a save: after the
    /// wait the save goes ahead without the lock (and says so in the log),
    /// and the plugin's lock is left as it was.
    #[test]
    fn a_save_gives_up_on_a_lock_held_too_long() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.toml");
        std::fs::write(&path, "[logging]\nlevel = \"info\"\n").unwrap();
        take_by_hand(&path, "pid=1 at_ms=1 id=00000000000000bb\n");
        let started = std::time::Instant::now();
        let patch = serde_json::json!({ "logging": { "level": "debug" } });
        patch_plugin_config_file(&path, &patch).unwrap();
        assert!(started.elapsed() >= file_lock::WAIT);
        assert!(started.elapsed() < file_lock::WAIT + std::time::Duration::from_secs(2));
        assert!(std::fs::read_to_string(&path).unwrap().contains("debug"));
        assert_eq!(
            std::fs::read_to_string(plugin_config_lock_path(&path)).unwrap(),
            "pid=1 at_ms=1 id=00000000000000bb\n"
        );
    }

    /// A plugin that died holding the lock left its lock file for good. One
    /// not changed for ten seconds is taken over at once, by one waiter at a
    /// time, so every save made then lands; nothing is left beside the
    /// config afterwards.
    #[test]
    fn a_lock_left_by_a_dead_plugin_is_taken_over_by_one_save_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.toml");
        std::fs::write(&path, "").unwrap();
        take_by_hand(&path, "pid=999999 at_ms=1 id=00000000000000cc\n");
        age_lock(&path, 11);
        let started = std::time::Instant::now();
        std::thread::scope(|s| {
            for n in 0..6 {
                let path = &path;
                s.spawn(move || {
                    // The file lock alone: `patch_plugin_config_file` would
                    // keep these apart with the lock inside this process.
                    let held = lock_plugin_config_file(path);
                    assert!(held.held());
                    let text = std::fs::read_to_string(path).unwrap();
                    write_atomic(path, format!("{text}k{n} = true\n").as_bytes()).unwrap();
                });
            }
        });
        assert!(started.elapsed() < file_lock::WAIT);
        let text = std::fs::read_to_string(&path).unwrap();
        for n in 0..6 {
            assert!(
                text.contains(&format!("k{n} = true\n")),
                "edit {n} was lost"
            );
        }
        assert_eq!(names(dir.path()), vec!["plugin.toml".to_string()]);
    }

    /// Of several waiters that all saw a dead lock, the second used to
    /// take away the lock the first had just made in its place. Only the
    /// waiter that could create the takeover file may delete a dead lock:
    /// while another's is there the dead lock stands, and one left by a
    /// waiter that died itself is cleared away with it.
    #[test]
    fn a_dead_lock_is_taken_over_by_whoever_has_the_takeover_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let takeover = dir.path().join(".config.toml.lock.takeover");
        take_by_hand(&path, "pid=999999 at_ms=1 id=00000000000000ff\n");
        age_lock(&path, 11);
        std::fs::write(&takeover, "pid=999998 at_ms=1 id=00000000000000fe\n").unwrap();
        assert!(!lock_plugin_config_file(&path).held());
        assert_eq!(
            std::fs::read_to_string(plugin_config_lock_path(&path)).unwrap(),
            "pid=999999 at_ms=1 id=00000000000000ff\n"
        );

        age_lock(&path, 11);
        std::fs::File::options()
            .write(true)
            .open(&takeover)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(11))
            .unwrap();
        let started = std::time::Instant::now();
        let held = lock_plugin_config_file(&path);
        assert!(held.held());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(!takeover.exists());
        drop(held);
        assert!(!plugin_config_lock_path(&path).exists());
    }

    /// A save that held on past ten seconds and had its lock taken over
    /// must not delete the lock of the plugin that has it now; one that
    /// says it is still at work keeps its lock.
    #[test]
    fn a_lock_taken_over_is_left_alone_and_a_refreshed_one_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.toml");
        let slow = lock_plugin_config_file(&path);
        age_lock(&path, 11);
        assert!(slow.refresh());
        let line = std::fs::read_to_string(plugin_config_lock_path(&path)).unwrap();
        age_lock(&path, 11);
        let next = lock_plugin_config_file(&path);
        assert!(next.held());
        let theirs = std::fs::read_to_string(plugin_config_lock_path(&path)).unwrap();
        assert_ne!(theirs, line);
        assert!(!slow.refresh());
        drop(slow);
        assert_eq!(
            std::fs::read_to_string(plugin_config_lock_path(&path)).unwrap(),
            theirs
        );
        drop(next);
        assert!(!plugin_config_lock_path(&path).exists());
    }

    /// The lock has to hold against a plugin in another process and another
    /// language: a Python process takes it by the shared steps with nothing
    /// but its standard library. homeCore waits while it holds, and then
    /// both count up in one file, each under the lock; no count is lost.
    #[test]
    fn a_plugin_in_another_language_shares_the_lock() {
        use std::io::BufRead;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("count.toml");
        std::fs::write(&path, "0").unwrap();
        let spawned = std::process::Command::new("python3")
            .arg("-c")
            .arg(PEER)
            .arg(&path)
            .arg("40")
            .stdout(std::process::Stdio::piped())
            .spawn();
        let mut peer = match spawned {
            Ok(peer) => peer,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("SKIPPED: no python3 on this machine to take the lock from");
                return;
            }
            Err(e) => panic!("python3: {e}"),
        };
        let mut said = String::new();
        std::io::BufReader::new(peer.stdout.take().unwrap())
            .read_line(&mut said)
            .unwrap();
        assert_eq!(said.trim(), "held");
        let started = std::time::Instant::now();
        let first = lock_plugin_config_file(&path);
        assert!(first.held());
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(150),
            "did not wait for the other process: {:?}",
            started.elapsed()
        );
        drop(first);
        for _ in 0..40 {
            let held = lock_plugin_config_file(&path);
            assert!(held.held());
            let n: u32 = std::fs::read_to_string(&path)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            write_atomic(&path, (n + 1).to_string().as_bytes()).unwrap();
            drop(held);
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        assert!(peer.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "80");
    }

    /// The plugin of the test above: the lock taken by the shared steps
    /// alone, waiting while the file exists.
    const PEER: &str = r#"
import os, sys, time
cfg, n = sys.argv[1], int(sys.argv[2])
d, b = os.path.split(cfg)
lock = os.path.join(d, "." + b + ".lock")
def take():
    while True:
        try:
            fd = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            break
        except FileExistsError:
            time.sleep(0.01)
    os.write(fd, b"pid=%d at_ms=%d id=%016x\n" % (os.getpid(), int(time.time() * 1000), 7))
    os.close(fd)
take()
print("held", flush=True)
time.sleep(0.4)
os.unlink(lock)
for _ in range(n):
    take()
    with open(cfg) as f:
        v = int(f.read().strip() or 0)
    with open(cfg + ".peer", "w") as f:
        f.write(str(v + 1))
    os.replace(cfg + ".peer", cfg)
    os.unlink(lock)
    time.sleep(0.003)
"#;

    /// An uninstall waits for the install or update that is running.
    #[tokio::test]
    async fn an_uninstall_waits_for_a_running_install() {
        let installing = plugin_install_lock().lock().await;
        assert!(plugin_install_lock().try_lock().is_err());
        drop(installing);
    }
}

#[cfg(test)]
mod tests {
    /// A plugin's config holds the broker password core minted for it (and
    /// often a cloud account's): a new file is the owner's alone, and one
    /// an operator locked down stays locked down when rewritten.
    #[cfg(unix)]
    #[test]
    fn a_config_written_holds_secrets_so_others_cant_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let new = dir.path().join("plugins").join("plugin.hue.toml");
        super::write_atomic(&new, b"[homecore]\npassword = \"s\"\n").unwrap();
        assert_eq!(mode(&new), 0o600);

        let kept = dir.path().join("homecore.toml");
        std::fs::write(&kept, b"x").unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o640)).unwrap();
        super::write_atomic(&kept, b"y").unwrap();
        assert_eq!(mode(&kept), 0o640);
    }

    #[test]
    fn clearing_a_key_from_a_section_that_is_not_there_adds_no_section() {
        let before = "[server]\nport = 8080\n";
        let after = super::apply_section_patch(
            before,
            &serde_json::json!({ "location": { "temperature_unit": null } }),
        )
        .unwrap();
        assert!(!after.contains("[location]"), "{after}");
        // And it still parses as a config.
        let _: toml::Value = toml::from_str(&after).unwrap();
    }

    #[test]
    fn clearing_the_last_key_removes_the_section_but_keeps_one_with_more() {
        let only_unit = "[location]\ntemperature_unit = \"°F\"\n";
        let patch = serde_json::json!({ "location": { "temperature_unit": null } });
        let after = super::apply_section_patch(only_unit, &patch).unwrap();
        assert!(!after.contains("[location]"), "{after}");

        let with_place =
            "[location]\nlatitude = 38.9\nlongitude = -77.0\ntemperature_unit = \"°F\"\n";
        let after = super::apply_section_patch(with_place, &patch).unwrap();
        let v: toml::Value = toml::from_str(&after).unwrap();
        assert_eq!(v["location"]["latitude"].as_float(), Some(38.9));
        assert!(v["location"].get("temperature_unit").is_none());
    }

    #[test]
    fn a_plugin_section_a_patch_empties_stays() {
        let before = "# the bridge\n[bridge]\ntoken = \"x\"\n";
        let patch = serde_json::json!({ "bridge": { "token": null } });
        let after = super::apply_plugin_patch(before, &patch).unwrap();
        assert!(after.contains("# the bridge\n[bridge]"), "{after}");
        // One the patch would only have made is still not written.
        let patch = serde_json::json!({ "other": { "x": null } });
        let after = super::apply_plugin_patch(before, &patch).unwrap();
        assert!(!after.contains("[other]"), "{after}");
    }

    #[test]
    fn a_nested_section_left_empty_leaves_no_empty_parent_header() {
        let after = super::apply_section_patch(
            "[server]\nport = 8080\n",
            &serde_json::json!({ "auth.admin_uds": { "enabled": null } }),
        )
        .unwrap();
        assert!(!after.contains("[auth"), "{after}");
    }

    use super::*;

    fn make_temp_config(content: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut f = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    #[test]
    fn flips_enabled_preserving_other_fields() {
        let f = make_temp_config(
            r#"
[server]
host = "0.0.0.0"

[[plugins]]
id      = "hc-hue"
binary  = "/usr/local/bin/hc-hue"
config  = "config/hc-hue/config.toml"
enabled = false

[[plugins]]
id      = "hc-sonos"
binary  = "/usr/local/bin/hc-sonos"
config  = "config/hc-sonos/config.toml"
enabled = false
"#,
        );

        persist_plugin_enabled(f.path(), "hc-hue", true).unwrap();
        let after = std::fs::read_to_string(f.path()).unwrap();

        assert!(after.contains("id      = \"hc-hue\""));
        assert!(after.contains("enabled = true")); // hue flipped
        assert!(after.contains("id      = \"hc-sonos\""));
        // Sonos still false — only the matching entry was touched.
        assert_eq!(after.matches("enabled = false").count(), 1);
        // Server section still present and untouched.
        assert!(after.contains("[server]"));
        assert!(after.contains("host = \"0.0.0.0\""));
    }

    #[test]
    fn preserves_standalone_comments() {
        let f = make_temp_config(
            r#"
# This is the appliance flavor.

[[plugins]]
# Philips Hue plugin
id      = "hc-hue"
binary  = "/usr/local/bin/hc-hue"
config  = "config/hc-hue/config.toml"
enabled = false
"#,
        );

        persist_plugin_enabled(f.path(), "hc-hue", true).unwrap();
        let after = std::fs::read_to_string(f.path()).unwrap();

        // Standalone comments and other fields survive.
        assert!(after.contains("# This is the appliance flavor."));
        assert!(after.contains("# Philips Hue plugin"));
        assert!(after.contains("binary  = \"/usr/local/bin/hc-hue\""));
        assert!(after.contains("enabled = true"));

        // Note: inline trailing comments on the line being edited are
        // dropped — toml_edit's value replacement resets the
        // suffix decor. We accept that limitation; standalone comments
        // (the more common style in seeded configs) are preserved.
    }

    #[test]
    fn errors_when_plugin_id_missing() {
        let f = make_temp_config(
            r#"
[[plugins]]
id      = "hc-hue"
enabled = false
"#,
        );

        let err = persist_plugin_enabled(f.path(), "hc-mystery", true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("hc-mystery"));
    }

    #[test]
    fn apply_patch_replaces_field_in_existing_section() {
        let input = r#"
[server]
host = "0.0.0.0"
port = 8080

[battery]
threshold_pct    = 20.0
recover_band_pct = 5.0
"#;
        let patch = serde_json::json!({ "battery": { "threshold_pct": 25.5 } });
        let after = apply_section_patch(input, &patch).unwrap();

        // toml_edit may preserve the original key-padding from the source
        // document, so don't assert exact spacing. Match the value plus
        // the surrounding section context.
        assert!(after.contains("threshold_pct"));
        assert!(after.contains("25.5"));
        assert!(!after.contains("20.0")); // old value gone
        assert!(after.contains("recover_band_pct"));
        assert!(after.contains("5.0"));
        assert!(after.contains("[server]"));
        assert!(after.contains("port = 8080"));
    }

    #[test]
    fn apply_patch_dotted_section_path() {
        let input = r#"
[auth]
token_expiry_hours = 24

[auth.admin_uds]
enabled = false
path    = "/run/homecore/admin.sock"
"#;
        let patch = serde_json::json!({
            "auth.admin_uds": { "enabled": true }
        });
        let after = apply_section_patch(input, &patch).unwrap();

        assert!(after.contains("enabled = true"));
        assert!(after.contains(r#"path    = "/run/homecore/admin.sock""#));
        assert!(after.contains("token_expiry_hours = 24"));
    }

    #[test]
    fn apply_patch_creates_missing_section() {
        let input = r#"
[server]
port = 8080
"#;
        let patch = serde_json::json!({
            "battery": { "threshold_pct": 20.0 }
        });
        let after = apply_section_patch(input, &patch).unwrap();
        assert!(after.contains("[battery]"));
        assert!(after.contains("threshold_pct = 20.0"));
    }

    #[test]
    fn apply_patch_handles_arrays() {
        let input = r#"
[auth]
whitelist = []
"#;
        let patch = serde_json::json!({
            "auth": { "whitelist": ["127.0.0.1/32", "::1/128"] }
        });
        let after = apply_section_patch(input, &patch).unwrap();
        assert!(after.contains(r#""127.0.0.1/32""#));
        assert!(after.contains(r#""::1/128""#));
    }

    #[test]
    fn apply_patch_null_removes_a_key_and_keeps_the_rest() {
        let input = "[logging]\nlevel = \"info\"\n\n[logging.targets]\n# noisy\nhc_core = \"debug\"\nrumqttd = \"warn\"\n";
        let patch = serde_json::json!({
            "logging.targets": { "hc_core": null, "hc_api": "trace", "gone_already": null }
        });
        let after = apply_section_patch(input, &patch).unwrap();
        assert!(!after.contains("hc_core"), "{after}");
        assert!(after.contains(r#"rumqttd = "warn""#), "{after}");
        assert!(after.contains(r#"hc_api = "trace""#), "{after}");
        assert!(after.contains(r#"level = "info""#), "{after}");
    }

    #[test]
    fn apply_patch_rejects_nested_objects() {
        let input = "";
        let patch = serde_json::json!({
            "server": { "nested": { "no": "good" } }
        });
        assert!(apply_section_patch(input, &patch).is_err());
    }

    #[test]
    fn replace_aot_edits_existing_rows_in_place() {
        let input = r#"[logging]
level = "info"

# The office's
[[thermostat]]
id                 = "office"
setpoint           = 70.0   # winter
hysteresis         = 1.0

[[thermostat]]
id       = "den"
setpoint = 68.0
"#;
        let items = vec![serde_json::json!({ "id": "office", "setpoint": 71, "hysteresis": 1.0 })];
        let after = replace_array_of_tables(input, "thermostat", &items).unwrap();
        assert!(after.contains("# The office's"), "{after}");
        assert!(after.contains("id                 = \"office\""), "{after}");
        assert!(
            after.contains("setpoint           = 71.0   # winter"),
            "{after}"
        );
        assert!(
            !after.contains("den"),
            "a row the items no longer have goes: {after}"
        );
        assert!(after.starts_with("[logging]"));
        let parsed: toml::Value = toml::from_str(&after).unwrap();
        assert_eq!(parsed["thermostat"][0]["setpoint"].as_float(), Some(71.0));
    }

    #[test]
    fn replace_aot_adds_rows_and_drops_keys() {
        let input = "[[thermostat]]\nid = \"a\"\nmode = \"heat\"\n";
        let items = vec![
            serde_json::json!({ "id": "a" }),
            serde_json::json!({ "id": "b", "mode": "cool" }),
        ];
        let after = replace_array_of_tables(input, "thermostat", &items).unwrap();
        let parsed: toml::Value = toml::from_str(&after).unwrap();
        assert!(parsed["thermostat"][0].get("mode").is_none());
        assert_eq!(parsed["thermostat"][1]["mode"].as_str(), Some("cool"));
    }

    #[test]
    fn replace_aot_writes_proper_array_of_tables() {
        let input = r#"
[server]
port = 8080

[notify]
default_channel = "phone"

[[notify.channels]]
name = "old"
type = "pushover"
api_token = "obsolete"
user_key = "obsolete"
"#;
        let items = vec![
            serde_json::json!({
                "name": "phone",
                "type": "pushover",
                "api_token": "atok",
                "user_key": "ukey"
            }),
            serde_json::json!({
                "name": "ops",
                "type": "telegram",
                "bot_token": "bot",
                "chat_id": "12345"
            }),
        ];
        let after = replace_array_of_tables(input, "notify.channels", &items).unwrap();

        // Old entry replaced.
        assert!(!after.contains("obsolete"));
        // Two new entries present as proper [[notify.channels]] tables.
        assert_eq!(after.matches("[[notify.channels]]").count(), 2);
        assert!(after.contains(r#"name = "phone""#));
        assert!(after.contains(r#"type = "pushover""#));
        assert!(after.contains(r#"api_token = "atok""#));
        assert!(after.contains(r#"name = "ops""#));
        assert!(after.contains(r#"chat_id = "12345""#));
        // Sibling section untouched.
        assert!(after.contains(r#"default_channel = "phone""#));
        assert!(after.contains("[server]"));
        assert!(after.contains("port = 8080"));
    }

    #[test]
    fn a_section_a_patch_makes_still_has_its_header() {
        let after = apply_section_patch(
            "[server]\nport = 8080\n",
            &serde_json::json!({ "alerts": { "notify_channel": "all" } }),
        )
        .unwrap();
        assert!(after.contains("[alerts]"), "{after}");
        let parsed: toml::Value = toml::from_str(&after).unwrap();
        assert_eq!(parsed["alerts"]["notify_channel"].as_str(), Some("all"));
        let after = apply_section_patch(
            "",
            &serde_json::json!({ "logging.targets": { "hc_core": "debug" } }),
        )
        .unwrap();
        let parsed: toml::Value = toml::from_str(&after).unwrap();
        assert_eq!(
            parsed["logging"]["targets"]["hc_core"].as_str(),
            Some("debug")
        );
    }

    #[test]
    fn a_new_row_starts_with_its_name_and_type() {
        let items = vec![serde_json::json!({
            "user_key": "u", "api_token": "t", "type": "pushover", "name": "phone"
        })];
        let after = replace_array_of_tables("", "notify.channels", &items).unwrap();
        let at = |k: &str| after.find(k).unwrap();
        assert!(at("name =") < at("type =") && at("type =") < at("api_token ="));
        assert!(at("api_token =") < at("user_key ="));
    }

    #[test]
    fn a_section_made_only_to_hold_rows_isnt_written_empty() {
        let after =
            replace_array_of_tables("[server]\nport = 8080\n", "notify.channels", &[]).unwrap();
        assert!(!after.contains("[notify]"), "{after}");
        let items = vec![serde_json::json!({ "name": "p", "type": "pushover" })];
        let after =
            replace_array_of_tables("[server]\nport = 8080\n", "notify.channels", &items).unwrap();
        assert!(after.contains("[[notify.channels]]"));
        assert!(!after.contains("\n[notify]\n"), "{after}");
    }

    #[test]
    fn replace_aot_handles_empty_items_list() {
        let input = r#"
[notify]

[[notify.channels]]
name = "doomed"
type = "pushover"
api_token = "x"
user_key = "y"
"#;
        let after = replace_array_of_tables(input, "notify.channels", &[]).unwrap();
        assert!(!after.contains("doomed"));
        assert!(!after.contains("[[notify.channels]]"));
        assert!(after.contains("[notify]"));
    }

    #[test]
    fn replace_aot_creates_section_when_missing() {
        let input = r#"
[server]
port = 8080
"#;
        let items = vec![serde_json::json!({
            "name": "phone",
            "type": "pushover",
            "api_token": "t",
            "user_key": "u"
        })];
        let after = replace_array_of_tables(input, "notify.channels", &items).unwrap();
        assert!(after.contains("[[notify.channels]]"));
        assert!(after.contains(r#"name = "phone""#));
    }

    #[test]
    fn replace_aot_rejects_nested_objects() {
        let input = "";
        let items = vec![serde_json::json!({
            "name": "x",
            "nested": { "no": "good" }
        })];
        assert!(replace_array_of_tables(input, "notify.channels", &items).is_err());
    }

    #[test]
    fn errors_when_no_plugins_section() {
        let f = make_temp_config(
            r#"
[server]
host = "0.0.0.0"
"#,
        );

        let err = persist_plugin_enabled(f.path(), "hc-hue", true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("[[plugins]]"));
    }
}
