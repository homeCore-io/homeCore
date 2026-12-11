//! redb-backed device registry: get, upsert, list.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use hc_types::device::{DeviceChange, DeviceState};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

const DEVICES: TableDefinition<&str, &str> = TableDefinition::new("devices");
/// Plugin devices a person removed: kept out when their plugin reports them
/// again, until brought back.
const FORGOTTEN: TableDefinition<&str, &str> = TableDefinition::new("forgotten_devices");
/// TRANSITION(plugin-identity): devices moved to a new id, old id → record,
/// for what keeps ids outside homeCore (the web app's pages and cards) to
/// follow them, even if it wasn't listening when the rename happened.
const RENAMED: TableDefinition<&str, &str> = TableDefinition::new("renamed_devices");

/// A plugin device a person removed, and when.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ForgottenDevice {
    pub device_id: String,
    pub plugin_id: String,
    /// What it was called, to recognise it in the list.
    pub name: String,
    pub removed_at: chrono::DateTime<chrono::Utc>,
}

/// TRANSITION(plugin-identity): a device that moved to a new id, and when.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RenamedDevice {
    pub from: String,
    pub to: String,
    pub renamed_at: chrono::DateTime<chrono::Utc>,
}

/// What a [`DeviceStore::upsert`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceWrite {
    /// The device was not there before.
    Added,
    /// Its name, room, type or other metadata changed.
    MetadataChanged,
    /// Only what it reports changed — attributes, availability, timestamps.
    StateOnly,
}

pub struct DeviceStore {
    db: Arc<Database>,
    /// Every device, newest first: what is on disk, or newer for a device in
    /// `dirty`. By id (in the table's order), so reads never parse records:
    /// listing ~200 devices from disk took ~5 ms, and dozens of places list
    /// them, some on every event.
    cache: RwLock<BTreeMap<String, Arc<DeviceState>>>,
    /// Held across each disk write and its cache update, so two writers can't
    /// leave the cache or the disk holding the older of their two records.
    writing: Mutex<()>,
    /// Devices whose newest state is in `cache` only: changes to what a
    /// device reports, written at the next [`flush`](Self::flush). See
    /// [`upsert_state_only`](Self::upsert_state_only).
    dirty: Mutex<HashSet<String>>,
    /// Devices last heard from by reports that changed nothing else, whose
    /// newer "last heard" is in `cache` only. See [`DeviceStore::note_seen`].
    seen: Mutex<HashSet<String>>,
}

/// Keep the newer "last heard" (and its provenance) of `previous` in `state`:
/// a report noted while the caller was building `state` from an older read.
fn keep_newer_seen(state: &mut DeviceState, previous: &DeviceState) {
    if previous.last_seen > state.last_seen {
        state.last_seen = previous.last_seen;
        state.last_change = previous.last_change.clone();
    }
}

/// A record with nothing of its own: named by its id, in no room, nothing
/// chosen for it — what a report for an unknown id makes.
fn is_bare(d: &DeviceState) -> bool {
    d.name == d.device_id
        && d.name_override.is_none()
        && d.area.is_none()
        && d.area_override.is_none()
        && d.ui_hint.is_none()
        && d.security.is_none()
        && d.status_icon.is_none()
}

impl DeviceStore {
    pub fn new(db: Arc<Database>) -> Result<Self> {
        let write_txn = db.begin_write()?;
        write_txn.open_table(DEVICES)?;
        write_txn.open_table(FORGOTTEN)?;
        write_txn.open_table(RENAMED)?;
        write_txn.commit()?;
        let cache = RwLock::new(Self::load(&db)?);
        Ok(Self {
            db,
            cache,
            writing: Mutex::new(()),
            dirty: Mutex::new(HashSet::new()),
            seen: Mutex::new(HashSet::new()),
        })
    }

    /// Every readable device on disk. One that no longer parses is skipped
    /// with a warning, not fatal.
    fn load(db: &Database) -> Result<BTreeMap<String, Arc<DeviceState>>> {
        let read_txn = db.begin_read()?;
        let table = read_txn.open_table(DEVICES)?;
        let mut out = BTreeMap::new();
        let mut bad = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            match serde_json::from_str::<DeviceState>(v.value()) {
                Ok(state) => {
                    out.insert(k.value().to_string(), Arc::new(state));
                }
                Err(_) => bad.push(k.value().to_string()),
            }
        }
        crate::warn_unreadable("device", &bad);
        Ok(out)
    }

    /// Note that a device reported, changing nothing but when it was last
    /// heard and the report's provenance — without writing to disk.
    ///
    /// **Most reports change nothing.** Hue re-sends every scene about once a
    /// minute, and every plugin repeats itself; written straight away, each
    /// was a whole device record and a sync to disk — on the house, most of
    /// ~800 MB an hour of writes. Reads see a noted report at once; disk
    /// catches up at [`flush_seen`](Self::flush_seen), all in one commit. A
    /// crash loses at most that long of "last heard" times, nothing else.
    ///
    /// The cached device is replaced (one device copied), so reads that list
    /// every device share the cache instead of copying each to lay the noted
    /// report over it.
    pub fn note_seen(
        &self,
        device_id: &str,
        last_seen: DateTime<Utc>,
        last_change: Option<DeviceChange>,
    ) {
        {
            let mut cache = self.cache.write().unwrap();
            let Some(cached) = cache.get_mut(device_id) else {
                return; // removed since
            };
            if last_seen < cached.last_seen {
                return;
            }
            let state = Arc::make_mut(cached);
            state.last_seen = last_seen;
            state.last_change = last_change;
        }
        self.seen.lock().unwrap().insert(device_id.to_string());
    }

    /// Write the noted reports to disk in one commit. Returns how many.
    pub fn flush_seen(&self) -> Result<usize> {
        let _writing = self.writing.lock().unwrap();
        let ids: Vec<String> = self.seen.lock().unwrap().iter().cloned().collect();
        self.persist(ids)
    }

    /// Write every device changed only in memory
    /// ([`upsert_state_only`](Self::upsert_state_only)) to disk in one commit.
    /// Returns how many.
    pub fn flush(&self) -> Result<usize> {
        let _writing = self.writing.lock().unwrap();
        let ids: Vec<String> = self.dirty.lock().unwrap().iter().cloned().collect();
        self.persist(ids)
    }

    /// Write these devices as they stand in memory in one commit; they are
    /// then neither dirty nor noted. Call with `writing` held.
    fn persist(&self, ids: Vec<String>) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        // Unmarked first: a change made while this commits marks its device
        // again, and the next flush writes it.
        {
            let mut dirty = self.dirty.lock().unwrap();
            let mut seen = self.seen.lock().unwrap();
            for id in &ids {
                dirty.remove(id);
                seen.remove(id);
            }
        }
        let states: Vec<Arc<DeviceState>> = {
            let cache = self.cache.read().unwrap();
            ids.iter().filter_map(|id| cache.get(id).cloned()).collect()
        };
        // Serialised first: a failed write is retried below, so one record
        // that can't be must not hold back the rest at every flush.
        let records: Vec<(&str, String)> = states
            .iter()
            .filter_map(|s| match serde_json::to_string(&**s) {
                Ok(json) => Some((s.device_id.as_str(), json)),
                Err(e) => {
                    tracing::warn!(device_id = %s.device_id, error = %e, "device state not saved: it can't be serialised");
                    None
                }
            })
            .collect();
        let written = (|| -> Result<usize> {
            let write_txn = self.db.begin_write()?;
            {
                let mut table = write_txn.open_table(DEVICES)?;
                for (id, json) in &records {
                    table.insert(*id, json.as_str())?;
                }
            }
            write_txn.commit()?;
            Ok(records.len())
        })();
        if written.is_err() {
            // Nothing reached disk: mark them all again, or each one's newest
            // state would live only in memory until it next changed, and a
            // restart would bring the older one back.
            let mut dirty = self.dirty.lock().unwrap();
            for (id, _) in &records {
                dirty.insert((*id).to_string());
            }
        }
        written
    }

    pub fn get(&self, device_id: &str) -> Result<Option<DeviceState>> {
        Ok(self
            .cache
            .read()
            .unwrap()
            .get(device_id)
            .map(|s| DeviceState::clone(s)))
    }

    /// One device, shared with the store's memory rather than copied.
    pub fn get_shared(&self, device_id: &str) -> Option<Arc<DeviceState>> {
        self.cache.read().unwrap().get(device_id).cloned()
    }

    /// Every device, shared with the store's memory rather than copied: for
    /// readers that only look. See [`list`](Self::list) for owned copies.
    pub fn list_shared(&self) -> Vec<Arc<DeviceState>> {
        self.cache.read().unwrap().values().cloned().collect()
    }

    /// The devices whose id starts with `prefix`, without copying the rest.
    pub fn list_prefix(&self, prefix: &str) -> Vec<DeviceState> {
        self.cache
            .read()
            .unwrap()
            .range::<str, _>((
                std::ops::Bound::Included(prefix),
                std::ops::Bound::Unbounded,
            ))
            .take_while(|(id, _)| id.starts_with(prefix))
            .map(|(_, state)| DeviceState::clone(state))
            .collect()
    }

    /// How many devices there are.
    pub fn count(&self) -> usize {
        self.cache.read().unwrap().len()
    }

    /// Put `state` in memory over `previous`, keeping a newer "last heard"
    /// noted meanwhile (and marking it for the next [`flush_seen`]).
    ///
    /// [`flush_seen`]: Self::flush_seen
    fn cache_insert(&self, cache: &mut BTreeMap<String, Arc<DeviceState>>, state: &DeviceState) {
        let mut state = state.clone();
        let mut newer_seen = false;
        if let Some(previous) = cache.get(&state.device_id) {
            newer_seen = previous.last_seen > state.last_seen;
            keep_newer_seen(&mut state, previous);
        }
        let mut seen = self.seen.lock().unwrap();
        if newer_seen {
            seen.insert(state.device_id.clone());
        } else {
            seen.remove(&state.device_id);
        }
        cache.insert(state.device_id.clone(), Arc::new(state));
    }

    /// Take in a change to what a known device reports — its attributes,
    /// availability, when it was heard — in memory only, if that is all that
    /// changed; disk catches up at the next [`flush`](Self::flush), all in one
    /// commit. `false` when it is a new device or its metadata changed: those
    /// go through [`upsert`](Self::upsert), written at once.
    ///
    /// **Why not write each one.** One synced commit per report took 1–40 ms,
    /// and the state bridge handles reports one at a time: when commits slowed,
    /// reports came in faster than it wrote them, the event bus overflowed and
    /// reports were lost — at a steady 250 a second in the sandbox. Reads see
    /// the change at once; a crash loses at most one flush interval of
    /// readings, which plugins report again.
    pub fn upsert_state_only(&self, state: &DeviceState) -> bool {
        {
            let mut cache = self.cache.write().unwrap();
            match cache.get(&state.device_id) {
                Some(previous) if previous.same_metadata(state) => {}
                _ => return false,
            }
            self.cache_insert(&mut cache, state);
            // Marked under the cache lock, where `upsert` unmarks: otherwise
            // an `upsert` finishing in between could unmark this newer state.
            self.dirty.lock().unwrap().insert(state.device_id.clone());
        }
        true
    }

    /// Write a device, and say what kind of write it was — so the caller can
    /// announce a new device or changed metadata without a second read.
    ///
    /// The previous record is compared under `writing`, so two writers racing
    /// on one device each compare against what the other actually left.
    pub fn upsert(&self, state: &DeviceState) -> Result<DeviceWrite> {
        let json = serde_json::to_string(state).context("device state serialisation failed")?;
        let _writing = self.writing.lock().unwrap();
        let write_txn = self.db.begin_write()?;
        let kind = {
            let mut table = write_txn.open_table(DEVICES)?;
            // Compared with the cache, which holds the newest record. A record
            // on disk that no longer parses isn't cached: it is being replaced
            // by one that does, a change worth telling clients about.
            let previous = self.cache.read().unwrap().get(&state.device_id).cloned();
            let kind = match previous {
                Some(previous) if previous.same_metadata(state) => DeviceWrite::StateOnly,
                Some(_) => DeviceWrite::MetadataChanged,
                None if table.get(state.device_id.as_str())?.is_some() => {
                    DeviceWrite::MetadataChanged
                }
                None => DeviceWrite::Added,
            };
            table.insert(state.device_id.as_str(), json.as_str())?;
            if kind == DeviceWrite::Added {
                // TRANSITION(plugin-identity): an id renamed away and now a
                // device again is not an old id any more.
                write_txn
                    .open_table(RENAMED)?
                    .remove(state.device_id.as_str())?;
            }
            kind
        };
        write_txn.commit()?;
        let mut cache = self.cache.write().unwrap();
        self.cache_insert(&mut cache, state);
        // Unmarked under the cache lock: a state-only change landing after
        // this marks its device again, and the next flush writes it.
        self.dirty.lock().unwrap().remove(&state.device_id);
        Ok(kind)
    }

    /// Change device `device_id` as it stands now — `edit` says whether it
    /// changed anything — and write it. Whether it did.
    ///
    /// For a change to one part of a record made from elsewhere, such as a
    /// rename repointing a child: an [`upsert`](Self::upsert) of a copy read
    /// earlier would put back what the device reported since. The edit is
    /// made in memory under the cache lock, where reports land, and what is
    /// then in memory is written.
    pub fn modify(
        &self,
        device_id: &str,
        edit: impl FnOnce(&mut DeviceState) -> bool,
    ) -> Result<bool> {
        let _writing = self.writing.lock().unwrap();
        {
            let mut cache = self.cache.write().unwrap();
            let Some(cached) = cache.get_mut(device_id) else {
                return Ok(false);
            };
            let mut state = DeviceState::clone(cached);
            if !edit(&mut state) {
                return Ok(false);
            }
            *cached = Arc::new(state);
        }
        self.persist(vec![device_id.to_string()])?;
        Ok(true)
    }

    /// Every device, each an owned copy. Readers that only look should use
    /// [`list_shared`](Self::list_shared), which copies nothing.
    pub fn list(&self) -> Result<Vec<DeviceState>> {
        Ok(self
            .list_shared()
            .iter()
            .map(|s| DeviceState::clone(s))
            .collect())
    }

    pub fn delete(&self, device_id: &str) -> Result<bool> {
        let _writing = self.writing.lock().unwrap();
        let write_txn = self.db.begin_write()?;
        let removed = {
            let mut table = write_txn.open_table(DEVICES)?;
            let result = table.remove(device_id)?.is_some();
            result
        };
        write_txn.commit()?;
        self.cache.write().unwrap().remove(device_id);
        self.dirty.lock().unwrap().remove(device_id);
        self.seen.lock().unwrap().remove(device_id);
        Ok(removed)
    }

    // ---- removed plugin devices ----

    pub fn forget(&self, f: &ForgottenDevice) -> Result<()> {
        let json = serde_json::to_string(f)?;
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(FORGOTTEN)?;
            table.insert(f.device_id.as_str(), json.as_str())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn is_forgotten(&self, device_id: &str) -> Result<bool> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(FORGOTTEN)?;
        Ok(table.get(device_id)?.is_some())
    }

    pub fn list_forgotten(&self) -> Result<Vec<ForgottenDevice>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(FORGOTTEN)?;
        let mut out = Vec::new();
        for row in table.iter()? {
            let (_, v) = row?;
            match serde_json::from_str::<ForgottenDevice>(v.value()) {
                Ok(f) => out.push(f),
                Err(e) => tracing::warn!(error = %e, "skipping an unreadable removed device"),
            }
        }
        out.sort_by_key(|f| std::cmp::Reverse(f.removed_at));
        Ok(out)
    }

    // ---- renamed devices (TRANSITION(plugin-identity)) ----

    /// Remember that `from` is now `to`. A device renamed again (`a` → `b` →
    /// `c`) leaves every earlier id pointing at the latest.
    pub fn record_rename(&self, r: &RenamedDevice) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        Self::note_rename(&mut write_txn.open_table(RENAMED)?, r)?;
        write_txn.commit()?;
        Ok(())
    }

    /// [`record_rename`](Self::record_rename) in the caller's transaction.
    fn note_rename(table: &mut redb::Table<&str, &str>, r: &RenamedDevice) -> Result<()> {
        let mut earlier = Vec::new();
        for row in table.iter()? {
            let (k, v) = row?;
            if let Ok(mut old) = serde_json::from_str::<RenamedDevice>(v.value()) {
                if old.to == r.from {
                    old.to = r.to.clone();
                    earlier.push((k.value().to_string(), old));
                }
            }
        }
        for (k, old) in earlier {
            // Moved back to where it once was: no longer a rename.
            if old.from == old.to {
                table.remove(k.as_str())?;
            } else {
                table.insert(k.as_str(), serde_json::to_string(&old)?.as_str())?;
            }
        }
        // `to` is a device now, whatever it once was renamed to (`a` → `b`,
        // then `c` → `a`): not an old id any more.
        table.remove(r.to.as_str())?;
        table.insert(r.from.as_str(), serde_json::to_string(r)?.as_str())?;
        Ok(())
    }

    /// TRANSITION(plugin-identity): move device `from` to `to` in one commit
    /// — the record at its new id, none at the old, `to` no longer removed
    /// ([`forget`](Self::forget)), and the rename recorded. The record moved
    /// is `from` as it stands now, so a report taken in meanwhile goes with
    /// it. `None` when there is no device `from`.
    ///
    /// When `to` exists already, `from`'s record wins — it carries what the
    /// house set by hand — unless it is bare and `to` isn't ([`is_bare`]): an
    /// old id brought back by a stray report (a retained message still on
    /// the broker) mustn't wipe the device's name and room.
    pub fn rename(
        &self,
        from: &str,
        to: &str,
        renamed_at: DateTime<Utc>,
    ) -> Result<Option<DeviceState>> {
        let _writing = self.writing.lock().unwrap();
        let (old, existing) = {
            let cache = self.cache.read().unwrap();
            (cache.get(from).cloned(), cache.get(to).cloned())
        };
        let Some(old) = old else {
            return Ok(None);
        };
        let moved = match existing {
            Some(existing) if is_bare(&old) && !is_bare(&existing) => DeviceState::clone(&existing),
            _ => {
                let mut moved = DeviceState::clone(&old);
                moved.device_id = to.to_string();
                moved
            }
        };
        let json = serde_json::to_string(&moved).context("device state serialisation failed")?;
        let write_txn = self.db.begin_write()?;
        {
            let mut devices = write_txn.open_table(DEVICES)?;
            devices.insert(to, json.as_str())?;
            devices.remove(from)?;
            write_txn.open_table(FORGOTTEN)?.remove(to)?;
            Self::note_rename(
                &mut write_txn.open_table(RENAMED)?,
                &RenamedDevice {
                    from: from.to_string(),
                    to: to.to_string(),
                    renamed_at,
                },
            )?;
        }
        write_txn.commit()?;
        let mut cache = self.cache.write().unwrap();
        cache.remove(from);
        self.cache_insert(&mut cache, &moved);
        let mut dirty = self.dirty.lock().unwrap();
        dirty.remove(from);
        dirty.remove(to);
        self.seen.lock().unwrap().remove(from);
        Ok(Some(moved))
    }

    /// Whether `device_id` is an old id of a device renamed since.
    pub fn was_renamed(&self, device_id: &str) -> Result<bool> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(RENAMED)?;
        Ok(table.get(device_id)?.is_some())
    }

    /// Every rename, oldest id first.
    pub fn list_renamed(&self) -> Result<Vec<RenamedDevice>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(RENAMED)?;
        let mut out = Vec::new();
        for row in table.iter()? {
            let (_, v) = row?;
            if let Ok(r) = serde_json::from_str(v.value()) {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Whether there was such a record.
    pub fn unforget(&self, device_id: &str) -> Result<bool> {
        let write_txn = self.db.begin_write()?;
        let removed = {
            let mut table = write_txn.open_table(FORGOTTEN)?;
            let r = table.remove(device_id)?.is_some();
            r
        };
        write_txn.commit()?;
        Ok(removed)
    }
}

#[cfg(test)]
mod forgotten_tests {
    use super::*;

    #[test]
    fn a_removed_device_is_remembered_until_brought_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(dir.path().join("d.redb")).unwrap());
        let store = DeviceStore::new(db).unwrap();
        let f = ForgottenDevice {
            device_id: "hue_lamp".into(),
            plugin_id: "plugin.hue".into(),
            name: "Lamp".into(),
            removed_at: chrono::Utc::now(),
        };
        assert!(!store.is_forgotten("hue_lamp").unwrap());
        store.forget(&f).unwrap();
        assert!(store.is_forgotten("hue_lamp").unwrap());
        assert_eq!(store.list_forgotten().unwrap(), vec![f]);
        assert!(store.unforget("hue_lamp").unwrap());
        assert!(!store.is_forgotten("hue_lamp").unwrap());
    }
}

#[cfg(test)]
mod unreadable_tests {
    use super::*;

    /// One record that no longer deserializes must not hide every device.
    #[test]
    fn a_corrupt_device_record_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(dir.path().join("d.redb")).unwrap());
        let store = DeviceStore::new(Arc::clone(&db)).unwrap();
        store
            .upsert(&DeviceState::new("lamp", "Lamp", "plugin.test"))
            .unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(DEVICES)
            .unwrap()
            .insert("broken", "{not json")
            .unwrap();
        w.commit().unwrap();

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].device_id, "lamp");
    }
}

#[cfg(test)]
mod seen_tests {
    use super::*;
    use chrono::Duration;

    fn store() -> (tempfile::TempDir, Arc<Database>, DeviceStore) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(dir.path().join("d.redb")).unwrap());
        let store = DeviceStore::new(db.clone()).unwrap();
        (dir, db, store)
    }

    /// What is on disk, bypassing the in-memory notes.
    fn on_disk(db: &Database, id: &str) -> DeviceState {
        let txn = db.begin_read().unwrap();
        let table = txn.open_table(DEVICES).unwrap();
        serde_json::from_str(table.get(id).unwrap().unwrap().value()).unwrap()
    }

    #[test]
    fn a_report_that_changed_nothing_is_seen_at_once_and_written_at_the_flush() {
        let (_dir, db, store) = store();
        let lamp = DeviceState::new("lamp", "Lamp", "plugin.x");
        store.upsert(&lamp).unwrap();
        let later = lamp.last_seen + Duration::seconds(30);

        store.note_seen("lamp", later, None);
        assert_eq!(store.get("lamp").unwrap().unwrap().last_seen, later);
        assert_eq!(store.list().unwrap()[0].last_seen, later);
        assert_eq!(
            on_disk(&db, "lamp").last_seen,
            lamp.last_seen,
            "not written yet"
        );

        assert_eq!(store.flush_seen().unwrap(), 1);
        assert_eq!(on_disk(&db, "lamp").last_seen, later);
        assert_eq!(store.flush_seen().unwrap(), 0, "nothing left to write");
    }

    #[test]
    fn a_newer_full_write_wins_and_an_older_one_does_not() {
        let (_dir, db, store) = store();
        let mut lamp = DeviceState::new("lamp", "Lamp", "plugin.x");
        store.upsert(&lamp).unwrap();
        let noted = lamp.last_seen + Duration::seconds(30);
        store.note_seen("lamp", noted, None);

        // Written by someone holding a copy from before the note.
        store.upsert(&lamp).unwrap();
        assert_eq!(store.get("lamp").unwrap().unwrap().last_seen, noted);

        lamp.last_seen = noted + Duration::seconds(5);
        store.upsert(&lamp).unwrap();
        assert_eq!(
            store.flush_seen().unwrap(),
            0,
            "the full write superseded it"
        );
        assert_eq!(on_disk(&db, "lamp").last_seen, lamp.last_seen);
    }

    #[test]
    fn a_removed_device_is_not_brought_back_by_the_flush() {
        let (_dir, _db, store) = store();
        let lamp = DeviceState::new("lamp", "Lamp", "plugin.x");
        store.upsert(&lamp).unwrap();
        store.note_seen("lamp", lamp.last_seen + Duration::seconds(1), None);
        store.delete("lamp").unwrap();
        assert_eq!(store.flush_seen().unwrap(), 0);
        assert!(store.get("lamp").unwrap().is_none());
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    /// A change to what a known device reports is read at once, reaches disk
    /// at the next flush, and is not dirty after it; a new device or changed
    /// metadata is not taken in memory only.
    #[test]
    fn state_only_changes_are_read_at_once_and_written_at_the_flush() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.redb");
        let db = Arc::new(Database::create(&path).unwrap());
        let store = DeviceStore::new(Arc::clone(&db)).unwrap();
        let mut lamp = DeviceState::new("lamp", "Lamp", "plugin.test");
        assert!(
            !store.upsert_state_only(&lamp),
            "a new device is written at once"
        );
        store.upsert(&lamp).unwrap();

        lamp.attributes.insert("on".into(), serde_json::json!(true));
        assert!(store.upsert_state_only(&lamp));
        assert_eq!(
            store.get("lamp").unwrap().unwrap().attributes.get("on"),
            Some(&serde_json::json!(true)),
            "read at once"
        );
        let on_disk = || {
            let txn = db.begin_read().unwrap();
            let table = txn.open_table(DEVICES).unwrap();
            let json = table.get("lamp").unwrap().unwrap().value().to_string();
            serde_json::from_str::<DeviceState>(&json).unwrap()
        };
        assert_eq!(on_disk().attributes.get("on"), None, "not on disk yet");
        assert_eq!(store.flush().unwrap(), 1);
        assert_eq!(
            on_disk().attributes.get("on"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(store.flush().unwrap(), 0, "nothing left to write");

        lamp.name = "Desk lamp".into();
        assert!(
            !store.upsert_state_only(&lamp),
            "metadata is written at once"
        );
    }

    /// Reads come from memory, so they must follow every write and survive a
    /// restart (a fresh store over the same file).
    #[test]
    fn reads_follow_writes_and_a_reopened_store_sees_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.redb");
        {
            let store = DeviceStore::new(Arc::new(Database::create(&path).unwrap())).unwrap();
            let mut lamp = DeviceState::new("lamp", "Lamp", "plugin.test");
            assert_eq!(store.upsert(&lamp).unwrap(), DeviceWrite::Added);
            lamp.attributes.insert("on".into(), serde_json::json!(true));
            assert_eq!(store.upsert(&lamp).unwrap(), DeviceWrite::StateOnly);
            lamp.name = "Desk lamp".into();
            assert_eq!(store.upsert(&lamp).unwrap(), DeviceWrite::MetadataChanged);
            store
                .upsert(&DeviceState::new("fan", "Fan", "plugin.test"))
                .unwrap();
            assert!(store.delete("fan").unwrap());
            assert!(store.get("fan").unwrap().is_none());
            assert_eq!(store.count(), 1);
        }
        let store = DeviceStore::new(Arc::new(Database::create(&path).unwrap())).unwrap();
        let lamp = store.get("lamp").unwrap().unwrap();
        assert_eq!(lamp.name, "Desk lamp");
        assert_eq!(lamp.attributes.get("on"), Some(&serde_json::json!(true)));
        assert_eq!(store.list().unwrap().len(), 1);
    }
}
