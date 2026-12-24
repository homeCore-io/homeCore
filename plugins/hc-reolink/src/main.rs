//! hc-reolink — Reolink cameras, NVRs and Home Hubs in homeCore.
//!
//! Each configured address is signed in to once and watched (`host`): its
//! cameras become `camera` devices reporting what they see in homeCore's
//! shared names, with a spotlight (`light`) and siren (`siren`) where they
//! have them; a detection that starts takes a snapshot, kept in the plugin's
//! files folder for its screens; PTZ, presets and infrared are actions and
//! writes. Live video is go2rtc's: the plugin adds each camera's streams to
//! it (`go2rtc`), and the app plays them through its own server.
//!
//! Detections are asked for every few seconds (polling). Reolink's push on
//! port 9000 comes next, with polling kept behind it.

mod api;
mod camera;
mod config;
mod go2rtc;
mod host;
mod push;
mod redact;
mod siren;

#[cfg(test)]
mod fake;

use anyhow::Result;
use plugin_sdk_rs::types::{AlertSeverity, PluginAlertKind, PluginNotice};
use plugin_sdk_rs::{PluginClient, PluginConfig};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use config::Config;

const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAY_SECS: u64 = 30;

#[tokio::main]
async fn main() {
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/config.toml".to_string());
    let (_log_guard, log_level, mqtt_logs) = init_logging(&config_path);

    let cfg = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            let why = crate::redact::redact(&e.to_string());
            error!(error = %why, path = %config_path, "Could not read the settings file {config_path}: {why}. The plugin stops; fix the file and start it again");
            std::process::exit(1);
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        match run(&cfg, &config_path, log_level.clone(), mqtt_logs.clone()).await {
            Ok(()) => return,
            Err(e) if attempt < MAX_ATTEMPTS => {
                let why = crate::redact::redact(&e.to_string());
                error!(error = %why, attempt, "Could not start (attempt {attempt} of {MAX_ATTEMPTS}): {why}. Trying again in {RETRY_DELAY_SECS} s");
                tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECS)).await;
            }
            Err(e) => {
                let why = crate::redact::redact(&e.to_string());
                error!(error = %why, "Could not start after {MAX_ATTEMPTS} attempts: {why}. The plugin exits and homeCore starts it again after a pause");
                std::process::exit(1);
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
    plugin_sdk_rs::logging::init_logging(
        config_path,
        "hc-reolink",
        "hc_reolink=info,plugin_sdk_rs=info",
        &bootstrap.logging,
    )
}

fn beside_config(config_path: &str, name: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(name)
}

/// The folder its snapshots are kept in and served from: beside the config,
/// and a copy of the plugin (`plugin.reolink-2`), whose config is in the
/// same folder, gets its own.
fn files_dir(config_path: &str, plugin_id: &str) -> PathBuf {
    plugin_sdk_rs::instance_file(
        &beside_config(config_path, "reolink-files"),
        plugin_id,
        config::PACKAGE,
    )
}

async fn run(
    cfg: &Config,
    config_path: &str,
    log_level: plugin_sdk_rs::logging::LogLevelHandle,
    mqtt_logs: plugin_sdk_rs::mqtt_log_layer::MqttLogHandle,
) -> Result<()> {
    let client = PluginClient::connect(PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    })
    .await?
    .with_device_persistence(beside_config(config_path, ".published-device-ids.json"));
    mqtt_logs.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.log_forward_level,
    );
    let publisher = client.device_publisher();
    let notices = client.notices();

    // Snapshots live here, served to the plugin's screens by name.
    let files_dir = files_dir(config_path, &cfg.homecore.plugin_id);

    let go2rtc = if cfg.reolink.go2rtc.url.trim().is_empty() {
        None
    } else {
        Some(go2rtc::Go2rtc::new(cfg.reolink.go2rtc.url.trim())?)
    };
    // Each siren's `on` as it changes, published in order: a command's
    // answer with the command, the rest (an auto-stop, a pushed status) plain.
    let (sirens, mut siren_reports) =
        siren::Sirens::new(cfg.reolink.siren_max_secs, cfg.reolink.siren_times);
    let siren_publisher = publisher.clone();
    tokio::spawn(async move {
        while let Some(r) = siren_reports.recv().await {
            let state = json!({ "on": r.on });
            let sent = match &r.command {
                Some(cmd) => {
                    siren_publisher
                        .publish_state_partial_for_command(
                            &r.device,
                            &state,
                            cmd,
                            siren_publisher.plugin_id(),
                        )
                        .await
                }
                None => {
                    siren_publisher
                        .publish_state_partial(&r.device, &state)
                        .await
                }
            };
            if let Err(e) = sent {
                let why = crate::redact::redact(&e.to_string());
                warn!(device_id = %r.device, error = %why, "Could not publish that the siren {} is {}: {why}. homeCore shows its old state until the siren next changes", r.device, if r.on { "sounding" } else { "off" });
            }
        }
    });
    let ctx = Arc::new(host::Ctx {
        sirens,
        publisher: publisher.clone(),
        cfg: cfg.reolink.clone(),
        files_dir: files_dir.clone(),
        go2rtc,
        targets: Mutex::new(HashMap::new()),
        alerts: Mutex::new(HashMap::new()),
        status: Mutex::new(HashMap::new()),
        hosts: cfg.reolink.hosts.len(),
        live: Mutex::new(HashMap::new()),
    });

    let ctx_for_status = ctx.clone();
    // Stopped or restarted by homeCore: give each session back. A device
    // allows only a few, and one left behind holds its place for an hour. The
    // SDK runs this, then marks the cameras offline and exits.
    let signed_in: Arc<Mutex<Vec<Arc<host::Host>>>> = Arc::new(Mutex::new(Vec::new()));
    let ctx_for_stop = ctx.clone();
    let hosts_for_stop = signed_in.clone();
    let mgmt = client
        .enable_management(
            60,
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            Some(log_level),
        )
        .await?
        .with_capabilities(capabilities())
        .with_alert_kinds(alert_kinds())
        .with_files_dir(files_dir)
        .with_stop_handler(move || {
            let ctx = ctx_for_stop.clone();
            let hosts = hosts_for_stop.lock().map(|h| h.clone()).unwrap_or_default();
            async move {
                // No siren this plugin started outlives it.
                ctx.sirens.stop_all().await;
                let mut out = tokio::task::JoinSet::new();
                for h in hosts {
                    out.spawn(async move { h.api.logout().await });
                }
                out.join_all().await;
                info!("Stopping: stopped the sirens this plugin started and gave back each device's session, so none is left holding one of its few sign-ins");
            }
        })
        .with_custom_handler(move |cmd| match cmd["action"].as_str()? {
            "status" => Some(json!({
                "status": "ok",
                "hosts": ctx_for_status.status.lock().ok()?.clone(),
            })),
            _ => None,
        });
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };
    let mgmt = mgmt.with_config_descriptor(config::config_descriptor());
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };

    let (tx, mut rx) = mpsc::channel::<(String, Value)>(64);
    let dropped = client.dropped_commands();
    let busy = publisher.clone();
    // The event loop first: see the template for why the order matters.
    tokio::spawn(async move {
        if let Err(e) = client
            .run_managed(
                move |device_id, payload| queue(&tx, &dropped, &busy, device_id, payload),
                mgmt,
            )
            .await
        {
            let why = crate::redact::redact(&e.to_string());
            error!(error = %why, "The plugin's connection to homeCore's broker ended: {why}. It reconnects to the broker by itself, so this is a bug; please report it. The plugin exits and homeCore starts it again");
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    if cfg.reolink.hosts.is_empty() {
        notices.raise(
            PluginNotice::warning(
                "no_cameras_configured",
                "No cameras or NVRs are configured, so this plugin watches nothing.",
            )
            .with_remedy(
                "Add a camera or NVR under Cameras and NVRs: its address, user name and password.",
            ),
        );
    } else {
        notices.clear("no_cameras_configured");
    }
    if ctx.go2rtc.is_none() {
        notices.raise(
            PluginNotice::info(
                "no_live_video",
                "No go2rtc address is set, so the cameras have snapshots but no live video.",
            )
            .with_remedy("Set go2rtc's address under Live video."),
        );
    } else {
        notices.clear("no_live_video");
        if let Some(g) = &ctx.go2rtc {
            let up = g.alive().await;
            ctx.alert(
                "go2rtc_unreachable",
                "",
                (!up).then(|| "go2rtc isn't answering, so there's no live video.".to_string()),
            )
            .await;
        }
    }

    for entry in &cfg.reolink.hosts {
        match host::Host::new(entry.clone()) {
            Ok(h) => {
                if let Ok(mut list) = signed_in.lock() {
                    list.push(h.clone());
                }
                tokio::spawn(host::run(ctx.clone(), h));
            }
            Err(e) => {
                let why = crate::redact::redact(&e.to_string());
                warn!(host = %entry.id, error = %why, "Could not set up the Reolink device {}: {why}. It is skipped until its settings are fixed and the plugin restarts", entry.id)
            }
        }
    }
    info!(
        hosts = cfg.reolink.hosts.len(),
        "Watching the {} Reolink cameras and NVRs in the settings",
        cfg.reolink.hosts.len()
    );
    // go2rtc, watched: its alert raised and cleared as it comes and goes,
    // and the streams added once it is back.
    if ctx.go2rtc.is_some() {
        let ctx = ctx.clone();
        let hosts = signed_in.lock().map(|h| h.clone()).unwrap_or_default();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(host::GO2RTC_CHECK_EVERY).await;
                host::check_go2rtc(&ctx, &hosts).await;
            }
        });
    }

    // Commands, each on its own task: a slow camera doesn't hold the rest.
    while let Some((device_id, payload)) = rx.recv().await {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            match host::command(&ctx, &device_id, &payload).await {
                Ok(host::Done::Echoed) => {}
                Ok(host::Done::Unsaid) => {
                    let ok = plugin_sdk_rs::CommandResult::ok().for_command(&payload);
                    if let Err(e) = ctx.publisher.publish_command_result(&device_id, &ok).await {
                        tracing::warn!(device = %device_id, error = %e, "Carried out a command for {device_id} but could not send its result: {e}. homeCore counts it as unconfirmed unless the device's state shows the change");
                    }
                }
                Err(e) => host::report_failure(&ctx, &device_id, &payload, &e).await,
            }
        });
    }
    Ok(())
}

/// Hand a command to the command loop. One that can't be taken is counted
/// (the heartbeat's `dropped_commands`) and logged, and when the queue is
/// full, answered `busy` so whoever sent it hears now.
fn queue(
    tx: &mpsc::Sender<(String, Value)>,
    dropped: &plugin_sdk_rs::DroppedCommands,
    busy: &plugin_sdk_rs::DevicePublisher,
    device_id: String,
    payload: Value,
) {
    let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
    if let Err(e) = tx.try_send((device_id.clone(), payload)) {
        dropped.record(&device_id, &e.to_string());
        if matches!(e, mpsc::error::TrySendError::Full(_)) {
            busy.report_busy(&device_id, "Reolink", command_id.as_deref());
        }
    }
}

/// The alerts this plugin can raise, about its addresses and go2rtc.
fn alert_kinds() -> Vec<PluginAlertKind> {
    vec![
        PluginAlertKind {
            topic: "host_unreachable".into(),
            label: "A camera or NVR isn't answering".into(),
            description: Some("Its cameras are offline until it answers again.".into()),
            severity: AlertSeverity::Warning,
            default_on: true,
            notify_by_default: false,
        },
        PluginAlertKind {
            topic: "login_refused".into(),
            label: "A camera or NVR refused the sign-in".into(),
            description: Some(
                "The user name or password is wrong, or it's locked for a few minutes after too many tries.".into(),
            ),
            severity: AlertSeverity::Warning,
            default_on: true,
            notify_by_default: false,
        },
        PluginAlertKind {
            topic: "account_limited".into(),
            label: "A camera's account may not use everything it has".into(),
            description: Some(
                "Its spotlight, siren or infrared aren't offered, as the account signed in may not use them.".into(),
            ),
            severity: AlertSeverity::Info,
            default_on: true,
            notify_by_default: false,
        },
        PluginAlertKind {
            topic: "push_down".into(),
            label: "A camera or NVR isn't pushing events".into(),
            description: Some(
                "Its detections are asked for every few seconds instead of arriving the moment they happen.".into(),
            ),
            severity: AlertSeverity::Info,
            default_on: true,
            notify_by_default: false,
        },
        PluginAlertKind {
            topic: "no_serial".into(),
            label: "A camera or NVR didn't say its serial number".into(),
            description: Some(
                "Its cameras' device ids are made from it, so they aren't added until it does.".into(),
            ),
            severity: AlertSeverity::Warning,
            default_on: true,
            notify_by_default: false,
        },
        PluginAlertKind {
            topic: "go2rtc_unreachable".into(),
            label: "go2rtc isn't answering".into(),
            description: Some("Cameras still report what they see; there's no live video.".into()),
            severity: AlertSeverity::Warning,
            default_on: true,
            notify_by_default: false,
        },
    ]
}

/// The plugin's own actions: what each address says now, for its screens.
fn capabilities() -> plugin_sdk_rs::types::Capabilities {
    use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(),
        actions: vec![Action {
            id: "status".into(),
            label: "Cameras and NVRs".into(),
            description: Some("Each address: signed in or not, its model, its cameras.".into()),
            params: None,
            result: Some(json!({ "hosts": { "type": "object" } })),
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: RequiresRole::ReadOnly,
            timeout_ms: Some(5_000),
            danger: false,
        }],
        api_scopes: Vec::new(),
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    /// A command the queue can't take is counted, as the heartbeat's
    /// `dropped_commands` says, not only logged.
    #[tokio::test]
    async fn a_command_that_cant_be_queued_is_counted() {
        let (tx, _rx) = mpsc::channel(1);
        let dropped = plugin_sdk_rs::DroppedCommands::test_instance();
        let busy = plugin_sdk_rs::DevicePublisher::test_instance("plugin.reolink");
        for _ in 0..3 {
            queue(
                &tx,
                &dropped,
                &busy,
                "reolink.cam".into(),
                json!({ "on": true }),
            );
        }
        assert_eq!(dropped.count(), 2);
    }

    /// Two copies keep their configs in one folder: each serves only its
    /// own snapshots, and the first keeps the folder it had.
    #[test]
    fn a_copy_keeps_its_snapshots_apart() {
        let first = files_dir("/h/config/plugins/plugin.reolink.toml", "plugin.reolink");
        let copy = files_dir(
            "/h/config/plugins/plugin.reolink-2.toml",
            "plugin.reolink-2",
        );
        assert_eq!(first, PathBuf::from("/h/config/plugins/reolink-files"));
        assert_ne!(first, copy);
        assert_eq!(copy.parent(), first.parent());
    }
}

#[cfg(test)]
mod conformance_tests {
    #[test]
    fn the_declaration_follows_the_rules() {
        plugin_sdk_rs::conformance::check_all(
            &super::camera::spotlight_schema(),
            &super::capabilities(),
        )
        .assert_ok();
    }

    #[test]
    fn every_action_is_both_advertised_and_routed() {
        plugin_sdk_rs::conformance::check_actions_routed(&super::capabilities(), &["status"])
            .assert_ok();
    }
}
