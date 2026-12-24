mod alerts;
mod aux_schema;
mod bridge;
mod commands;
mod config;
mod hue;
mod pairing;
mod sync;
mod translator;
mod ui_actions;

use anyhow::Result;
use plugin_sdk_rs::{PluginClient, PluginConfig};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use bridge::{Bridge, RefreshEvent, RefreshRequest, UnpairRequest};
use config::HuePluginConfig;

const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAY_SECS: u64 = 60;

/// Set when the plugin is told to stop, before homeCore is told its devices
/// are offline: what runs on (startup, a pairing) says nothing after it.
pub(crate) static STOPPING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[tokio::main]
async fn main() {
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/config.toml".to_string());

    let (_log_guard, log_level_handle, mqtt_log_handle) = init_logging(&config_path);

    let cfg = match HuePluginConfig::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, path = %config_path, "Could not load the settings file {config_path}: {e:#}. The plugin stops; fix the file and start it again");
            std::process::exit(1);
        }
    };

    if !cfg.hue.compact_motion_facets {
        warn!(
            "compact_motion_facets is false in the settings, so each Hue motion, temperature \
             and light level sensor registers as a separate homeCore device. Set it to true \
             (the default) to make each physical sensor one homeCore device"
        );
    }

    // Only finding the bridges is retried: it happens before anything
    // connects to homeCore. Everything after connecting runs once. Retrying
    // that too is how one process came to hold two MQTT clients named
    // plugin.hue, pushing each other off the broker for three days.
    let mut bridges = Vec::new();
    for attempt in 1..=MAX_ATTEMPTS {
        info!(
            attempt,
            max = MAX_ATTEMPTS,
            "Starting hc-hue (attempt {attempt} of {MAX_ATTEMPTS}): looking for Hue bridges"
        );
        match find_bridges(&cfg).await {
            Ok(found) => {
                bridges = found;
                break;
            }
            Err(e) => {
                if attempt < MAX_ATTEMPTS {
                    error!(error = %e, attempt, "hc-hue could not look for Hue bridges (attempt {attempt} of {MAX_ATTEMPTS}): {e:#}. Retrying in {RETRY_DELAY_SECS} s");
                    tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECS)).await;
                } else {
                    error!(error = %e, "hc-hue could not look for Hue bridges after {MAX_ATTEMPTS} attempts: {e:#}. The plugin exits; homeCore starts it again");
                    std::process::exit(1);
                }
            }
        }
    }

    if let Err(e) = start(
        &cfg,
        bridges,
        &config_path,
        log_level_handle,
        mqtt_log_handle,
    )
    .await
    {
        // Exit rather than start again in this process: homeCore restarts a
        // plugin that stops, with a clean connection.
        error!(error = %format!("{e:#}"), "hc-hue stopped while connecting to homeCore or running the bridges: {e:#}. The plugin exits; homeCore starts it again with a fresh connection");
        std::process::exit(1);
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
    // Logging is not up yet, so a config that cannot be read for its logging
    // settings is said on stderr (homeCore keeps a plugin's stderr); the
    // config load proper reports it again, through the log.
    let bootstrap: Bootstrap = match std::fs::read_to_string(config_path)
        .map_err(anyhow::Error::from)
        .and_then(|s| toml::from_str(&s).map_err(anyhow::Error::from))
    {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "hc-hue: logging settings not read from {config_path}: {e:#}; using defaults"
            );
            Bootstrap::default()
        }
    };
    plugin_sdk_rs::logging::init_logging(config_path, "hc-hue", "hc_hue=info", &bootstrap.logging)
}

/// The bridges to run: discovered, merged with the config. Safe to retry —
/// nothing is connected yet.
async fn find_bridges(cfg: &HuePluginConfig) -> Result<Vec<hue::models::BridgeTarget>> {
    // Discovery blocks startup, and when the config already names every
    // bridge by host AND id its results are thrown away by
    // `effective_bridges`. Skip it rather than pay for it.
    let discovered = if cfg.discovery_would_be_discarded() {
        info!("Every bridge in the settings names its host and id, so bridge discovery is skipped");
        Vec::new()
    } else {
        hue::discovery::discover_bridges(&cfg.hue).await?
    };
    let bridges = cfg.effective_bridges(&discovered);

    // None in the settings and none found is not a reason to stop: a bridge
    // added on the plugin's page is in homeCore's learned state, which comes
    // once connected (`start`). Stopping here instead restarted the plugin
    // every two minutes while discovery came up empty (Philips' lookup
    // answering 429), with the house's paired bridge never tried.
    if bridges.is_empty() {
        info!("No Hue bridge in the settings or found on the network; using the ones added on the plugin's page");
    }

    Ok(bridges)
}

/// Connect to homeCore and run. Called once per process: see `main`.
async fn start(
    cfg: &HuePluginConfig,
    mut bridges: Vec<hue::models::BridgeTarget>,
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
        // Cross-restart device tracking — the SDK mirrors every
        // register/unregister to disk, and `publisher.reconcile_devices`
        // can later prune anything that vanished from upstream while
        // the plugin was offline. File lives next to config.toml.
        .with_device_persistence(published_ids_path(config_path));
    mqtt_log_handle.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.log_forward_level,
    );
    let publisher = client.device_publisher();
    // Every device id is this instance's: set it before any is made.
    hue::ids::init(&publisher)?;
    // Conditions for the plugin page, not only the log.
    let client_notices = client.notices();
    let (cmd_tx, cmd_rx) = mpsc::channel::<(String, serde_json::Value)>(256);

    // Manual-refresh channel — `refresh_devices` and
    // `cleanup_stale_devices` manifest actions push a RefreshRequest
    // through here. The bridge runtime re-walks every configured API
    // endpoint and forwards per-bridge progress events back to the
    // streaming action's sink.
    let (refresh_tx, refresh_rx) = mpsc::channel::<RefreshRequest>(8);
    // Streaming `pair_bridge` action publishes newly-paired bridges back
    // to the runtime over this channel; the bridge runtime adds them to
    // its apis vec and refreshes without restart.
    let (new_bridge_tx, new_bridge_rx) = mpsc::channel::<hue::models::BridgeTarget>(8);
    // `unpair_bridge` action → runtime: drop a bridge and delete its devices.
    let (unpair_tx, unpair_rx) = mpsc::channel::<UnpairRequest>(4);

    // Shared view of core's durable learned-state doc (bridge app_keys). Filled
    // by the SDK state handler below; read at startup to reconnect bridges with
    // their persisted keys, and updated by pairing when a new key is learned.
    let learned_state: pairing::LearnedState = std::sync::Arc::new(std::sync::Mutex::new(None));
    let state_writer = client.state_writer();
    let pairing_handle = pairing::PairingHandle::new(
        cfg.clone(),
        new_bridge_tx.clone(),
        learned_state.clone(),
        state_writer.clone(),
    );

    // Enable management protocol (heartbeat + remote config/log commands +
    // capability manifest).
    let mut mgmt = client
        .enable_management(
            60,
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            Some(log_level_handle),
        )
        .await?
        .with_capabilities(capabilities_manifest());
    // Receive core's durable learned-state (bridge app_keys) — retained on
    // connect, then on change. Just stash it; startup + pairing read the cell.
    {
        let ls = learned_state.clone();
        mgmt = mgmt.with_state_handler(move |doc| {
            *ls.lock().unwrap() = Some(doc);
        });
    }
    // Publish the operator-config JSON Schema so the config editor can render a
    // typed form (rides on the capability manifest).
    if let Some(schema) = config::config_schema() {
        mgmt = mgmt.with_config_schema(schema);
    }
    // …and the plugin-authored config descriptor, which the editor renders
    // instead of guessing a form from the schema. Rides the same manifest.
    mgmt = mgmt.with_config_descriptor(config::config_descriptor());
    // Layer the streaming pair_bridge action on top of the management +
    // capabilities handle.
    // The plugin's own quick actions — rooms, bridges to find, pairing the
    // page watches — answered from a thread of their own, as the SDK's
    // custom handler is synchronous; pairing itself runs on this runtime.
    let rt = tokio::runtime::Handle::current();
    let quick_handle = pairing_handle.clone();
    // SIGTERM: the runtime goes quiet before the SDK marks devices offline
    // (a read finishing after would mark one online again). It has 1 s.
    // The runtime goes quiet when it is free to; one busy reading a slow
    // bridge is stopped where it is, or the read finishing after the SDK
    // said "offline" said its devices online again.
    let (stop_tx, stop_rx) = mpsc::channel::<tokio::sync::oneshot::Sender<()>>(1);
    let runtime_task: std::sync::Arc<std::sync::Mutex<Option<tokio::task::AbortHandle>>> =
        Default::default();
    let stop_runtime = runtime_task.clone();
    let mgmt = mgmt
        .with_stop_handler(move || {
            let tx = stop_tx.clone();
            let runtime = stop_runtime.clone();
            async move {
                STOPPING.store(true, std::sync::atomic::Ordering::SeqCst);
                let (ack, done) = tokio::sync::oneshot::channel();
                if tx.send(ack).await.is_ok() {
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(300), done).await;
                }
                if let Some(task) = runtime.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    task.abort();
                }
            }
        })
        .with_alert_kinds(alerts::kinds())
        .with_custom_handler(move |cmd| {
            let action = cmd["action"].as_str()?.to_string();
            let params = cmd.clone();
            let handle = quick_handle.clone();
            let rt = rt.clone();
            answer(async move { ui_actions::run(&action, &params, &handle, &rt).await })
        });
    // Its own screens: the built `ui/` folder it carries, served from here.
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };
    let mgmt = pairing::register_actions(mgmt, pairing_handle);
    // …and its inverse, unpair_bridge: forget a bridge, delete its devices, and
    // clear its stored app_key from learned state.
    let unpair_handle =
        pairing::UnpairHandle::new(unpair_tx, learned_state.clone(), state_writer.clone());
    let mgmt = pairing::register_unpair_action(mgmt, unpair_handle);

    // Streaming refresh_devices / cleanup_stale_devices: both feed the
    // same refresh-then-reconcile path in Bridge::run, but stream
    // per-bridge progress so the operator sees each bridge starting +
    // finishing instead of staring at a 5–30 s silent spinner.
    let refresh_tx_refresh = refresh_tx.clone();
    let mgmt = mgmt.with_streaming_action(plugin_sdk_rs::StreamingAction::new(
        "refresh_devices",
        move |ctx, _params| {
            let tx = refresh_tx_refresh.clone();
            async move { refresh_devices_streaming(ctx, tx).await }
        },
    ));
    let refresh_tx_cleanup = refresh_tx.clone();
    let mgmt = mgmt.with_streaming_action(plugin_sdk_rs::StreamingAction::new(
        "cleanup_stale_devices",
        move |ctx, _params| {
            let tx = refresh_tx_cleanup.clone();
            async move { refresh_devices_streaming(ctx, tx).await }
        },
    ));

    // Start the SDK event loop FIRST so the MQTT eventloop is pumping while
    // we register devices.
    let cmd_tx_clone = cmd_tx.clone();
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
                            busy.report_busy(&device_id, "Hue", command_id.as_deref());
                        }
                    }
                },
                mgmt,
            )
            .await
        {
            error!(error = %e, "The connection to homeCore's broker stopped: {e}. It reconnects to the broker by itself, so this is a bug; please report it. Commands from homeCore no longer reach the Hue bridges; restart the plugin");
        }
    });

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Wait briefly for core's retained learned-state to arrive (delivered on
    // connect by the state handler), then merge persisted app_keys/inventory into
    // the bridge targets. Config app_keys remain the fallback, so existing
    // installs are unaffected. Best-effort — times out to config-only.
    for _ in 0..20 {
        if learned_state.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let learned_now = learned_state.lock().unwrap().clone();
    if let Some(learned) = learned_now {
        config::apply_learned_bridges(&mut bridges, &learned);
        info!("Applied the bridge keys and addresses homeCore keeps for this plugin (learned state) to {} bridge(s)", bridges.len());
    } else {
        // Late is not never: once it comes, hand its keys and bridges to the
        // runtime as if just paired, which adopts a key for a running bridge
        // and starts one it doesn't have. Without this, a bridge whose key is
        // only in learned state stayed unpaired until the next restart.
        let ls = learned_state.clone();
        let tx = new_bridge_tx.clone();
        let known = bridges.clone();
        tokio::spawn(async move {
            // Core sends none to a plugin that never wrote any (keys all in
            // the settings), so stop watching after a while.
            let mut learned = None;
            for _ in 0..600 {
                if let Some(l) = ls.lock().unwrap().clone() {
                    learned = Some(l);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            let Some(learned) = learned else { return };
            let mut targets = known;
            config::apply_learned_bridges(&mut targets, &learned);
            info!("The bridge keys and addresses homeCore keeps for this plugin (learned state) arrived after start; handing them to the running bridges now");
            for t in targets.into_iter().filter(|t| t.app_key.is_some()) {
                if tx.send(t).await.is_err() {
                    break;
                }
            }
        });
    }

    // No bridge anywhere: the plugin runs, so one can be added on its page,
    // and says so there. Cleared when a bridge is added (`Bridge`).
    if bridges.is_empty() {
        warn!("No Hue bridge yet: add one on the plugin's page");
        client_notices.raise(
            plugin_sdk_rs::types::PluginNotice::warning("no_bridges", "No Hue bridge yet.").with_remedy(
                "Add one on this page: Look for bridges, or give the bridge's address, then press its link button.",
            ),
        );
    }

    // Register bridge devices via DevicePublisher (PluginClient is consumed).
    for bridge in &bridges {
        register_bridge_device(&publisher, bridge).await;
    }

    if STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
        return std::future::pending().await;
    }
    if let Err(e) = publisher.publish_plugin_status("active").await {
        error!(error = %e, "Could not tell homeCore that hc-hue is active: {e}. homeCore may show the plugin as not active; the bridges run anyway");
    }

    info!(
        count = bridges.len(),
        "Registered {} Hue bridge(s) with homeCore; starting their runtime",
        bridges.len()
    );

    // Stopped while starting (no runtime yet to abort): say nothing more.
    if STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
        return std::future::pending().await;
    }
    let bridge_runtime = Bridge::new(
        cfg.clone(),
        bridges,
        publisher,
        learned_state.clone(),
        state_writer,
        client_notices,
        new_bridge_tx,
    );
    let runtime =
        tokio::spawn(bridge_runtime.run(cmd_rx, refresh_rx, new_bridge_rx, unpair_rx, stop_rx));
    *runtime_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(runtime.abort_handle());
    match runtime.await {
        Ok(ended) => ended,
        // Stopped on SIGTERM: the SDK ends the process once it has said
        // every device offline; returning first would end it sooner.
        Err(e) if e.is_cancelled() => std::future::pending().await,
        Err(e) => Err(anyhow::anyhow!("the Hue runtime failed: {e}")),
    }
}

/// A bridge's name in homeCore: its own name ("Hue Bridge Hue Bridge" it
/// was); one left at Hue's "Hue Bridge", or nameless, says its address too,
/// so two of them can be told apart.
pub(crate) fn bridge_label(bridge: &hue::models::BridgeTarget) -> String {
    let name = bridge.name.trim();
    // Its id is no name either (a bridge known only from learned state).
    let generic = name.is_empty()
        || name.eq_ignore_ascii_case("hue bridge")
        || name.eq_ignore_ascii_case(&bridge.bridge_id);
    match (generic, bridge.host.is_empty()) {
        (false, _) => name.to_string(),
        (true, false) => format!("Hue Bridge ({})", bridge.host),
        (true, true) => "Hue Bridge".to_string(),
    }
}

/// A bridge's own device: registered, listening for commands, described.
/// At startup for every configured bridge, and by the runtime for one paired
/// while the plugin runs.
pub(crate) async fn register_bridge_device(
    publisher: &plugin_sdk_rs::DevicePublisher,
    bridge: &hue::models::BridgeTarget,
) {
    if STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let bridge_device_id = bridge.device_id();
    if let Err(e) = publisher
        .register_device_full(
            &bridge_device_id,
            &bridge_label(bridge),
            Some("bridge"),
            None,
            None,
        )
        .await
    {
        error!(device_id = %bridge_device_id, host = %bridge.host, error = %e, "Could not register Hue bridge {} ({bridge_device_id}) with homeCore: {e}. Its lights still run; it is registered again when the plugin restarts", bridge.host);
    }
    if let Err(e) = publisher.subscribe_commands(&bridge_device_id).await {
        error!(device_id = %bridge_device_id, host = %bridge.host, error = %e, "Could not subscribe to homeCore commands for Hue bridge {} ({bridge_device_id}): {e}. Commands to the bridge device are not heard until the plugin restarts", bridge.host);
    }
    // The last device declaring nothing. Its own schema, because the aux
    // publisher deliberately skips anything that owns one — and a bridge
    // was in that set without having one.
    // Including whatever `bridge_state` publishes beyond the declared
    // half — its own id, its kind, its name.
    let bridge_schema = match serde_json::from_value::<plugin_sdk_rs::types::DeviceSchema>(
        translator::bridge_schema(),
    ) {
        Ok(parsed) => serde_json::to_value(crate::aux_schema::with_published(
            parsed,
            &translator::bridge_state(bridge, true, serde_json::json!({})),
        ))
        .unwrap_or_else(|_| translator::bridge_schema()),
        Err(_) => translator::bridge_schema(),
    };
    if let Err(e) = publisher
        .register_device_schema_json(&bridge_device_id, &bridge_schema)
        .await
    {
        warn!(device_id = %bridge_device_id, host = %bridge.host, error = %e, "Could not send Hue bridge {} ({bridge_device_id})'s schema to homeCore: {e}. It is sent again when the plugin restarts", bridge.host);
    }
    // Checked again: the SDK may have said it offline while this ran.
    if STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if let Err(e) = publisher
        .publish_availability(&bridge_device_id, true)
        .await
    {
        error!(device_id = %bridge_device_id, host = %bridge.host, error = %e, "Could not tell homeCore that Hue bridge {} ({bridge_device_id}) is online: {e}. homeCore may show it offline", bridge.host);
    }
}

/// Run a quick action to its answer for the SDK's synchronous handler, on a
/// thread with a runtime of its own.
///
/// The handler runs on one of this runtime's threads, and an action can wait
/// on a task of this runtime: saving a bridge's address waits for room in the
/// MQTT queue, which the client's task empties. On a runtime with one thread
/// (a container given one CPU), or with every thread waiting like this, that
/// task never ran. `block_in_place` hands this thread's other work to another
/// first.
fn answer<F>(work: F) -> Option<serde_json::Value>
where
    F: std::future::Future<Output = Option<serde_json::Value>> + Send + 'static,
{
    let wait = move || {
        std::thread::spawn(move || {
            let local = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            local.block_on(work)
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

/// A quick, non-streaming action for the plugin's page.
fn quick(
    id: &str,
    label: &str,
    description: &str,
    params: Option<serde_json::Value>,
    role: plugin_sdk_rs::types::RequiresRole,
) -> plugin_sdk_rs::types::Action {
    plugin_sdk_rs::types::Action {
        id: id.into(),
        label: label.into(),
        description: Some(description.into()),
        params,
        result: None,
        stream: false,
        cancelable: false,
        concurrency: plugin_sdk_rs::types::Concurrency::default(),
        item_key: None,
        item_operations: None,
        requires_role: role,
        timeout_ms: Some(15_000),
        danger: false,
    }
}

/// Capability manifest for hc-hue. Plugin actions exposed to the admin
/// UI (Plugins → Hue) and to hc-mcp via `list_plugin_actions`.
fn capabilities_manifest() -> plugin_sdk_rs::types::Capabilities {
    use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(), // SDK fills from configured plugin_id
        actions: vec![
            quick(
                "rooms",
                "Rooms and zones",
                "Every bridge's rooms and zones: how many lights and scenes each has, and the homeCore device for it when it is published as one.",
                None,
                RequiresRole::ReadOnly,
            ),
            quick(
                "find_bridges",
                "Look for bridges",
                "Hue bridges on the network, and whether each is already added.",
                None,
                RequiresRole::Admin,
            ),
            quick(
                "pair_start",
                "Add a bridge",
                "Start adding a bridge — by `bridge_id` from Look for bridges, or by `host` — then press its link button within 90 seconds. Returns at once; ask Pairing status to follow it.",
                Some(serde_json::json!({
                    "bridge_id": { "type": "string", "description": "From Look for bridges" },
                    "host": { "type": "string", "description": "Its address, when it is not found by itself" },
                    "name": { "type": "string" },
                })),
                RequiresRole::Admin,
            ),
            quick(
                "pair_status",
                "Pairing status",
                "How adding a bridge is going: looking, waiting for the button (and how long is left), paired, failed or canceled.",
                None,
                RequiresRole::ReadOnly,
            ),
            quick("pair_cancel", "Stop adding a bridge", "Stop waiting for the link button.", None, RequiresRole::Admin),
            quick(
                "set_bridge_address",
                "Change a bridge's address",
                "Point a bridge at a new address (after checking it answers as the same bridge); takes effect when the plugin restarts.",
                Some(serde_json::json!({
                    "bridge_id": { "type": "string" },
                    "host": { "type": "string", "description": "Its new address" },
                })),
                RequiresRole::Admin,
            ),
            Action {
                id: "refresh_devices".into(),
                label: "Refresh devices".into(),
                description: Some(
                    "Re-walk every configured Hue bridge and republish all \
                     lights, groups, scenes, and sensors to homeCore. \
                     Also reconciles the published-device snapshot — \
                     anything that was registered last session but no \
                     longer exists on its bridge gets unregistered. \
                     Streams per-bridge progress so you see each bridge \
                     starting and finishing as the walk runs. Use this \
                     after renaming devices or moving them between rooms \
                     in the Hue app, or when something looks stale."
                        .into(),
                ),
                params: None,
                result: Some(serde_json::json!({
                    "bridges": { "type": "integer" },
                    "ok": { "type": "integer" },
                    "failed": { "type": "integer" },
                })),
                stream: true,
                cancelable: false,
                concurrency: Concurrency::Single,
                item_key: Some("bridge_id".into()),
                item_operations: None,
                requires_role: RequiresRole::User,
                timeout_ms: Some(120_000),
                danger: false,
            },
            Action {
                id: "cleanup_stale_devices".into(),
                label: "Clean up stale devices".into(),
                description: Some(
                    "Force a fresh sync from every configured bridge and \
                     unregister any homeCore devices that no longer exist \
                     on the bridge. Same effect as `refresh_devices` but \
                     framed for cleanup instead of routine refresh — use \
                     this to clear zombies left over from config edits, \
                     bridge replacements, or development churn. For a \
                     wipe-and-rebuild (re-register everything from \
                     scratch), use the core API: \
                     `DELETE /api/v1/plugins/plugin.hue/devices`."
                        .into(),
                ),
                params: None,
                result: Some(serde_json::json!({
                    "bridges": { "type": "integer" },
                    "ok": { "type": "integer" },
                    "failed": { "type": "integer" },
                })),
                stream: true,
                cancelable: false,
                concurrency: Concurrency::Single,
                item_key: Some("bridge_id".into()),
                item_operations: None,
                requires_role: RequiresRole::Admin,
                timeout_ms: Some(120_000),
                danger: true,
            },
            Action {
                id: "pair_bridge".into(),
                label: "Pair Hue bridge".into(),
                description: Some(
                    "Pair a new Hue bridge by polling its link-button. \
                     Pass `host` to target a specific IP, or omit it to \
                     discover bridges on the network. If exactly one \
                     unpaired bridge is found it's auto-selected; if \
                     multiple are found you'll be prompted to pick one. \
                     The action then waits for you to press the physical \
                     link button — once pressed, the new app key is \
                     saved securely in homeCore and the bridge starts \
                     publishing immediately."
                        .into(),
                ),
                params: Some(serde_json::json!({
                    "host": {
                        "type": "string",
                        "description": "Optional bridge IP/hostname; auto-discovers if omitted",
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional friendly name for the new bridge entry",
                    },
                })),
                result: Some(serde_json::json!({
                    "bridge_id": { "type": "string" },
                    "host": { "type": "string" },
                    "name": { "type": "string" },
                })),
                stream: true,
                cancelable: true,
                concurrency: Concurrency::Single,
                item_key: Some("bridge_id".into()),
                item_operations: Some(vec![plugin_sdk_rs::types::ItemOp::Add]),
                requires_role: RequiresRole::Admin,
                timeout_ms: Some(90_000),
                danger: false,
            },
            Action {
                id: "unpair_bridge".into(),
                label: "Remove bridge".into(),
                description: Some(
                    "Forget a paired Hue bridge: unregister all of its devices \
                     from homeCore, clear its stored app key, and drop its \
                     runtime connection. Works even if the bridge is offline. \
                     The bridge can be re-paired later by pressing its link \
                     button. Pass the `bridge_id` of the bridge to remove — the \
                     config editor's per-bridge Remove action drives this."
                        .into(),
                ),
                params: Some(serde_json::json!({
                    "bridge_id": {
                        "type": "string",
                        "description": "bridge_id of the bridge to remove",
                    },
                })),
                result: Some(serde_json::json!({
                    "bridge_id": { "type": "string" },
                    "devices_removed": { "type": "integer" },
                    "was_running": { "type": "boolean" },
                })),
                stream: true,
                cancelable: false,
                concurrency: Concurrency::Single,
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::Admin,
                timeout_ms: Some(60_000),
                danger: true,
            },
        ],
        api_scopes: Vec::new(),
    }
}

/// Streaming `refresh_devices` (and `cleanup_stale_devices`). Sends a
/// `RefreshRequest` carrying a progress sink to the bridge runtime,
/// then forwards each bridge-start / bridge-done event to the
/// operator as a stream item so the action visibly does something
/// instead of going silent for the duration of the walk.
async fn refresh_devices_streaming(
    ctx: plugin_sdk_rs::StreamContext,
    refresh_tx: mpsc::Sender<RefreshRequest>,
) -> anyhow::Result<()> {
    use serde_json::json;

    let (progress_tx, mut progress_rx) = mpsc::channel::<RefreshEvent>(64);
    if refresh_tx
        .send(RefreshRequest {
            progress: Some(progress_tx),
            // Both manifest actions that reach here are things a person
            // pressed, so both say everything again rather than only what
            // this process has not seen before.
            force_republish: true,
        })
        .await
        .is_err()
    {
        return ctx
            .error("bridge runtime unavailable — plugin may be shutting down")
            .await;
    }

    ctx.progress(
        Some(5),
        Some("starting"),
        Some("Walking configured Hue bridges"),
    )
    .await?;

    let mut total_bridges: Option<usize> = None;
    let mut completed = 0usize;

    while let Some(ev) = progress_rx.recv().await {
        match ev {
            RefreshEvent::AllStart {
                total_bridges: total,
            } => {
                total_bridges = Some(total);
                let _ = ctx
                    .progress(
                        Some(10),
                        Some("walking"),
                        Some(&format!("Refreshing {total} bridge(s)")),
                    )
                    .await;
            }
            RefreshEvent::BridgeStart { bridge_id, name } => {
                let _ = ctx
                    .item_add(json!({
                        "bridge_id": bridge_id,
                        "name": name,
                        "status": "refreshing",
                    }))
                    .await;
            }
            RefreshEvent::BridgeDone {
                bridge_id,
                name,
                elapsed_ms,
                ok,
                error,
            } => {
                completed += 1;
                let percent = total_bridges
                    .filter(|t| *t > 0)
                    .map(|t| (completed * 100 / t).min(95) as u8);
                let _ = ctx
                    .item_update(json!({
                        "bridge_id": bridge_id,
                        "name": name,
                        "status": if ok { "ok" } else { "error" },
                        "elapsed_ms": elapsed_ms,
                        "error": error,
                    }))
                    .await;
                if let Some(p) = percent {
                    let _ = ctx
                        .progress(
                            Some(p),
                            Some(if ok { "bridge_ok" } else { "bridge_error" }),
                            Some(&format!(
                                "{} / {} bridges done",
                                completed,
                                total_bridges.unwrap_or(0)
                            )),
                        )
                        .await;
                }
            }
            RefreshEvent::AllDone {
                bridges,
                ok,
                failed,
            } => {
                ctx.progress(Some(100), Some("done"), Some("Refresh complete"))
                    .await?;
                return ctx
                    .complete(json!({
                        "bridges": bridges,
                        "ok":      ok,
                        "failed":  failed,
                    }))
                    .await;
            }
        }
    }

    // Channel closed without an AllDone — bridge runtime exited mid-flight.
    ctx.error("bridge runtime closed before refresh completed")
        .await
}

/// Path for the cross-restart device-id snapshot, sibling to the
/// plugin's config.toml. The file is owned by the SDK's device
/// tracker — see `PluginClient::with_device_persistence`. Falls
/// back to the current directory if the config path has no parent.
fn published_ids_path(config_path: &str) -> std::path::PathBuf {
    std::path::Path::new(config_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(".published-device-ids.json")
}

#[cfg(test)]
mod answer_tests {
    use super::*;

    /// An action runs on one of the runtime's threads, as the SDK runs it,
    /// and waits for room in a queue that a task on the same runtime empties
    /// (the MQTT client's, when it saves a bridge's address). The answer has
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
                Some(serde_json::json!({ "status": "ok" }))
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
