//! redb-backed device schema registry: upsert and get.
//!
//! Every schema is also held in memory, written through on each change, so
//! reads never parse records: the app's device list reads them all.

use anyhow::{Context, Result};
use hc_types::DeviceSchema;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

pub const DEVICE_SCHEMAS: TableDefinition<&str, &[u8]> = TableDefinition::new("device_schemas");

pub struct SchemaStore {
    db: Arc<Database>,
    /// Every readable schema on disk, by device id.
    cache: RwLock<BTreeMap<String, Arc<DeviceSchema>>>,
    /// Held across each write and its cache update.
    writing: Mutex<()>,
}

/// Whether two schemas say the same thing, whatever order their maps are in.
fn same_schema(a: &DeviceSchema, b: &DeviceSchema) -> bool {
    match (serde_json::to_value(a), serde_json::to_value(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

impl SchemaStore {
    pub fn new(db: Arc<Database>) -> Result<Self> {
        let write_txn = db.begin_write()?;
        write_txn.open_table(DEVICE_SCHEMAS)?;
        write_txn.commit()?;
        let cache = RwLock::new(Self::load(&db)?);
        Ok(Self {
            db,
            cache,
            writing: Mutex::new(()),
        })
    }

    fn load(db: &Database) -> Result<BTreeMap<String, Arc<DeviceSchema>>> {
        let read_txn = db.begin_read()?;
        let table = read_txn.open_table(DEVICE_SCHEMAS)?;
        let mut results = BTreeMap::new();
        let mut bad = Vec::new();
        for entry in table.iter()? {
            let (key, value) = entry?;
            let device_id = key.value().to_string();
            match serde_json::from_slice::<DeviceSchema>(value.value()) {
                Ok(schema) => {
                    results.insert(device_id, Arc::new(schema));
                }
                Err(_) => bad.push(device_id),
            }
        }
        crate::warn_unreadable("device schema", &bad);
        Ok(results)
    }

    pub fn upsert(&self, device_id: &str, schema: &DeviceSchema) -> Result<()> {
        let bytes = serde_json::to_vec(schema).context("device schema serialisation failed")?;
        let _writing = self.writing.lock().unwrap();
        // Every plugin sends every device's schema again each time it starts,
        // nearly always unchanged: a synced commit each held the state bridge
        // up at exactly the moment every device was reporting.
        let unchanged = self
            .cache
            .read()
            .unwrap()
            .get(device_id)
            // Compared as JSON values, whose maps are ordered. Compared as
            // bytes, two equal schemas rarely matched: their attributes are
            // a hash map, written out in a different order by each copy, so
            // the commit this is here to skip ran for nearly every device.
            .is_some_and(|cached| same_schema(cached, schema));
        if unchanged {
            return Ok(());
        }
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(DEVICE_SCHEMAS)?;
            table.insert(device_id, bytes.as_slice())?;
        }
        write_txn.commit()?;
        self.cache
            .write()
            .unwrap()
            .insert(device_id.to_string(), Arc::new(schema.clone()));
        Ok(())
    }

    pub fn get(&self, device_id: &str) -> Result<Option<DeviceSchema>> {
        Ok(self
            .cache
            .read()
            .unwrap()
            .get(device_id)
            .map(|s| DeviceSchema::clone(s)))
    }

    pub fn list(&self) -> Result<Vec<(String, DeviceSchema)>> {
        Ok(self
            .cache
            .read()
            .unwrap()
            .iter()
            .map(|(id, s)| (id.clone(), DeviceSchema::clone(s)))
            .collect())
    }

    pub fn delete(&self, device_id: &str) -> Result<bool> {
        let _writing = self.writing.lock().unwrap();
        let write_txn = self.db.begin_write()?;
        let removed = {
            let mut table = write_txn.open_table(DEVICE_SCHEMAS)?;
            let removed = table.remove(device_id)?.is_some();
            removed
        };
        write_txn.commit()?;
        self.cache.write().unwrap().remove(device_id);
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One schema that no longer deserializes must not hide every other one.
    /// The same schema read twice is the same schema, though each copy's
    /// attribute map has an order of its own.
    #[test]
    fn a_schema_sent_again_is_seen_as_unchanged() {
        let attributes: serde_json::Map<String, serde_json::Value> = (0..40)
            .map(|n| (format!("attr_{n}"), serde_json::json!({ "kind": "bool" })))
            .collect();
        let text = serde_json::json!({ "attributes": attributes }).to_string();
        let a: DeviceSchema = serde_json::from_str(&text).unwrap();
        let b: DeviceSchema = serde_json::from_str(&text).unwrap();
        assert!(super::same_schema(&a, &b));
        let mut other: serde_json::Value = serde_json::from_str(&text).unwrap();
        other["attributes"]["attr_0"]["kind"] = serde_json::json!("integer");
        let c: DeviceSchema = serde_json::from_value(other).unwrap();
        assert!(!super::same_schema(&a, &c));
    }

    #[test]
    fn a_corrupt_schema_record_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(dir.path().join("s.redb")).unwrap());
        let store = SchemaStore::new(Arc::clone(&db)).unwrap();
        store.upsert("lamp", &DeviceSchema::default()).unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(DEVICE_SCHEMAS)
            .unwrap()
            .insert("broken", b"{not json".as_slice())
            .unwrap();
        w.commit().unwrap();

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "lamp");
    }
}
