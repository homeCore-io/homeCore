//! Changing the plugin's own config file without undoing homeCore's change.
//!
//! homeCore writes a plugin's config file too: a save in the plugin's
//! settings, its log level, a broker password minted for it. A plugin that
//! saves something there itself (hc-thermostat keeps each setpoint) read the
//! file, changed it and wrote it whole, and so did homeCore, with nothing
//! between the two processes: when both did it at once, whichever wrote last
//! put back the other's old values, and one change was lost without a word.
//!
//! Both sides now hold a lock from reading the file to writing it back. Take
//! it with [`lock`], read, change, write with [`write`], and drop the guard:
//!
//! ```no_run
//! # fn main() -> std::io::Result<()> {
//! let path = std::path::Path::new("config/config.toml");
//! let _held = plugin_sdk_rs::config_file::lock(path);
//! let text = std::fs::read_to_string(path)?;
//! let changed = text.replace("old", "new");
//! plugin_sdk_rs::config_file::write(path, changed.as_bytes())?;
//! # Ok(()) }
//! ```
//!
//! # The lock
//!
//! The lock is a file, so that a plugin in any language can take it with its
//! standard library alone (it was an advisory `flock` first, which Node.js
//! does not have). The rules, the same in homeCore (`config_writer.rs` in
//! hc-api) and in every SDK; `docs/plugin-development.md` §6 is the spec:
//!
//! - **Name**: `.<config file name>.lock` beside the config ([`lock_path`]).
//! - **Take**: create it, failing if it exists (`create_new`), and write one
//!   line, `pid=<pid> at_ms=<unix ms> id=<16 hex digits>\n`. Whoever created
//!   it holds the lock. The line is for people and for the holder to know
//!   its own lock again; nothing else reads it.
//! - **Release**: delete it, if it still holds the holder's own line.
//! - **Wait**: when it exists, try again after 5 to 15 ms (picked at random
//!   each time) for up to 2 s, then log a warning and go ahead without it.
//! - **Stale**: a lock file changed more than 10 s ago (or dated more than
//!   10 s ahead) was left by a holder that died. A waiter that sees one
//!   creates `.<name>.lock.takeover` the same exclusive way, so that one
//!   waiter at a time is here; looks at the lock again; deletes it if it is
//!   still stale; deletes the takeover file; and tries to create the lock
//!   like anyone else. A takeover file that is itself 10 s old is deleted.
//! - **Holding long**: an edit holds the lock for milliseconds. A holder
//!   that could take seconds calls [`ConfigLock::refresh`] at least every
//!   5 s, which sets the file's time to now.

use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use tracing::warn;

/// How long [`lock`] waits for the other side. Each holds it for one read
/// and one write, a few milliseconds; longer than this means a holder that
/// is stuck, and waiting on it would hang the plugin's command handling.
const WAIT: Duration = Duration::from_secs(2);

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

/// The lock file for the config file at `config`: `.<file name>.lock` beside
/// it (`config/.config.toml.lock`). homeCore uses the same.
pub fn lock_path(config: &Path) -> PathBuf {
    let name = config
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    config.with_file_name(format!(".{name}.lock"))
}

/// Held from reading the config file to writing it back. Dropping it lets
/// the next one in.
#[must_use = "the lock is let go when this is dropped: keep it until the file is written"]
#[derive(Debug)]
pub struct ConfigLock {
    /// The lock file and the line this holder wrote in it, when the lock was
    /// taken.
    held: Option<(PathBuf, String)>,
}

impl ConfigLock {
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

impl Drop for ConfigLock {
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
                Err(e) if cfg!(windows) && e.kind() == ErrorKind::PermissionDenied && tries < 5 => {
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
/// next, and names the file a write is made in beside the config.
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

/// Take the lock for the config file at `config`, waiting up to two seconds
/// for homeCore (or another task of this plugin) to finish its own edit.
///
/// Never fails: when the lock file cannot be made, or the other side holds
/// it too long, that is logged and the returned guard holds nothing, so the
/// edit still happens, as it did before there was a lock. This blocks for
/// the wait; the file work around it blocks as well.
pub fn lock(config: &Path) -> ConfigLock {
    let at = lock_path(config);
    let line = owner_line();
    let started = Instant::now();
    loop {
        match create(&at, &line) {
            Ok(()) => {
                return ConfigLock {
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
                    "Could not create the lock file {} for the config file {} ({e}). The config is changed without it; if homeCore saves this plugin's settings at the same moment, one of the two changes can be lost. Check that the folder exists and can be written",
                    at.display(),
                    config.display()
                );
                return ConfigLock { held: None };
            }
        }
        if started.elapsed() >= WAIT {
            warn!(
                path = %config.display(),
                lock = %at.display(),
                waited_ms = started.elapsed().as_millis() as u64,
                "The config file {} has been locked by another writer (homeCore, or this plugin) for over {} s, far longer than an edit takes. The config is changed without the lock; if that writer is still at work, one of the two changes can be lost. A lock left by a writer that died is taken over once it is {} s old",
                config.display(),
                WAIT.as_secs(),
                STALE.as_secs()
            );
            return ConfigLock { held: None };
        }
        if !clear_if_stale(&at) {
            pause();
        }
    }
}

/// Write the config file at `path` whole: to a file beside it, then moved
/// into place, so a reader never sees half of it and a crash midway leaves
/// the old one. A file that exists keeps its permissions; a new one is the
/// owner's only, since a config holds the plugin's broker password.
///
/// Call it with the [`lock`] held when the new text was made from the old.
pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    // A name of this write's own: two tasks writing at once after the lock
    // could not be had must not write into one file.
    let tmp = path.with_file_name(format!(".{name}.tmp.{}.{}", std::process::id(), unique()));
    let written = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        match std::fs::metadata(path) {
            Ok(meta) => f.set_permissions(meta.permissions())?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        // Best effort: the error returned is the one that matters.
        if let Err(e) = std::fs::remove_file(&tmp) {
            if e.kind() != ErrorKind::NotFound {
                warn!(
                    path = %tmp.display(),
                    error = %e,
                    "Could not remove {} after a failed write of the config file ({e}); it can be deleted by hand",
                    tmp.display()
                );
            }
        }
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of this test's own, removed when it ends.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hc-sdk-config-file-{name}-{}-{}",
                std::process::id(),
                unique()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Take the lock as any other implementation does: by the spec's steps,
    /// with none of this module's code.
    fn take_by_hand(config: &Path, line: &str) {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path(config))
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap();
    }

    /// Make the lock file look last changed `secs` ago (ahead when negative).
    fn date_lock(config: &Path, secs: i64) {
        let now = SystemTime::now();
        let when = if secs >= 0 {
            now - Duration::from_secs(secs as u64)
        } else {
            now + Duration::from_secs((-secs) as u64)
        };
        File::options()
            .write(true)
            .open(lock_path(config))
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// homeCore and the other SDKs use the same file: each pins the same
    /// name in a test of its own. Change all or none.
    #[test]
    fn the_lock_file_is_the_one_homecore_uses() {
        assert_eq!(
            lock_path(Path::new("/srv/hc/config/plugins/thermostat.toml")),
            Path::new("/srv/hc/config/plugins/.thermostat.toml.lock")
        );
        assert_eq!(
            lock_path(Path::new("config.toml")),
            Path::new(".config.toml.lock")
        );
    }

    /// The lock was an advisory `flock`, which a Node.js plugin has no way
    /// to take. It is a file made exclusively now, holding one line; this
    /// pins that line, which every implementation writes alike, and that
    /// letting go deletes the file.
    #[test]
    fn the_lock_is_a_file_with_the_holders_line_deleted_on_release() {
        let dir = Dir::new("line");
        let path = dir.0.join("config.toml");
        let held = lock(&path);
        assert!(held.held());
        let line = std::fs::read_to_string(lock_path(&path)).unwrap();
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
            let mode = std::fs::metadata(lock_path(&path)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }
        drop(held);
        assert_eq!(dir.names(), Vec::<String>::new());
    }

    /// A plugin saving to its own config read the file and wrote it whole
    /// while homeCore did the same, and whichever wrote last undid the
    /// other's change. Here "homeCore" holds the lock as it does across its
    /// read and write; the plugin's edit waits for it and so keeps
    /// homeCore's change.
    #[test]
    fn an_edit_waits_for_the_one_homecore_is_making() {
        let dir = Dir::new("waits");
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "level = \"info\"\nsetpoint = 20\n").unwrap();

        take_by_hand(&path, "pid=1 at_ms=1 id=00000000000000aa\n");
        let core_read = std::fs::read_to_string(&path).unwrap();

        let plugin = {
            let path = path.clone();
            std::thread::spawn(move || {
                let held = lock(&path);
                assert!(held.held());
                let text = std::fs::read_to_string(&path).unwrap();
                write(
                    &path,
                    text.replace("setpoint = 20", "setpoint = 22").as_bytes(),
                )
                .unwrap();
            })
        };
        // The plugin is waiting on the lock; homeCore finishes its edit.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!plugin.is_finished(), "the edit did not wait for the lock");
        std::fs::write(&path, core_read.replace("info", "debug")).unwrap();
        std::fs::remove_file(lock_path(&path)).unwrap();
        plugin.join().unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("level = \"debug\""),
            "homeCore's change: {text}"
        );
        assert!(
            text.contains("setpoint = 22"),
            "the plugin's change: {text}"
        );
    }

    /// Edits made at once by tasks of the plugin itself all land too. (Few
    /// of them: each write is synced to disk, and on a busy disk a long
    /// queue of them outlasts the two-second wait.)
    #[test]
    fn edits_made_at_once_all_land() {
        let dir = Dir::new("at-once");
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "").unwrap();
        std::thread::scope(|s| {
            for n in 0..6 {
                let path = &path;
                s.spawn(move || {
                    let _held = lock(path);
                    let text = std::fs::read_to_string(path).unwrap();
                    write(path, format!("{text}k{n} = true\n").as_bytes()).unwrap();
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        for n in 0..6 {
            assert!(
                text.contains(&format!("k{n} = true\n")),
                "edit {n} was lost"
            );
        }
    }

    /// A stuck holder does not hang the plugin: after the wait the edit goes
    /// ahead without the lock (and says so in the log), and the holder's
    /// lock is left as it was.
    #[test]
    fn a_lock_held_too_long_is_given_up_on() {
        let dir = Dir::new("stuck");
        let path = dir.0.join("config.toml");
        let stuck = lock(&path);
        let line = std::fs::read_to_string(lock_path(&path)).unwrap();
        let started = Instant::now();
        let second = lock(&path);
        assert!(!second.held());
        assert!(started.elapsed() >= WAIT);
        assert!(started.elapsed() < WAIT + Duration::from_secs(2));
        drop(second);
        assert_eq!(std::fs::read_to_string(lock_path(&path)).unwrap(), line);
        drop(stuck);
        assert!(!lock_path(&path).exists());
    }

    /// A holder that died left its lock file for good, and nothing could
    /// take the lock again. One not changed for ten seconds is taken over,
    /// at once, and nothing is left beside the config afterwards.
    #[test]
    fn a_lock_left_by_a_dead_holder_is_taken_over() {
        let dir = Dir::new("stale");
        let path = dir.0.join("config.toml");
        take_by_hand(&path, "pid=999999 at_ms=1 id=00000000000000bb\n");
        date_lock(&path, 11);
        let started = Instant::now();
        let held = lock(&path);
        assert!(held.held());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(dir.names(), vec![".config.toml.lock".to_string()]);
        drop(held);
        assert_eq!(dir.names(), Vec::<String>::new());
    }

    /// A lock dated far ahead (the clock was set back since) is left behind
    /// as well; one a little old or a little ahead is a live holder's.
    #[test]
    fn a_lock_dated_far_ahead_is_stale_and_a_recent_one_is_not() {
        let dir = Dir::new("ahead");
        let path = dir.0.join("config.toml");
        take_by_hand(&path, "pid=999999 at_ms=1 id=00000000000000cc\n");
        date_lock(&path, -60);
        assert!(lock(&path).held());

        take_by_hand(&path, "pid=999999 at_ms=1 id=00000000000000dd\n");
        date_lock(&path, 5);
        assert!(!lock(&path).held());
        date_lock(&path, -5);
        assert!(!lock(&path).held());
    }

    /// Several waiters finding the same dead lock: only one may take it
    /// over at a time, so every one of their edits lands.
    #[test]
    fn waiters_at_a_dead_lock_take_it_one_at_a_time() {
        let dir = Dir::new("stale-many");
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "").unwrap();
        take_by_hand(&path, "pid=999999 at_ms=1 id=00000000000000ee\n");
        date_lock(&path, 60);
        std::thread::scope(|s| {
            for n in 0..6 {
                let path = &path;
                s.spawn(move || {
                    let held = lock(path);
                    assert!(held.held());
                    let text = std::fs::read_to_string(path).unwrap();
                    write(path, format!("{text}k{n} = true\n").as_bytes()).unwrap();
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        for n in 0..6 {
            assert!(
                text.contains(&format!("k{n} = true\n")),
                "edit {n} was lost"
            );
        }
        assert_eq!(dir.names(), vec!["config.toml".to_string()]);
    }

    /// Of several waiters that all saw a dead lock, the second used to
    /// take away the lock the first had just made in its place. Only the
    /// waiter that could create the takeover file may delete a dead lock:
    /// while another's is there the dead lock stands, and one left by a
    /// waiter that died itself is cleared away with it.
    #[test]
    fn a_dead_lock_is_taken_over_by_whoever_has_the_takeover_file() {
        let dir = Dir::new("takeover");
        let path = dir.0.join("config.toml");
        let takeover = dir.0.join(".config.toml.lock.takeover");
        take_by_hand(&path, "pid=999999 at_ms=1 id=00000000000000ff\n");
        date_lock(&path, 11);
        std::fs::write(&takeover, "pid=999998 at_ms=1 id=00000000000000fe\n").unwrap();
        assert!(!lock(&path).held());
        assert_eq!(
            std::fs::read_to_string(lock_path(&path)).unwrap(),
            "pid=999999 at_ms=1 id=00000000000000ff\n"
        );

        date_lock(&path, 11);
        File::options()
            .write(true)
            .open(&takeover)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(11))
            .unwrap();
        let started = Instant::now();
        let held = lock(&path);
        assert!(held.held());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!takeover.exists());
        drop(held);
        assert!(!lock_path(&path).exists());
    }

    /// A holder whose lock was taken over (it held on past ten seconds)
    /// must not delete the lock of whoever has it now.
    #[test]
    fn a_holder_that_lost_its_lock_leaves_the_new_holders_alone() {
        let dir = Dir::new("lost");
        let path = dir.0.join("config.toml");
        let slow = lock(&path);
        date_lock(&path, 11);
        let next = lock(&path);
        assert!(next.held());
        let line = std::fs::read_to_string(lock_path(&path)).unwrap();
        assert!(!slow.refresh());
        drop(slow);
        assert_eq!(std::fs::read_to_string(lock_path(&path)).unwrap(), line);
        drop(next);
        assert!(!lock_path(&path).exists());
    }

    /// Work that holds the lock for long says it is alive, and keeps it.
    #[test]
    fn a_refreshed_lock_is_not_taken_over() {
        let dir = Dir::new("refresh");
        let path = dir.0.join("config.toml");
        let slow = lock(&path);
        date_lock(&path, 11);
        assert!(slow.refresh());
        let age = std::fs::metadata(lock_path(&path))
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(age < Duration::from_secs(5), "{age:?}");
        drop(slow);
    }

    /// A folder that is not there (or can't be written) has no lock to
    /// wait for: the edit goes ahead at once, unlocked, and says so.
    #[test]
    fn a_lock_that_cant_be_made_is_given_up_on_at_once() {
        let dir = Dir::new("missing");
        let path = dir.0.join("no-such-folder").join("config.toml");
        let started = Instant::now();
        assert!(!lock(&path).held());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    /// The lock has to hold between processes and between languages: a
    /// Python process takes it by the spec's steps with nothing but its
    /// standard library. This side waits while it holds, and then both
    /// count up in one file, each under the lock; no count is lost.
    #[test]
    fn another_process_in_another_language_shares_the_lock() {
        use std::io::BufRead;
        let dir = Dir::new("python");
        let path = dir.0.join("count.toml");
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
            Err(e) if e.kind() == ErrorKind::NotFound => {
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
        let started = Instant::now();
        let first = lock(&path);
        assert!(first.held());
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "did not wait for the other process: {:?}",
            started.elapsed()
        );
        drop(first);
        for _ in 0..40 {
            let held = lock(&path);
            assert!(held.held());
            let n: u32 = std::fs::read_to_string(&path)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            write(&path, (n + 1).to_string().as_bytes()).unwrap();
            drop(held);
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(peer.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "80");
    }

    /// The other side of the test above: the lock taken by the spec's steps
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

    /// The config holds the plugin's broker password: a write keeps the
    /// file's permissions, and a new file is the owner's alone.
    #[cfg(unix)]
    #[test]
    fn a_write_keeps_the_files_permissions_and_a_new_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("perms");
        let new = dir.0.join("new.toml");
        write(&new, b"a = 1\n").unwrap();
        assert_eq!(
            std::fs::metadata(&new).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let kept = dir.0.join("kept.toml");
        std::fs::write(&kept, "x").unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o640)).unwrap();
        write(&kept, b"y").unwrap();
        assert_eq!(
            std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "y");
        assert_eq!(
            dir.names(),
            vec!["kept.toml".to_string(), "new.toml".to_string()]
        );
    }
}
