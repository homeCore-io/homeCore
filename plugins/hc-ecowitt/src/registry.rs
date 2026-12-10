//! Dynamic device registry — auto-registers devices with homeCore on first sight.

use anyhow::Result;
use plugin_sdk_rs::{DeviceHardware, DevicePublisher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

use crate::parser::DeviceUpdate;

/// Tracks which devices have been registered with homeCore.
/// On first sight of a device_id, registers it automatically.
pub struct DeviceRegistry {
    registered: HashSet<String>,
    /// The attribute names last published in each device's schema.
    ///
    /// The schema is derived from what a device actually reports, and that set
    /// grows as sensors are paired. Republishing on every reading would churn a
    /// retained topic several times a minute for no change, so it is published
    /// only when the set of names differs from last time.
    published_attrs: std::collections::HashMap<String, Vec<String>>,
    /// Set by the `republish_devices` action; read once on the next report.
    force_republish: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    publisher: DevicePublisher,
    #[allow(dead_code)]
    plugin_id: String,
    /// TRANSITION(plugin-identity): the configured `device_prefix`, which
    /// names each device's id from before ids carried the instance.
    old_prefix: String,
    cache_path: PathBuf,
}

impl DeviceRegistry {
    pub fn new(
        publisher: DevicePublisher,
        plugin_id: String,
        old_prefix: String,
        config_path: &str,
    ) -> Self {
        let cache_path = Path::new(config_path)
            .parent()
            .unwrap_or(Path::new("."))
            .join(".published-device-ids.json");

        Self {
            registered: HashSet::new(),
            published_attrs: std::collections::HashMap::new(),
            force_republish: None,
            publisher,
            plugin_id,
            old_prefix,
            cache_path,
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
            let _ = self
                .publisher
                .publish_state(&device_id, &update.state)
                .await;
        }
    }

    /// Publish this device's schema when the set of attributes it reports has
    /// changed since last time — first sighting included.
    async fn publish_schema_if_changed(&mut self, device_id: &str, update: &DeviceUpdate) {
        let Some(obj) = update.state.as_object() else {
            return;
        };
        let mut names: Vec<String> = obj.keys().cloned().collect();
        names.sort();
        if self.published_attrs.get(device_id) == Some(&names) {
            return;
        }
        if let Err(e) = crate::schema::publish(&self.publisher, device_id, &update.state).await {
            warn!(device_id, error = %e, "Failed to publish device schema");
            return;
        }
        self.published_attrs.insert(device_id.to_string(), names);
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

        let _ = self.publisher.publish_availability(device_id, true).await;

        info!(device_id = %device_id, device_type = update.device_type, name = %update.name, "Auto-registered new device");
        self.registered.insert(device_id.to_string());
        let _ = self.save_cache();
    }

    /// The devices the gateway has reported since the plugin started.
    pub fn reported(&self) -> &HashSet<String> {
        &self.registered
    }

    fn save_cache(&self) -> Result<()> {
        let ids: Vec<&String> = self.registered.iter().collect();
        let payload = serde_json::to_vec_pretty(&ids)?;
        std::fs::write(&self.cache_path, payload)?;
        Ok(())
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

    /// The old id uses the prefix the operator configured, not the default.
    #[test]
    fn previous_id_follows_the_configured_prefix() {
        assert_eq!(previous_id("wx", "temp_3"), "wx_temp_3");
    }
}
