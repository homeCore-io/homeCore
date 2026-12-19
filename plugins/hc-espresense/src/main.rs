//! hc-espresense: room presence from ESPresense nodes.
//!
//! The nodes are small ESP32 boards, one per room, that hear Bluetooth
//! phones, watches and tags and say how far away each is. They publish on
//! `espresense/…` on homeCore's own broker (signing in with a device login);
//! this plugin owns that branch (`topics` in its package). It works out who
//! is in which room from the nearest node, whose room it is by each room's
//! ranking, and activates the room's homeCore scene for that person. It
//! never commands another plugin's devices: scenes do that.

use plugin_sdk_rs::{AsyncActionFuture, PluginClient, PluginConfig};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

mod actions;
mod board;
mod config;
mod engine;
mod espresense;
mod locate;
mod pairing;
mod periods;
mod priority;
mod readings;
mod schema;
mod store;

use engine::{Engine, Input};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HEARTBEAT_SECS: u64 = 30;
/// Messages waiting for the engine. A node reports each device it hears
/// about once a second; past this the plugin is behind and says so.
const QUEUE: usize = 4096;

#[tokio::main]
async fn main() {
    let config_path = parse_flag("--config")
        .or_else(|| std::env::args().nth(1).filter(|a| !a.starts_with("--")))
        .unwrap_or_else(|| "config/config.toml".to_string());

    let (_log_guard, log_level_handle, mqtt_log_handle) = init_logging_bootstrap(&config_path);

    let cfg = match config::Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, path = %config_path, "Could not load the settings file {config_path}: {e}. The plugin stops; fix the file and start it again");
            std::process::exit(1);
        }
    };
    info!(version = VERSION, plugin_id = %cfg.homecore.plugin_id, "Starting hc-espresense {VERSION} as {}: connecting to the homeCore broker at {}:{}", cfg.homecore.plugin_id, cfg.homecore.broker_host, cfg.homecore.broker_port);

    loop {
        match run(
            &cfg,
            &config_path,
            log_level_handle.clone(),
            mqtt_log_handle.clone(),
        )
        .await
        {
            Ok(()) => return,
            Err(e) => {
                error!(error = %e, "Start-up failed while connecting to homeCore at {}:{}: {e}. Trying again in 30 s", cfg.homecore.broker_host, cfg.homecore.broker_port);
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

fn init_logging_bootstrap(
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
        "hc-espresense",
        "hc_espresense=info",
        &bootstrap.logging,
    )
}

fn parse_flag(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let idx = args.iter().position(|a| a == flag)?;
    args.get(idx + 1).cloned()
}

/// A file beside the config.
fn sibling(config_path: &str, name: &str) -> std::path::PathBuf {
    std::path::Path::new(config_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(name)
}

async fn run(
    cfg: &config::Config,
    config_path: &str,
    log_level_handle: plugin_sdk_rs::logging::LogLevelHandle,
    mqtt_log_handle: plugin_sdk_rs::mqtt_log_layer::MqttLogHandle,
) -> anyhow::Result<()> {
    let client = PluginClient::connect(PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    })
    .await?
    .with_device_persistence(sibling(config_path, ".published-device-ids.json"));
    mqtt_log_handle.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.log_forward_level,
    );

    let (tx, rx) = mpsc::channel::<Input>(QUEUE);
    let dropped = Arc::new(AtomicU64::new(0));

    let mgmt = client
        .enable_management(
            HEARTBEAT_SECS,
            Some(VERSION.to_string()),
            Some(config_path.to_string()),
            Some(log_level_handle),
        )
        .await?
        .with_capabilities(actions::manifest())
        .with_config_descriptor(config::config_descriptor())
        .with_async_handler({
            let tx = tx.clone();
            move |cmd| {
                let action = cmd.get("action").and_then(|a| a.as_str())?;
                if !actions::ACTIONS.contains(&action) {
                    return None;
                }
                let tx = tx.clone();
                let cmd = cmd.clone();
                Some(Box::pin(async move {
                    let (reply, answer) = oneshot::channel();
                    if tx.send(Input::Action { cmd, reply }).await.is_err() {
                        return json!({ "status": "error", "error": "the plugin is stopping" });
                    }
                    answer.await.unwrap_or_else(
                        |_| json!({ "status": "error", "error": "the plugin is stopping" }),
                    )
                }) as AsyncActionFuture)
            }
        })
        .with_message_handler({
            let tx = tx.clone();
            let dropped = Arc::clone(&dropped);
            move |topic, payload, retained| {
                if tx
                    .try_send(Input::Message {
                        topic,
                        payload,
                        retained,
                    })
                    .is_err()
                {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, VERSION),
        None => mgmt,
    };

    let publisher = client.device_publisher();
    let engine = Engine::new(
        publisher.clone(),
        client.notices(),
        store::Store::new(plugin_sdk_rs::instance_file(
            &sibling(config_path, ".espresense.json"),
            &cfg.homecore.plugin_id,
            config::PACKAGE,
        )),
        cfg.espresense.tuning(),
        cfg.espresense.step(),
        mgmt.api_access_updates(),
        tx.clone(),
        Arc::clone(&dropped),
    )
    .with_broker_port(cfg.homecore.broker_port);

    let cmd_tx = tx.clone();
    let state_tx = tx.clone();
    let run_handle = tokio::spawn(async move {
        if let Err(e) = client
            .run_managed_with_state(
                move |hc_id, cmd| {
                    if cmd_tx
                        .try_send(Input::Command {
                            hc_id: hc_id.clone(),
                            cmd,
                        })
                        .is_err()
                    {
                        warn!(hc_id, queue = QUEUE, "Dropped a command for {hc_id}: the plugin's queue of {QUEUE} waiting messages is full, so it is behind. The command gets no answer; send it again");
                    }
                },
                // homeCore's modes, for the times of day.
                // Rare, and never to be lost: a full queue is waited on.
                move |id, state| match state_tx.try_send(Input::DeviceState { id, state }) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(input)) => {
                        let tx = state_tx.clone();
                        tokio::spawn(async move {
                            let id = match &input {
                                Input::DeviceState { id, .. } => id.clone(),
                                _ => String::new(),
                            };
                            if tx.send(input).await.is_err() {
                                warn!(mode = %id, "The new state of the homeCore mode {id} was not taken: the plugin is stopping");
                            }
                        });
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(input)) => {
                        let id = match &input {
                            Input::DeviceState { id, .. } => id.as_str(),
                            _ => "",
                        };
                        warn!(mode = id, "The new state of the homeCore mode {id} was not taken: the plugin is stopping");
                    }
                },
                mgmt,
            )
            .await
        {
            error!(error = %e, "The connection loop to homeCore stopped: {e}. It reconnects to the broker by itself, so this is a bug; please report it. The plugin exits");
        }
    });

    for filter in espresense::SUBSCRIPTIONS {
        if let Err(e) = publisher.subscribe_topic(filter).await {
            // Stop this client before trying again, or the retry would be a
            // second copy connected under the same id.
            run_handle.abort();
            let _ = run_handle.await;
            return Err(e.context(format!("subscribing to {filter}")));
        }
    }
    info!(topics = ?espresense::SUBSCRIPTIONS, "Listening to ESPresense nodes on the broker: {}", espresense::SUBSCRIPTIONS.join(", "));

    let tick_tx = tx.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            if tick_tx.send(Input::Tick).await.is_err() {
                return;
            }
        }
    });
    drop(tx);

    let mut run_handle = run_handle;
    let mut actor = tokio::spawn(engine.run(rx));
    tokio::select! {
        r = &mut run_handle => {
            if let Err(e) = r {
                error!(error = %e, "The connection task to homeCore ended abnormally: {e}. It reconnects to the broker by itself, so this is a bug; please report it. The presence engine is stopped and the plugin exits");
            }
            actor.abort();
        }
        r = &mut actor => {
            error!(result = ?r.err(), "The presence engine stopped unexpectedly; exiting so homeCore restarts the plugin");
            std::process::exit(1);
        }
    }
    Ok(())
}
