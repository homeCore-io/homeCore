//! A controller's identity: its MAC is its local id, so its device id is the
//! plugin's instance and the MAC (`wled.20500d54366c`), the same whatever its
//! address or name.

use plugin_sdk_rs::DevicePublisher;
use serde_json::Value;
use tracing::warn;

use crate::config::{DeviceConfig, WledConfig};

/// A controller's MAC from its `/json/info` (`"mac": "20500d54366c"`), as a
/// local id: 12 lower-case hex digits, separators dropped.
pub fn mac_of(info: &Value) -> Option<String> {
    let raw = info.get("mac")?.as_str()?;
    let mac: String = raw
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.'))
        .collect::<String>()
        .to_ascii_lowercase();
    is_local_id(&mac).then_some(mac)
}

/// Whether a `[[devices]]` `hc_id` is a local id: a full MAC, 12 lower-case
/// hex digits.
pub fn is_local_id(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Give every controller its device id from its MAC. One whose `hc_id`
/// isn't a MAC (an id from before 0.3, `wled_54366c`, or a typo) has no
/// device id: it is taken out with a warning and returned, so the caller can
/// say so on the plugin page.
pub fn assign_ids(cfg: &mut WledConfig, publisher: &DevicePublisher) -> Vec<DeviceConfig> {
    let mut skipped = Vec::new();
    for mut d in std::mem::take(&mut cfg.devices) {
        let id = if is_local_id(&d.local_id) {
            publisher.device_id(&d.local_id)
        } else {
            Err(anyhow::anyhow!(
                "`hc_id` must be the controller's MAC, 12 hex digits"
            ))
        };
        match id {
            Ok(id) => {
                d.device_id = id;
                cfg.devices.push(d);
            }
            Err(e) => {
                warn!(hc_id = %d.local_id, host = %d.host, error = %e, "Controller has no valid id; skipping it");
                skipped.push(d);
            }
        }
    }
    skipped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mac_is_the_local_id() {
        // The house's two controllers.
        assert_eq!(
            mac_of(&serde_json::json!({ "mac": "20500d54366c" })).as_deref(),
            Some("20500d54366c")
        );
        assert_eq!(
            mac_of(&serde_json::json!({ "mac": "20:E7:C8:6A:CE:04" })).as_deref(),
            Some("20e7c86ace04")
        );
        assert_eq!(mac_of(&serde_json::json!({ "mac": "6ace04" })), None);
        assert_eq!(mac_of(&serde_json::json!({})), None);
        assert!(is_local_id("20e7c86ace04"));
        assert!(!is_local_id("wled_6ace04"));
    }

    /// A controller listed by its MAC gets the instance and the MAC; one
    /// listed under anything else (an id from before 0.3) is skipped and
    /// handed back, not registered under some other id.
    #[test]
    fn the_device_id_is_the_instance_and_the_mac() {
        let mut cfg: WledConfig = toml::from_str(
            "[[devices]]\nhost = \"10.0.10.75\"\nhc_id = \"20500d54366c\"\nname = \"wled-54366c.local\"\n\n\
             [[devices]]\nhost = \"10.0.10.76\"\nhc_id = \"wled_6ace04\"\nname = \"wled-6ace04\"\n",
        )
        .unwrap();
        assert_eq!(cfg.devices[0].device_id, "");
        let skipped = assign_ids(&mut cfg, &DevicePublisher::test_instance("plugin.wled"));
        assert_eq!(cfg.devices.len(), 1);
        assert_eq!(cfg.devices[0].device_id, "wled.20500d54366c");
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].local_id, "wled_6ace04");
    }
}
