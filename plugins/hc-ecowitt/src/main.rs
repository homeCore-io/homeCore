mod battery;
mod config;
mod form_parser;
mod gateway_device;
mod id_map;
mod parser;
mod poller;
mod registry;
mod retire;
mod schema;
mod server;
mod udp_discovery;
mod units;

use anyhow::Result;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{PluginClient, PluginConfig};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use config::Config;
use registry::DeviceRegistry;
use server::SharedState;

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
            error!(error = %e, path = %config_path, "Could not load the settings file {config_path}: {e}. The plugin stops; fix the file and start it again");
            std::process::exit(1);
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        info!(
            attempt,
            max = MAX_ATTEMPTS,
            broker = %cfg.homecore.broker_host,
            "Starting hc-ecowitt (attempt {attempt} of {MAX_ATTEMPTS}): connecting to the homeCore broker at {}:{}",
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
                    error!(error = %e, attempt, "Start-up attempt {attempt} of {MAX_ATTEMPTS} failed: {e}. Trying again in {RETRY_DELAY_SECS} s");
                    tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECS)).await;
                } else {
                    error!(error = %e, "Start-up failed {MAX_ATTEMPTS} times, the last with: {e}. The plugin stops; check the broker address and password in the settings file, then start it again");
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
    plugin_sdk_rs::logging::init_logging(
        config_path,
        "hc-ecowitt",
        "hc_ecowitt=info",
        &bootstrap.logging,
    )
}

async fn try_start(
    cfg: &Config,
    config_path: &str,
    log_level_handle: plugin_sdk_rs::logging::LogLevelHandle,
    mqtt_log_handle: plugin_sdk_rs::mqtt_log_layer::MqttLogHandle,
) -> Result<()> {
    // --- Plugin SDK connection ---
    let sdk_config = PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    };

    let client = PluginClient::connect(sdk_config)
        .await?
        // SDK persistence so the tracked-device set survives restarts. Not
        // reconciled against what reports: a sensor with a flat battery is
        // silent too. retire.rs asks the gateway what is paired instead.
        .with_device_persistence(published_ids_path(config_path));
    mqtt_log_handle.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.log_forward_level,
    );
    // Conditions the operator needs to see on the plugin page, not only in
    // the log. Taken before run() consumes the client.
    let notices = client.notices();
    let publisher = client.device_publisher();
    // Cloneable handle for the gateway-device poller — needs to publish
    // alongside the sensor registry from a separate task.
    let gateway_publisher = publisher.clone();
    // And for retiring devices whose sensors are no longer paired.
    let retire_publisher = publisher.clone();

    // Cached gateway IP for the management custom_handler.
    //
    // Resolution priority on read: configured > on-disk cache. So
    // an explicit [ecowitt].gateway_ip always wins.
    //
    // The on-disk cache `.cached-gateway-ip` next to config.toml
    // makes the previously-discovered IP survive a plugin restart —
    // without it, every restart needed a fresh `Discover gateways`
    // click to re-prime an in-memory cache. The cache is updated
    // whenever any resolution path succeeds.
    let cache_path = cached_gateway_ip_path(config_path, &cfg.homecore.plugin_id);
    let initial_cache = cfg
        .ecowitt
        .gateway_ip
        .clone()
        .or_else(|| {
            std::fs::read_to_string(&cache_path)
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty());
    let gateway_ip: std::sync::Arc<std::sync::Mutex<Option<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(initial_cache));
    // Set by `republish_devices`, read once by the registry on the gateway's
    // next report. A flag rather than a direct call because the management
    // handler is built before the shared state it would otherwise reach into.
    let force_republish = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let force_for_mgmt = Arc::clone(&force_republish);
    let gateway_for_mgmt = std::sync::Arc::clone(&gateway_ip);
    let cache_path_for_handler = cache_path.clone();
    // Static manual_hosts list, captured once at startup. The
    // dispatcher probes these via HTTP /get_device_info to reach
    // consoles on VLANs UDP broadcast can't traverse.
    let manual_hosts = cfg.ecowitt.manual_hosts.clone();
    // Gateway web-UI password, captured once. Used for the /set_*
    // cgi-bin endpoints on firmware revisions that gate writes
    // behind the local web-UI login (e.g., GW1100 with a password).
    let gateway_password = cfg.ecowitt.gateway_password.clone();
    // The console as a device: its MAC says which console is this plugin's.
    let gateway_state = gateway_device::new_state();
    // The address the gateway last answered at, with its own MAC. What the
    // hourly retirement asks for the paired sensors — never a console that
    // merely answers at a cached address.
    let verified_gateway: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));

    // Enable management protocol + capability manifest.
    let mgmt = client
        .enable_management(
            60,
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            Some(log_level_handle),
        )
        .await?
        .with_capabilities(capabilities_manifest(cfg.ecowitt.listen_port))
        .with_async_handler(action_handler(ActionContext {
            force_republish: force_for_mgmt,
            gateway: gateway_for_mgmt,
            manual_hosts,
            cache_path: cache_path_for_handler,
            gateway_password,
            configured: cfg.ecowitt.gateway_ip.clone(),
            device_state: Arc::clone(&gateway_state),
            sensor_list: SensorListCache::default(),
        }));

    // Streaming action: set_custom_server. Auto-detect + POST +
    // possible GET fallback can stack up past the 5s management
    // RPC timeout, so it lives here instead of inside the sync
    // dispatcher above.
    let stream_handle = StreamHandle {
        gateway_cache: std::sync::Arc::clone(&gateway_ip),
        manual_hosts: cfg.ecowitt.manual_hosts.clone(),
        listen_port: cfg.ecowitt.listen_port,
        cache_path: cache_path.clone(),
        gateway_password: cfg.ecowitt.gateway_password.clone(),
    };
    let mgmt = mgmt.with_streaming_action(plugin_sdk_rs::StreamingAction::new(
        "set_custom_server",
        move |ctx, params| {
            let h = stream_handle.clone();
            async move { set_custom_server_streaming(ctx, params, h).await }
        },
    ));

    // Publish the operator-config JSON Schema so the hc-web editor renders a
    // typed form (rides on the capability manifest).
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };

    // …and the plugin-authored descriptor the editor renders instead of
    // guessing a form from the schema. Rides the same manifest.
    let mgmt = mgmt.with_config_descriptor(config::config_descriptor());

    // Its own screens: the built `ui/` folder it carries, served from here.
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };

    // Publish active status.
    if let Err(e) = client.publish_plugin_status("active").await {
        error!(error = %e, "Could not tell homeCore the plugin is active: {e}. Start-up carries on");
    }

    // Start SDK event loop. Weather sensors are read-only: a command for one
    // is answered at once with a refusal, never left unanswered.
    let cmd_publisher = publisher.clone();
    let on_command = move |device_id: String, payload: serde_json::Value| {
        let p = cmd_publisher.clone();
        tokio::spawn(async move { registry::refuse_command(&p, &device_id, &payload).await });
    };
    tokio::spawn(async move {
        if let Err(e) = client.run_managed(on_command, mgmt).await {
            error!(error = %e, "The connection loop to homeCore stopped: {e}. It reconnects to the broker by itself, so this is a bug; please report it. Commands and settings requests from homeCore are no longer handled; restart the plugin");
        }
    });

    tokio::time::sleep(Duration::from_millis(100)).await;

    // --- Create shared state with dynamic device registry ---
    let mut registry = DeviceRegistry::new(publisher, cfg.homecore.plugin_id.clone(), config_path);
    registry.with_force_republish(Arc::clone(&force_republish));

    // Parse allowed_source_ips into a typed set. Bad entries are
    // logged and dropped — a typo shouldn't take the plugin down, but
    // it should be visible. An empty set after parsing means "accept
    // any" (same as the pre-allowlist default).
    let mut allowed_source_ips: std::collections::HashSet<std::net::IpAddr> =
        std::collections::HashSet::new();
    for raw in &cfg.ecowitt.allowed_source_ips {
        match raw.parse::<std::net::IpAddr>() {
            Ok(addr) => {
                allowed_source_ips.insert(addr);
            }
            Err(e) => {
                warn!(value = %raw, error = %e, "Ignoring \"{raw}\" in [ecowitt].allowed_source_ips: it is not an IP address ({e}). Uploads from it are not allowed; correct the entry in Settings");
            }
        }
    }

    let shared = Arc::new(SharedState {
        registry: Mutex::new(registry),
        allowed_source_ips,
        last_report: Mutex::new(None),
    });

    info!(
        bind_addr = %cfg.ecowitt.bind_addr,
        listen_port = cfg.ecowitt.listen_port,
        allowed_source_ips = cfg.ecowitt.allowed_source_ips.len(),
        gateway_ip = ?cfg.ecowitt.gateway_ip,
        poll_interval = cfg.ecowitt.poll_interval_secs,
        "Ecowitt plugin started: receiving gateway uploads on {}:{}, {}",
        cfg.ecowitt.bind_addr,
        cfg.ecowitt.listen_port,
        match &cfg.ecowitt.gateway_ip {
            Some(ip) => format!("polling the gateway at {ip} every {} s", cfg.ecowitt.poll_interval_secs),
            None => "not polling (no gateway_ip set)".to_string(),
        }
    );

    // Loopback + no poller is a configuration that cannot receive data from a
    // gateway anywhere else on the network — which is where gateways are. Say so
    // at startup rather than letting it look healthy while the sensors go stale.
    let bind_is_loopback = cfg
        .ecowitt
        .bind_addr
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(true);
    if bind_is_loopback && cfg.ecowitt.gateway_ip.is_none() {
        warn!(
            bind_addr = %cfg.ecowitt.bind_addr,
            "Receiver is bound to loopback and no polling gateway_ip is set, so this plugin can \
             only accept POSTs originating on this host. An Ecowitt gateway is a separate device \
             on the network and its uploads will be dropped with no error at either end. Set \
             [ecowitt].bind_addr = \"0.0.0.0\" (and list the gateway in allowed_source_ips), or \
             set gateway_ip to poll it instead."
        );
        // The log line above is the same diagnosis, but it scrolls past at
        // startup and the operator is looking at the plugin page — where,
        // without this, the plugin reads "active" while receiving nothing.
        // Config-derived, so it cannot resolve without a restart; raised once.
        notices.raise(
            PluginNotice::warning(
                "receiver_unreachable",
                format!(
                    "The receiver is bound to {}, so it only accepts uploads originating on \
                     this host. An Ecowitt gateway is a separate device on the network, and \
                     its uploads are dropped with no error at either end.",
                    cfg.ecowitt.bind_addr
                ),
            )
            .with_remedy(
                "Set [ecowitt].gateway_ip to the gateway's address and it will be polled \
                 over outbound HTTP, the option that also works when homeCore runs in a \
                 container on a bridge network. To receive uploads instead, set \
                 [ecowitt].bind_addr = \"0.0.0.0\", list the gateway in \
                 [ecowitt].allowed_source_ips, and make sure the listen port is reachable \
                 from the gateway (containers must publish it).",
            ),
        );
    }

    // Watchdog: the listener being up says nothing about data actually arriving.
    // A successful poll counts as a report too, so a setup that only polls
    // is not told its uploads never arrived.
    tokio::spawn(server::watch_for_silence(
        Arc::clone(&shared),
        server::SilenceWatch {
            bind_addr: cfg.ecowitt.bind_addr.clone(),
            port: cfg.ecowitt.listen_port,
            poll: cfg
                .ecowitt
                .gateway_ip
                .clone()
                .map(|ip| (ip, cfg.ecowitt.poll_interval_secs)),
        },
        notices.clone(),
    ));

    // --- Start optional poller ---
    if let Some(ref gateway_ip) = cfg.ecowitt.gateway_ip {
        let ip = gateway_ip.clone();
        let interval = cfg.ecowitt.poll_interval_secs;
        let state = Arc::clone(&shared);
        tokio::spawn(async move {
            poller::run_poller(ip, interval, state).await;
        });
        info!(gateway_ip = %gateway_ip, interval_secs = interval, "Polling the gateway at {gateway_ip} for readings every {interval} s, because [ecowitt].gateway_ip is set");
    }

    // --- Start gateway-as-device poller ---
    //
    // Publishes the console's settings/info as attributes of a single
    // virtual device per plugin instance. Uses the same gateway-IP
    // resolution chain as the manifest actions (cached → configured
    // → manual_hosts → UDP), so it works whether or not gateway_ip
    // is statically configured.
    //
    // Cadence: every 300s. Settings change rarely; this is a polish
    // surface, not a real-time data path. Trigger an immediate
    // refresh by restarting the plugin or calling `set_custom_server`
    // (which writes through `set_custom_server_streaming` — a future
    // patch can have it nudge the poller).
    {
        let publisher = gateway_publisher;
        let plugin_id = cfg.homecore.plugin_id.clone();
        let manual_hosts = cfg.ecowitt.manual_hosts.clone();
        let configured_ip = cfg.ecowitt.gateway_ip.clone();
        let cache_path = cache_path.clone();
        let gateway_cache = std::sync::Arc::clone(&gateway_ip);
        let password = cfg.ecowitt.gateway_password.clone();
        let device_state = Arc::clone(&gateway_state);
        let verified = Arc::clone(&verified_gateway);
        let notices = notices.clone();
        tokio::spawn(async move {
            // Brief grace period so the SDK loop is ready to accept
            // publish() calls before the first refresh fires.
            tokio::time::sleep(Duration::from_secs(3)).await;
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            // When the lost gateway was last looked for by broadcast.
            let mut last_search: Option<std::time::Instant> = None;
            loop {
                interval.tick().await;
                let ip = match resolve_gateway_for_poller(
                    &gateway_cache,
                    configured_ip.as_deref(),
                    &manual_hosts,
                    &cache_path,
                )
                .await
                {
                    Some(ip) => ip,
                    None => {
                        debug!("gateway-device poller: no gateway resolved yet");
                        continue;
                    }
                };
                let e = match gateway_device::refresh(
                    &publisher,
                    &plugin_id,
                    &ip,
                    &password,
                    &device_state,
                )
                .await
                {
                    Ok(()) => {
                        if let Ok(mut v) = verified.lock() {
                            *v = Some(ip);
                        }
                        notices.clear("gateway_moved");
                        continue;
                    }
                    Err(e) => e,
                };
                warn!(ip = %ip, error = %e, "Could not read the gateway's settings and details at {ip}: {e}. The gateway device is marked offline and read again in 5 minutes");
                if let Ok(mut v) = verified.lock() {
                    *v = None;
                }
                gateway_device::mark_offline(&publisher, &device_state).await;
                let other = e.downcast_ref::<gateway_device::OtherGateway>().is_some();
                if other {
                    notices.raise(
                        PluginNotice::warning("gateway_moved", e.to_string()).with_remedy(
                            if configured_ip.is_some() {
                                "Set [ecowitt].gateway_ip to this gateway's address (give it \
                                 a static DHCP lease), or clear it so the plugin finds the \
                                 gateway itself."
                            } else {
                                "The plugin looks for its gateway by MAC. Give it a static \
                                 DHCP lease, or set [ecowitt].gateway_ip."
                            },
                        ),
                    );
                }
                // A cached address is looked for again, by the gateway's
                // MAC: at once when another console answers there, else at
                // most hourly. A configured one is the operator's to change.
                if configured_ip.is_some() {
                    continue;
                }
                let Some(mac) = gateway_device::known_mac(&device_state).await else {
                    continue;
                };
                let due =
                    other || last_search.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600));
                if !due {
                    continue;
                }
                last_search = Some(std::time::Instant::now());
                match find_gateway_by_mac(&mac, &manual_hosts).await {
                    Some(found) if found != ip => {
                        info!(mac = %mac, from = %ip, to = %found, "The gateway {mac} moved from {ip} to {found} (found by its MAC); reading it at the new address now");
                        update_cache(&gateway_cache, &cache_path, &found);
                        interval.reset_immediately();
                    }
                    Some(_) => {}
                    None => {
                        warn!(mac = %mac, ip = %ip, "The gateway {mac} did not answer as itself at {ip} and was not found elsewhere on the network by its MAC. It is looked for again within the hour; check it is powered and on the network")
                    }
                }
            }
        });
        info!("Reading the gateway's own settings and details every 300 s, to show the gateway as a device in homeCore");
    }

    // --- Retire devices whose sensors are no longer paired (retire.rs) ---
    //
    // Hourly, the first a quarter of an hour in so the gateway has reported
    // what it hears. Through the same gateway resolution as the poller above.
    {
        let publisher = retire_publisher;
        let shared = Arc::clone(&shared);
        let verified = Arc::clone(&verified_gateway);
        let since_path = unpaired_since_path(config_path, &cfg.homecore.plugin_id);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(15 * 60)).await;
            let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
            loop {
                interval.tick().await;
                // Only the gateway as last confirmed by its MAC: another
                // console's sensor list would retire this one's sensors.
                let Some(ip) = verified.lock().ok().and_then(|v| v.clone()) else {
                    warn!("Skipping this hour's check for unpaired sensors: the gateway did not answer its last settings read, so its sensor list can't be trusted. Checked again in an hour");
                    continue;
                };
                retire_unpaired(&publisher, &shared, &ip, &since_path).await;
            }
        });
    }

    // --- Run HTTP POST receiver (blocks forever) ---
    // It returns only when the receiver can't run. Exiting would have the
    // plugin restarted over and over on a port another copy holds; polling
    // the gateway goes on without the receiver, so say so and keep running.
    let port = cfg.ecowitt.listen_port;
    let e = server::serve(&cfg.ecowitt.bind_addr, port, shared).await;
    let in_use = e.kind() == std::io::ErrorKind::AddrInUse;
    notices.raise(
        PluginNotice::warning(
            "receiver_port",
            if in_use {
                format!(
                    "Port {port} is already in use, so the receiver isn't running and \
                     uploads from the gateway are not received."
                )
            } else {
                format!("The receiver on port {port} stopped: {e}")
            },
        )
        .with_remedy(if in_use {
            "Another program, or another copy of this plugin, has the port. Choose another \
             [ecowitt].listen_port in Settings and point the gateway's custom upload at it, \
             or set gateway_ip to poll the gateway instead."
        } else {
            "Restart the plugin. Set gateway_ip to poll the gateway meanwhile."
        }),
    );
    std::future::pending::<()>().await;
    Ok(())
}

/// Capability manifest. All actions are sync — UDP discovery, cgi-bin
/// probes, and config writes all return within a few seconds.
///
/// Every action that needs a gateway IP accepts an optional `host`
/// param to override the cached / configured one. Without `host`, the
/// dispatcher uses the cached gateway from a previous discovery, the
/// configured `gateway_ip`, or runs UDP discovery and picks the first
/// responder — in that order.
///
/// `listen_port` is the homeCore-side port (`[ecowitt].listen_port`)
/// the consoles POST to; baked into the `set_custom_server` action's
/// `port` default so the form opens pre-populated.
fn capabilities_manifest(listen_port: u16) -> plugin_sdk_rs::types::Capabilities {
    use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
    use serde_json::json;

    let host_param = json!({
        "host": {
            "type": "string",
            "description": "Optional gateway IP/hostname; falls back to cached → configured → discovered",
        }
    });

    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(),
        actions: vec![
            Action {
                id: "discover_gateways".into(),
                label: "Discover gateways".into(),
                description: Some(
                    "Send a UDP CMD_BROADCAST query on port 45000 and \
                     listen ~3 seconds for replies. Returns the list \
                     of consoles on the LAN with MAC, IP, model, and \
                     firmware. Updates the in-memory gateway cache so \
                     subsequent actions can target the discovered IP \
                     without re-discovering."
                        .into(),
                ),
                params: None,
                result: Some(json!({
                    "discovered": { "type": "array" },
                    "count": { "type": "integer" },
                    "selected": { "type": "string" },
                })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // 3s UDP broadcast, then an HTTP probe per manual_host
                // (8s client timeout each, now concurrent).
                timeout_ms: Some(30_000),
                danger: false,
            },
            Action {
                id: "republish_devices".into(),
                label: "Republish devices".into(),
                description: Some(
                    "Describe every sensor to homeCore again on the next \
                     report from the gateway. Use when a device has lost its \
                     readings or controls: schemas are published only when a \
                     sensor's reported set changes, so one dropped by homeCore \
                     would otherwise stay missing."
                        .into(),
                ),
                params: None,
                result: Some(json!({ "note": { "type": "string" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // Sets a flag and returns; it makes no request to the
                // gateway. The window is core's, not this action's.
                timeout_ms: Some(10_000),
                danger: false,
            },
            Action {
                id: "sensors".into(),
                label: "Paired sensors".into(),
                description: Some(
                    "The gateway's list of paired sensors, with each one's \
                     signal and battery, as the plugin last read it. Kept \
                     for a minute, so asking again does not reach the \
                     gateway each time; with no gateway address known it \
                     answers at once with an empty list and looks for none."
                        .into(),
                ),
                params: None,
                result: Some(json!({
                    "gateway": { "type": "boolean" },
                    "sensors": { "type": "object" },
                    "age_secs": { "type": "integer" },
                })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                // A read: anyone who can see the devices may ask.
                requires_role: RequiresRole::ReadOnly,
                // Answered from memory within a minute of the last read;
                // otherwise two pages at once, at an 8s client timeout each.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "refresh_sensors".into(),
                label: "Refresh sensor inventory".into(),
                description: Some(
                    "Query `/get_sensors_info?page=1` and `?page=2` on \
                     the gateway. Returns the live sensor list with \
                     signal levels and battery values."
                        .into(),
                ),
                params: Some(host_param.clone()),
                result: Some(json!({ "sensors": { "type": "object" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // Two pages, now fetched concurrently, at an 8s client
                // timeout each.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "get_gateway_info".into(),
                label: "Gateway info".into(),
                description: Some(
                    "Pull `/get_device_info` from the gateway: model, \
                     firmware, MAC, network. Diagnostic snapshot."
                        .into(),
                ),
                params: Some(host_param.clone()),
                result: Some(json!({ "info": { "type": "object" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // One 8s call — but resolve_gateway_ip may first fall back
                // to manual-host probes and UDP discovery to find the console.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "get_network".into(),
                label: "Network info".into(),
                description: Some(
                    "Pull `/get_network_info` from the gateway: Wi-Fi \
                     SSID / RSSI / IP / netmask / gateway / DNS."
                        .into(),
                ),
                params: Some(host_param.clone()),
                result: Some(json!({ "network": { "type": "object" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // As get_gateway_info: an 8s call behind gateway resolution.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "get_units".into(),
                label: "Units / display config".into(),
                description: Some(
                    "Pull `/get_units_info` from the gateway: current \
                     unit selections (temp °C/°F, wind m/s vs mph, \
                     pressure hPa vs inHg, rainfall mm vs in)."
                        .into(),
                ),
                params: Some(host_param.clone()),
                result: Some(json!({ "units": { "type": "object" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // As get_gateway_info: an 8s call behind gateway resolution.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "get_calibration".into(),
                label: "Calibration offsets".into(),
                description: Some(
                    "Pull `/get_calibration` from the gateway: every \
                     sensor's calibration offset (per-channel temperature, \
                     humidity, pressure, rain gain, etc.)."
                        .into(),
                ),
                params: Some(host_param.clone()),
                result: Some(json!({ "calibration": { "type": "object" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // As get_gateway_info: an 8s call behind gateway resolution.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "refresh_iot_devices".into(),
                label: "IoT device list".into(),
                description: Some(
                    "Pull `/get_iotdevice_list` from the gateway: \
                     connected Ecowitt IoT outlets / valves / etc."
                        .into(),
                ),
                params: Some(host_param.clone()),
                result: Some(json!({ "iot_devices": { "type": "object" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // As get_gateway_info: an 8s call behind gateway resolution.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "get_custom_server".into(),
                label: "Custom-server upload settings".into(),
                description: Some(
                    "Pull the gateway's current custom-server upload \
                     settings: server, port, path, interval, protocol \
                     type. Useful as a 'before' snapshot ahead of a \
                     `set_custom_server`."
                        .into(),
                ),
                params: Some(host_param.clone()),
                result: Some(json!({ "custom_server": { "type": "object" } })),
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::User,
                // Dialect auto-detect can make more than one 8s request.
                timeout_ms: Some(20_000),
                danger: false,
            },
            Action {
                id: "set_custom_server".into(),
                label: "Set custom-server upload".into(),
                description: Some(
                    "Point the gateway's data uploads at this hc-ecowitt \
                     plugin's HTTP receiver. Both `server` and `port` \
                     auto-default to the right values for a typical setup: \
                     `port` is pre-filled with the plugin's configured \
                     `[ecowitt].listen_port`, and `server` is auto-detected \
                     at submit time by opening a TCP connection to the \
                     gateway and reading the plugin's local socket IP (the \
                     IP the gateway can reach the plugin at, regardless of \
                     how many NICs the plugin's host has). Override either \
                     by filling in the field. Different firmware revisions \
                     accept different parameter names, so the request goes \
                     out with both modern and legacy aliases populated. \
                     Verify with `get_custom_server` afterwards."
                        .into(),
                ),
                params: Some(json!({
                    "host": {
                        "type": "string",
                        "description": "Optional gateway IP; falls back to cached → configured → discovered",
                    },
                    "server": {
                        "type": "string",
                        "description": "Destination server IP. Leave blank to auto-detect the plugin's IP from the gateway's perspective (recommended).",
                    },
                    "port": {
                        "type": "integer",
                        "default": listen_port as i64,
                        "minimum": 1,
                        "maximum": 65535,
                        "description": "Destination port. Defaults to this plugin's configured listen_port.",
                    },
                    "path": {
                        "type": "string",
                        "default": "/data/report/",
                        "description": "URL path the gateway POSTs to",
                    },
                    "interval_secs": {
                        "type": "integer",
                        "default": 60,
                        "minimum": 16,
                        "maximum": 3600,
                        "description": "Upload interval (Ecowitt firmware enforces a 16s minimum)",
                    },
                    "protocol": {
                        "type": "string",
                        "enum": ["ecowitt", "wunderground"],
                        "default": "ecowitt",
                        "description": "Upload protocol type",
                    },
                    "enable": {
                        "type": "boolean",
                        "default": true,
                        "description": "Enable the custom-server upload after setting",
                    },
                    "username": {
                        "type": "string",
                        "description": "Optional Wunderground station ID (`wunderground` protocol only)",
                    },
                    "password": {
                        "type": "string",
                        "description": "Optional Wunderground station password (`wunderground` protocol only)",
                    },
                })),
                result: Some(json!({
                    "endpoint": { "type": "string" },
                    "raw_response": { "type": "string" },
                    "server_used": { "type": "string" },
                    "port_used": { "type": "integer" },
                })),
                stream: true,
                cancelable: false,
                concurrency: Concurrency::Single,
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::Admin,
                timeout_ms: Some(60_000),
                danger: false,
            },
            Action {
                id: "reboot_gateway".into(),
                label: "Reboot gateway".into(),
                description: Some(
                    "Reboot the gateway via its web UI's reboot endpoint. \
                     Probes `/reboot.html`, `/reboot.cgi`, and \
                     `/cgi-bin/reboot` in order; first 200 wins. \
                     Interrupts uploads for ~30 seconds."
                        .into(),
                ),
                params: Some(host_param),
                result: None,
                stream: false,
                cancelable: false,
                concurrency: Concurrency::default(),
                item_key: None,
                item_operations: None,
                requires_role: RequiresRole::Admin,
                // Three candidate URLs tried in order, first 200 wins —
                // deliberately serial, so up to 3x the 8s client timeout.
                timeout_ms: Some(30_000),
                danger: true,
            },
        ],
        api_scopes: Vec::new(),
    }
}

/// What the plugin's own actions need, captured once at startup.
#[derive(Clone)]
struct ActionContext {
    /// Set by `republish_devices`, read once by the registry.
    force_republish: Arc<std::sync::atomic::AtomicBool>,
    gateway: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    manual_hosts: Vec<String>,
    cache_path: std::path::PathBuf,
    gateway_password: String,
    /// `[ecowitt].gateway_ip`: when set, the gateway, whatever discovery finds.
    configured: Option<String>,
    /// The gateway device, whose MAC says which console is this plugin's.
    device_state: gateway_device::GatewayDeviceState,
    /// The gateway's sensor list as last read, for the `sensors` query.
    sensor_list: SensorListCache,
}

/// How long a read of the gateway's sensor list answers the `sensors` query
/// before the gateway is asked again.
const SENSOR_LIST_FRESH: Duration = Duration::from_secs(60);

/// One read of the gateway's sensor list: when, from which address, and the
/// pages as `refresh_sensors` returns them (`page_1`, `page_2`; a page that
/// failed is `{ "error": … }`).
struct SensorList {
    at: std::time::Instant,
    host: String,
    pages: serde_json::Value,
}

/// The last read, shared by the `sensors` query and `refresh_sensors`. Held
/// across a read, so two screens opening together ask the gateway once.
type SensorListCache = Arc<Mutex<Option<SensorList>>>;

/// Both pages of the gateway's sensor list, by `page_<n>`. A page that could
/// not be read holds its error instead of a list.
async fn read_sensor_pages(ip: &str) -> serde_json::Value {
    // Both pages at once: sequentially this was two 8s requests, and
    // a slow console spent the whole action budget on page 1.
    let pages = futures_util::future::join_all((1..=2).map(|page| {
        let url = format!("http://{ip}/get_sensors_info?page={page}");
        async move { (page, http_get_json(&url).await) }
    }))
    .await;

    let mut combined = serde_json::Map::new();
    for (page, res) in pages {
        match res {
            Ok(v) => {
                combined.insert(format!("page_{page}"), v);
            }
            Err(e) => {
                combined.insert(
                    format!("page_{page}"),
                    serde_json::json!({ "error": e.to_string() }),
                );
            }
        }
    }
    serde_json::Value::Object(combined)
}

/// The `sensors` query: the gateway's paired sensors, for a screen to show
/// signal and model beside each device. A screen asks this whenever it
/// opens, so it must be cheap and must change nothing:
///
/// - only the address already known (found earlier, or configured) is asked.
///   With none, the answer is an empty list and `gateway: false`; it never
///   probes hosts or broadcasts to find one, which is `discover_gateways`'
///   job and a person's decision;
/// - a read is kept for [`SENSOR_LIST_FRESH`], failures included, so opening
///   a screen again does not reach the gateway again (nor wait out a dead
///   one's timeout each time). `refresh_sensors` is how a person asks afresh,
///   and what it reads replaces what is kept here.
async fn sensors_query(ctx: &ActionContext) -> serde_json::Value {
    use serde_json::json;
    let known = ctx
        .gateway
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .or_else(|| ctx.configured.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(ip) = known else {
        return json!({ "status": "ok", "gateway": false, "sensors": {} });
    };

    let mut kept = ctx.sensor_list.lock().await;
    if let Some(list) = kept
        .as_ref()
        .filter(|l| l.host == ip && l.at.elapsed() < SENSOR_LIST_FRESH)
    {
        return json!({
            "status": "ok",
            "gateway": true,
            "host": list.host,
            "sensors": list.pages,
            "age_secs": list.at.elapsed().as_secs(),
        });
    }
    let pages = read_sensor_pages(&ip).await;
    if let Some(e) = pages
        .as_object()
        .and_then(|m| m.values().find_map(|p| p.get("error")))
    {
        debug!(ip, error = %e, "Could not read all of the sensor list from the gateway at {ip} for a screen: {e}. The screen shows signal and model as not known; asked again in a minute at the earliest");
    }
    *kept = Some(SensorList {
        at: std::time::Instant::now(),
        host: ip.clone(),
        pages: pages.clone(),
    });
    json!({
        "status": "ok",
        "gateway": true,
        "host": ip,
        "sensors": pages,
        "age_secs": 0,
    })
}

/// Which discovered console is this plugin's gateway: the configured
/// address always; else the one with the gateway's known MAC; else the
/// cached one, while it answered or while the gateway is known (another
/// console is not it); else the first found. Discovery used to take the
/// first console that answered, replacing the gateway every task here
/// polls — and the one whose sensor list retires devices.
fn pick_gateway(
    found: &[serde_json::Value],
    configured: Option<&str>,
    known_mac: Option<&str>,
    cached: Option<&str>,
) -> Option<String> {
    if let Some(c) = configured {
        return Some(c.to_string());
    }
    let ip_of = |v: &serde_json::Value| {
        v.get("ip")
            .or_else(|| v.get("host"))
            .and_then(|s| s.as_str())
            .map(str::to_string)
    };
    let mac_of = |v: &serde_json::Value| {
        v.get("mac")
            .or_else(|| v.pointer("/info/sta_mac"))
            .or_else(|| v.pointer("/info/mac"))
            .and_then(|s| s.as_str())
            .map(str::to_string)
    };
    if let Some(known) = known_mac {
        if let Some(ip) = found
            .iter()
            .find(|v| mac_of(v).is_some_and(|m| gateway_device::same_mac(&m, known)))
            .and_then(ip_of)
        {
            return Some(ip);
        }
    }
    if let Some(c) = cached {
        if known_mac.is_some() || found.iter().any(|v| ip_of(v).as_deref() == Some(c)) {
            return Some(c.to_string());
        }
    }
    found.first().and_then(ip_of).or(cached.map(str::to_string))
}

/// The management handler for the plugin's own actions.
fn action_handler(
    ctx: ActionContext,
) -> impl Fn(&serde_json::Value) -> Option<plugin_sdk_rs::AsyncActionFuture> + Send + Sync + 'static
{
    move |cmd| {
        let action = cmd["action"].as_str()?.to_string();
        if action == "republish_devices" {
            ctx.force_republish
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Some(Box::pin(async {
                serde_json::json!({
                    "status": "ok",
                    "note": "Every device is described again on the gateway's next report.",
                })
            }));
        }
        // Answered on the SDK's task for this request, waiting on the
        // runtime: it used to block a runtime thread (a thread and a runtime
        // of its own, joined) for as long as the gateway took.
        let cmd = cmd.clone();
        let ctx = ctx.clone();
        Some(Box::pin(async move {
            run_action(&action, &cmd, &ctx).await.unwrap_or_else(|| {
                serde_json::json!({
                    "status": "error",
                    "error": format!("action '{action}' failed or is unknown"),
                })
            })
        }))
    }
}

/// Manifest action dispatcher. Reads the optional `host` param off
/// `cmd`, falls back to the cached gateway IP, then to manual_hosts
/// HTTP probes, then UDP discovery. Returns `None` for unknown
/// actions so the SDK falls through.
async fn run_action(
    action: &str,
    cmd: &serde_json::Value,
    ctx: &ActionContext,
) -> Option<serde_json::Value> {
    use serde_json::json;
    use std::time::Duration;
    let gateway_cache = Arc::clone(&ctx.gateway);
    let manual_hosts: &[String] = &ctx.manual_hosts;
    let cache_path: &std::path::Path = &ctx.cache_path;
    let gateway_password: &str = &ctx.gateway_password;
    let configured = ctx.configured.as_deref();
    let device_state = &ctx.device_state;

    if action == "discover_gateways" {
        // UDP broadcast first — picks up everything on the same
        // broadcast domain.
        let (mut found, udp_error) = match udp_discovery::discover_gateways(Duration::from_secs(3))
            .await
        {
            Ok(f) => (f, None),
            Err(e) => {
                warn!(error = %e, "Could not search for gateways by UDP broadcast: {e}. Only the manual_hosts are probed");
                (Vec::new(), Some(e.to_string()))
            }
        };

        // Then HTTP-probe each manual_host. These are typically
        // consoles on VLANs the broadcast can't reach. Add their
        // /get_device_info responses to the result list, deduped by
        // IP.
        // Concurrently: the HTTP client allows 8s per request, so probing
        // these one at a time meant a handful of unreachable manual_hosts
        // could outlast any sane action timeout on their own.
        let to_probe: Vec<&String> = manual_hosts
            .iter()
            .filter(|host| {
                !found.iter().any(|v| {
                    v.get("ip").and_then(|s| s.as_str()) == Some(host.as_str())
                        || v.get("host").and_then(|s| s.as_str()) == Some(host.as_str())
                })
            })
            .collect();

        let probed = futures_util::future::join_all(to_probe.into_iter().map(|host| async move {
            let url = format!("http://{host}/get_device_info?");
            match http_get_json(&url).await {
                Ok(info) => Some(json!({
                    "host": host,
                    "ip": host,
                    "source": "manual_hosts",
                    "info": info,
                })),
                Err(e) => {
                    tracing::debug!(host, error = %e, "manual_hosts probe failed");
                    None
                }
            }
        }))
        .await;
        found.extend(probed.into_iter().flatten());

        let cached = gateway_cache.lock().ok().and_then(|g| g.clone());
        let known = gateway_device::known_mac(device_state).await;
        let selected = pick_gateway(&found, configured, known.as_deref(), cached.as_deref());
        if let Some(ref ip) = selected {
            if configured.is_none() && cached.as_deref() != Some(ip.as_str()) {
                update_cache(&gateway_cache, cache_path, ip);
            }
        }

        // Say what happened in a sentence. Returning an empty array and
        // nothing else left the UI stringifying the whole result map, which
        // reads as a malfunction rather than an answer — and "found nothing"
        // and "did not run" looked identical from the outside.
        //
        // The nothing-found case names the likeliest cause. UDP discovery is a
        // broadcast to 255.255.255.255:45000, and a Docker bridge network does
        // not forward broadcast — so on the standard compose stack this cannot
        // succeed no matter how many gateways are on the LAN. That is the same
        // limitation homeCore-io/docker documents for the mDNS/SSDP plugins,
        // and it is invisible from in here: the send succeeds, nothing answers.
        let mut message = if let (true, Some(e)) = (found.is_empty(), &udp_error) {
            format!(
                "The UDP broadcast could not be sent ({e}), and {}.",
                if manual_hosts.is_empty() {
                    "no manual_hosts are configured".to_string()
                } else {
                    format!("none of the {} manual_hosts answered", manual_hosts.len())
                }
            )
        } else if found.is_empty() {
            if manual_hosts.is_empty() {
                "No gateways answered the UDP broadcast, and no manual_hosts \
                 are configured. If homeCore runs in a container on a bridge \
                 network, broadcast cannot reach the LAN. Use host networking, \
                 or set [ecowitt].manual_hosts to the gateway's IP so it can be \
                 probed directly."
                    .to_string()
            } else {
                format!(
                    "No gateways answered the UDP broadcast, and none of the {} \
                     configured manual_hosts responded to an HTTP probe. Check \
                     the addresses are reachable from this host.",
                    manual_hosts.len()
                )
            }
        } else {
            format!(
                "Found {} gateway{}.",
                found.len(),
                if found.len() == 1 { "" } else { "s" }
            )
        };
        if let (Some(c), Some(s)) = (&cached, &selected) {
            if c == s && found.len() > 1 {
                message.push_str(&format!(" Kept this plugin's gateway at {c}."));
            }
        }

        return Some(json!({
            "status": "ok",
            "message": message,
            "discovered": found,
            "count": found.len(),
            "selected": selected,
            "manual_hosts_configured": manual_hosts.len(),
        }));
    }

    // A screen's read: answered from what is kept, or from the address
    // already known. It never goes looking for a gateway.
    if action == "sensors" {
        return Some(sensors_query(ctx).await);
    }

    // Every other action needs a gateway IP. Resolve in order:
    //   1. cmd["host"] override
    //   2. cached IP (from prior discovery or initial config)
    //   3. configured manual_hosts (first that answers HTTP probe)
    //   4. UDP discovery (cache the result)
    let ip = match resolve_gateway_ip(cmd, &gateway_cache, manual_hosts, cache_path).await {
        Ok(ip) => ip,
        Err(msg) => {
            return Some(json!({
                "status": "error",
                "error": msg,
            }))
        }
    };

    match action {
        "refresh_sensors" => {
            let pages = read_sensor_pages(&ip).await;
            // What a person just asked for is what the screens show next.
            // Only from this plugin's gateway: a `host` given for this one
            // action may be some other console.
            let asked_other = cmd
                .get("host")
                .and_then(|v| v.as_str())
                .is_some_and(|h| !h.trim().is_empty());
            if !asked_other {
                *ctx.sensor_list.lock().await = Some(SensorList {
                    at: std::time::Instant::now(),
                    host: ip.clone(),
                    pages: pages.clone(),
                });
            }
            Some(json!({
                "status": "ok",
                "host": ip,
                "sensors": pages,
            }))
        }
        "get_gateway_info" => simple_get(&ip, "/get_device_info?", "info").await,
        "get_network" => simple_get(&ip, "/get_network_info?", "network").await,
        "get_units" => simple_get(&ip, "/get_units_info?", "units").await,
        "get_calibration" => simple_get(&ip, "/get_calibration?", "calibration").await,
        "refresh_iot_devices" => simple_get(&ip, "/get_iotdevice_list?", "iot_devices").await,
        "get_custom_server" => match fetch_custom_server(&ip, gateway_password).await {
            Ok((dialect, normalized, raw)) => Some(json!({
                "status": "ok",
                "host": ip,
                "dialect": match dialect {
                    GwDialect::Modern => "customserver",
                    GwDialect::Ws => "ws_settings",
                },
                "custom_server": normalized,
                "raw": raw,
            })),
            Err(e) => Some(json!({
                "status": "error",
                "host": ip,
                "error": format!("get_custom_server: {e}"),
            })),
        },
        // set_custom_server is registered as a streaming action below
        // (with_streaming_action) — it can blow past the 5s management
        // RPC timeout when auto-detect + POST + GET-fallback stack up,
        // so it lives outside this sync custom_handler dispatch.
        "reboot_gateway" => {
            // Different firmware revs expose reboot at different paths.
            // Try the most common ones in order; first 200 wins.
            let candidates = [
                format!("http://{ip}/reboot.html"),
                format!("http://{ip}/reboot.cgi"),
                format!("http://{ip}/cgi-bin/reboot"),
            ];
            for url in &candidates {
                match http_get_text(url).await {
                    Ok(_) => {
                        return Some(json!({
                            "status": "ok",
                            "host": ip,
                            "endpoint": url,
                        }));
                    }
                    Err(e) => {
                        tracing::debug!(url = %url, error = %e, "reboot endpoint probe");
                    }
                }
            }
            Some(json!({
                "status": "error",
                "host": ip,
                "error": "no known reboot endpoint accepted; check gateway firmware",
            }))
        }
        _ => None,
    }
}

/// Resolve the gateway IP for an action. Order:
///
/// 1. `cmd["host"]` override.
/// 2. Cached IP (set by a prior discover_gateways or any earlier
///    fallback). Validated quickly: if the cached host doesn't answer
///    /get_device_info we fall through to a fresh resolution.
/// 3. Each configured `manual_hosts` entry, in order; first that
///    responds to an HTTP probe wins. This is the path that handles
///    VLAN-isolated consoles UDP broadcast can't reach.
/// 4. UDP discovery — picks the first responder.
///
/// Caches the resolved IP for next time.
async fn resolve_gateway_ip(
    cmd: &serde_json::Value,
    cache: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
    manual_hosts: &[String],
    cache_path: &std::path::Path,
) -> std::result::Result<String, String> {
    if let Some(host) = cmd.get("host").and_then(|v| v.as_str()) {
        let host = host.trim();
        if !host.is_empty() {
            // For this action only. It used to become the cached gateway,
            // so asking one other console a question made it the gateway
            // every background task polled (and retired sensors against).
            return Ok(host.to_string());
        }
    }
    let cached = cache.lock().ok().and_then(|g| g.clone());
    if let Some(ip) = cached.as_ref().filter(|s| !s.is_empty()) {
        // Trust the cache without re-probing. If the gateway became
        // unreachable, the action's own HTTP call will surface the
        // error in its response and the user can pick another host.
        return Ok(ip.clone());
    }

    // Manual hosts before UDP. They're explicitly configured by the
    // operator, so prefer them — they're also faster (one HTTP call
    // vs a 3s broadcast wait). Track which ones we tried for the
    // error message in case all of them fail.
    let mut manual_attempts: Vec<String> = Vec::new();
    for host in manual_hosts {
        let url = format!("http://{host}/get_device_info?");
        if http_get_json(&url).await.is_ok() {
            update_cache(cache, cache_path, host);
            return Ok(host.clone());
        }
        manual_attempts.push(host.clone());
    }

    let found = udp_discovery::discover_gateways(std::time::Duration::from_secs(3))
        .await
        .map_err(|e| format!("UDP discovery fallback failed: {e}"))?;
    if let Some(ip) = found
        .first()
        .and_then(|v| v.get("ip").and_then(|s| s.as_str()).map(str::to_string))
        .or_else(|| {
            found
                .first()
                .and_then(|v| v.get("host").and_then(|s| s.as_str()).map(str::to_string))
        })
    {
        update_cache(cache, cache_path, &ip);
        return Ok(ip);
    }

    // Every fallback exhausted — be specific about what's missing
    // so the operator can act without reading the source.
    let manual_status = if manual_hosts.is_empty() {
        "[ecowitt].manual_hosts is empty".to_string()
    } else {
        format!(
            "[ecowitt].manual_hosts didn't respond ({})",
            manual_attempts.join(", ")
        )
    };
    Err(format!(
        "no gateway IP available, none of: \
         (1) `host` action param, \
         (2) cached IP from a prior discover_gateways, \
         (3) {manual_status}, \
         (4) UDP CMD_BROADCAST on port 45000 (returned 0 consoles in 3s; \
         likely the console is on a VLAN this plugin's broadcast can't reach). \
         Fix: set `[ecowitt].gateway_ip = \"…\"` or \
         `[ecowitt].manual_hosts = [\"…\"]` in config.toml, or fill in the \
         `host` field on this action."
    ))
}

/// Resolver for the gateway-device poller: the configured `gateway_ip`
/// (always, as the config says it wins), else the cached IP, else the first
/// `manual_hosts` entry that answers. No UDP discovery — that's noisy to
/// fire every 5 minutes from a background task; the poller looks for its
/// gateway by MAC when it is lost ([`find_gateway_by_mac`]). `None` when
/// nothing answers.
async fn resolve_gateway_for_poller(
    cache: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
    configured: Option<&str>,
    manual_hosts: &[String],
    cache_path: &std::path::Path,
) -> Option<String> {
    if let Some(ip) = configured.filter(|s| !s.is_empty()) {
        return Some(ip.to_string());
    }
    if let Some(ip) = cache
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|s| !s.is_empty())
    {
        return Some(ip);
    }
    for host in manual_hosts {
        let url = format!("http://{host}/get_device_info?");
        if http_get_json(&url).await.is_ok() {
            update_cache(cache, cache_path, host);
            return Some(host.clone());
        }
    }
    None
}

/// Where the gateway with `mac` is now: the `manual_hosts` first, then a
/// UDP broadcast. For when it stopped answering at its cached address, or a
/// different console answers there.
async fn find_gateway_by_mac(mac: &str, manual_hosts: &[String]) -> Option<String> {
    for host in manual_hosts {
        if gateway_device::mac_at(host)
            .await
            .is_ok_and(|m| gateway_device::same_mac(&m, mac))
        {
            return Some(host.clone());
        }
    }
    match udp_discovery::discover_gateways(std::time::Duration::from_secs(3)).await {
        Ok(found) => found
            .iter()
            .find(|v| {
                v.get("mac")
                    .and_then(|s| s.as_str())
                    .is_some_and(|m| gateway_device::same_mac(m, mac))
            })
            .and_then(|v| v.get("ip").and_then(|s| s.as_str()))
            .map(str::to_string),
        Err(e) => {
            warn!(mac, error = %e, "Could not search for the gateway {mac} by UDP broadcast: {e}. It is not found this time");
            None
        }
    }
}

/// Update the in-memory + on-disk cache of the resolved gateway IP.
/// Disk writes are best-effort — we don't fail the action just
/// because the cache file isn't writable.
fn update_cache(
    cache: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
    cache_path: &std::path::Path,
    ip: &str,
) {
    if let Ok(mut g) = cache.lock() {
        *g = Some(ip.to_string());
    }
    // The config folder; a failure here shows as the write's failure below.
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(cache_path, ip.as_bytes()) {
        tracing::warn!(
            path = %cache_path.display(),
            error = %e,
            "Could not save the gateway address {ip} to {}: {e}. It is used until the plugin restarts, then looked up again",
            cache_path.display()
        );
    }
}

/// One per copy of the plugin, each with its own gateway.
fn cached_gateway_ip_path(config_path: &str, plugin_id: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(config_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(".cached-gateway-ip");
    plugin_sdk_rs::instance_file(&path, plugin_id, config::PACKAGE)
}

/// Common shape: GET a cgi-bin endpoint, parse JSON, wrap in a
/// `{ status, host, <field>: ... }` envelope.
async fn simple_get(ip: &str, path: &str, response_field: &str) -> Option<serde_json::Value> {
    use serde_json::json;
    let url = format!("http://{ip}{path}");
    match http_get_json(&url).await {
        Ok(v) => Some(json!({
            "status": "ok",
            "host": ip,
            response_field: v,
        })),
        Err(e) => Some(json!({
            "status": "error",
            "host": ip,
            "error": format!("{path}: {e}"),
        })),
    }
}

/// Bundle of long-lived state the streaming `set_custom_server`
/// action closure needs. Cloneable so the SDK can wrap it into the
/// per-invocation handler closure.
#[derive(Clone)]
struct StreamHandle {
    gateway_cache: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    manual_hosts: Vec<String>,
    listen_port: u16,
    cache_path: std::path::PathBuf,
    /// Password for the gateway's local web UI. Empty when no
    /// password is configured. Used to authenticate before privileged
    /// `/set_*` endpoints on firmware revisions that require it.
    gateway_password: String,
}

/// What `set_custom_server` writes to the gateway, from its params.
#[derive(Debug, PartialEq)]
struct UploadSettings<'a> {
    port: u64,
    path: &'a str,
    interval: u64,
    protocol: &'a str,
    enable: bool,
}

/// `set_custom_server`'s params, defaults filled in. A value given but
/// outside what the manifest declares is refused in words: the gateway
/// would take it, and the uploads would go nowhere.
fn upload_settings(
    params: &serde_json::Value,
    listen_port: u16,
) -> Result<UploadSettings<'_>, String> {
    let given = |k: &str| params.get(k).filter(|v| !v.is_null());
    let port = match given("port") {
        None => 0,
        Some(v) => v
            .as_u64()
            .filter(|p| *p <= 65535)
            .ok_or_else(|| format!("port must be a number from 1 to 65535, not {v}"))?,
    };
    let interval = match given("interval_secs") {
        None => 60,
        Some(v) => v
            .as_u64()
            .filter(|s| (16..=3600).contains(s))
            .ok_or_else(|| format!("interval_secs must be 16 to 3600 seconds, not {v}"))?,
    };
    let protocol = match given("protocol") {
        None => "ecowitt",
        Some(v) => v
            .as_str()
            .filter(|p| matches!(*p, "ecowitt" | "wunderground"))
            .ok_or_else(|| format!("protocol must be \"ecowitt\" or \"wunderground\", not {v}"))?,
    };
    let enable = match given("enable") {
        None => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("enable must be true or false, not {v}"))?,
    };
    Ok(UploadSettings {
        port: if port == 0 { listen_port as u64 } else { port },
        path: params
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("/data/report/"),
        interval,
        protocol,
        enable,
    })
}

/// Streaming `set_custom_server`. Same protocol as the old sync
/// version (POST /set_customserver with both modern + legacy
/// aliases populated; GET-with-query-string fallback if POST is
/// rejected). Wrapped in stage events so the operator can see what
/// the action is doing — and so the work can comfortably exceed
/// core's 5s sync RPC timeout.
async fn set_custom_server_streaming(
    ctx: plugin_sdk_rs::StreamContext,
    params: serde_json::Value,
    handle: StreamHandle,
) -> anyhow::Result<()> {
    use serde_json::json;

    let settings = match upload_settings(&params, handle.listen_port) {
        Ok(s) => s,
        Err(msg) => return ctx.error(msg).await,
    };
    ctx.progress(Some(0), Some("starting"), Some("Resolving gateway IP"))
        .await?;
    let ip = match resolve_gateway_ip(
        &params,
        &handle.gateway_cache,
        &handle.manual_hosts,
        &handle.cache_path,
    )
    .await
    {
        Ok(ip) => ip,
        Err(msg) => return ctx.error(msg).await,
    };
    ctx.progress(Some(25), Some("resolved"), Some(&format!("Gateway: {ip}")))
        .await?;

    // Resolve `server` (auto-detect when blank) and `port` (default
    // to listen_port). Same logic as the prior sync version, just
    // with progress events sprinkled in.
    let server_override = params
        .get("server")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let server = match server_override {
        Some(s) => {
            ctx.progress(
                Some(45),
                Some("server-override"),
                Some(&format!("Using explicit server={s}")),
            )
            .await?;
            s
        }
        None => {
            ctx.progress(
                Some(35),
                Some("detecting"),
                Some(&format!(
                    "Detecting plugin's IP from gateway {ip}'s perspective"
                )),
            )
            .await?;
            match detect_local_ip_to(&ip).await {
                Ok(local) => {
                    ctx.progress(
                        Some(55),
                        Some("detected"),
                        Some(&format!("Detected server={local}")),
                    )
                    .await?;
                    local
                }
                Err(e) => {
                    return ctx
                        .error(format!(
                            "server auto-detect failed ({e}); pass an explicit `server` param"
                        ))
                        .await;
                }
            }
        }
    };

    let UploadSettings {
        port,
        path,
        interval,
        protocol,
        enable,
    } = settings;
    // Per-protocol creds (e.g., Wunderground station ID + key). NOT
    // the gateway's web-UI password — that lives on `handle`.
    let creds_user = params
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let creds_pwd = params
        .get("password")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Probe the gateway to learn which dialect it speaks
    // (`/get_customserver` for GW2000, `/get_ws_settings` for GW1100).
    // Same call validates connectivity + auth before we attempt the
    // write.
    ctx.progress(
        Some(60),
        Some("probing"),
        Some("Probing gateway dialect (GW2000 vs GW1100)"),
    )
    .await?;
    let dialect = match fetch_custom_server(&ip, &handle.gateway_password).await {
        Ok((d, _, _)) => d,
        Err(e) => {
            return ctx
                .error(format!(
                    "Could not read current customserver settings ({e}). \
                    Check gateway IP and (if a password is set) [ecowitt].gateway_password."
                ))
                .await;
        }
    };
    let dialect_label = match dialect {
        GwDialect::Modern => "GW2000-style (/set_customserver)",
        GwDialect::Ws => "GW1100-style (/set_ws_settings)",
    };
    ctx.progress(
        Some(70),
        Some("posting"),
        Some(&format!("Writing settings via {dialect_label}")),
    )
    .await?;

    let (endpoint_used, raw_response) = match push_custom_server(
        &ip,
        &handle.gateway_password,
        dialect,
        &server,
        port,
        path,
        interval,
        protocol,
        enable,
        creds_user,
        creds_pwd,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            return ctx.error(format!("set customserver failed: {e}")).await;
        }
    };

    ctx.progress(Some(100), Some("done"), Some("Upload destination updated"))
        .await?;

    let result = json!({
        "host": ip,
        "endpoint": endpoint_used,
        "dialect": match dialect {
            GwDialect::Modern => "customserver",
            GwDialect::Ws => "ws_settings",
        },
        "server_used": server,
        "port_used": port,
        "raw_response": raw_response,
    });
    ctx.complete(result).await
}

/// Detect the local IP the plugin's host uses to reach `gateway`.
///
/// Open a quick TCP connection to the gateway's HTTP port and read
/// our local socket address. The OS picks the route + source IP that
/// will actually carry packets to that gateway, so the result is
/// guaranteed to be the IP the gateway can post back to (matching
/// any firewall, VLAN, or multi-NIC layout the plugin host happens
/// to be on).
///
/// Tries port 80 first, falls back to 443 — every Ecowitt console we
/// know about exposes its cgi-bin on plain HTTP, but if the host
/// blocks 80 we still want a usable answer.
async fn detect_local_ip_to(gateway: &str) -> anyhow::Result<String> {
    use tokio::net::TcpStream;
    let candidates = [80u16, 443];
    let mut last_err: Option<String> = None;
    for port in candidates {
        let target = format!("{gateway}:{port}");
        match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            TcpStream::connect(&target),
        )
        .await
        {
            Ok(Ok(stream)) => {
                let local = stream.local_addr()?;
                return Ok(local.ip().to_string());
            }
            Ok(Err(e)) => {
                last_err = Some(format!("{target}: {e}"));
            }
            Err(_) => {
                last_err = Some(format!("{target}: connect timed out"));
            }
        }
    }
    anyhow::bail!(
        "could not connect to gateway on any candidate port: {}",
        last_err.unwrap_or_else(|| "unknown".into())
    )
}

fn urlencoding(s: &str) -> String {
    // Minimal URL-encode for the GET-fallback path. We only emit ASCII
    // values from a controlled param set, so a permissive escape is
    // fine — `:` `/` `=` `&` are the meaningful ones.
    s.chars()
        .map(|c| match c {
            '0'..='9' | 'a'..='z' | 'A'..='Z' | '-' | '_' | '.' | '~' => c.to_string(),
            _ => format!("%{:02X}", c as u32),
        })
        .collect()
}

async fn http_post_form(url: &str, form: &[(&str, String)]) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;
    let resp = client.post(url).form(form).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        // The status is the error; the body only adds to it, if it reads.
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("status {status}: {body}");
    }
    Ok(resp.text().await?)
}

pub async fn http_get_json(url: &str) -> anyhow::Result<serde_json::Value> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("status {}", resp.status());
    }
    let v: serde_json::Value = resp.json().await?;
    Ok(v)
}

/// When each device was first found with no sensor paired behind it, sibling
/// to config.toml, so a restart doesn't restart the wait.
fn unpaired_since_path(config_path: &str, plugin_id: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(config_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(".unpaired-since.json");
    plugin_sdk_rs::instance_file(&path, plugin_id, config::PACKAGE)
}

/// One check of the gateway's sensor slots, retiring the devices that have
/// had nothing paired behind them for a day (retire.rs has the rules).
/// Judges nothing unless both pages answer with a slot list.
async fn retire_unpaired(
    publisher: &plugin_sdk_rs::DevicePublisher,
    shared: &Arc<SharedState>,
    ip: &str,
    since_path: &std::path::Path,
) {
    let mut pages = Vec::new();
    for page in 1..=2 {
        match http_get_json(&format!("http://{ip}/get_sensors_info?page={page}")).await {
            Ok(v) if v.is_array() => pages.push(v),
            Ok(v) => {
                warn!(page, ip, answer = %v, "The gateway at {ip} answered page {page} of its sensor list with something that is not a list; retiring no devices this hour");
                return;
            }
            Err(e) => {
                warn!(page, ip, error = %e, "Could not read page {page} of the sensor list from the gateway at {ip}: {e}. Retiring no devices this hour");
                return;
            }
        }
    }
    let Some(slots) = retire::slots(&pages) else {
        return;
    };
    let reported = shared.registry.lock().await.reported().clone();
    let unbacked = retire::unbacked(&publisher.known_devices(), &reported, &slots);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut since = retire::load(since_path);
    for id in &unbacked {
        if !since.contains_key(id) {
            info!(device_id = %id, "No sensor is paired for {id} on the gateway at {ip}; it is retired from homeCore if that holds for a day");
        }
    }
    let due = retire::step(&mut since, &unbacked, now);
    for id in due {
        match publisher
            .unregister_device(publisher.plugin_id(), &id)
            .await
        {
            Ok(()) => {
                info!(device_id = %id, "Retired {id} from homeCore: no sensor has been paired for it on the gateway for a day")
            }
            Err(e) => {
                warn!(device_id = %id, error = %e, "Could not retire {id} from homeCore (no sensor paired for it for a day): {e}. Tried again at the next hourly check");
                // Try again next time, without restarting the wait.
                since.insert(id, now.saturating_sub(retire::GRACE.as_secs()));
            }
        }
    }
    retire::save(since_path, &since);
}

/// Path of the cross-restart device-id snapshot, sibling to
/// config.toml. Owned by the SDK device tracker.
fn published_ids_path(config_path: &str) -> std::path::PathBuf {
    std::path::Path::new(config_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(".published-device-ids.json")
}

async fn http_get_text(url: &str) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("status {}", resp.status());
    }
    Ok(resp.text().await?)
}

async fn http_post_json(url: &str, body: &serde_json::Value) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;
    let resp = client.post(url).json(body).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        // The status is the error; the body only adds to it, if it reads.
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("status {status}: {body}");
    }
    Ok(resp.text().await?)
}

/// Standard base64 encode (RFC 4648, no padding-stripping). Inline
/// to avoid a separate dependency — only used by the GW1100 login
/// flow which sends `{"pwd":"<base64(password)>"}`. Empty input
/// yields empty output, matching the JS `baseCode("")` behavior.
fn base64_encode(input: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(CHARS[((n >> 18) & 63) as usize] as char);
        out.push(CHARS[((n >> 12) & 63) as usize] as char);
        out.push(CHARS[((n >> 6) & 63) as usize] as char);
        out.push(CHARS[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(CHARS[((n >> 18) & 63) as usize] as char);
        out.push(CHARS[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(CHARS[((n >> 18) & 63) as usize] as char);
        out.push(CHARS[((n >> 12) & 63) as usize] as char);
        out.push(CHARS[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

/// Authenticate to the gateway's web UI. POSTs JSON
/// `{"pwd":"<base64(password)>"}` to `/set_login_info` — the same
/// handshake the gateway's own browser UI uses (see `axjs.js` →
/// `baseCode()`). Returns Ok on `status=="1"` in the response body.
///
/// Auth state is server-side, keyed by source IP/socket — the
/// gateway issues no Set-Cookie and there's no token to track.
/// Subsequent privileged calls just need to come from the same
/// client within the gateway's session lifetime (firmware-defined,
/// typically ~5 minutes).
async fn gw_login(ip: &str, password: &str) -> anyhow::Result<()> {
    let url = format!("http://{ip}/set_login_info");
    let body = serde_json::json!({
        "pwd": base64_encode(password.as_bytes()),
    });
    let raw = http_post_json(&url, &body).await?;
    let parsed: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("login response not JSON: {e}; body={raw}"))?;
    let status = parsed
        .get("status")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    if status == "1" {
        Ok(())
    } else {
        let msg = parsed
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("login rejected");
        anyhow::bail!("{msg} (status={status})")
    }
}

/// Fetch the gateway's customserver settings, transparently handling
/// firmware-revision differences.
///
/// Tries `/get_customserver` (GW2000-style) first; on failure (404 or
/// non-success status) falls back to `/get_ws_settings` (GW1100-style)
/// and normalizes its schema into the common shape. If either call
/// returns a hard auth-style error (401/403) and a password is
/// configured, performs `gw_login` and retries once.
///
/// Returns a `(dialect, normalized_json, raw_json)` triple so callers
/// can pick the right `set_*` endpoint and present the raw response
/// to operators if needed.
pub async fn fetch_custom_server(
    ip: &str,
    password: &str,
) -> anyhow::Result<(GwDialect, serde_json::Value, serde_json::Value)> {
    // GW2000 modern path.
    let modern_url = format!("http://{ip}/get_customserver?");
    if let Ok(v) = http_get_json(&modern_url).await {
        return Ok((GwDialect::Modern, v.clone(), v));
    }
    // GW1100 path. Try once, login if needed, retry once.
    let legacy_url = format!("http://{ip}/get_ws_settings");
    let raw = match http_get_json(&legacy_url).await {
        Ok(v) => v,
        Err(_) if !password.is_empty() => {
            gw_login(ip, password).await?;
            http_get_json(&legacy_url).await?
        }
        Err(e) => anyhow::bail!("neither /get_customserver nor /get_ws_settings responded: {e}"),
    };
    let normalized = normalize_ws_settings(&raw);
    Ok((GwDialect::Ws, normalized, raw))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GwDialect {
    Modern,
    Ws,
}

/// Translate GW1100 `/get_ws_settings` output into the same shape
/// the GW2000 `/get_customserver` returns, so UI consumers see one
/// schema regardless of firmware. Fields not present in the source
/// are simply omitted.
fn normalize_ws_settings(raw: &serde_json::Value) -> serde_json::Value {
    use serde_json::json;
    let proto = raw
        .get("Protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("ecowitt");
    let enabled = raw
        .get("Customized")
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("enable"))
        .unwrap_or(false);
    let (server, path, port, interval) = if proto.eq_ignore_ascii_case("wunderground") {
        (
            raw.get("usr_wu_id").and_then(|v| v.as_str()).unwrap_or(""),
            raw.get("usr_wu_path")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            raw.get("usr_wu_port")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            raw.get("usr_wu_upload")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        )
    } else {
        (
            raw.get("ecowitt_ip").and_then(|v| v.as_str()).unwrap_or(""),
            raw.get("ecowitt_path")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            raw.get("ecowitt_port")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            raw.get("ecowitt_upload")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        )
    };
    json!({
        "protocol": proto,
        "enable": enabled,
        "server": server,
        "path": path,
        "port": port,
        "interval": interval,
    })
}

/// Push customserver settings to the gateway. Picks `/set_customserver`
/// (GW2000 form-encoded with both modern + legacy field aliases) or
/// `/set_ws_settings` (GW1100 JSON body) based on the dialect detected
/// by `fetch_custom_server`. Logs in first when a password is set.
///
/// Returns the endpoint used and raw response body.
#[allow(clippy::too_many_arguments)]
async fn push_custom_server(
    ip: &str,
    password: &str,
    dialect: GwDialect,
    server: &str,
    port: u64,
    path: &str,
    interval: u64,
    protocol: &str,
    enable: bool,
    creds_user: &str,
    creds_pwd: &str,
) -> anyhow::Result<(String, String)> {
    if !password.is_empty() {
        // Firmware without a login still takes the write; one that needs
        // it refuses below, and that refusal is the error said.
        if let Err(e) = gw_login(ip, password).await {
            warn!(ip, error = %e, "Could not sign in to the gateway at {ip} before changing its custom upload settings: {e}. Writing anyway; firmware that needs the sign-in refuses the write");
        }
    }
    match dialect {
        GwDialect::Modern => {
            let proto_num = match protocol {
                "wunderground" | "wu" => "1",
                _ => "0",
            };
            let enable_str = if enable { "1" } else { "0" };
            let mut form: Vec<(&str, String)> = vec![
                ("type", proto_num.to_string()),
                ("protocol", protocol.to_string()),
                ("server", server.to_string()),
                ("ip", server.to_string()),
                ("address", server.to_string()),
                ("port", port.to_string()),
                ("pport", port.to_string()),
                ("path", path.to_string()),
                ("cf_path", path.to_string()),
                ("interval", interval.to_string()),
                ("intvl", interval.to_string()),
                ("uptime", interval.to_string()),
                ("enable", enable_str.into()),
                ("ena", enable_str.into()),
            ];
            if !creds_user.is_empty() {
                form.push(("usr", creds_user.to_string()));
                form.push(("station_id", creds_user.to_string()));
            }
            if !creds_pwd.is_empty() {
                form.push(("pwd", creds_pwd.to_string()));
                form.push(("station_pw", creds_pwd.to_string()));
            }
            let url = format!("http://{ip}/set_customserver?");
            match http_post_form(&url, &form).await {
                Ok(body) => Ok((url, body)),
                Err(e) => {
                    // GW2000 GET-with-query-string fallback.
                    let qs: String = form
                        .iter()
                        .map(|(k, v)| format!("{}={}", k, urlencoding(v)))
                        .collect::<Vec<_>>()
                        .join("&");
                    let get_url = format!("{url}{qs}");
                    let body = http_get_text(&get_url).await.map_err(|e2| {
                        anyhow::anyhow!(
                            "/set_customserver POST failed ({e}); GET fallback failed ({e2})"
                        )
                    })?;
                    Ok((get_url, body))
                }
            }
        }
        GwDialect::Ws => {
            let body = if protocol.eq_ignore_ascii_case("wunderground") {
                serde_json::json!({
                    "Customized": if enable { "enable" } else { "disable" },
                    "Protocol": "wunderground",
                    "usr_wu_id": server,
                    "usr_wu_path": path,
                    "usr_wu_port": port.to_string(),
                    "usr_wu_upload": interval.to_string(),
                })
            } else {
                serde_json::json!({
                    "Customized": if enable { "enable" } else { "disable" },
                    "Protocol": "ecowitt",
                    "ecowitt_ip": server,
                    "ecowitt_path": path,
                    "ecowitt_port": port.to_string(),
                    "ecowitt_upload": interval.to_string(),
                })
            };
            let url = format!("http://{ip}/set_ws_settings");
            let raw = http_post_json(&url, &body).await?;
            Ok((url, raw))
        }
    }
}

#[cfg(test)]
mod gateway_pick_tests {
    use super::*;
    use serde_json::json;

    fn found() -> Vec<serde_json::Value> {
        vec![
            json!({ "ip": "10.0.0.7", "mac": "AA:AA:AA:AA:AA:AA" }),
            json!({ "ip": "10.0.0.9", "mac": "7C:87:CE:BE:93:C4" }),
            json!({ "host": "10.1.0.5", "ip": "10.1.0.5", "source": "manual_hosts",
                    "info": { "sta_mac": "bb:bb:bb:bb:bb:bb" } }),
        ]
    }

    /// The gateway is followed by MAC, wherever it now is.
    #[test]
    fn the_known_gateway_is_found_by_its_mac() {
        let f = found();
        assert_eq!(
            pick_gateway(&f, None, Some("7c87cebe93c4"), Some("10.0.0.3")).as_deref(),
            Some("10.0.0.9")
        );
        assert_eq!(
            pick_gateway(&f, None, Some("bbbbbbbbbbbb"), None).as_deref(),
            Some("10.1.0.5")
        );
    }

    /// Another console answering first does not replace the gateway.
    #[test]
    fn another_console_does_not_replace_the_gateway() {
        let f = found();
        // Known but not found: the cached address is kept.
        assert_eq!(
            pick_gateway(&f, None, Some("cccccccccccc"), Some("10.0.0.3")).as_deref(),
            Some("10.0.0.3")
        );
        // Not known yet, cached one answered: kept.
        assert_eq!(
            pick_gateway(&f, None, None, Some("10.0.0.9")).as_deref(),
            Some("10.0.0.9")
        );
        // The configured address always.
        assert_eq!(
            pick_gateway(&f, Some("10.0.0.50"), Some("7c87cebe93c4"), None).as_deref(),
            Some("10.0.0.50")
        );
        // Nothing known or cached: the first found.
        assert_eq!(
            pick_gateway(&f, None, None, None).as_deref(),
            Some("10.0.0.7")
        );
        assert_eq!(pick_gateway(&[], None, None, None), None);
    }
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    /// Core allows an action that declares no `timeout_ms` five seconds
    /// (`management_rpc.rs::DEFAULT_TIMEOUT`). Every action here reaches the
    /// gateway over HTTP behind an **8 second** client timeout — longer than
    /// that window on its own — and `resolve_gateway_ip` may first fall back
    /// through manual-host probes and UDP discovery just to find the console.
    ///
    /// So an undeclared action here does not merely risk a 504; it invites
    /// one. The author knew: `set_custom_server` was moved to a streaming
    /// action for exactly this reason. The other nine were left sync and
    /// undeclared until 2026-08-03.
    #[test]
    fn every_action_outlasts_cores_default_window() {
        const CORE_DEFAULT_MS: u64 = 5_000;
        const HTTP_CLIENT_MS: u64 = 8_000;

        let manifest = capabilities_manifest(8080);
        assert!(!manifest.actions.is_empty(), "manifest declares no actions");

        for a in &manifest.actions {
            let declared = a.timeout_ms.unwrap_or(CORE_DEFAULT_MS);
            assert!(
                declared > HTTP_CLIENT_MS,
                "action '{}' declares timeout_ms {:?}, which does not even \
                 cover one {}ms HTTP request to the gateway",
                a.id,
                a.timeout_ms,
                HTTP_CLIENT_MS
            );
        }
    }

    /// `set_custom_server` writes what it is given to the gateway, so a value
    /// its manifest rules out is refused with words, before anything is
    /// sent: port 70000 would reach the gateway as some other port, and the
    /// uploads would go nowhere with no error at either end.
    #[test]
    fn set_custom_server_refuses_values_outside_its_manifest() {
        use serde_json::json;
        let empty = json!({});
        let ok = upload_settings(&empty, 8888).unwrap();
        assert_eq!(ok.port, 8888);
        assert_eq!(ok.interval, 60);
        assert_eq!(ok.protocol, "ecowitt");
        for bad in [
            json!({ "port": 70000 }),
            json!({ "interval_secs": 5 }),
            json!({ "interval_secs": 7200 }),
            json!({ "protocol": "mqtt" }),
            json!({ "port": "eighty" }),
            json!({ "enable": "yes" }),
        ] {
            let e = upload_settings(&bad, 8888).expect_err(&bad.to_string());
            assert!(!e.is_empty());
        }
        let given = json!({ "protocol": "wunderground", "interval_secs": 16, "port": 80 });
        let wu = upload_settings(&given, 8888).unwrap();
        assert_eq!(
            (wu.port, wu.interval, wu.protocol),
            (80, 16, "wunderground")
        );
    }

    /// A stand-in gateway on loopback: answers every request with `{"ok":1}`.
    async fn fake_gateway() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"ok":1}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        addr.to_string()
    }

    /// An action that talks to the gateway waits on the runtime, not on a
    /// thread of it: answered on a single-threaded runtime, the stand-in
    /// gateway on that same runtime still gets to answer. A handler that
    /// blocked its thread until the gateway replied left nothing to run the
    /// reply (or anything else on that worker) for up to the 8 s timeout.
    #[tokio::test(flavor = "current_thread")]
    async fn a_gateway_action_does_not_block_the_runtime() {
        let host = fake_gateway().await;
        let dir = std::env::temp_dir().join(format!("hc-ecowitt-test-{}", std::process::id()));
        let handler = action_handler(ActionContext {
            force_republish: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            gateway: Arc::new(std::sync::Mutex::new(None)),
            manual_hosts: Vec::new(),
            cache_path: dir.join(".cached-gateway-ip"),
            gateway_password: String::new(),
            configured: None,
            device_state: gateway_device::new_state(),
            sensor_list: SensorListCache::default(),
        });
        let cmd = serde_json::json!({ "action": "get_gateway_info", "host": host });
        let reply = tokio::time::timeout(Duration::from_secs(4), handler(&cmd).unwrap())
            .await
            .expect("answered");
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["info"]["ok"], 1);
        // A `host` is for that action only: it doesn't become the gateway.
        assert!(!dir.join(".cached-gateway-ip").exists());
    }

    /// A stand-in gateway that answers every request with a one-slot sensor
    /// list, and counts the requests it gets.
    async fn counting_gateway() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"[{"img":"wh31","type":"6","id":"A1","rssi":"-58","signal":"4","idst":"1"}]"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        (addr.to_string(), hits)
    }

    /// An address nothing listens on: bound, then let go.
    async fn dead_gateway() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().to_string()
    }

    fn context(gateway: Option<&str>, configured: Option<&str>) -> ActionContext {
        ActionContext {
            force_republish: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            gateway: Arc::new(std::sync::Mutex::new(gateway.map(str::to_string))),
            manual_hosts: Vec::new(),
            cache_path: std::env::temp_dir().join("hc-ecowitt-test-unused"),
            gateway_password: String::new(),
            configured: configured.map(str::to_string),
            device_state: gateway_device::new_state(),
            sensor_list: SensorListCache::default(),
        }
    }

    fn hits(n: &Arc<std::sync::atomic::AtomicUsize>) -> usize {
        n.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The sensor list is a read for anyone who can see the devices, so a
    /// screen may ask it with `host.query` when it opens. Every other action
    /// here reaches or changes the gateway and stays for people who may act.
    #[test]
    fn sensors_is_the_only_read_only_action() {
        use plugin_sdk_rs::types::RequiresRole;
        let read_only: Vec<String> = capabilities_manifest(8080)
            .actions
            .into_iter()
            .filter(|a| matches!(a.requires_role, RequiresRole::ReadOnly))
            .map(|a| a.id)
            .collect();
        assert_eq!(read_only, ["sensors"]);
    }

    /// With no gateway address known there is nothing to ask: the answer is
    /// an empty list at once, not an error, and no search for a gateway (a
    /// UDP broadcast waits three seconds; this must not).
    #[tokio::test]
    async fn sensors_with_no_gateway_known_answers_empty_and_looks_for_none() {
        let ctx = context(None, None);
        let cmd = serde_json::json!({ "action": "sensors" });
        let reply = tokio::time::timeout(Duration::from_secs(1), run_action("sensors", &cmd, &ctx))
            .await
            .expect("answered without looking for a gateway")
            .unwrap();
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["gateway"], false);
        assert_eq!(reply["sensors"], serde_json::json!({}));
        assert!(ctx.sensor_list.lock().await.is_none());
        assert!(ctx.gateway.lock().unwrap().is_none());
    }

    /// Opening a screen twice asks the gateway once: the second answer is
    /// the first, from memory.
    #[tokio::test]
    async fn sensors_is_answered_from_memory_within_a_minute() {
        let (host, asked) = counting_gateway().await;
        let ctx = context(Some(&host), None);
        let cmd = serde_json::json!({ "action": "sensors" });

        let first = run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(first["status"], "ok", "{first}");
        assert_eq!(first["gateway"], true);
        assert_eq!(first["sensors"]["page_1"][0]["id"], "A1");
        assert_eq!(first["sensors"]["page_2"][0]["signal"], "4");
        assert_eq!(hits(&asked), 2, "one request for each page");

        let second = run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(second["sensors"], first["sensors"]);
        assert_eq!(hits(&asked), 2, "the gateway was asked again");
    }

    /// A read older than a minute is not served: the gateway is asked again.
    #[tokio::test]
    async fn sensors_asks_again_once_the_read_is_old() {
        let (host, asked) = counting_gateway().await;
        let ctx = context(Some(&host), None);
        let cmd = serde_json::json!({ "action": "sensors" });
        run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(hits(&asked), 2);

        // Age the read rather than wait a minute.
        let old = std::time::Instant::now()
            .checked_sub(SENSOR_LIST_FRESH + Duration::from_secs(1))
            .expect("the clock is more than a minute past its start");
        ctx.sensor_list.lock().await.as_mut().unwrap().at = old;

        let again = run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(again["age_secs"], 0);
        assert_eq!(hits(&asked), 4);
    }

    /// The configured address is asked when discovery has found none, and a
    /// read from one address never answers for another.
    #[tokio::test]
    async fn sensors_asks_the_configured_gateway_and_never_answers_for_another() {
        let (host, asked) = counting_gateway().await;
        let ctx = context(None, Some(&host));
        let cmd = serde_json::json!({ "action": "sensors" });
        let reply = run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(reply["host"], host);
        assert_eq!(hits(&asked), 2);

        // The gateway moved: what was read from the old address is not it.
        let (moved, asked_moved) = counting_gateway().await;
        *ctx.gateway.lock().unwrap() = Some(moved.clone());
        let reply = run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(reply["host"], moved);
        assert_eq!(hits(&asked_moved), 2);
        assert_eq!(hits(&asked), 2);
    }

    /// A gateway that does not answer is said in the answer, page by page
    /// (the screen says it once), and that too is kept for the minute: a
    /// screen opened again does not wait out the gateway's timeout again.
    #[tokio::test]
    async fn sensors_says_a_failed_read_and_does_not_retry_at_once() {
        let host = dead_gateway().await;
        let ctx = context(Some(&host), None);
        let cmd = serde_json::json!({ "action": "sensors" });
        let reply = run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(reply["gateway"], true);
        for page in ["page_1", "page_2"] {
            let said = reply["sensors"][page]["error"].as_str().unwrap_or_default();
            assert!(!said.is_empty(), "{page} names no reason: {reply}");
        }
        let kept_at = ctx.sensor_list.lock().await.as_ref().unwrap().at;
        run_action("sensors", &cmd, &ctx).await.unwrap();
        assert_eq!(ctx.sensor_list.lock().await.as_ref().unwrap().at, kept_at);
    }

    /// "Ask the gateway" (`refresh_sensors`) always reaches the gateway, and
    /// what it reads is what the screens are given next. Asking some other
    /// console with `host` is for that answer only.
    #[tokio::test]
    async fn refresh_sensors_always_asks_and_replaces_what_is_kept() {
        let (host, asked) = counting_gateway().await;
        let ctx = context(Some(&host), None);
        let query = serde_json::json!({ "action": "sensors" });
        let refresh = serde_json::json!({ "action": "refresh_sensors" });

        run_action("sensors", &query, &ctx).await.unwrap();
        let first_at = ctx.sensor_list.lock().await.as_ref().unwrap().at;
        let reply = run_action("refresh_sensors", &refresh, &ctx).await.unwrap();
        assert_eq!(reply["sensors"]["page_1"][0]["id"], "A1");
        assert_eq!(hits(&asked), 4, "refresh_sensors answered from memory");
        assert!(ctx.sensor_list.lock().await.as_ref().unwrap().at > first_at);
        run_action("sensors", &query, &ctx).await.unwrap();
        assert_eq!(hits(&asked), 4);

        let (other, asked_other) = counting_gateway().await;
        let elsewhere = serde_json::json!({ "action": "refresh_sensors", "host": other });
        run_action("refresh_sensors", &elsewhere, &ctx)
            .await
            .unwrap();
        assert_eq!(hits(&asked_other), 2);
        assert_eq!(ctx.sensor_list.lock().await.as_ref().unwrap().host, host);
    }
}
