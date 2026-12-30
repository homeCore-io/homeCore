//! A copy of the state database that opens, taken while homeCore runs.
//!
//! A backup used to read `state.redb` like any other file. redb keeps the
//! pages of the commit before the last one and no further back, so when two
//! or more commits landed while the file was being read (the device flush
//! every second, a plugin registering its devices), the copy's header pointed
//! at pages that had since been written over. Such a copy either fails to
//! open ("All roots are corrupted") or opens with nothing in it, and nothing
//! said so until the day it was restored.

use anyhow::{Context, Result};
use redb::{Database, ReadableDatabase};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The open state database and where its file is.
#[derive(Clone)]
pub struct StateDb {
    db: Arc<Database>,
    path: PathBuf,
}

impl StateDb {
    pub(crate) fn new(db: Arc<Database>, path: impl Into<PathBuf>) -> Self {
        Self {
            db,
            path: path.into(),
        }
    }

    /// Copy the database's file to `dest` as it stands after its last
    /// commit. The bytes copied.
    ///
    /// redb lets one write run at a time, so holding one (and giving it up
    /// unused) keeps every commit out while the file is read: the copy is of
    /// one moment. Writers wait for it; this is a plain file copy, so not for
    /// long. Blocking.
    pub fn copy_to(&self, dest: &Path) -> Result<u64> {
        self.copy_with(dest, |from, to| std::fs::copy(from, to))
    }

    /// [`copy_to`](Self::copy_to), with the copying itself given: a test's
    /// slow one stands in for a large database on a slow disk.
    fn copy_with(
        &self,
        dest: &Path,
        copy: impl FnOnce(&Path, &Path) -> std::io::Result<u64>,
    ) -> Result<u64> {
        let hold = self
            .db
            .begin_write()
            .context("could not hold the state database still to copy it")?;
        let copied = copy(&self.path, dest)
            .with_context(|| format!("copying {} to {}", self.path.display(), dest.display()));
        hold.abort()
            .context("could not let go of the state database after copying it")?;
        copied
    }
}

/// Whether the file at `path` is a state database that opens and holds
/// something: what a restore asks before it puts one in the live one's place.
/// Opening repairs a copy taken while its database was open, as every backup's
/// is, so the file may be written to. Blocking.
pub fn check_opens(path: &Path) -> Result<()> {
    let db = Database::open(path)
        .map_err(|e| anyhow::anyhow!("it does not open as a state database: {e}"))?;
    let read = db
        .begin_read()
        .map_err(|e| anyhow::anyhow!("it opens but can't be read: {e}"))?;
    let tables = read
        .list_tables()
        .map_err(|e| anyhow::anyhow!("it opens but its tables can't be listed: {e}"))?
        .count();
    if tables == 0 {
        anyhow::bail!("it opens but holds nothing: no users, devices or rules");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use redb::{ReadableTable, TableDefinition};
    use std::sync::atomic::{AtomicBool, Ordering};

    const T: TableDefinition<&str, &[u8]> = TableDefinition::new("devices");

    /// A copy that takes its time, as one of a large database does: long
    /// enough for several commits to land meanwhile, were they let in.
    fn slowly(from: &Path, to: &Path) -> std::io::Result<u64> {
        use std::io::{Read, Write};
        let (mut src, mut dst) = (std::fs::File::open(from)?, std::fs::File::create(to)?);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                return Ok(total);
            }
            dst.write_all(&buf[..n])?;
            total += n as u64;
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// A backup read the file while homeCore went on committing to it. With
    /// commits a few milliseconds apart, as when a plugin registers its
    /// devices, most such copies did not open at all.
    #[test]
    fn a_copy_taken_while_the_database_commits_opens_with_everything_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        let db = Arc::new(Database::create(&path).unwrap());
        let write = |n: u64| {
            let w = db.begin_write().unwrap();
            {
                let mut t = w.open_table(T).unwrap();
                for i in 0..300u64 {
                    if n == 0 || (i + n).is_multiple_of(15) {
                        let value = vec![(n % 251) as u8; 4096 + (n % 512) as usize];
                        t.insert(format!("dev{i}").as_str(), value.as_slice())
                            .unwrap();
                    }
                }
            }
            w.commit().unwrap();
        };
        write(0);
        let state = StateDb::new(Arc::clone(&db), &path);
        let stop = AtomicBool::new(false);
        // Stops the writer however this ends: a failed check would otherwise
        // leave it writing, and the test waiting for it, for good.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        std::thread::scope(|s| {
            let _stop = Stop(&stop);
            s.spawn(|| {
                let mut n = 1;
                while !stop.load(Ordering::Relaxed) {
                    write(n);
                    n += 1;
                    // Room for the copier: redb's write lock is not fair.
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });
            for round in 0..15 {
                let copy = dir.path().join(format!("copy{round}.redb"));
                state.copy_with(&copy, slowly).unwrap();
                check_opens(&copy).unwrap_or_else(|e| panic!("copy {round}: {e:#}"));
                let c = Database::open(&copy).unwrap();
                let read = c.begin_read().unwrap();
                let t = read.open_table(T).unwrap();
                let mut rows = 0;
                for row in t.iter().unwrap() {
                    let (_, v) = row.unwrap();
                    let bytes = v.value();
                    assert!(bytes.iter().all(|b| *b == bytes[0]), "a torn value");
                    rows += 1;
                }
                assert_eq!(rows, 300, "copy {round}");
            }
        });
    }

    #[test]
    fn a_file_that_is_no_database_and_a_database_with_nothing_in_it_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.redb");
        std::fs::write(&junk, b"not a database").unwrap();
        let e = format!("{:#}", check_opens(&junk).unwrap_err());
        assert!(e.contains("does not open"), "{e}");

        let empty = dir.path().join("empty.redb");
        drop(Database::create(&empty).unwrap());
        let e = format!("{:#}", check_opens(&empty).unwrap_err());
        assert!(e.contains("holds nothing"), "{e}");
    }
}
