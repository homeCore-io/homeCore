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
/// Where homeCore 0.3.5 kept the one-time move of its own devices to
/// `core.<id>`. Nothing reads it now; dropped at start where it is left.
const RENAMED: TableDefinition<&str, &str> = TableDefinition::new("renamed_devices");

/// A plugin device a person removed, and when.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ForgottenDevice {
    pub device_id: String,
    pub plugin_id: String,
    /// What it was called, to recognise it in the list.
    pub name: String,
    pub removed_at: chrono::DateTime<chrono::Utc>,
    /// Removed because its plugin was uninstalled, not one by one: kept out
    /// so a plugin still running briefly after its Stop can't bring it back,
    /// and brought back when the plugin is installed again.
    #[serde(default)]
    pub uninstalled: bool,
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

impl DeviceStore {
    pub fn new(db: Arc<Database>) -> Result<Self> {
        let write_txn = db.begin_write()?;
        write_txn.open_table(DEVICES)?;
        write_txn.open_table(FORGOTTEN)?;
        write_txn.delete_table(RENAMED)?;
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
                    tracing::warn!(
                        device_id = %s.device_id,
                        error = %e,
                        "Did not save the state of device {} to the state database: it cannot be turned into JSON ({e}). The other devices are saved; this one keeps its last saved state after a restart",
                        s.device_id
                    );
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

    /// Take in what `state` reports for a known device, in memory like
    /// [`upsert_state_only`](Self::upsert_state_only), whatever its metadata
    /// says: the name, room and the rest stay as the record holds them now.
    /// `false` when there is no such device.
    ///
    /// For core's own devices (a timer counting, a helper changing): they
    /// read the record, change its state and write it back whole. A rename
    /// landing between the two was written over with the old name.
    pub fn write_state(&self, state: &DeviceState) -> bool {
        let mut cache = self.cache.write().unwrap();
        let Some(current) = cache.get(&state.device_id) else {
            return false;
        };
        let merged = current.with_state_of(state);
        self.cache_insert(&mut cache, &merged);
        self.dirty.lock().unwrap().insert(state.device_id.clone());
        true
    }

    /// Write a device, and say what kind of write it was — so the caller can
    /// announce a new device or changed metadata without a second read.
    ///
    /// The previous record is compared under `writing`, so two writers racing
    /// on one device each compare against what the other actually left.
    pub fn upsert(&self, state: &DeviceState) -> Result<DeviceWrite> {
        Ok(self
            .write(state, false)?
            .expect("a write that may add a device always writes"))
    }

    /// [`upsert`](Self::upsert), but only if the device is still there:
    /// `None`, and nothing written, when it is not.
    ///
    /// For a writer that read the device, worked on it and writes it back (a
    /// state report, an availability). Someone removing the device in between
    /// had it written straight back as a new device: it was in the list
    /// again, and among the removed devices too. The check is made under the
    /// lock [`delete`](Self::delete) holds, so the two cannot cross.
    pub fn upsert_existing(&self, state: &DeviceState) -> Result<Option<DeviceWrite>> {
        self.write(state, true)
    }

    fn write(&self, state: &DeviceState, only_existing: bool) -> Result<Option<DeviceWrite>> {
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
                // Dropping the transaction writes nothing.
                None if only_existing => return Ok(None),
                None => DeviceWrite::Added,
            };
            table.insert(state.device_id.as_str(), json.as_str())?;
            kind
        };
        write_txn.commit()?;
        let mut cache = self.cache.write().unwrap();
        self.cache_insert(&mut cache, state);
        // Unmarked under the cache lock: a state-only change landing after
        // this marks its device again, and the next flush writes it.
        self.dirty.lock().unwrap().remove(&state.device_id);
        Ok(Some(kind))
    }

    /// Change a device as it stands now: `change` is given the newest record
    /// and what it leaves is written, all under the store's own write path.
    /// `None` when there is no such device. The id can't be changed.
    ///
    /// **Why not read, change and [`upsert`](Self::upsert).** A caller that
    /// read a device, waited on anything, then wrote its copy back put the
    /// whole record back as it was read: a state report that arrived in
    /// between was undone, so renaming a lamp or moving it to another room
    /// could show it on again after it had gone off. Here only what `change`
    /// touches is changed. `change` may be run twice (a report can land while
    /// the write commits), so it must set values, not toggle them.
    pub fn update(
        &self,
        device_id: &str,
        change: &dyn Fn(&mut DeviceState),
    ) -> Result<Option<(DeviceWrite, DeviceState)>> {
        let apply = |current: &DeviceState| {
            let mut state = current.clone();
            change(&mut state);
            state.device_id = current.device_id.clone();
            state
        };
        let _writing = self.writing.lock().unwrap();
        let Some(read) = self.cache.read().unwrap().get(device_id).cloned() else {
            return Ok(None);
        };
        let state = apply(&read);
        let json = serde_json::to_string(&state).context("device state serialisation failed")?;
        let before = serde_json::to_string(&*read).context("device state serialisation failed")?;
        if json == before {
            return Ok(Some((DeviceWrite::StateOnly, state)));
        }
        let kind = if read.same_metadata(&state) {
            DeviceWrite::StateOnly
        } else {
            DeviceWrite::MetadataChanged
        };
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(DEVICES)?;
            table.insert(device_id, json.as_str())?;
        }
        write_txn.commit()?;

        let mut cache = self.cache.write().unwrap();
        match cache.get(device_id) {
            // Nothing landed while this committed: memory and disk agree.
            Some(current) if Arc::ptr_eq(current, &read) => {
                cache.insert(device_id.to_string(), Arc::new(state.clone()));
                self.dirty.lock().unwrap().remove(device_id);
                self.seen.lock().unwrap().remove(device_id);
                Ok(Some((kind, state)))
            }
            // A report landed meanwhile (reports don't wait on `writing`):
            // the change is laid over it rather than over what was read, and
            // the next flush puts the newer state on disk.
            Some(current) => {
                let state = apply(current);
                cache.insert(device_id.to_string(), Arc::new(state.clone()));
                self.dirty.lock().unwrap().insert(device_id.to_string());
                Ok(Some((kind, state)))
            }
            // Removals hold `writing`, so this can't be; said rather than
            // putting back a device that is gone.
            None => Ok(None),
        }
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
            let (key, v) = row?;
            match serde_json::from_str::<ForgottenDevice>(v.value()) {
                Ok(f) => out.push(f),
                Err(e) => tracing::warn!(
                    key = key.value(),
                    error = %e,
                    "Leaving out removed device {} from the list of removed devices: its stored record does not read ({e}). It stays in the state database unchanged",
                    key.value()
                ),
            }
        }
        out.sort_by_key(|f| std::cmp::Reverse(f.removed_at));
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
            uninstalled: false,
        };
        assert!(!store.is_forgotten("hue_lamp").unwrap());
        store.forget(&f).unwrap();
        assert!(store.is_forgotten("hue_lamp").unwrap());
        assert_eq!(store.list_forgotten().unwrap(), vec![f]);
        assert!(store.unforget("hue_lamp").unwrap());
        assert!(!store.is_forgotten("hue_lamp").unwrap());
    }

    /// 0.3.5's list of moved devices is dropped at start, and a store
    /// without it opens as well.
    #[test]
    fn the_old_renamed_devices_table_is_dropped() {
        use redb::ReadableDatabase;
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(dir.path().join("d.redb")).unwrap());
        let w = db.begin_write().unwrap();
        w.open_table(RENAMED)
            .unwrap()
            .insert("mode_night", r#"{"to":"core.mode_night"}"#)
            .unwrap();
        w.commit().unwrap();
        DeviceStore::new(Arc::clone(&db)).unwrap();
        let r = db.begin_read().unwrap();
        assert!(r.open_table(RENAMED).is_err(), "the table is gone");
        drop(r);
        DeviceStore::new(db).unwrap();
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

    /// A timer's tick written from a copy read before a rename keeps the rename.
    #[test]
    fn a_state_write_keeps_a_rename_made_since_the_device_was_read() {
        let (_dir, _db, store) = store();
        let timer = DeviceState::new("core.timer_tea", "Tea", "core.timer");
        store.upsert(&timer).unwrap();
        let mut read = store.get("core.timer_tea").unwrap().unwrap();
        store
            .update("core.timer_tea", &|d| {
                d.name_override = Some("Kettle".into())
            })
            .unwrap();
        read.attributes
            .insert("state".into(), serde_json::json!("running"));
        assert!(store.write_state(&read));
        let now = store.get("core.timer_tea").unwrap().unwrap();
        assert_eq!(now.name_override.as_deref(), Some("Kettle"));
        assert_eq!(now.attributes["state"], serde_json::json!("running"));
        assert!(!store.write_state(&DeviceState::new("ghost", "g", "p")));
    }

    /// A rename made from a copy read before a state report used to put the
    /// whole old record back, undoing the report. A change through `update`
    /// touches only what it names, and reaches disk.
    #[test]
    fn a_change_keeps_a_state_report_made_since_the_caller_read_the_device() {
        let (_dir, db, store) = store();
        let lamp = DeviceState::new("lamp", "Lamp", "plugin.x");
        store.upsert(&lamp).unwrap();
        // What a handler read before it waited on something else.
        let _stale = store.get("lamp").unwrap().unwrap();

        let mut report = lamp.clone();
        report
            .attributes
            .insert("on".into(), serde_json::json!(true));
        assert!(store.upsert_state_only(&report));

        let (kind, written) = store
            .update("lamp", &|d| d.name_override = Some("Reading lamp".into()))
            .unwrap()
            .unwrap();
        assert_eq!(kind, DeviceWrite::MetadataChanged);
        assert_eq!(written.attributes["on"], serde_json::json!(true));
        let now = store.get("lamp").unwrap().unwrap();
        assert_eq!(now.name_override.as_deref(), Some("Reading lamp"));
        assert_eq!(now.attributes["on"], serde_json::json!(true));
        let disk = on_disk(&db, "lamp");
        assert_eq!(disk.name_override.as_deref(), Some("Reading lamp"));
        assert_eq!(disk.attributes["on"], serde_json::json!(true));

        // Nothing to change: nothing written, and said to be so.
        let (kind, _) = store
            .update("lamp", &|d| d.name_override = Some("Reading lamp".into()))
            .unwrap()
            .unwrap();
        assert_eq!(kind, DeviceWrite::StateOnly);
        assert!(store.update("ghost", &|_| {}).unwrap().is_none());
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

    /// A state report read the device, and wrote it back after someone had
    /// removed it: the device was added again, listed and removed at once.
    #[test]
    fn a_device_removed_meanwhile_is_not_written_back() {
        let (_dir, _db, store) = store();
        let mut lamp = DeviceState::new("test.lamp", "Lamp", "plugin.test");
        store.upsert(&lamp).unwrap();

        // Still there: written, state or metadata.
        lamp.attributes.insert("on".into(), serde_json::json!(true));
        assert_eq!(
            store.upsert_existing(&lamp).unwrap(),
            Some(DeviceWrite::StateOnly)
        );
        lamp.name = "Lamp two".into();
        assert_eq!(
            store.upsert_existing(&lamp).unwrap(),
            Some(DeviceWrite::MetadataChanged)
        );

        // Removed while the report was being worked out.
        assert!(store.delete("test.lamp").unwrap());
        lamp.attributes
            .insert("on".into(), serde_json::json!(false));
        assert!(!store.upsert_state_only(&lamp));
        assert_eq!(store.upsert_existing(&lamp).unwrap(), None);
        assert!(store.get("test.lamp").unwrap().is_none());
        assert!(store.list().unwrap().is_empty());
        // A new device still goes in the usual way.
        assert_eq!(store.upsert(&lamp).unwrap(), DeviceWrite::Added);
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
