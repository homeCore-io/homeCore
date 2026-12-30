//! The rule engine's view of every device: attributes to read now, and a
//! [`DeviceSnapshot`] that a firing takes without copying.

use dashmap::mapref::one::Ref;
use dashmap::DashMap;
use hc_scripting::DeviceSnapshot;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::Mutex;

/// Each device's current attributes. Reads go to a concurrent map; every
/// write also updates the shared snapshot, so [`snapshot`](Self::snapshot)
/// is a reference count rather than a copy of the house.
#[derive(Default)]
pub struct LiveDevices {
    attrs: DashMap<String, HashMap<String, JsonValue>>,
    snapshot: Mutex<DeviceSnapshot>,
}

impl LiveDevices {
    pub fn new() -> Self {
        Self::default()
    }

    /// The device's attributes as they are now.
    pub fn get(&self, device_id: &str) -> Option<Ref<'_, String, HashMap<String, JsonValue>>> {
        self.attrs.get(device_id)
    }

    /// Replace the device's attributes.
    pub fn insert(&self, device_id: String, attributes: HashMap<String, JsonValue>) {
        let object = JsonValue::Object(
            attributes
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        // Both under the snapshot lock, so a snapshot never sees a device
        // older than a read just made.
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.insert(device_id.clone(), object);
        self.attrs.insert(device_id, attributes);
    }

    /// Forget a device that left the house.
    pub fn remove(&self, device_id: &str) {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.remove(device_id);
        self.attrs.remove(device_id);
    }

    /// The ids of every device held.
    pub fn ids(&self) -> Vec<String> {
        self.attrs.iter().map(|e| e.key().clone()).collect()
    }

    /// Every device as it is now, unchanged by later reports.
    pub fn snapshot(&self) -> DeviceSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}
