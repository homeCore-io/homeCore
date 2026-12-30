//! Changing the plugin's own config file without undoing homeCore's change.
//!
//! homeCore writes a plugin's config file too: a save in the plugin's
//! settings, its log level, a broker password minted for it. A plugin that
//! saves something there itself (hc-thermostat keeps each setpoint) read the
//! file, changed it and wrote it whole, and so did homeCore, with nothing
//! between the two processes: when both did it at once, whichever wrote last
//! put back the other's old values, and one change was lost without a word.
//!
//! Both sides now hold a lock from reading the file to writing it back: an
//! advisory lock on a file beside the config, named by [`lock_path`]. Take it
//! with [`lock`], read, change, write with [`write`], and drop the guard:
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
//! homeCore does the same in `hc-api`'s `config_writer.rs`. The two must
//! agree on the lock file's name and on taking it exclusively; change them
//! together. The lock file is never removed: removing it would let two
//! holders each lock a different file of the same name.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::warn;

/// How long [`lock`] waits for the other side. Each holds it for one read
/// and one write, a few milliseconds; longer than this means a holder that
/// is stuck, and waiting on it would hang the plugin's command handling.
const WAIT: Duration = Duration::from_secs(2);

/// How often the lock is tried while waiting.
const RETRY: Duration = Duration::from_millis(10);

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
    /// The open lock file, when the lock was taken; closing it releases it.
    file: Option<File>,
}

impl ConfigLock {
    /// Whether the lock was taken. `false` after the logged fallback: the
    /// edit goes ahead unguarded.
    pub fn held(&self) -> bool {
        self.file.is_some()
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            if let Err(e) = file.unlock() {
                // Closing the file, next, releases it in any case.
                warn!(
                    error = %e,
                    "Could not release the lock on a config file ({e}); it is released as the lock file is closed, so nothing waits on it"
                );
            }
        }
    }
}

/// Take the lock for the config file at `config`, waiting up to two seconds
/// for homeCore (or another task of this plugin) to finish its own edit.
///
/// Never fails: when the lock file cannot be made or locked, or the other
/// side holds it too long, that is logged and the returned guard holds
/// nothing, so the edit still happens, as it did before there was a lock.
/// This blocks for the wait; the file work around it blocks as well.
pub fn lock(config: &Path) -> ConfigLock {
    let at = lock_path(config);
    let file = match open(&at) {
        Ok(file) => file,
        Err(e) => {
            warn!(
                path = %config.display(),
                lock = %at.display(),
                error = %e,
                "Could not open the lock file {} for the config file {} ({e}). The config is changed without it; if homeCore saves this plugin's settings at the same moment, one of the two changes can be lost. Check that the folder can be written",
                at.display(),
                config.display()
            );
            return ConfigLock { file: None };
        }
    };
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return ConfigLock { file: Some(file) },
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < WAIT => {
                std::thread::sleep(RETRY);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                warn!(
                    path = %config.display(),
                    lock = %at.display(),
                    waited_ms = started.elapsed().as_millis() as u64,
                    "The config file {} has been locked by another writer (homeCore, or this plugin) for over {} s, far longer than an edit takes. The config is changed without the lock; if that writer is still at work, one of the two changes can be lost",
                    config.display(),
                    WAIT.as_secs()
                );
                return ConfigLock { file: None };
            }
            Err(std::fs::TryLockError::Error(e)) => {
                warn!(
                    path = %config.display(),
                    lock = %at.display(),
                    error = %e,
                    "Could not lock {} for the config file {} ({e}); this file system may not support file locks. The config is changed without it; if homeCore saves this plugin's settings at the same moment, one of the two changes can be lost",
                    at.display(),
                    config.display()
                );
                return ConfigLock { file: None };
            }
        }
    }
}

fn open(at: &Path) -> std::io::Result<File> {
    if let Some(parent) = at.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    // Never truncated: the file is only a thing to lock.
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(at)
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
    let tmp = path.with_file_name(format!(".{name}.tmp.{}", std::process::id()));
    let written = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        match std::fs::metadata(path) {
            Ok(meta) => f.set_permissions(meta.permissions())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        // Best effort: the error returned is the one that matters, and a
        // leftover is overwritten by the next write from this process.
        if let Err(e) = std::fs::remove_file(&tmp) {
            if e.kind() != std::io::ErrorKind::NotFound {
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
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// homeCore locks the same file: `config_writer.rs` in hc-api pins the
    /// same name in a test of its own. Change both or neither.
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

    /// A plugin saving to its own config read the file and wrote it whole
    /// while homeCore did the same, and whichever wrote last undid the
    /// other's change. Here "homeCore" holds the lock as it does (an
    /// exclusive lock on the lock file) across its read and write; the
    /// plugin's edit waits for it and so keeps homeCore's change.
    #[test]
    fn an_edit_waits_for_the_one_homecore_is_making() {
        let dir = Dir::new("waits");
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "level = \"info\"\nsetpoint = 20\n").unwrap();

        let core = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(&path))
            .unwrap();
        core.lock().unwrap();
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
        core.unlock().unwrap();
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

    /// Edits made at once by tasks of the plugin itself all land too.
    #[test]
    fn edits_made_at_once_all_land() {
        let dir = Dir::new("at-once");
        let path = dir.0.join("config.toml");
        std::fs::write(&path, "").unwrap();
        std::thread::scope(|s| {
            for n in 0..16 {
                let path = &path;
                s.spawn(move || {
                    let _held = lock(path);
                    let text = std::fs::read_to_string(path).unwrap();
                    write(path, format!("{text}k{n} = true\n").as_bytes()).unwrap();
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        for n in 0..16 {
            assert!(
                text.contains(&format!("k{n} = true\n")),
                "edit {n} was lost"
            );
        }
    }

    /// A stuck holder does not hang the plugin: after the wait the edit goes
    /// ahead without the lock (and says so in the log).
    #[test]
    fn a_lock_held_too_long_is_given_up_on() {
        let dir = Dir::new("stuck");
        let path = dir.0.join("config.toml");
        let _stuck = lock(&path);
        let started = Instant::now();
        let second = lock(&path);
        assert!(!second.held());
        assert!(started.elapsed() >= WAIT);
        assert!(started.elapsed() < WAIT + Duration::from_secs(2));
    }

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
    }
}
