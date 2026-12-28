//! `hc-zwave` — homeCore plugin for Z-Wave via the zwave-js-server WebSocket API.
//!
//! Connects directly to a running `zwave-js-server` (bundled inside ZwaveJS UI or
//! standalone), receives live Z-Wave events, and publishes canonical device state
//! to the homeCore MQTT broker.  Outbound commands (`homecore/devices/zwave_+/cmd`)
//! are translated to `node.set_value` WebSocket calls.
//!
//! ## Usage
//!
//! ```sh
//! hc-zwave [config/config.toml]
//! ```

mod actions;
mod battery;
mod bridge;
mod config;
mod confirm;
mod convert;
mod inclusion;
mod lock;
mod network;
mod schema;
mod translator;
mod types;
mod zwclient;

use anyhow::Result;
use config::Config;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{PluginClient, PluginConfig};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info};

const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAY_SECS: u64 = 60;

#[tokio::main]
async fn main() {
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/config.toml".to_string());

    let (_log_guard, log_level_handle, mqtt_log_handle) = init_logging(&config_path);

    let cfg = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            error!(
                error = %e,
                path = %config_path,
                "Could not read the settings file {config_path}: {e}. hc-zwave stops; fix the file and homeCore starts it again"
            );
            std::process::exit(1);
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        info!(
            attempt,
            max = MAX_ATTEMPTS,
            "Starting hc-zwave, connecting to homeCore's broker at {}:{} (attempt {attempt} of {MAX_ATTEMPTS})",
            cfg.homecore.broker_host,
            cfg.homecore.broker_port
        );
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
                    error!(
                        error = %e,
                        attempt,
                        "hc-zwave could not start (connecting to homeCore's broker at {}:{}, or checking its plugin id): {e}. Trying again in {RETRY_DELAY_SECS} s (attempt {attempt} of {MAX_ATTEMPTS})",
                        cfg.homecore.broker_host,
                        cfg.homecore.broker_port
                    );
                    tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECS)).await;
                } else {
                    error!(
                        error = %e,
                        "hc-zwave could not start after {MAX_ATTEMPTS} attempts (connecting to homeCore's broker at {}:{}, or checking its plugin id): {e}. It exits; homeCore starts it again after a back-off",
                        cfg.homecore.broker_host,
                        cfg.homecore.broker_port
                    );
                    std::process::exit(1);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Logging: stderr (filtered) + rotating compressed file in logs/
// ---------------------------------------------------------------------------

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
    // Only the logging settings, before there is a log to say anything in:
    // an unreadable config gets default logging here, and `Config::load`
    // then fails on it loudly. Blocking, but nothing else runs yet.
    let bootstrap: Bootstrap = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default();
    plugin_sdk_rs::logging::init_logging(
        config_path,
        "hc-zwave",
        "hc_zwave=info",
        &bootstrap.logging,
    )
}

// ---------------------------------------------------------------------------
// Startup — everything that can fail (retried up to MAX_ATTEMPTS times)
// ---------------------------------------------------------------------------

async fn try_start(
    cfg: &Config,
    config_path: &str,
    log_level_handle: plugin_sdk_rs::logging::LogLevelHandle,
    mqtt_log_handle: plugin_sdk_rs::mqtt_log_layer::MqttLogHandle,
) -> Result<()> {
    // --- homeCore MQTT (via SDK) ----------------------------------------------
    let sdk_config = PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    };

    let client = PluginClient::connect(sdk_config)
        .await?
        // Which devices this plugin registered, kept across restarts. Nothing
        // is removed by difference any more (see `bridge`); the record stays
        // for the SDK's own bookkeeping.
        .with_device_persistence(published_ids_cache_path(config_path));
    mqtt_log_handle.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.log_forward_level,
    );
    let publisher = client.device_publisher();
    bridge::check_instance(&publisher)?;
    // Conditions for the plugin page, not only the log.
    let notices = client.notices();
    let (cmd_tx, cmd_rx) = mpsc::channel::<(String, serde_json::Value)>(256);

    // It reads the code names from disk: off the runtime.
    let shared = {
        let (cfg, config_path, notices) = (cfg.clone(), config_path.to_string(), notices.clone());
        tokio::task::spawn_blocking(move || {
            bridge::Shared::new(cfg, &config_path, publisher, notices)
        })
        .await?
    };

    let for_handler = shared.clone();
    let mgmt = client
        .enable_management(
            60,
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            Some(log_level_handle),
        )
        .await?
        .with_capabilities(actions::manifest())
        .with_alert_kinds(actions::alert_kinds())
        .with_custom_handler(move |cmd| actions::handle(&for_handler, cmd));
    let mgmt = inclusion::register_actions(mgmt, shared.clone());

    // Publish the operator-config JSON Schema so the editor renders a typed
    // form (rides on the capability manifest)…
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };
    // …and the plugin-authored descriptor the editor renders instead.
    let mgmt = mgmt.with_config_descriptor(config::config_descriptor());

    // Its own screens: the built `ui/` folder it carries, served from here.
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };

    // Start the SDK event loop FIRST so the MQTT eventloop is pumping while
    // we register devices.
    // A command that cannot be queued is counted (heartbeat
    // `dropped_commands`) and logged, not lost in silence.
    let dropped = client.dropped_commands();
    let busy = client.device_publisher();
    tokio::spawn(async move {
        if let Err(e) = client
            .run_managed(
                move |device_id, payload| {
                    // Handed straight to the bridge, which sends it now or
                    // says it couldn't — never later.
                    let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
                    if let Err(e) = cmd_tx.try_send((device_id.clone(), payload)) {
                        dropped.record(&device_id, &e.to_string());
                        if matches!(e, mpsc::error::TrySendError::Full(_)) {
                            busy.report_busy(&device_id, "Z-Wave", command_id.as_deref());
                        }
                    }
                },
                mgmt,
            )
            .await
        {
            error!(
                error = %e,
                "The connection to homeCore's broker ended (the SDK event loop stopped): {e}. It reconnects to the broker by itself, so this is a bug; please report it. No commands or state pass between homeCore and Z-Wave until hc-zwave is restarted"
            );
        }
    });

    // Brief yield to let the eventloop connect before we start publishing.
    tokio::time::sleep(Duration::from_millis(100)).await;

    info!(
        config      = %config_path,
        plugin_id   = %cfg.homecore.plugin_id,
        broker_host = %cfg.homecore.broker_host,
        broker_port = cfg.homecore.broker_port,
        server_url  = %network::redact_url(&cfg.server.url),
        "hc-zwave started: talking to homeCore's broker at {}:{} as {}, next connecting to zwave-js-server at {}",
        cfg.homecore.broker_host,
        cfg.homecore.broker_port,
        cfg.homecore.plugin_id,
        network::redact_url(&cfg.server.url),
    );

    if cfg.server.url.trim().is_empty() {
        notices.raise(
            PluginNotice::error(
                "not_configured",
                "No zwave-js-server address is set, so this plugin has nothing to connect to.",
            )
            .with_remedy(if cfg.homecore.plugin_id == config::PACKAGE {
                "In the plugin's Settings, set the server address to the zwave-js-server \
                 WebSocket address, such as ws://192.168.1.10:3000. That server is a separate \
                 service and must be running before this plugin can see any devices."
            } else {
                "This is another copy of the Z-Wave plugin, for a second Z-Wave network. In \
                 its Settings, set the server address to that network's own zwave-js-server, \
                 such as ws://192.168.1.10:3001. It must not be the server another copy uses."
            }),
        );
    }

    bridge::run(shared, cmd_rx).await;
    Ok(())
}

fn published_ids_cache_path(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".published-device-ids.json")
}
