//! Dynamic device registry — auto-registers devices with homeCore on first sight.

use plugin_sdk_rs::{DeviceHardware, DevicePublisher};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::Path;
use tracing::{info, warn};

use crate::parser::DeviceUpdate;

/// Tracks which devices have been registered with homeCore.
/// On first sight of a device_id, registers it automatically.
pub struct DeviceRegistry {
    registered: HashSet<String>,
    /// What each device's published schema describes: every attribute it has
    /// reported, by the value it was described from.
    ///
    /// The schema is derived from what a device actually reports, and that set
    /// grows as sensors are paired. Republishing on every reading would churn a
    /// retained topic several times a minute for no change, so it is published
    /// only when a report carries a name it does not describe yet.
    published_attrs: std::collections::HashMap<String, Map<String, Value>>,
    /// Set by the `republish_devices` action; read once on the next report.
    force_republish: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    publisher: DevicePublisher,
    #[allow(dead_code)]
    plugin_id: String,
    /// TRANSITION(plugin-identity): the configured `device_prefix`, which
    /// names each device's id from before ids carried the instance.
    old_prefix: String,
}

impl DeviceRegistry {
    pub fn new(
        publisher: DevicePublisher,
        plugin_id: String,
        old_prefix: String,
        config_path: &str,
    ) -> Self {
        remove_dead_snapshot(config_path);
        Self {
            registered: HashSet::new(),
            published_attrs: std::collections::HashMap::new(),
            force_republish: None,
            publisher,
            plugin_id,
            old_prefix,
        }
    }

    /// Wire the flag `republish_devices` sets.
    pub fn with_force_republish(&mut self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.force_republish = Some(flag);
    }

    /// Forget what has been described, so the next report describes it again.
    ///
    /// **What `republish_devices` sets.** Schema publication is gated on the
    /// reported attribute set having changed, which is right for a station
    /// posting every minute and wrong when core has lost a schema — an
    /// unregister deletes the device *and* its schema, a restore from an older
    /// backup predates it — because the set has not changed and nothing
    /// republishes. Only restarting the plugin helped.
    ///
    /// Takes effect on the gateway's next report rather than immediately:
    /// this plugin is a receiver, and there is nothing to describe until the
    /// hardware says something.
    pub fn forget_published_schemas(&mut self) {
        self.published_attrs.clear();
    }

    /// Process a batch of device updates: register new devices, publish state for all.
    pub async fn process_updates(&mut self, updates: Vec<DeviceUpdate>) {
        // A person asked for everything to be described again, and this is the
        // first report since. Exactly once: the flag clears as it is read.
        if self
            .force_republish
            .as_ref()
            .is_some_and(|f| f.swap(false, std::sync::atomic::Ordering::Relaxed))
        {
            info!("Republish requested, describing every device again");
            self.forget_published_schemas();
        }

        for update in updates {
            let device_id = match self.publisher.device_id(&update.local_id) {
                Ok(id) => id,
                Err(e) => {
                    warn!(local_id = %update.local_id, error = %e, "Skipping a reading with no valid device id");
                    continue;
                }
            };
            if !self.registered.contains(&device_id) {
                self.register_device(&device_id, &update).await;
            }
            self.publish_schema_if_changed(&device_id, &update).await;
            if let Err(e) = self
                .publisher
                .publish_state(&device_id, &update.state)
                .await
            {
                warn!(device_id, error = %e, "Failed to publish state");
            }
        }
    }

    /// Publish this device's schema when the set of attributes it reports has
    /// changed since last time — first sighting included.
    async fn publish_schema_if_changed(&mut self, device_id: &str, update: &DeviceUpdate) {
        let Some(described) = self.schema_change(device_id, &update.state) else {
            return;
        };
        let value = Value::Object(described.clone());
        if let Err(e) = crate::schema::publish(&self.publisher, device_id, &value).await {
            warn!(device_id, error = %e, "Failed to publish device schema");
            return;
        }
        self.published_attrs
            .insert(device_id.to_string(), described);
    }

    /// What the schema describes after `state` — every attribute the device
    /// has reported, by its latest value — or `None` when the one published
    /// already covers it. A reading missing from one report stays described.
    fn schema_change(&self, device_id: &str, state: &Value) -> Option<Map<String, Value>> {
        let obj = state.as_object()?;
        let before = self.published_attrs.get(device_id);
        if before.is_some_and(|b| obj.keys().all(|k| b.contains_key(k))) {
            return None;
        }
        let mut described = before.cloned().unwrap_or_default();
        described.extend(obj.iter().map(|(k, v)| (k.clone(), v.clone())));
        Some(described)
    }

    async fn register_device(&mut self, device_id: &str, update: &DeviceUpdate) {
        // TRANSITION(plugin-identity): the id this device had before ids
        // carried the instance; core moves it, rules and history included.
        let hardware =
            DeviceHardware::new().previously(previous_id(&self.old_prefix, &update.local_id));
        if let Err(e) = self
            .publisher
            .register_device_detailed(
                device_id,
                &update.name,
                Some(update.device_type),
                None, // area — not known from sensor data
                None,
                Some(&hardware),
            )
            .await
        {
            warn!(device_id = %device_id, error = %e, "Failed to register device");
            return;
        }

        if let Err(e) = self.publisher.subscribe_commands(device_id).await {
            warn!(device_id = %device_id, error = %e, "Failed to subscribe commands");
        }

        if let Err(e) = self.publisher.publish_availability(device_id, true).await {
            warn!(device_id, error = %e, "Failed to publish availability");
        }

        info!(device_id = %device_id, device_type = update.device_type, name = %update.name, "Auto-registered new device");
        self.registered.insert(device_id.to_string());
    }

    /// The devices the gateway has reported since the plugin started.
    pub fn reported(&self) -> &HashSet<String> {
        &self.registered
    }
}

/// `.published-device-ids.json` beside the config: written by this registry
/// on every new device and read by nothing (the SDK keeps its own snapshot,
/// `.published-device-ids.<plugin_id>.json`), and shared by every copy of
/// the plugin. No longer written; an old one is removed.
fn remove_dead_snapshot(config_path: &str) {
    let dead = Path::new(config_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(".published-device-ids.json");
    match std::fs::remove_file(&dead) {
        Ok(()) => info!(path = %dead.display(), "Removed an unused device-id file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            warn!(path = %dead.display(), error = %e, "Could not remove an unused device-id file")
        }
    }
}

/// TRANSITION(plugin-identity): the id a device had before ids carried the
/// instance — the configured `device_prefix` and the local id
/// (`ecowitt_temp_1` for `ecowitt.temp_1`). Sent as `previous_id` so core
/// renames the device, its rules and its history. Goes with the per-device
/// rename.
pub fn previous_id(device_prefix: &str, local_id: &str) -> String {
    format!("{device_prefix}_{local_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The house's ecowitt devices, old id → new local id
    /// (`sandbox/replica/house/devices.json`).
    const HOUSE: [(&str, &str); 6] = [
        ("ecowitt_weather", "weather"),
        ("ecowitt_indoor", "indoor"),
        ("ecowitt_piezo_rain", "piezo_rain"),
        ("ecowitt_lightning", "lightning"),
        ("ecowitt_temp_1", "temp_1"),
        ("ecowitt_gw_7c87cebe93c4", "gw_7c87cebe93c4"),
    ];

    #[test]
    fn new_and_previous_ids_for_the_house() {
        let publisher = DevicePublisher::test_instance("plugin.ecowitt");
        for (old, local) in HOUSE {
            assert_eq!(
                publisher.device_id(local).unwrap(),
                format!("ecowitt.{local}")
            );
            assert_eq!(previous_id("ecowitt", local), old);
        }
    }

    /// A report without one of a device's readings — a value the gateway
    /// could not read (`--`), or the poll and the upload naming slightly
    /// different sets — does not take that reading out of its schema: the
    /// schema describes everything the device has reported, so it is not
    /// republished smaller and then larger again report by report.
    #[test]
    fn a_reading_missing_from_one_report_stays_in_the_schema() {
        let mut reg = DeviceRegistry::new(
            DevicePublisher::test_instance("plugin.ecowitt"),
            "plugin.ecowitt".into(),
            "ecowitt".into(),
            "/nonexistent/config.toml",
        );
        let id = "ecowitt.temp_1";
        let full =
            serde_json::json!({ "temperature": 20.5, "humidity": 40.0, "battery_low": false });
        let described = reg.schema_change(id, &full).expect("first sight");
        reg.published_attrs.insert(id.into(), described);

        let lost = serde_json::json!({ "humidity": 41.0, "battery_low": false });
        assert!(
            reg.schema_change(id, &lost).is_none(),
            "a reading that went missing for one report is still described"
        );

        let more = serde_json::json!({ "humidity": 41.0, "battery_low": false, "voltage": 1.4 });
        let described = reg.schema_change(id, &more).expect("a new reading");
        let mut names: Vec<&String> = described.keys().collect();
        names.sort();
        assert_eq!(names, ["battery_low", "humidity", "temperature", "voltage"]);
        assert_eq!(
            described["temperature"], 20.5,
            "described from its last value"
        );
    }

    /// The dead snapshot goes; the SDK's own (scoped) one stays.
    #[test]
    fn only_the_dead_snapshot_is_removed() {
        let dir = std::env::temp_dir().join(format!("hc-ecowitt-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dead = dir.join(".published-device-ids.json");
        let sdk = dir.join(".published-device-ids.plugin.ecowitt.json");
        std::fs::write(&dead, "[]").unwrap();
        std::fs::write(&sdk, "[]").unwrap();
        let config = dir.join("plugin.ecowitt.toml");
        remove_dead_snapshot(config.to_str().unwrap());
        assert!(!dead.exists());
        assert!(sdk.exists());
        // Nothing there is fine too.
        remove_dead_snapshot(config.to_str().unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The old id uses the prefix the operator configured, not the default.
    #[test]
    fn previous_id_follows_the_configured_prefix() {
        assert_eq!(previous_id("wx", "temp_3"), "wx_temp_3");
    }
}
