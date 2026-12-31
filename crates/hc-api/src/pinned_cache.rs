//! Interpreters and engines homeCore has already downloaded and checked, kept
//! so the next runtime install that needs one is not another download.
//!
//! A runtime is handed an interpreter (the Python or Node.js a plugin was
//! built for) or an engine through homeCore, which downloads it from the
//! registry and checks its sha256. Those are tens of megabytes, and every
//! plugin placed with the same one asked the registry for it again.
//!
//! One file per kind, version and CPU, in `cache/runtime-downloads/` in the
//! home, named with the sha256 it had when it was checked. A copy is used
//! only while that is still the sha256 the registry's signed index lists and
//! the bytes still hash to it; anything else is deleted and downloaded
//! again. What no placement has used for [`KEPT_UNUSED_FOR`] is deleted
//! ([`sweep`]): a plugin uninstalled and installed again does not wait for
//! the download twice, and the folder holds one file for each interpreter
//! and engine in use or used lately. Nothing here is needed again once lost.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long a copy no placement uses is kept, counted from when it was last
/// handed to a runtime.
pub const KEPT_UNUSED_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Where the copies are kept: beside `plugins/`, with the other caches.
pub fn dir(plugins_dir: &Path) -> Option<PathBuf> {
    Some(
        plugins_dir
            .parent()?
            .join("cache")
            .join("runtime-downloads"),
    )
}

fn plain(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 64
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+'))
}

/// `interpreter-python-3.15.2-x86_64`: what a copy is of, the start of its
/// file name. `None` for a name that would not make a plain file name; that
/// one is not kept.
pub fn stem(word: &str, kind: &str, version: &str, arch: &str) -> Option<String> {
    [word, kind, version, arch]
        .iter()
        .all(|p| plain(p))
        .then(|| format!("{word}-{kind}-{version}-{arch}"))
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The kept copy of `stem`, when there is one and it is still what the
/// registry lists: the name carries `sha256` and the bytes hash to it. A copy
/// of anything else under that stem is deleted, and the reason logged.
pub fn read(dir: &Path, stem: &str, sha256: &str) -> Option<Vec<u8>> {
    let sha = sha256.trim().to_ascii_lowercase();
    if !is_sha256(&sha) {
        return None;
    }
    let want = format!("{stem}.{sha}");
    let mut found = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == want {
            found = Some(entry.path());
        } else if name
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('.'))
        {
            // The registry lists other bytes for it now.
            match std::fs::remove_file(entry.path()) {
                Ok(()) => tracing::info!(
                    "Deleted the kept copy {name}: the registry now lists {stem} with another \
                     sha256 ({sha}). It is downloaded again"
                ),
                Err(e) => tracing::warn!(
                    error = %e,
                    "Could not delete the kept copy {name}, which the registry no longer lists \
                     ({e}). It is not used; delete it by hand from {}",
                    dir.display()
                ),
            }
        }
    }
    let path = found?;
    match std::fs::read(&path) {
        Ok(bytes) if crate::registry::sha256_hex(&bytes) == sha => {
            // Used now: what counts when nothing is placed on it any more.
            let touched = std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_modified(SystemTime::now()));
            if let Err(e) = touched {
                tracing::debug!(
                    error = %e,
                    "Could not mark the kept copy {} as used just now ({e}); it may be deleted \
                     sooner once nothing uses it, and is then downloaded again",
                    path.display()
                );
            }
            Some(bytes)
        }
        Ok(_) => {
            tracing::warn!(
                "The kept copy {} no longer has the sha256 in its name, so it is damaged. It is \
                 deleted and downloaded again",
                path.display()
            );
            let _ = std::fs::remove_file(&path);
            None
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Could not read the kept copy {} ({e}). It is downloaded again",
                path.display()
            );
            None
        }
    }
}

/// Keep checked bytes for next time. Written beside and renamed, so a copy
/// is never half there. A failure costs only the next download, and is said.
pub fn keep(dir: &Path, stem: &str, sha256: &str, bytes: &[u8]) {
    let sha = sha256.trim().to_ascii_lowercase();
    if !is_sha256(&sha) {
        return;
    }
    let to = dir.join(format!("{stem}.{sha}"));
    let wrote = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut tmp, bytes)?;
        tmp.persist(&to).map_err(|e| e.error)?;
        Ok(())
    })();
    if let Err(e) = wrote {
        tracing::warn!(
            error = %e,
            "Could not keep a copy of {stem} at {} ({e}). Nothing is lost: it is downloaded \
             again the next time a runtime needs it",
            to.display()
        );
    }
}

/// Delete every copy whose stem is not in `used` and that was last handed
/// over more than `unused_for` ago, and anything else left in the folder.
/// Returns how many files went.
pub fn sweep(dir: &Path, used: &HashSet<String>, unused_for: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0; // nothing kept yet
    };
    let mut gone = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let copy = name
            .rsplit_once('.')
            .filter(|(_, sha)| is_sha256(sha))
            .map(|(stem, _)| stem);
        // A copy whose age cannot be read counts as old: it goes.
        let lately = || {
            entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age < unused_for)
        };
        if copy.is_some_and(|stem| used.contains(stem) || lately()) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => {
                gone += 1;
                tracing::info!(
                    "Deleted the kept copy {name}: no plugin on any runtime has used it for {} \
                     days",
                    unused_for.as_secs() / 86_400
                );
            }
            Err(e) => tracing::warn!(
                error = %e,
                "Could not delete the kept copy {name}, which nothing uses any more ({e}). It \
                 takes space until it is deleted by hand from {}",
                dir.display()
            ),
        }
    }
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(bytes: &[u8]) -> String {
        crate::registry::sha256_hex(bytes)
    }

    #[test]
    fn a_kept_copy_is_used_while_it_is_what_the_registry_lists() {
        let home = tempfile::tempdir().unwrap();
        let dir = dir(&home.path().join("plugins")).unwrap();
        let stem = stem("interpreter", "python", "3.15.2", "x86_64").unwrap();
        assert_eq!(stem, "interpreter-python-3.15.2-x86_64");
        assert_eq!(read(&dir, &stem, &sha(b"one")), None, "nothing kept yet");

        keep(&dir, &stem, &sha(b"one"), b"one");
        assert_eq!(
            read(&dir, &stem, &sha(b"one")).as_deref(),
            Some(&b"one"[..])
        );
        // In capitals, as an index may list it.
        assert_eq!(
            read(&dir, &stem, &sha(b"one").to_uppercase()).as_deref(),
            Some(&b"one"[..])
        );

        // The registry lists other bytes now: the copy is not used, and goes.
        assert_eq!(read(&dir, &stem, &sha(b"two")), None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_damaged_copy_is_deleted_not_served() {
        let home = tempfile::tempdir().unwrap();
        let dir = dir(&home.path().join("plugins")).unwrap();
        let stem = stem("engine", "zigbee2mqtt", "2.14.4", "aarch64").unwrap();
        keep(&dir, &stem, &sha(b"good"), b"good");
        let path = dir.join(format!("{stem}.{}", sha(b"good")));
        std::fs::write(&path, b"changed on disk").unwrap();
        assert_eq!(read(&dir, &stem, &sha(b"good")), None);
        assert!(!path.exists());
    }

    #[test]
    fn what_nothing_uses_is_swept_and_what_is_used_stays() {
        let home = tempfile::tempdir().unwrap();
        let dir = dir(&home.path().join("plugins")).unwrap();
        let node = stem("interpreter", "node", "24.22.3", "x86_64").unwrap();
        let python = stem("interpreter", "python", "3.15.2", "x86_64").unwrap();
        keep(&dir, &node, &sha(b"n"), b"n");
        keep(&dir, &python, &sha(b"p"), b"p");
        std::fs::write(dir.join("left-behind.tmp"), b"x").unwrap();

        let used = HashSet::from([node.clone()]);
        // Unused, but handed over lately: kept, so installing again is quick.
        // What is not a copy goes at once.
        assert_eq!(sweep(&dir, &used, KEPT_UNUSED_FOR), 1);
        assert!(read(&dir, &python, &sha(b"p")).is_some());

        // Unused for longer than that: it goes, and what is used stays
        // however old it is.
        let long_ago = SystemTime::now() - KEPT_UNUSED_FOR - Duration::from_secs(60);
        for stem_and_sha in [(&node, sha(b"n")), (&python, sha(b"p"))] {
            std::fs::File::options()
                .write(true)
                .open(dir.join(format!("{}.{}", stem_and_sha.0, stem_and_sha.1)))
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        assert_eq!(sweep(&dir, &used, KEPT_UNUSED_FOR), 1);
        assert!(read(&dir, &node, &sha(b"n")).is_some());
        assert_eq!(read(&dir, &python, &sha(b"p")), None);
        assert_eq!(sweep(&dir, &HashSet::new(), Duration::ZERO), 1);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // No folder at all is nothing to sweep.
        assert_eq!(
            sweep(&home.path().join("nowhere"), &used, Duration::ZERO),
            0
        );
    }

    #[test]
    fn a_name_that_is_not_a_plain_file_name_is_not_kept() {
        assert_eq!(stem("interpreter", "../etc", "1.0", "x86_64"), None);
        assert_eq!(stem("interpreter", "python", "", "x86_64"), None);
        assert_eq!(stem("interpreter", "py-thon", "1.0", "x86_64"), None);
    }
}
