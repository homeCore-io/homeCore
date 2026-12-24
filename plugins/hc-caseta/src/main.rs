mod bridge;
mod config;
mod devices;
mod import;
mod lip;
mod memory;
mod pico;
mod schema;
mod session;
#[cfg(test)]
mod test_support;
mod ui_actions;

use anyhow::Result;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{PluginClient, PluginConfig};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use config::Config;
use devices::{DeviceEntry, SceneEntry};

const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAY_SECS: u64 = 60;

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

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
                "Could not load the settings file {config_path}: {e}. The plugin stops; fix the file and start it again"
            );
            std::process::exit(1);
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        info!(
            attempt,
            max = MAX_ATTEMPTS,
            "Starting hc-caseta (attempt {attempt} of {MAX_ATTEMPTS}) for the Smart Bridge PRO at {}:{}",
            cfg.caseta.host,
            cfg.caseta.port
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
                        "hc-caseta could not start (attempt {attempt} of {MAX_ATTEMPTS}): {e}. Trying again in {RETRY_DELAY_SECS} s"
                    );
                    tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECS)).await;
                } else {
                    error!(
                        error = %e,
                        "hc-caseta could not start after {MAX_ATTEMPTS} attempts, the last failing with: {e}. The plugin exits; homeCore starts it again after a pause that grows with each failure, up to a minute"
                    );
                    std::process::exit(1);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Logging initialisation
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
    // Only the log settings, before there is a log to complain to: a file
    // that cannot be read or parsed here fails the real config load just
    // after, which reports it.
    let bootstrap: Bootstrap = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default();
    plugin_sdk_rs::logging::init_logging(
        config_path,
        "hc-caseta",
        "hc_caseta=info",
        &bootstrap.logging,
    )
}

// ---------------------------------------------------------------------------
// Startup — retried up to MAX_ATTEMPTS on failure
// ---------------------------------------------------------------------------

async fn try_start(
    cfg: &Config,
    config_path: &str,
    log_level_handle: plugin_sdk_rs::logging::LogLevelHandle,
    mqtt_log_handle: plugin_sdk_rs::mqtt_log_layer::MqttLogHandle,
) -> Result<()> {
    // --- Plugin SDK connection --------------------------------------------------
    let sdk_config = PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    };

    let client = PluginClient::connect(sdk_config)
        .await?
        // Cross-restart device tracking via the SDK. Same path the
        // plugin used to manage by hand, so existing snapshots are
        // picked up unchanged.
        .with_device_persistence(published_ids_cache_path(config_path));
    mqtt_log_handle.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.log_forward_level,
    );
    let publisher = client.device_publisher();
    // Conditions for the plugin page, not only the log. Taken before run()
    // consumes the client.
    let notices = client.notices();
    let (cmd_tx, cmd_rx) = mpsc::channel::<bridge::Command>(256);
    let (reconnect_tx, reconnect_rx) = mpsc::channel::<()>(1);

    // Enable management protocol (heartbeat + remote config/log commands).
    let mgmt = client
        .enable_management(
            60,
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            Some(log_level_handle),
        )
        .await?;

    // Publish the operator-config JSON Schema so the hc-web editor renders a
    // typed form (rides on the capability manifest).
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };
    // …and the plugin-authored descriptor the editor renders instead of
    // guessing a form from the schema. Rides the same manifest.
    let mgmt = mgmt.with_config_descriptor(config::config_descriptor());

    // Backs the descriptor's `import` field. The plugin parses, because only
    // it knows Lutron's export format; the editor writes, because config is
    // core-owned. Rows land unsaved so they can be reviewed first.
    let mgmt = mgmt.with_streaming_action(plugin_sdk_rs::StreamingAction::new(
        "import_integration_report",
        |ctx: plugin_sdk_rs::StreamContext, params: serde_json::Value| async move {
            let text = params
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            match import::parse_integration_report(text) {
                Ok(out) => {
                    let summary = out.summary();
                    info!(
                        devices = out.devices.len(),
                        scenes = out.scenes.len(),
                        "Read a pasted Lutron integration report: {} device(s) and {} scene(s) found, sent back to the editor for review before saving",
                        out.devices.len(),
                        out.scenes.len()
                    );
                    ctx.complete(serde_json::json!({
                        "devices": out.devices,
                        "scenes": out.scenes,
                        "summary": summary,
                    }))
                    .await
                }
                Err(e) => ctx.error(e.to_string()).await,
            }
        },
    ));

    // --- Build device registry --------------------------------------------------
    // A row with no `kind` is one the operator imported but has not classified.
    // Skipping it keeps the rest of the house working — the alternative, a hard
    // parse failure, took the whole plugin offline on the first save after an
    // import.
    //
    // Every id is `<instance>.<local id>`, the instance from the SDK. A local
    // id is made of numbers, so the only way this fails is an instance core
    // can't use, and then nothing could be registered anyway.
    let mut devices: Vec<DeviceEntry> = Vec::with_capacity(cfg.devices.len());
    for d in &cfg.devices {
        match DeviceEntry::new(d.clone(), publisher.device_id(&d.local_id())?) {
            Some(entry) => devices.push(entry),
            None => warn!(
                integration_id = d.integration_id,
                name = %d.name,
                "Device {} (integration ID {}) has no kind set, so it is not registered with homeCore; choose a kind for it in Settings › Devices to enable it",
                d.name,
                d.integration_id
            ),
        }
    }

    let memory_path = memory::Memory::path_for(config_path, publisher.plugin_id());
    let memory = memory::Memory::load(&memory_path);
    // A scene's id is its phantom button, so a rename in the Lutron app
    // keeps it.
    let scenes: Vec<SceneEntry> = cfg
        .scenes
        .iter()
        .map(|s| {
            Ok(SceneEntry::new(
                s.clone(),
                publisher.device_id(&s.local_id())?,
            ))
        })
        .collect::<Result<_>>()?;

    // What the page lists, from the settings: each device's kind and each
    // scene's button. Readable by anyone who can see devices, unlike the
    // settings file.
    let mut layout = ui_actions::Layout {
        host: cfg.caseta.host.clone(),
        port: cfg.caseta.port,
        ..Default::default()
    };
    for d in &devices {
        let kind = d.kind.word().to_string();
        layout.kinds.insert(d.hc_id.clone(), kind);
        layout.order.push(d.hc_id.clone());
    }
    for s in &scenes {
        layout.scenes.insert(
            s.hc_id.clone(),
            (
                s.config.name.clone(),
                s.config.bridge_id,
                s.config.button_component,
            ),
        );
    }
    let status = ui_actions::handle(layout);

    // The page's quick actions — is the bridge connected, what has it heard,
    // reconnect — answered from what the bridge loop last knew.
    let status_handle = status.clone();
    let mgmt = mgmt
        .with_capabilities(ui_actions::capabilities())
        .with_custom_handler(move |cmd| {
            let action = cmd["action"].as_str()?;
            ui_actions::run(action, &status_handle, &reconnect_tx)
        });

    // Its own screens: the built `ui/` folder it carries, served from here.
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };

    // Start the SDK event loop FIRST so the MQTT eventloop is pumping while
    // we register devices.
    let cmd_tx_clone = cmd_tx.clone();
    let dropped = client.dropped_commands();
    let busy = publisher.clone();
    tokio::spawn(async move {
        if let Err(e) = client
            .run_managed(
                move |device_id, payload| {
                    take_command(&cmd_tx_clone, &dropped, &busy, device_id, payload);
                },
                mgmt,
            )
            .await
        {
            error!(
                error = %e,
                "The connection to homeCore's broker stopped: {e}. It reconnects to the broker by itself, so this is a bug; please report it. Commands from homeCore no longer reach this plugin; restart the plugin"
            );
        }
    });

    // Brief yield to let the eventloop connect before publishing.
    tokio::time::sleep(Duration::from_millis(100)).await;

    if cfg.caseta.host.trim().is_empty() {
        notices.raise(
            PluginNotice::error(
                "not_configured",
                "No Smart Bridge PRO address is set, so this plugin cannot connect to \
                 anything.",
            )
            .with_remedy(
                "Set the bridge's IP under Configuration, with the telnet integration \
                 username and password. Note this needs the Smart Bridge **PRO** — the \
                 standard bridge has no telnet integration to connect to.",
            ),
        );
    }

    let mut bridge = bridge::Bridge::new(
        devices,
        scenes,
        publisher.clone(),
        cfg.caseta.clone(),
        notices,
        status,
        (memory, memory_path),
    );

    // --- Register all devices and scenes with homeCore ---------------------------
    let live = bridge.register_all().await;

    // Reconcile against the SDK-tracked set: anything from a prior
    // session that's no longer in [[devices]] / [[scenes]] gets unregistered.
    if let Err(e) = publisher.reconcile_devices(live).await {
        warn!(
            error = %e,
            "Could not remove devices from an earlier run that are no longer in the settings: {e}. They stay listed in homeCore until the next start tries again"
        );
    }

    bridge.run(cmd_rx, reconnect_rx).await;
    Ok(())
}

/// Hand a command from homeCore to the bridge loop. One that cannot be
/// queued is counted (heartbeat `dropped_commands`, logged) and, for a full
/// queue, answered `busy` at once rather than left to time out.
fn take_command(
    tx: &mpsc::Sender<bridge::Command>,
    dropped: &plugin_sdk_rs::DroppedCommands,
    busy: &plugin_sdk_rs::DevicePublisher,
    device_id: String,
    payload: serde_json::Value,
) {
    // Stamped with when it arrived, so one that waits out a
    // reconnect is refused rather than sent late.
    let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
    if let Err(e) = tx.try_send((device_id.clone(), payload, Instant::now())) {
        dropped.record(&device_id, &e.to_string());
        if matches!(e, mpsc::error::TrySendError::Full(_)) {
            busy.report_busy(&device_id, "Caséta", command_id.as_deref());
        }
    }
}

fn published_ids_cache_path(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".published-device-ids.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command the queue could not take was a log line and nothing else:
    /// not in the heartbeat's `dropped_commands`, and the rule that sent it
    /// waited out homeCore's timeout instead of hearing "busy".
    #[tokio::test]
    async fn a_command_the_queue_cannot_take_is_counted() {
        let (tx, _rx) = mpsc::channel::<bridge::Command>(1);
        let dropped = plugin_sdk_rs::DroppedCommands::test_instance();
        let busy = plugin_sdk_rs::DevicePublisher::test_instance("plugin.caseta");
        for _ in 0..3 {
            take_command(
                &tx,
                &dropped,
                &busy,
                "caseta.2".into(),
                serde_json::json!({"on": true}),
            );
        }
        assert_eq!(dropped.count(), 2);
    }
}
