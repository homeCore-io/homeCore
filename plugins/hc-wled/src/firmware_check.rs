//! Keeping each controller's firmware status current: what it runs (every
//! refresh), and what its project has released (when a check is due).
//!
//! Releases are fetched once per firmware source and kept for an hour, so a
//! house of twelve WLEDs on one source asks GitHub once, not twelve times —
//! its unauthenticated limit is sixty an hour.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::{info, warn};

use crate::firmware;
use crate::runtime::Runtime;

static RELEASES: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);
const KEEP: Duration = Duration::from_secs(3600);

/// Longer than any install takes — a backup, a download, sending the file
/// and three minutes for it to come back are under ten.
const INSTALL_GIVEN_UP_AFTER: Duration = Duration::from_secs(15 * 60);

async fn releases(repo: &str, fresh: bool) -> Result<Value, String> {
    if !fresh {
        if let Some((at, v)) = RELEASES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .get(repo)
        {
            if at.elapsed() < KEEP {
                return Ok(v.clone());
            }
        }
    }
    match firmware::fetch_releases(repo).await {
        Ok(v) => {
            RELEASES
                .lock()
                .unwrap()
                .get_or_insert_with(HashMap::new)
                .insert(repo.to_string(), (Instant::now(), v.clone()));
            Ok(v)
        }
        Err(e) => {
            warn!(repo, error = %e, "Could not read the firmware releases of {repo} from GitHub: {e}. The updates on offer stay as last read; they are checked again at the next check");
            Err(format!("couldn't read {repo}'s releases: {e}"))
        }
    }
}

/// Update one controller's status from its `/json/info`, and — when `check`
/// — from its project's releases.
pub async fn refresh(rt: &Runtime, hc_id: &str, info: &Value, check: bool) {
    let s = |k: &str| {
        info.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (ver, release, repo) = (s("ver"), s("release"), s("repo"));
    {
        let mut all = rt.firmware.lock().unwrap();
        let st = all.entry(hc_id.to_string()).or_default();
        // One begun and never ended (the screen sending a file was closed
        // first): over, and said to have failed.
        if st.installing.is_some()
            && st
                .installing_since
                .is_none_or(|t| t.elapsed() > INSTALL_GIVEN_UP_AFTER)
        {
            st.installing = None;
            st.installing_since = None;
            st.state = Some("failed".into());
            st.failure = Some("nothing was heard of how the install ended".into());
        }
        if st.installing.is_none() {
            st.installed = ver;
        }
        st.release = release.clone();
        st.repo = repo.clone();
    }
    if !check {
        return;
    }
    let (Some(release), Some(repo)) = (release, repo) else {
        return;
    };
    // Not read (said in the log): the offers stay as last read.
    let Ok(list) = releases(&repo, false).await else {
        return;
    };
    let offers = firmware::offers(&list, &release, rt.cfg.wled.firmware_channel());
    let mut all = rt.firmware.lock().unwrap();
    let st = all.entry(hc_id.to_string()).or_default();
    st.offers = offers;
    st.checked_at = Some(chrono::Utc::now().to_rfc3339());
    if let Some(o) = st.newer() {
        info!(hc_id, installed = ?st.installed, available = %o.version, "Firmware update available for WLED {hc_id}: it runs {}, and {repo} has released {}", st.installed.as_deref().unwrap_or("an unknown version"), o.version);
    }
}

/// Check now, whatever the schedule — the "Check now" button.
pub async fn check_now(rt: &Runtime, hc_id: &str, host: &str) -> Result<(), String> {
    let info: Value = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?
        .get(format!("http://{host}/json/info"))
        .send()
        .await
        .map_err(|e| format!("the controller isn't answering: {e}"))?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    // A person asking wants an answer from GitHub, not from the hour-old copy.
    let asked = match info.get("repo").and_then(Value::as_str) {
        Some(repo) => releases(repo, true).await.map(|_| ()),
        None => Err("the controller doesn't say where its firmware comes from".into()),
    };
    // What it runs is current either way.
    refresh(rt, hc_id, &info, true).await;
    rt.publish_firmware(hc_id).await;
    asked
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An install from a file is begun and ended by the screen that sends
    /// the file (`firmware_file_begin`, `firmware_file_end`). A screen closed
    /// between the two never ends it: "Installing firmware" must not stay an
    /// alert, and every later install refused, until the plugin restarts.
    #[tokio::test]
    async fn an_install_never_heard_from_again_ends_as_failed() {
        let cfg: crate::config::WledConfig = toml::from_str(
            "[wled]\nfirmware_check_hours = 0\n[[devices]]\nhost = \"192.0.2.10\"\nhc_id = \"20500d54366c\"\nname = \"Porch\"\n",
        )
        .unwrap();
        let rt = Runtime::new(
            cfg,
            "",
            plugin_sdk_rs::DevicePublisher::test_instance("plugin.wled"),
            plugin_sdk_rs::PluginNotices::test_instance(),
        );
        let id = "wled.20500d54366c";
        let info = serde_json::json!({"ver": "16.0.1", "release": "ESP32", "repo": "wled/WLED"});
        let begin = |ago: Duration| {
            let mut all = rt.firmware.lock().unwrap();
            let s = all.entry(id.to_string()).or_default();
            s.installed = Some("16.0.0".into());
            s.installing = Some("16.0.1".into());
            s.state = Some("installing".into());
            s.installing_since = Instant::now().checked_sub(ago);
        };
        let topics = || -> Vec<String> {
            rt.firmware.lock().unwrap()[id]
                .alerts()
                .into_iter()
                .map(|a| a.topic)
                .collect()
        };
        // Under way: still installing.
        begin(Duration::from_secs(120));
        refresh(&rt, id, &info, false).await;
        assert_eq!(topics(), ["firmware_updating"]);
        // Long past what an install takes: over, and said to have failed.
        begin(Duration::from_secs(3600));
        refresh(&rt, id, &info, false).await;
        assert_eq!(topics(), ["firmware_update_failed"]);
        let s = rt.firmware.lock().unwrap()[id].clone();
        assert!(s.installing.is_none());
        assert_eq!(s.installed.as_deref(), Some("16.0.1"));
    }
}
