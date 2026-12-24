mod actions;
mod bridge;
mod bridge_info;
mod catalog;
mod command;
mod config;
mod controller;
mod discovery;
#[cfg(test)]
mod fake;
mod firmware;
mod firmware_check;
mod identity;
mod presets;
mod retry;
mod runtime;
mod schema;
mod state;
mod wled;

use anyhow::Result;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{PluginClient, PluginConfig};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use config::WledConfig;

const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAY_SECS: u64 = 30;

#[tokio::main]
async fn main() {
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/config.toml".to_string());

    let (_log_guard, log_level_handle, mqtt_log_handle) = init_logging(&config_path);

    let cfg = match WledConfig::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, path = %config_path, "Could not load the settings file {config_path}: {e:#}. The plugin stops; fix the file and start it again");
            std::process::exit(1);
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        info!(attempt, max = MAX_ATTEMPTS, "Starting hc-wled (attempt {attempt} of {MAX_ATTEMPTS}): connecting to homeCore's broker at {}:{}", cfg.homecore.broker_host, cfg.homecore.broker_port);
        match try_start(
            &cfg,
            &config_path,
            log_level_handle.clone(),
            mqtt_log_handle.clone(),
        )
        .await
        {
            Ok(()) => return,
            Err(e) => {
                if attempt < MAX_ATTEMPTS {
                    error!(error = %e, attempt, "Could not start (attempt {attempt} of {MAX_ATTEMPTS}), connecting to homeCore's broker at {}:{} or setting up management: {e:#}. Trying again in {RETRY_DELAY_SECS} s", cfg.homecore.broker_host, cfg.homecore.broker_port);
                    tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECS)).await;
                } else {
                    error!(error = %e, "Could not start after {MAX_ATTEMPTS} attempts, connecting to homeCore's broker at {}:{} or setting up management: {e:#}. The plugin stops; check the broker address and the plugin's password, then start it again", cfg.homecore.broker_host, cfg.homecore.broker_port);
                    std::process::exit(1);
                }
            }
        }
    }
}

fn init_logging(
    config_path: &str,
) -> (
    tracing_appender::non_blocking::WorkerGuard,
    plugin_sdk_rs::logging::LogLevelHandle,
    plugin_sdk_rs::mqtt_log_layer::MqttLogHandle,
) {
    #[derive(serde::Deserialize, Default)]
    struct Bootstrap {
        #[serde(default)]
        logging: plugin_sdk_rs::logging::LoggingConfig,
    }
    let bootstrap: Bootstrap = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default();
    plugin_sdk_rs::logging::init_logging(config_path, "hc-wled", "hc_wled=info", &bootstrap.logging)
}

async fn try_start(
    cfg: &WledConfig,
    config_path: &str,
    log_level_handle: plugin_sdk_rs::logging::LogLevelHandle,
    mqtt_log_handle: plugin_sdk_rs::mqtt_log_layer::MqttLogHandle,
) -> Result<()> {
    let sdk_config = PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    };

    let client = PluginClient::connect(sdk_config)
        .await?
        // Cross-restart device tracking via the SDK. The path is the
        // same `.published-device-ids.json` the plugin used to manage
        // by hand, so existing snapshots are picked up unchanged.
        .with_device_persistence(published_ids_cache_path(config_path));
    mqtt_log_handle.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.log_forward_level,
    );
    let publisher = client.device_publisher();
    // Conditions for the plugin page, not only the log.
    let notices = client.notices();

    // Each controller's device id is the instance and its MAC.
    let mut cfg = cfg.clone();
    let skipped = identity::assign_ids(&mut cfg, &publisher);
    if skipped.is_empty() {
        notices.clear("controllers_without_mac");
    } else {
        let names: Vec<String> = skipped
            .iter()
            .map(|d| format!("{} ({}, hc_id = \"{}\")", d.name, d.host, d.local_id))
            .collect();
        notices.raise(
            PluginNotice::warning(
                "controllers_without_mac",
                format!(
                    "Not added: their hc_id isn't the controller's MAC: {}.",
                    names.join(", ")
                ),
            )
            .with_remedy(
                "Set each one's hc_id to its MAC (12 hex digits, from the controller's \
                 /json/info), or add it again from Discover: its entry takes the MAC.",
            ),
        );
    }
    let cfg = &cfg;
    let (cmd_tx, cmd_rx) = mpsc::channel(256);

    // What the bridge, the refresher and the plugin's actions share.
    let rt = runtime::Runtime::new(cfg.clone(), config_path, publisher.clone(), notices.clone());
    let rt_for_mgmt = rt.clone();

    // Enable management protocol (heartbeat + remote config/log commands +
    // capability manifest).
    let mgmt = client
        .enable_management(
            60,
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            Some(log_level_handle),
        )
        .await?
        .with_capabilities(actions::manifest())
        .with_alert_kinds(schema::alert_kinds())
        .with_custom_handler(move |cmd| {
            let action = cmd["action"].as_str()?.to_string();
            // Core merges an action's params into the command itself.
            let params = cmd.clone();
            let rt = rt_for_mgmt.clone();
            let action_for_err = action.clone();
            let result = answer(async move { actions::run(&rt, &action, &params).await });
            result.or(Some(json!({
                "status": "error",
                "error": format!("action '{action_for_err}' failed or is unknown"),
            })))
        });

    // Publish the operator-config JSON Schema so the hc-web editor renders a
    // typed form (rides on the capability manifest).
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };
    // …and the plugin-authored descriptor the editor renders instead of
    // guessing a form from the schema. Rides the same manifest.
    let mgmt = mgmt.with_config_descriptor(config::config_descriptor());

    // Its own screens — its page, a controller's panel, the automation
    // editor's WLED step: the built `ui/` folder it carries, served from here.
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };

    // Start the SDK event loop FIRST so the MQTT eventloop is pumping while
    // we register devices.  Without this, queued publishes block forever once
    // the rumqttc internal buffer (64) fills up.
    let cmd_tx_clone = cmd_tx.clone();
    // A command that cannot be queued is counted (heartbeat
    // `dropped_commands`) and logged, not lost in silence.
    let dropped = client.dropped_commands();
    let busy = publisher.clone();
    tokio::spawn(async move {
        if let Err(e) = client
            .run_managed(
                move |device_id, payload| {
                    let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
                    if let Err(e) = cmd_tx_clone.try_send((device_id.clone(), payload)) {
                        dropped.record(&device_id, &e.to_string());
                        if matches!(e, mpsc::error::TrySendError::Full(_)) {
                            busy.report_busy(&device_id, "WLED", command_id.as_deref());
                        }
                    }
                },
                mgmt,
            )
            .await
        {
            error!(error = %e, "The connection to homeCore's broker stopped: {e}. It reconnects to the broker by itself, so this is a bug; please report it. Commands and state no longer pass between homeCore and the WLED controllers; restart the plugin");
        }
    });

    // Brief yield to let the eventloop connect before we start publishing.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // An empty device list is the normal state right after install, and until
    // now it looked identical to a healthy plugin: active, zero devices, no
    // explanation. Worth saying out loud, with the container caveat, because
    // mDNS is exactly what a bridge network does not carry.
    if cfg.devices.is_empty() {
        notices.raise(
            PluginNotice::warning(
                "no_devices_configured",
                "No WLED devices are configured, so this plugin publishes nothing.",
            )
            .with_remedy(
                "Run the Discover devices action, which browses mDNS for \
                 _wled._tcp.local. If it finds nothing and homeCore is running in a \
                 container on a bridge network, that is expected — mDNS is multicast \
                 and does not cross the bridge. Add each controller by IP under \
                 Configuration instead.",
            ),
        );
    } else {
        notices.clear("no_devices_configured");
    }

    // Register all devices via DevicePublisher (PluginClient is consumed).
    let schema = schema::schema_json();
    let capabilities = schema::capabilities();
    for dev in &cfg.devices {
        if let Err(e) = publisher
            .register_device_detailed(
                &dev.device_id,
                &dev.name,
                // A WLED controller is a light, and said so nowhere: it
                // registered with no `device_type` at all, so every client
                // filtering or ranking by type skipped it.
                Some("light"),
                dev.area.as_deref(),
                Some(capabilities.clone()),
                None,
            )
            .await
        {
            warn!(hc_id = %dev.device_id, host = %dev.host, error = %e, "Could not register WLED {} ({}) with homeCore at startup: {e}. Its identity is sent again at its next info refresh; the Republish devices action sends everything again", dev.name, dev.device_id);
        }
        if let Err(e) = publisher
            .register_device_schema_json(&dev.device_id, &schema)
            .await
        {
            warn!(hc_id = %dev.device_id, error = %e, "Could not send WLED {} ({})'s control schema to homeCore at startup: {e}. Its controls may be missing until the next info refresh or the Republish devices action", dev.name, dev.device_id);
        }
        // Names this controller no longer publishes (`brightness`, `cct`,
        // `color`, …), removed from the stored state.
        if let Err(e) = publisher
            .publish_state_partial(&dev.device_id, &schema::retired_state())
            .await
        {
            warn!(hc_id = %dev.device_id, error = %e, "Could not clear the old state names (brightness, cct, color, ...) from WLED {} ({}) in homeCore: {e}. They stay shown until the next start clears them", dev.name, dev.device_id);
        }
        if let Err(e) = publisher.subscribe_commands(&dev.device_id).await {
            error!(hc_id = %dev.device_id, error = %e, "Could not subscribe to commands for WLED {} ({}): {e}. Commands sent to it from homeCore are not received; restart the plugin", dev.name, dev.device_id);
        }
    }

    // Reconcile against the SDK-tracked set: anything from a prior
    // session that's no longer in `[[devices]]` gets unregistered. Not while
    // an entry is skipped for its hc_id: it may be a controller registered
    // before whose entry was mistyped, and retiring it would take its
    // automations with it.
    let live: std::collections::HashSet<String> =
        cfg.devices.iter().map(|d| d.device_id.clone()).collect();
    if !skipped.is_empty() {
        warn!(skipped = skipped.len(), "Not removing controllers taken out of the settings this start: {} entries have no valid hc_id (MAC), and one may be a controller registered before whose hc_id was mistyped. Fix their hc_id; removal is done at the next start", skipped.len());
    } else if let Err(e) = publisher.reconcile_devices(live).await {
        warn!(error = %e, "Could not remove controllers no longer in the settings from homeCore: {e}. They stay listed until the next start tries again");
    }

    // Slow info-poller: per-device task that polls /json/info,
    // /json/nodes, /presets.json every 5 minutes and partial-merges
    // firmware/hardware/wifi/peer attributes onto the existing device.
    // Surfaces the data the manifest's get-actions used to fetch on
    // demand but never had a place to display.
    bridge_info::spawn_per_device(rt.clone());

    bridge::run(rt, cmd_rx).await;
    Ok(())
}

/// Path of the cross-restart device-id snapshot, sibling to
/// `config.toml`. Owned by the SDK's device tracker — see
/// `PluginClient::with_device_persistence`.
fn published_ids_cache_path(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".published-device-ids.json")
}

/// Run an action to its answer for the SDK's synchronous handler, on a
/// thread with a runtime of its own (the WLED client is async).
///
/// The handler runs on one of this runtime's threads, and an action can wait
/// on a task of this runtime: `republish_devices` publishes two messages a
/// device and waits for room in the MQTT queue, which the client's task
/// empties. On a runtime with one thread (a container given one CPU), or with
/// every thread waiting like this, that task never ran and the plugin hung.
/// `block_in_place` hands this thread's other work to another first.
fn answer<F>(work: F) -> Option<serde_json::Value>
where
    F: std::future::Future<Output = Option<serde_json::Value>> + Send + 'static,
{
    let wait = move || {
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            runtime.block_on(work)
        })
        .join()
        .ok()
        .flatten()
    };
    let multi_thread = tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi_thread {
        tokio::task::block_in_place(wait)
    } else {
        wait()
    }
}

#[cfg(test)]
mod answer_tests {
    use super::*;

    /// An action runs on one of the runtime's threads, as the SDK runs it,
    /// and waits for room in a queue that a task on the same runtime empties
    /// (the MQTT client's, when it republishes every device). The answer has
    /// to come back: waiting must not hold the thread that task needs.
    fn answered_on(workers: usize) -> bool {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build()
            .unwrap();
        let (queue_tx, mut queue_rx) = mpsc::channel::<u32>(1);
        rt.spawn(async move { while queue_rx.recv().await.is_some() {} });
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            // Let the emptying task go idle on its channel first.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let reply = answer(async move {
                for n in 0..4 {
                    queue_tx.send(n).await.ok()?;
                }
                Some(json!({ "status": "ok" }))
            });
            let _ = done_tx.send(reply);
        });
        let answered = done_rx
            .recv_timeout(Duration::from_secs(5))
            .is_ok_and(|a| a.is_some_and(|a| a["status"] == "ok"));
        rt.shutdown_background();
        answered
    }

    #[test]
    fn an_action_waiting_on_the_runtime_is_answered_on_one_thread() {
        assert!(answered_on(1));
    }

    #[test]
    fn an_action_waiting_on_the_runtime_is_answered_on_several_threads() {
        for _ in 0..20 {
            assert!(answered_on(4));
        }
    }
}
