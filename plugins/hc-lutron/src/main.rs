mod bridge;
mod config;
mod dbxml;
mod devices;
mod labels;
mod lip;
mod schema;
#[cfg(test)]
mod test_support;
mod ui_actions;

use anyhow::Result;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{PluginClient, PluginConfig};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use config::Config;
use devices::{DeviceEntry, SceneEntry, TimeclockEntry};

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
            "Starting hc-lutron (attempt {attempt} of {MAX_ATTEMPTS}) for the RadioRA 2 Main Repeater at {}:{}",
            cfg.lutron.host,
            cfg.lutron.port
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
                        "hc-lutron could not start (attempt {attempt} of {MAX_ATTEMPTS}): {e}. Trying again in {RETRY_DELAY_SECS} s"
                    );
                    tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECS)).await;
                } else {
                    error!(
                        error = %e,
                        "hc-lutron could not start after {MAX_ATTEMPTS} attempts, the last failing with: {e}. The plugin exits; homeCore starts it again after a pause that grows with each failure, up to a minute"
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
        "hc-lutron",
        "hc_lutron=info",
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
    // Conditions the operator needs on the plugin page, not only in the log.
    // Taken before run() consumes the client.
    let notices = client.notices();
    report_skipped_devices(&cfg.skipped_devices, &notices);
    // Where the household's button names are kept: the learned state,
    // which homeCore stores and hands back on every start.
    let state_writer = client.state_writer();
    let (learned_tx, learned_rx) = mpsc::unbounded_channel::<serde_json::Value>();
    let (cmd_tx, cmd_rx) = mpsc::channel::<(String, serde_json::Value)>(256);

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

    // Backs the descriptor's `import` field. One control, two ways in: paste a
    // DbXmlInfo.xml, or leave it empty and let the plugin fetch the design from
    // the repeater. Both end in the same parse, so there is one mapping from
    // RA2's vocabulary to ours rather than two that can drift.
    //
    // The plugin parses, because only it knows RA2's schema; the editor writes,
    // because config is core-owned. Rows land unsaved so they are reviewed.
    let repeater_host = cfg.lutron.host.clone();
    let mgmt = mgmt.with_streaming_action(plugin_sdk_rs::StreamingAction::new(
        "import_design",
        move |ctx: plugin_sdk_rs::StreamContext, params: serde_json::Value| {
            let host = repeater_host.clone();
            async move {
                let pasted = params
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();

                let xml = if pasted.is_empty() {
                    // Harmless if lost: only a progress line on the page;
                    // the fetch's own result is still sent.
                    let _ = ctx
                        .progress(
                            Some(10),
                            Some("fetching"),
                            Some("Reading the repeater's design"),
                        )
                        .await;
                    match dbxml::fetch(&host).await {
                        Ok(x) => x,
                        Err(e) => return ctx.error(e.to_string()).await,
                    }
                } else {
                    pasted
                };

                match dbxml::parse(&xml) {
                    Ok(found) => {
                        let summary = found.summary();
                        info!(
                            devices = found.devices.len(),
                            scenes = found.scenes.len(),
                            time_clocks = found.time_clocks.len(),
                            "Read the RadioRA 2 design: {} device(s), {} scene(s) and {} timeclock event(s) found, sent back to the editor for review before saving",
                            found.devices.len(),
                            found.scenes.len(),
                            found.time_clocks.len()
                        );
                        ctx.complete(serde_json::json!({
                            "devices": found.devices,
                            "scenes": found.scenes,
                            "time_clocks": found.time_clocks,
                            "summary": summary,
                        }))
                        .await
                    }
                    Err(e) => ctx.error(e.to_string()).await,
                }
            }
        },
    ));

    // The page's quick action — is the repeater connected — answered from
    // what the bridge loop last knew. The manifest carries it so the page can
    // ask on `/query` as anyone who can see devices.
    let link = ui_actions::link();
    let status_link = link.clone();
    let (status_host, status_port) = (cfg.lutron.host.clone(), cfg.lutron.port);
    let mgmt = mgmt.with_state_handler(move |doc| {
        if learned_tx.send(doc).is_err() {
            warn!(
                "homeCore sent the learned state (the household's button names) after the repeater connection loop had stopped, so the names are not applied; this only happens while the plugin is shutting down"
            );
        }
    });

    let mgmt = mgmt
        .with_capabilities(ui_actions::capabilities())
        .with_custom_handler(move |cmd| {
            let action = cmd["action"].as_str()?;
            ui_actions::run(action, &status_link, &status_host, status_port)
        });

    // Its own screens: the built `ui/` folder it carries, served from here.
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };

    // Start the SDK event loop FIRST so the MQTT eventloop is pumping while
    // we register devices.  Without this, queued publishes/subscribes block
    // forever once the rumqttc internal buffer (64) fills up.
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
                            busy.report_busy(&device_id, "Lutron", command_id.as_deref());
                        }
                    }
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

    // Brief yield to let the eventloop connect before we start publishing.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // --- Build device and scene registries -----------------------------------
    // Every id is `<instance>.<local id>`, the instance from the SDK. A local
    // id is made of numbers, so the only way this fails is an instance core
    // can't use, and then nothing could be registered anyway.
    let devices: Vec<DeviceEntry> = cfg
        .devices
        .iter()
        .map(|d| {
            Ok(DeviceEntry::new(
                d.clone(),
                publisher.device_id(&d.local_id())?,
            ))
        })
        .collect::<Result<_>>()?;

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

    let time_clocks: Vec<TimeclockEntry> = cfg
        .time_clocks
        .iter()
        .map(|tc| {
            Ok(TimeclockEntry::new(
                tc.clone(),
                publisher.device_id(&tc.local_id())?,
            ))
        })
        .collect::<Result<_>>()?;
    let current_ids: Vec<String> = devices
        .iter()
        .map(|dev| dev.hc_id.clone())
        .chain(scenes.iter().map(|scene| scene.hc_id.clone()))
        .chain(time_clocks.iter().map(|tc| tc.hc_id.clone()))
        .collect();
    // --- Register all devices with homeCore and subscribe to commands --------
    // Registration uses DevicePublisher (not PluginClient, which is consumed).
    for dev in &devices {
        if let Err(e) = publisher
            .register_device_full(
                &dev.hc_id,
                &dev.config.name,
                Some(dev.homecore_device_type()),
                dev.config.area.as_deref(),
                None,
            )
            .await
        {
            warn!(
                hc_id = %dev.hc_id,
                error = %e,
                "Could not register {} ({}) with homeCore: {e}. It is tried again when the repeater connects",
                dev.config.name,
                dev.hc_id
            );
        }
        if let Err(e) = publisher.subscribe_commands(&dev.hc_id).await {
            error!(
                hc_id = %dev.hc_id,
                error = %e,
                "Could not subscribe to commands for {} ({}): {e}. Commands from homeCore to it are not heard until the plugin restarts",
                dev.config.name,
                dev.hc_id
            );
        }
        if let Err(e) = publisher.publish_availability(&dev.hc_id, true).await {
            warn!(
                hc_id = %dev.hc_id,
                error = %e,
                "Could not mark {} ({}) online in homeCore at start: {e}. It is tried again when the repeater connects",
                dev.config.name,
                dev.hc_id
            );
        }
    }

    // --- Register scenes with homeCore ---------------------------------------
    for scene in &scenes {
        if let Err(e) = publisher
            .register_device_full(&scene.hc_id, &scene.config.name, Some("scene"), None, None)
            .await
        {
            warn!(
                hc_id = %scene.hc_id,
                error = %e,
                "Could not register scene {} ({}) with homeCore: {e}. It is tried again when the repeater connects",
                scene.config.name,
                scene.hc_id
            );
        }
        if let Err(e) = publisher.subscribe_commands(&scene.hc_id).await {
            error!(
                hc_id = %scene.hc_id,
                error = %e,
                "Could not subscribe to commands for scene {} ({}): {e}. It cannot be activated from homeCore until the plugin restarts",
                scene.config.name,
                scene.hc_id
            );
        }
        if let Err(e) = publisher.publish_availability(&scene.hc_id, true).await {
            warn!(
                hc_id = %scene.hc_id,
                error = %e,
                "Could not mark scene {} ({}) online in homeCore at start: {e}. It is tried again when the repeater connects",
                scene.config.name,
                scene.hc_id
            );
        }
    }

    // --- Register timeclock events with homeCore -----------------------------
    for tc in &time_clocks {
        if let Err(e) = publisher
            .register_device_full(
                &tc.hc_id,
                &tc.config.name,
                Some("timeclock_event"),
                tc.config.area.as_deref(),
                None,
            )
            .await
        {
            warn!(
                hc_id = %tc.hc_id,
                error = %e,
                "Could not register timeclock event {} ({}) with homeCore: {e}. It is tried again when the repeater connects",
                tc.config.name,
                tc.hc_id
            );
        }
        if let Err(e) = publisher.subscribe_commands(&tc.hc_id).await {
            error!(
                hc_id = %tc.hc_id,
                error = %e,
                "Could not subscribe to commands for timeclock event {} ({}): {e}. It cannot be enabled, disabled or run from homeCore until the plugin restarts",
                tc.config.name,
                tc.hc_id
            );
        }
        if let Err(e) = publisher.publish_availability(&tc.hc_id, true).await {
            warn!(
                hc_id = %tc.hc_id,
                error = %e,
                "Could not mark timeclock event {} ({}) online in homeCore at start: {e}. It is tried again when the repeater connects",
                tc.config.name,
                tc.hc_id
            );
        }
    }

    info!(
        devices = devices.len(),
        scenes = scenes.len(),
        time_clocks = time_clocks.len(),
        "Registered {} device(s), {} scene(s) and {} timeclock event(s) with homeCore; connecting to the Main Repeater at {}:{} next",
        devices.len(),
        scenes.len(),
        time_clocks.len(),
        cfg.lutron.host,
        cfg.lutron.port
    );

    // Reconcile against the SDK-tracked set: anything from a prior
    // session that's no longer in [[devices]] / [[scenes]] /
    // [[time_clocks]] gets unregistered.
    let live: std::collections::HashSet<String> = current_ids.iter().cloned().collect();
    if let Err(e) = publisher.reconcile_devices(live).await {
        warn!(
            error = %e,
            "Could not remove devices from an earlier run that are no longer in the settings: {e}. They stay listed in homeCore until the next start tries again"
        );
    }

    // Two ways to be "active" and do nothing at all, both of which used to be
    // visible only as a log line at startup — and the second not even that.
    if cfg.lutron.host.trim().is_empty() {
        notices.raise(
            PluginNotice::error(
                "not_configured",
                "No Main Repeater address is set, so this plugin cannot connect to \
                 anything. It will keep retrying against an empty address.",
            )
            .with_remedy(
                "Set the Main Repeater's IP under Configuration → Main Repeater, along \
                 with the telnet integration username and password. The plugin restarts \
                 itself when the config is saved.",
            ),
        );
    } else if devices.is_empty() && scenes.is_empty() && time_clocks.is_empty() {
        notices.raise(
            PluginNotice::warning(
                "no_devices_configured",
                "Connected to the repeater, but no devices, scenes or timeclock events \
                 are configured — so nothing is published to homeCore.",
            )
            .with_remedy(
                "Open Configuration → Devices and press Import to read the design \
                 straight from the repeater, then save. The rows are not applied until \
                 you save.",
            ),
        );
    }

    // --- Build and run bridge (handles LIP reconnection internally) ----------
    let bridge = bridge::Bridge::new(
        devices,
        scenes,
        time_clocks,
        publisher,
        cfg.lutron.clone(),
        notices,
        link,
        state_writer,
    );

    bridge.run(cmd_rx, learned_rx).await;
    Ok(())
}

/// Say which `[[devices]]` rows were skipped for a blank or unknown kind, in
/// the log and on the plugin page, so a missing device is never a mystery.
fn report_skipped_devices(
    skipped: &[config::SkippedDevice],
    notices: &plugin_sdk_rs::PluginNotices,
) {
    if skipped.is_empty() {
        notices.clear("devices_skipped");
        return;
    }
    for s in skipped {
        warn!(
            device = %s,
            "Device {s} in the settings, so it was skipped and not registered with homeCore; choose a kind for it in Settings › Devices to enable it"
        );
    }
    notices.raise(skipped_devices_notice(skipped));
}

fn skipped_devices_notice(skipped: &[config::SkippedDevice]) -> PluginNotice {
    let rows = skipped
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    let (count, verb) = if skipped.len() == 1 {
        ("One device row was".to_string(), "it is")
    } else {
        (format!("{} device rows were", skipped.len()), "they are")
    };
    PluginNotice::warning(
        "devices_skipped",
        format!(
            "{count} skipped because the Kind is blank or not one this plugin knows, so \
             {verb} not published: {rows}. Every other device loaded."
        ),
    )
    .with_remedy("Open Configuration, Devices and choose a Kind for each row listed, then save.")
}

/// Path of the cross-restart device-id snapshot, sibling to
/// config.toml. Owned by the SDK device tracker.
fn published_ids_cache_path(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".published-device-ids.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skipped_rows_notice_names_each_row() {
        let cfg = Config::parse(
            r#"
            [[devices]]
            integration_id = 11
            name = "Hall"
            kind = ""

            [[devices]]
            integration_id = 12
            name = "Porch"
            kind = "switch"
            "#,
        )
        .unwrap();
        let notices = plugin_sdk_rs::PluginNotices::test_instance();
        report_skipped_devices(&cfg.skipped_devices, &notices);
        let raised = notices.current();
        assert_eq!(raised.len(), 1);
        assert_eq!(raised[0].code, "devices_skipped");
        assert!(
            raised[0]
                .message
                .contains("row 1 (\"Hall\", integration ID 11): no kind"),
            "{}",
            raised[0].message
        );
        assert!(raised[0].message.starts_with("One device row was skipped"));

        // A config with nothing skipped clears it.
        report_skipped_devices(&[], &notices);
        assert!(notices.current().is_empty());
    }
}
