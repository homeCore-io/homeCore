//! What the bridge, the slow refresher and the plugin's actions share: the
//! controllers, their firmware, which restarts were asked for, and how to say
//! a device's alerts.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use plugin_sdk_rs::types::PluginAlert;
use plugin_sdk_rs::DevicePublisher;
use serde_json::Value;
use tokio::sync::Notify;
use tracing::warn;

use crate::config::{DeviceConfig, WledConfig};
use crate::firmware;

/// How long an unexpected restart stays an alert.
pub const RESTART_ALERT_FOR: Duration = Duration::from_secs(24 * 3600);

#[derive(Clone)]
pub struct Runtime {
    pub cfg: WledConfig,
    pub config_path: String,
    pub publisher: DevicePublisher,
    pub firmware: firmware::Statuses,
    /// When this plugin last restarted a controller itself (a reboot, an
    /// update), so the refresher doesn't call that one unexpected.
    pub expected_restart: Arc<Mutex<HashMap<String, Instant>>>,
    /// An unexpected restart, by device: when it was seen, for its alert.
    pub restarted: Arc<Mutex<HashMap<String, (Instant, String)>>>,
    /// Wakes a device's refresher early — after its presets change, say.
    pub refresh: Arc<HashMap<String, Arc<Notify>>>,
    /// Each controller's schema as last published, with its own names
    /// (`schema::schema_named`) — what a republish sends again.
    pub schemas: Arc<Mutex<HashMap<String, Value>>>,
    /// One warning naming every configured controller that is not answering.
    pub not_answering: plugin_sdk_rs::NotAnswering,
    /// A controller being identified: what it showed before the flash, and
    /// which identify flashed it last. A second identify during the flash
    /// keeps the first's "before" (not the white), and only the last puts it
    /// back.
    pub identifying: Arc<Mutex<HashMap<String, (Value, u64)>>>,
}

impl Runtime {
    pub fn new(
        cfg: WledConfig,
        config_path: &str,
        publisher: DevicePublisher,
        notices: plugin_sdk_rs::PluginNotices,
    ) -> Self {
        let refresh = cfg
            .devices
            .iter()
            .map(|d| (d.device_id.clone(), Arc::new(Notify::new())))
            .collect();
        Self {
            cfg,
            config_path: config_path.to_string(),
            publisher,
            firmware: Arc::default(),
            expected_restart: Arc::default(),
            restarted: Arc::default(),
            refresh: Arc::new(refresh),
            schemas: Arc::default(),
            not_answering: plugin_sdk_rs::NotAnswering::new(notices, "WLED controller"),
            identifying: Arc::default(),
        }
    }

    /// An identify starting: the state to put back afterwards (an earlier
    /// identify's, if one is still flashing, else `now`), and its turn.
    pub fn identify_begin(&self, hc_id: &str, now: Value) -> u64 {
        let mut all = self.identifying.lock().unwrap();
        let e = all.entry(hc_id.to_string()).or_insert((now, 0));
        e.1 += 1;
        e.1
    }

    /// An identify ending: the state to put back, if it was the last one
    /// started (an identify started since puts it back itself).
    pub fn identify_end(&self, hc_id: &str, turn: u64) -> Option<Value> {
        let mut all = self.identifying.lock().unwrap();
        if all.get(hc_id).map(|e| e.1) != Some(turn) {
            return None;
        }
        all.remove(hc_id).map(|e| e.0)
    }

    /// Say whether `dev` answered: its availability, and the plugin-page
    /// warning listing the controllers that do not.
    pub async fn mark(&self, dev: &DeviceConfig, online: bool) {
        if let Err(e) = self.publisher.set_available(&dev.device_id, online).await {
            warn!(hc_id = %dev.device_id, online, error = %e, "Could not tell homeCore that WLED {} ({}) is {}: {e}. homeCore may show it wrongly until its availability is sent again", dev.name, dev.host, if online { "online" } else { "offline" });
        }
        if online {
            self.not_answering.answered(&dev.device_id);
        } else {
            self.not_answering
                .failed(&dev.device_id, format!("{} ({})", dev.name, dev.host));
        }
    }

    pub fn device(&self, hc_id: &str) -> Option<&DeviceConfig> {
        self.cfg.devices.iter().find(|d| d.device_id == hc_id)
    }

    /// The device a plugin action names by `device_id` (its homeCore id) or
    /// `host`; the only one, when there is only one and none is named.
    pub fn named(&self, params: &Value) -> Result<&DeviceConfig, String> {
        let want = params
            .get("device_id")
            .or_else(|| params.get("host"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match want {
            Some(w) => self
                .cfg
                .devices
                .iter()
                .find(|d| d.host == w || d.is(w))
                .ok_or_else(|| format!("no WLED controller is {w}")),
            None if self.cfg.devices.len() == 1 => Ok(&self.cfg.devices[0]),
            None => Err("say which controller: `device_id`".into()),
        }
    }

    /// The schema to (re)publish for a controller: its named one, once the
    /// refresher has made it.
    pub fn schema_for(&self, hc_id: &str) -> Value {
        self.schemas
            .lock()
            .unwrap()
            .get(hc_id)
            .cloned()
            .unwrap_or_else(crate::schema::schema_json)
    }

    pub fn wake(&self, hc_id: &str) {
        if let Some(n) = self.refresh.get(hc_id) {
            n.notify_one();
        }
    }

    pub fn expect_restart(&self, hc_id: &str) {
        self.expected_restart
            .lock()
            .unwrap()
            .insert(hc_id.to_string(), Instant::now());
    }

    /// Whether this plugin restarted it in the last ten minutes.
    pub fn restart_was_expected(&self, hc_id: &str) -> bool {
        self.expected_restart
            .lock()
            .unwrap()
            .get(hc_id)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(600))
    }

    /// Everything true of the device now, as alerts, said to homeCore whole.
    pub async fn publish_alerts(&self, hc_id: &str) {
        let mut alerts: Vec<PluginAlert> = self
            .firmware
            .lock()
            .unwrap()
            .get(hc_id)
            .map(|s| s.alerts())
            .unwrap_or_default();
        {
            let mut r = self.restarted.lock().unwrap();
            if r.get(hc_id)
                .is_some_and(|(at, _)| at.elapsed() > RESTART_ALERT_FOR)
            {
                r.remove(hc_id);
            }
            if let Some((_, when)) = r.get(hc_id) {
                alerts.push(PluginAlert::new("restarted", "Restarted by itself").key(when.clone()));
            }
        }
        if let Err(e) = self.publisher.set_alerts(hc_id, &alerts).await {
            warn!(hc_id, error = %e, "Could not send the alerts (firmware update, restarted by itself) of WLED {hc_id} to homeCore: {e}. Sent again at its next info refresh");
        }
    }

    /// The firmware attributes, published on the device.
    pub async fn publish_firmware(&self, hc_id: &str) {
        let attrs = self
            .firmware
            .lock()
            .unwrap()
            .get(hc_id)
            .map(|s| s.attributes());
        if let Some(a) = attrs {
            if let Err(e) = self.publisher.publish_state_partial(hc_id, &a).await {
                warn!(hc_id, error = %e, "Could not send the firmware status of WLED {hc_id} to homeCore: {e}. Sent again at its next info refresh");
            }
        }
        self.publish_alerts(hc_id).await;
    }
}

#[cfg(test)]
mod not_answering_tests {
    use super::*;

    #[tokio::test]
    async fn a_controller_not_answering_is_named_until_it_answers() {
        let cfg: WledConfig = toml::from_str(
            "[[devices]]\nhost = \"192.0.2.10\"\nhc_id = \"wled_porch\"\nname = \"Porch\"\n",
        )
        .unwrap();
        let notices = plugin_sdk_rs::PluginNotices::test_instance();
        let rt = Runtime::new(
            cfg.clone(),
            "",
            DevicePublisher::test_instance("plugin.wled"),
            notices.clone(),
        );
        let dev = &cfg.devices[0];
        rt.mark(dev, false).await;
        let cur = notices.current();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].level, plugin_sdk_rs::types::NoticeLevel::Warning);
        assert!(
            cur[0].message.contains("Porch (192.0.2.10)"),
            "{}",
            cur[0].message
        );
        rt.mark(dev, true).await;
        assert!(notices.current().is_empty());
    }
}

#[cfg(test)]
mod identify_tests {
    use super::*;
    use serde_json::json;

    fn rt() -> Runtime {
        let cfg: WledConfig = toml::from_str(
            "[[devices]]\nhost = \"192.0.2.10\"\nhc_id = \"wled_porch\"\nname = \"Porch\"\n",
        )
        .unwrap();
        Runtime::new(
            cfg,
            "",
            DevicePublisher::test_instance("plugin.wled"),
            plugin_sdk_rs::PluginNotices::test_instance(),
        )
    }

    #[test]
    fn identified_twice_it_goes_back_to_what_it_showed_before_the_first() {
        let rt = rt();
        let first = rt.identify_begin("d", json!({ "bri": 40 }));
        // The second reads the white of the first's flash.
        let second = rt.identify_begin("d", json!({ "bri": 255 }));
        // The first's end leaves it to the second.
        assert_eq!(rt.identify_end("d", first), None);
        assert_eq!(rt.identify_end("d", second), Some(json!({ "bri": 40 })));
        // And then it is done.
        assert_eq!(rt.identify_end("d", second), None);
        let again = rt.identify_begin("d", json!({ "bri": 90 }));
        assert_eq!(rt.identify_end("d", again), Some(json!({ "bri": 90 })));
    }
}
