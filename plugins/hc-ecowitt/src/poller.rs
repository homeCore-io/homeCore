//! Periodic HTTP GET poller for the Ecowitt gateway's local API.

use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

use crate::parser::parse_livedata;
use crate::server::SharedState;

/// Poll the Ecowitt gateway API in a loop.
pub async fn run_poller(gateway_ip: String, interval_secs: u64, state: Arc<SharedState>) {
    let url = format!("http://{gateway_ip}/get_livedata_info?");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("HTTP client");

    // A zero period panics; the settings form says 1 s at least.
    let mut interval = tokio::time::interval(Duration::from_secs(interval_secs.max(1)));

    loop {
        interval.tick().await;

        match client.get(&url).send().await {
            Ok(resp) => match resp.json::<serde_json::Value>().await {
                Ok(data) => {
                    let updates = parse_livedata(&data);
                    if !updates.is_empty() {
                        let count = updates.len();
                        // A poll that brings readings proves the gateway is
                        // reachable, same as an upload, so the silence
                        // watchdog counts it.
                        state.note_report("poll", count).await;
                        let mut reg = state.registry.lock().await;
                        reg.process_updates(updates).await;
                        debug!(devices = count, "Polled Ecowitt gateway");
                    }
                }
                Err(e) => warn!(error = %e, "Failed to parse gateway response"),
            },
            Err(e) => warn!(error = %e, url = %url, "Failed to poll gateway"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::DeviceRegistry;
    use tokio::sync::Mutex;

    /// `poll_interval_secs = 0` in a hand-edited config: the poller keeps
    /// polling instead of panicking on a zero period and leaving the plugin
    /// running with no poller at all.
    #[tokio::test]
    async fn a_zero_poll_interval_does_not_kill_the_poller() {
        let state = Arc::new(SharedState {
            registry: Mutex::new(DeviceRegistry::new(
                plugin_sdk_rs::DevicePublisher::test_instance("plugin.ecowitt"),
                "plugin.ecowitt".into(),
                "ecowitt".into(),
                "/nonexistent/config.toml",
            )),
            old_device_prefix: "ecowitt".into(),
            allowed_source_ips: Default::default(),
            last_report: Mutex::new(None),
        });
        // Nothing listens on port 1 of loopback: each poll fails at once.
        let poller = tokio::spawn(run_poller("127.0.0.1:1".into(), 0, state));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!poller.is_finished(), "the poller stopped");
        poller.abort();
    }
}
