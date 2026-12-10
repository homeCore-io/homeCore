//! A controller's identity: its MAC is its local id, so its device id is the
//! plugin's instance and the MAC (`wled.20500d54366c`), the same whatever its
//! address or name.
//!
//! TRANSITION(plugin-identity): earlier versions listed each controller under
//! a whole device id (`hc_id = "wled_54366c"`, the MAC's last six digits, or
//! whatever was typed). [`settle`] asks each such controller for its MAC
//! once, rewrites its `[[devices]]` entry to `hc_id = "<mac>"` with
//! `previous_id = "<old id>"`, and the controller is registered with that
//! previous id, so homeCore renames the device with its rules and history.
//! The whole module but [`mac_of`] and [`is_local_id`] goes with the
//! transition layer.

use std::time::Duration;

use plugin_sdk_rs::{DeviceHardware, DevicePublisher};
use serde_json::Value;
use tracing::{info, warn};

use crate::config::{self, DeviceConfig, WledConfig};
use crate::wled::WledClient;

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

/// Whether a `[[devices]]` `hc_id` is already a local id (a full MAC).
pub fn is_local_id(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Give every controller its device id from its local id. A controller
/// whose local id isn't valid is dropped with a warning (none is, once
/// [`settle`] has run: a MAC always is).
pub fn assign_ids(cfg: &mut WledConfig, publisher: &DevicePublisher) {
    cfg.devices.retain_mut(|d| match publisher.device_id(&d.local_id) {
        Ok(id) => {
            d.device_id = id;
            true
        }
        Err(e) => {
            warn!(local_id = %d.local_id, error = %e, "Controller has no valid id; skipping it");
            false
        }
    });
}

/// TRANSITION(plugin-identity): move every controller listed under an old id
/// to its MAC, asking it for the MAC. Controllers that don't answer are
/// taken out of `cfg` and returned: they can't be registered until their
/// MAC is known (registering them under the old id would only need a second
/// rename). Their entries stay in the file as they were.
pub async fn settle(cfg: &mut WledConfig, config_path: &str, wait: Duration) -> Vec<DeviceConfig> {
    let mut held = Vec::new();
    let mut kept = Vec::new();
    for mut dev in std::mem::take(&mut cfg.devices) {
        if is_local_id(&dev.local_id) {
            kept.push(dev);
            continue;
        }
        match ask_mac(&dev.host, wait).await {
            Some(mac) => {
                let old = std::mem::replace(&mut dev.local_id, mac.clone());
                match config::devices::move_to_mac(config_path, &old, &mac) {
                    Ok(_) => info!(old, mac, "Controller moved to an id from its MAC"),
                    // Still registered under its MAC this time; asked again
                    // next start.
                    Err(e) => {
                        warn!(old, mac, error = %e, "Could not rewrite the controller's hc_id")
                    }
                }
                move_backups(cfg, config_path, &old, &mac);
                dev.previous_id.get_or_insert(old);
                kept.push(dev);
            }
            None => {
                warn!(hc_id = %dev.local_id, host = %dev.host,
                    "Controller didn't say its MAC; not registered until it does");
                held.push(dev);
            }
        }
    }
    cfg.devices = kept;
    held
}

/// TRANSITION(plugin-identity): keep asking the held controllers for their
/// MAC; once one answers, its entry is rewritten and the plugin exits so it
/// is restarted (by homeCore, which runs it) with that controller in.
pub fn retry_held(held: Vec<DeviceConfig>, cfg: WledConfig, config_path: String) {
    if held.is_empty() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let mut probe = WledConfig {
                devices: held.clone(),
                ..cfg.clone()
            };
            let still = settle(&mut probe, &config_path, Duration::from_secs(5)).await;
            if still.len() < held.len() {
                info!("A controller said its MAC; restarting to take it up under its new id");
                std::process::exit(0);
            }
        }
    });
}

/// TRANSITION(plugin-identity): registration hardware saying the id the
/// controller had before, when it had one, so core renames that device.
pub fn with_previous(dev: &DeviceConfig, hw: DeviceHardware) -> DeviceHardware {
    match dev.previous_id.as_deref().filter(|p| *p != dev.device_id) {
        Some(p) => hw.previously(p),
        None => hw,
    }
}

async fn ask_mac(host: &str, wait: Duration) -> Option<String> {
    let info = tokio::time::timeout(wait, WledClient::new(host).get_json("/json/info"))
        .await
        .ok()?
        .ok()?;
    mac_of(&info)
}

/// TRANSITION(plugin-identity): backups were kept by the old id; they are
/// kept by the MAC now.
fn move_backups(cfg: &WledConfig, config_path: &str, old: &str, mac: &str) {
    let root = cfg.wled.backups_path(config_path);
    let (from, to) = (root.join(old), root.join(mac));
    if from.is_dir() && !to.exists() {
        if let Err(e) = std::fs::rename(&from, &to) {
            warn!(from = %from.display(), error = %e, "Could not move the controller's backups");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    #[test]
    fn the_device_id_is_the_instance_and_the_mac() {
        let mut cfg: WledConfig = toml::from_str(
            "[[devices]]\nhost = \"10.0.10.75\"\nhc_id = \"20500d54366c\"\nname = \"wled-54366c.local\"\n",
        )
        .unwrap();
        assert_eq!(cfg.devices[0].previous_id, None);
        assert_eq!(cfg.devices[0].device_id, "");
        assign_ids(&mut cfg, &DevicePublisher::test_instance("plugin.wled"));
        assert_eq!(cfg.devices[0].device_id, "wled.20500d54366c");
    }

    /// One answer from a stand-in controller on loopback.
    async fn one_info_answer(body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes()).await;
            }
        });
        addr
    }

    /// TRANSITION(plugin-identity): the house's `wled_54366c` answers with its
    /// MAC and moves to it, its file entry and backups with it; one that
    /// doesn't answer is held, its entry untouched.
    #[tokio::test]
    async fn an_old_entry_moves_to_the_mac_or_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let path_s = path.to_str().unwrap();
        let host = one_info_answer(r#"{"mac":"20500d54366c","name":"wled-54366c"}"#).await;
        // Nothing listens on this one.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        std::fs::write(
            &path,
            format!(
                "[[devices]]\nhost = \"{host}\"\nhc_id = \"wled_54366c\"\nname = \"wled-54366c.local\"\n\n\
                 [[devices]]\nhost = \"{dead}\"\nhc_id = \"wled_6ace04\"\nname = \"wled-6ace04\"\n"
            ),
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("backups/wled_54366c")).unwrap();
        std::fs::write(dir.path().join("backups/wled_54366c/a.json"), "{}").unwrap();

        let mut cfg = WledConfig::load(path_s).unwrap();
        let held = settle(&mut cfg, path_s, Duration::from_secs(2)).await;
        assert_eq!(cfg.devices.len(), 1);
        assert_eq!(cfg.devices[0].local_id, "20500d54366c");
        assert_eq!(cfg.devices[0].previous_id.as_deref(), Some("wled_54366c"));
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].local_id, "wled_6ace04");
        assert!(dir.path().join("backups/20500d54366c/a.json").exists());

        let reread = WledConfig::load(path_s).unwrap();
        assert_eq!(reread.devices[0].local_id, "20500d54366c");
        assert_eq!(
            reread.devices[0].previous_id.as_deref(),
            Some("wled_54366c")
        );
        assert_eq!(reread.devices[1].local_id, "wled_6ace04");
        assert_eq!(reread.devices[1].previous_id, None);

        // A second start changes nothing for the moved one.
        let mut again = WledConfig::load(path_s).unwrap();
        again.devices.truncate(1);
        let held = settle(&mut again, path_s, Duration::from_secs(1)).await;
        assert!(held.is_empty());
        assert_eq!(again.devices[0].previous_id.as_deref(), Some("wled_54366c"));
    }
}
