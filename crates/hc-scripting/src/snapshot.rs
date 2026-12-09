//! Device states as a rule run sees them, taken without copying.
//!
//! A rule run reads the devices as they were when it fired, so it holds a
//! snapshot. Copying every device's attributes for each firing cost
//! milliseconds in a small house and grew with every device added: it was the
//! largest part of the time from a report to its rule's action. A
//! [`DeviceSnapshot`] is shared instead. Its devices sit in shards behind
//! reference counts; taking one is a single reference count, and changing a
//! device afterwards copies only that device's shard, and only while some run
//! still holds the old one.

use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::Arc;

const SHARDS: usize = 64;

type Shard = HashMap<String, Arc<JsonValue>>;

/// Every device's attributes (an object per device id), cheap to clone and
/// unchanged by later reports.
#[derive(Clone)]
pub struct DeviceSnapshot {
    shards: Arc<Vec<Arc<Shard>>>,
    hasher: std::collections::hash_map::RandomState,
}

impl Default for DeviceSnapshot {
    fn default() -> Self {
        Self {
            shards: Arc::new((0..SHARDS).map(|_| Arc::new(Shard::new())).collect()),
            hasher: Default::default(),
        }
    }
}

impl std::fmt::Debug for DeviceSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl DeviceSnapshot {
    pub fn new() -> Self {
        Self::default()
    }

    fn shard_of(&self, device_id: &str) -> usize {
        (self.hasher.hash_one(device_id) as usize) % SHARDS
    }

    /// The device's attributes, an object.
    pub fn get(&self, device_id: &str) -> Option<&JsonValue> {
        self.shards[self.shard_of(device_id)]
            .get(device_id)
            .map(Arc::as_ref)
    }

    pub fn contains_key(&self, device_id: &str) -> bool {
        self.shards[self.shard_of(device_id)].contains_key(device_id)
    }

    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.shards.iter().all(|s| s.is_empty())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &JsonValue)> {
        self.shards
            .iter()
            .flat_map(|s| s.iter().map(|(k, v)| (k, v.as_ref())))
    }

    /// Set a device's attributes. Snapshots taken earlier keep what they had.
    pub fn insert(&mut self, device_id: String, attributes: JsonValue) {
        let i = self.shard_of(&device_id);
        let shards = Arc::make_mut(&mut self.shards);
        Arc::make_mut(&mut shards[i]).insert(device_id, Arc::new(attributes));
    }

    pub fn remove(&mut self, device_id: &str) {
        let i = self.shard_of(device_id);
        if self.shards[i].contains_key(device_id) {
            let shards = Arc::make_mut(&mut self.shards);
            Arc::make_mut(&mut shards[i]).remove(device_id);
        }
    }
}

impl FromIterator<(String, JsonValue)> for DeviceSnapshot {
    fn from_iter<I: IntoIterator<Item = (String, JsonValue)>>(iter: I) -> Self {
        let mut snap = Self::default();
        for (id, attrs) in iter {
            snap.insert(id, attrs);
        }
        snap
    }
}

impl From<HashMap<String, JsonValue>> for DeviceSnapshot {
    fn from(map: HashMap<String, JsonValue>) -> Self {
        map.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_snapshot_keeps_what_it_had_when_a_device_changes() {
        let mut live: DeviceSnapshot = (0..500)
            .map(|i| (format!("dev{i}"), json!({"on": false})))
            .collect();
        let taken = live.clone();
        live.insert("dev7".into(), json!({"on": true}));
        live.remove("dev8");
        live.insert("new".into(), json!({}));

        assert_eq!(taken.get("dev7"), Some(&json!({"on": false})));
        assert!(taken.contains_key("dev8"));
        assert!(!taken.contains_key("new"));
        assert_eq!(taken.len(), 500);

        assert_eq!(live.get("dev7"), Some(&json!({"on": true})));
        assert!(!live.contains_key("dev8"));
        assert_eq!(live.len(), 500);
        assert_eq!(live.iter().count(), 500);
    }
}
