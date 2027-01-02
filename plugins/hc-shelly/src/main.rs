mod config;
mod rpc;
mod transport;

use anyhow::{Context, Result};
use config::Config;
use plugin_sdk_rs::device_actions::{with_actions, Action as DeviceAction};

use plugin_sdk_rs::types::schema::{
    AttributeKind, AttributeSchema, BoolStates, DeviceSchema, StateLabel,
};
use plugin_sdk_rs::types::{Capabilities, PluginNotice};
use plugin_sdk_rs::{
    CommandResult, DevicePublisher, DroppedCommands, PluginClient, PluginConfig, PluginNotices,
};
use rpc::{shelly_error, ShellyClient, ShellyError};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{error, info, warn};

#[derive(Debug, Clone, Copy)]
struct Timings {
    connect_timeout: Duration,
    rpc_timeout: Duration,
    poll_interval: Duration,
    idle_refresh_interval: Duration,
    ws_probe_interval: Duration,
    reconnect_delay: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            rpc_timeout: Duration::from_secs(6),
            poll_interval: Duration::from_secs(5),
            idle_refresh_interval: Duration::from_secs(30),
            ws_probe_interval: Duration::from_secs(30),
            reconnect_delay: Duration::from_secs(5),
        }
    }
}

#[tokio::main]
async fn main() {
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/config.toml".to_string());

    if let Err(e) = run(&config_path).await {
        error!(
            config = %config_path,
            error = %format_args!("{e:#}"),
            "Shelly plugin stopped"
        );
        std::process::exit(1);
    }
}

fn snapshot_path(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(".published-device-ids.json")
}

async fn run(config_path: &str) -> Result<()> {
    let (_guard, level, mqtt_logs) = plugin_sdk_rs::logging::init_logging(
        config_path,
        "hc-shelly",
        "hc_shelly=info,plugin_sdk_rs=info",
        &Default::default(),
    );
    let mut cfg = Config::load(config_path)?;

    let client = PluginClient::connect(PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    })
    .await?
    .with_device_persistence(snapshot_path(config_path));

    mqtt_logs.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.forward_level,
    );

    let publisher = client.device_publisher();
    let notices = client.notices();
    let dropped = client.dropped_commands();

    let mgmt = client
        .enable_management(
            60, // heartbeat seconds
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            Some(level),
        )
        .await?
        .with_capabilities(capabilities());
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };
    let mgmt = mgmt.with_config_descriptor(config::config_descriptor());

    let mgmt = mgmt.with_stop_handler(|| async {
        info!("Shelly plugin stopping");
    });

    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };
    let embedded = cfg.shelly.mqtt.broker_host.is_empty()
        && cfg
            .shelly
            .devices
            .iter()
            .any(|d| d.transport == config::Transport::Mqtt);
    let mgmt = if embedded {
        let (bus, _) = tokio::sync::broadcast::channel(256);
        cfg.shelly.mqtt.embedded = Some(transport::Embedded {
            publisher: publisher.clone(),
            bus: bus.clone(),
        });
        mgmt.with_message_handler(move |topic, payload, retained| {
            let mut msg = rumqttc::Publish::new(topic, rumqttc::QoS::AtMostOnce, payload);
            msg.retain = retained;
            let _ = bus.send(std::sync::Arc::new(msg));
        })
    } else {
        mgmt
    };

    let (tx, mut rx) = mpsc::channel::<(String, Value)>(64);
    let cb_dropped = dropped.clone();
    let cb_busy = publisher.clone();

    tokio::spawn(async move {
        if let Err(e) = client
            .run_managed(
                move |device_id, payload| {
                    let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
                    if let Err(err) = tx.try_send((device_id.clone(), payload)) {
                        cb_dropped.record(&device_id, &err.to_string());
                        if matches!(err, mpsc::error::TrySendError::Full(_)) {
                            cb_busy.report_busy(&device_id, "Shelly", command_id.as_deref());
                        }
                    }
                },
                mgmt,
            )
            .await
        {
            error!(
                error = %format_args!("{e:#}"),
                "homeCore MQTT event loop stopped"
            );
        }
    });

    if cfg.shelly.devices.is_empty() {
        notices.raise(
            PluginNotice::warning(
                "no_devices_configured",
                "No devices are configured, so this plugin publishes nothing.",
            )
            .with_remedy("Add a [[shelly.devices]] entry in this plugin's configuration."),
        );
    } else {
        notices.clear("no_devices_configured");
    }

    let mut routes = HashMap::new();
    let mut live = HashSet::new();
    let schema = device_schema_json();
    let timings = Timings::default();
    if embedded {
        publisher.subscribe_topic("shelly/#").await?;
    }
    // Resolve each address independently. Never retire an unseen device
    // while discovery is incomplete (it may simply be unplugged).
    let count = cfg.shelly.devices.len();
    let mut pending = tokio::task::JoinSet::new();
    for device in cfg.shelly.devices {
        pending.spawn(discover(
            device,
            cfg.shelly.mqtt.clone(),
            notices.clone(),
            timings,
        ));
    }
    if count == 0 {
        publisher.reconcile_devices(HashSet::new()).await?;
    }
    loop {
        let device = tokio::select! {
            cmd = rx.recv() => {
                let Some((id, payload)) = cmd else { anyhow::bail!("homeCore connection task stopped") };
                dispatch_command(&routes, &publisher, &dropped, &id, payload).await;
                continue;
            }
            found = pending.join_next(), if !pending.is_empty() => {
                let Some(device) = found.expect("pending discovery")? else { continue };
                device
            }
        };
        let id = publisher.device_id(
            device
                .expected_mac
                .as_deref()
                .context("missing verified MAC")?,
        )?;
        if !live.insert(id.clone()) {
            notices.raise(
                PluginNotice::error(
                    format!("duplicate_{}", device.id),
                    format!(
                        "{} points to an already registered dimmer ({id}).",
                        device.name
                    ),
                )
                .with_remedy("Remove the duplicate row or correct the address."),
            );
            continue;
        }
        publisher
            .register_device_detailed(
                &id,
                &device.name,
                Some("light"),
                None,
                None,
                Some(
                    &plugin_sdk_rs::DeviceHardware::new()
                        .manufacturer("Shelly")
                        .model("Dimmer Gen3"),
                ),
            )
            .await?;
        publisher.register_device_schema_json(&id, &schema).await?;
        publisher.subscribe_commands(&id).await?;
        publisher.publish_availability(&id, false).await?;

        let (sender, commands) = mpsc::channel(16);
        routes.insert(id.clone(), sender);
        tokio::spawn(worker(
            id,
            device,
            cfg.shelly.mqtt.clone(),
            publisher.clone(),
            notices.clone(),
            dropped.clone(),
            commands,
            timings,
        ));
        if live.len() == count {
            publisher.reconcile_devices(live.clone()).await?;
        }
    }
}

fn permanent(err: &anyhow::Error) -> bool {
    matches!(
        shelly_error(err),
        Some(ShellyError::Auth(_) | ShellyError::WrongModel { .. })
    )
}

async fn discover(
    mut device: config::DeviceEntry,
    broker: config::Mqtt,
    notices: PluginNotices,
    timings: Timings,
) -> Option<config::DeviceEntry> {
    let mut delay = timings.reconnect_delay;
    loop {
        let result = match connect_primary_with_status(&device, &broker, timings).await {
            Err(e) if device.transport == config::Transport::Websocket && !permanent(&e) => {
                connect_http_with_status(&device, &broker, timings).await
            }
            result => result,
        };
        match result {
            Ok((client, _)) => {
                device.expected_mac = Some(client.mac);
                DeviceNotices::new(&notices, &device).set_healthy();
                return Some(device);
            }
            Err(error) => {
                DeviceNotices::new(&notices, &device).set_offline_error(&error);
                if permanent(&error) {
                    warn!(row=%device.id,"Discovery stopped until settings change: {error:#}");
                    return None;
                }
                warn!(row=%device.id,?delay,"Discovery failed, retrying after delay: {error:#}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(300));
            }
        }
    }
}

async fn dispatch_command(
    routes: &HashMap<String, mpsc::Sender<Value>>,
    publisher: &DevicePublisher,
    dropped: &DroppedCommands,
    id: &str,
    payload: Value,
) {
    let Some(sender) = routes.get(id) else {
        dropped.record(id, "unknown device");
        let result = CommandResult::failed("not_found", "This Shelly dimmer is not configured.")
            .for_command(&payload);
        if let Err(error) = publisher.publish_command_result(id, &result).await {
            warn!(%id, error=%format_args!("{error:#}"), "Could not publish not_found command result");
        }
        return;
    };
    let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
    match sender.try_send(payload) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            dropped.record(id, "device command queue full");
            publisher.report_busy(id, "Shelly", command_id.as_deref());
        }
        Err(mpsc::error::TrySendError::Closed(payload)) => {
            dropped.record(id, "device worker stopped");
            let result =
                CommandResult::failed("offline", "This Shelly dimmer worker is not running.")
                    .for_command(&payload);
            if let Err(error) = publisher.publish_command_result(id, &result).await {
                warn!(%id, error=%format_args!("{error:#}"), "Could not publish worker-stopped command result");
            }
        }
    }
}

fn capabilities() -> Capabilities {
    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(),
        actions: vec![],
        api_scopes: vec![],
    }
}

fn device_actions() -> Vec<DeviceAction> {
    vec![DeviceAction::new("toggle")
        .label("Toggle")
        .icon("power")
        .sentence("toggle {device}")]
}

fn device_schema_json() -> Value {
    with_actions(&device_schema(), device_actions())
}

fn device_schema() -> DeviceSchema {
    let mut attributes = HashMap::new();

    attributes.insert(
        "on".to_string(),
        AttributeSchema {
            kind: AttributeKind::Bool,
            writable: true,
            display_name: Some("Power".to_string()),
            states: Some(BoolStates {
                when_true: StateLabel::verbed("on", "turns on"),
                when_false: StateLabel::verbed("off", "turns off"),
            }),
            ..Default::default()
        },
    );

    attributes.insert(
        "brightness_pct".to_string(),
        AttributeSchema {
            kind: AttributeKind::Float,
            writable: true,
            display_name: Some("Brightness".to_string()),
            unit: Some("%".to_string()),
            min: Some(0.0),
            max: Some(100.0),
            step: Some(1.0),
            ..Default::default()
        },
    );

    DeviceSchema {
        attributes,
        ..Default::default()
    }
}

struct DeviceNotices<'a> {
    notices: &'a PluginNotices,
    device: &'a config::DeviceEntry,
}

impl<'a> DeviceNotices<'a> {
    fn new(notices: &'a PluginNotices, device: &'a config::DeviceEntry) -> Self {
        Self { notices, device }
    }

    fn unreachable_code(&self) -> String {
        format!("shelly_unreachable_{}", self.device.id)
    }

    fn auth_code(&self) -> String {
        format!("shelly_auth_failed_{}", self.device.id)
    }

    fn wrong_model_code(&self) -> String {
        format!("shelly_wrong_model_{}", self.device.id)
    }

    fn ws_fallback_code(&self) -> String {
        format!("shelly_ws_fallback_{}", self.device.id)
    }

    fn target(&self) -> String {
        match self.device.transport {
            config::Transport::Mqtt => self.device.mqtt_topic.clone(),
            config::Transport::Udp => {
                format!("{}:{}", self.device.host, self.device.udp_port.unwrap_or(0))
            }
            config::Transport::Websocket | config::Transport::Http => self.device.host.clone(),
        }
    }

    fn unreachable_remedy(&self) -> &'static str {
        match self.device.transport {
            config::Transport::Mqtt => {
                "Check [shelly.mqtt] broker settings, confirm MQTT RPC is enabled on the dimmer, and verify its mqtt_topic prefix matches."
            }
            config::Transport::Udp => {
                "Check that the dimmer is powered on and reachable, and that its UDP RPC listener matches the configured udp_port."
            }
            config::Transport::Websocket | config::Transport::Http => {
                "Check that the dimmer is powered on, connected to the local network, and that its configured host address is correct."
            }
        }
    }

    fn set_healthy(&self) {
        self.notices.clear(&self.unreachable_code());
        self.notices.clear(&self.auth_code());
        self.notices.clear(&self.wrong_model_code());
        self.notices.clear(&self.ws_fallback_code());
    }

    fn set_ws_fallback(&self) {
        self.notices.clear(&self.unreachable_code());
        self.notices.clear(&self.auth_code());
        self.notices.clear(&self.wrong_model_code());
        self.notices.raise(
            PluginNotice::warning(
                self.ws_fallback_code(),
                format!(
                    "{} ({}) WebSocket is unavailable; using HTTP polling while retrying WebSocket.",
                    self.device.name, self.device.host
                ),
            )
            .with_remedy(
                "Check that the dimmer's local WebSocket RPC endpoint (/rpc) is reachable on the network; the plugin will automatically return to WebSocket when it recovers.",
            ),
        );
    }

    fn set_offline_error(&self, err: &anyhow::Error) {
        self.notices.clear(&self.ws_fallback_code());
        let target = self.target();
        match shelly_error(err) {
            Some(ShellyError::Auth(reason)) => {
                self.notices.clear(&self.unreachable_code());
                self.notices.clear(&self.wrong_model_code());
                self.notices.raise(
                    PluginNotice::error(
                        self.auth_code(),
                        format!(
                            "Authentication failed for {} ({target}): {reason}.",
                            self.device.name
                        ),
                    )
                    .with_remedy(
                        "Set or update the device's admin password in this plugin's configuration to match the dimmer's authentication password.",
                    ),
                );
            }
            Some(ShellyError::WrongModel { detail }) => {
                self.notices.clear(&self.unreachable_code());
                self.notices.clear(&self.auth_code());
                self.notices.raise(
                    PluginNotice::error(
                        self.wrong_model_code(),
                        format!(
                            "{} ({target}) is not a supported Shelly Dimmer Gen3 ({detail}).",
                            self.device.name
                        ),
                    )
                    .with_remedy(
                        "Remove this device entry or point it at a Shelly Dimmer Gen3 (gen 3, app DimmerG3). Other Shelly models are not supported.",
                    ),
                );
            }
            _ => {
                self.notices.clear(&self.auth_code());
                self.notices.clear(&self.wrong_model_code());
                self.notices.raise(
                    PluginNotice::warning(
                        self.unreachable_code(),
                        format!("{} ({target}) is unreachable.", self.device.name),
                    )
                    .with_remedy(self.unreachable_remedy()),
                );
            }
        }
    }
}

struct ProbeTask {
    epoch: u64,
    handle: tokio::task::JoinHandle<Result<(ShellyClient, Value)>>,
}

impl ProbeTask {
    fn spawn(
        epoch: u64,
        device: config::DeviceEntry,
        broker: config::Mqtt,
        timings: Timings,
    ) -> Self {
        let handle =
            tokio::spawn(
                async move { connect_primary_with_status(&device, &broker, timings).await },
            );
        Self { epoch, handle }
    }
}

impl Drop for ProbeTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn await_probe(
    probe: &mut Option<ProbeTask>,
) -> (
    u64,
    std::result::Result<Result<(ShellyClient, Value)>, tokio::task::JoinError>,
) {
    match probe {
        Some(task) => {
            let epoch = task.epoch;
            let result = (&mut task.handle).await;
            (epoch, result)
        }
        None => std::future::pending().await,
    }
}

async fn connect_primary_with_status(
    device: &config::DeviceEntry,
    broker: &config::Mqtt,
    timings: Timings,
) -> Result<(ShellyClient, Value)> {
    let mut client = ShellyClient::connect_with_timeouts(
        device,
        broker,
        timings.connect_timeout,
        timings.rpc_timeout,
    )
    .await?;
    let state = client.status().await?;
    Ok((client, state))
}

async fn connect_http_with_status(
    device: &config::DeviceEntry,
    broker: &config::Mqtt,
    timings: Timings,
) -> Result<(ShellyClient, Value)> {
    let http = config::DeviceEntry {
        transport: config::Transport::Http,
        ..device.clone()
    };
    connect_primary_with_status(&http, broker, timings).await
}

async fn discard_offline_command(
    publisher: &DevicePublisher,
    dropped: &DroppedCommands,
    id: &str,
    cmd: &Value,
) {
    dropped.record(id, "device offline");
    let result = CommandResult::failed(
        "offline",
        "Shelly dimmer is offline; command was discarded and will not be retried.",
    )
    .for_command(cmd);
    if let Err(error) = publisher.publish_command_result(id, &result).await {
        warn!(%id, error=%format_args!("{error:#}"), "Could not publish offline command result");
    }
}

async fn drain_offline_commands(
    publisher: &DevicePublisher,
    dropped: &DroppedCommands,
    id: &str,
    commands: &mut mpsc::Receiver<Value>,
) -> bool {
    let mut queued = 0usize;
    let mut closed = false;
    loop {
        match commands.try_recv() {
            Ok(cmd) => {
                queued += 1;
                discard_offline_command(publisher, dropped, id, &cmd).await;
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                closed = true;
                break;
            }
        }
    }
    if queued > 0 {
        warn!(%id, queued, "Discarded commands received while offline");
    }
    closed
}

#[allow(clippy::too_many_arguments)]
async fn worker(
    id: String,
    device: config::DeviceEntry,
    broker: config::Mqtt,
    publisher: DevicePublisher,
    notices: PluginNotices,
    dropped: DroppedCommands,
    mut commands: mpsc::Receiver<Value>,
    timings: Timings,
) {
    let device_notices = DeviceNotices::new(&notices, &device);
    let mut delay = timings.reconnect_delay;
    loop {
        let started = Instant::now();
        let result = serve(
            &id,
            &device,
            &broker,
            &publisher,
            &device_notices,
            &dropped,
            &mut commands,
            timings,
        )
        .await;
        if commands.is_closed() {
            return;
        }
        let Err(error) = result else { return };
        device_notices.set_offline_error(&error);
        if let Err(e) = publisher.publish_availability(&id, false).await {
            warn!(%id,"Could not report offline to homeCore: {e:#}");
        }
        if permanent(&error) {
            warn!(%id,"Stopped until settings change: {error:#}");
            while let Some(cmd) = commands.recv().await {
                discard_offline_command(&publisher, &dropped, &id, &cmd).await;
            }
            return;
        }
        if started.elapsed() >= Duration::from_secs(60) {
            delay = timings.reconnect_delay;
        }
        warn!(%id,?delay,"Dimmer unavailable, retrying after delay: {error:#}");
        let sleep = tokio::time::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(300));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                cmd = commands.recv() => match cmd {
                    Some(cmd) => discard_offline_command(&publisher, &dropped, &id, &cmd).await,
                    None => return,
                }
            }
        }
    }
}

// Advance the snapshot only after homeCore accepts the publish. A broker
// failure is independent of the dimmer's connectivity.
async fn report(
    publisher: &DevicePublisher,
    id: &str,
    last: &mut Option<Value>,
    state: Value,
    cmd: Option<&Value>,
) {
    let result = if let Some(prev) = last.as_ref() {
        let patch: serde_json::Map<_, _> = state
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, v)| prev[*key] != **v)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if patch.is_empty() {
            return;
        }
        let patch = Value::Object(patch);
        match cmd {
            Some(cmd) => {
                publisher
                    .publish_state_partial_for_command(id, &patch, cmd, publisher.plugin_id())
                    .await
            }
            None => publisher.publish_state_partial(id, &patch).await,
        }
    } else {
        publisher.publish_state(id, &state).await
    };
    match result {
        Ok(()) => *last = Some(state),
        Err(error) => {
            warn!(%id,"homeCore publish failed, will retry on the next reading: {error:#}")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve(
    id: &str,
    device: &config::DeviceEntry,
    broker: &config::Mqtt,
    publisher: &DevicePublisher,
    device_notices: &DeviceNotices<'_>,
    dropped: &DroppedCommands,
    commands: &mut mpsc::Receiver<Value>,
    timings: Timings,
) -> Result<()> {
    use config::Transport;

    let (mut client, initial_state, mut fallback) = match connect_primary_with_status(
        device, broker, timings,
    )
    .await
    {
        Ok((client, state)) => (client, state, false),
        Err(error)
            if device.transport == Transport::Websocket
                && !matches!(
                    shelly_error(&error),
                    Some(ShellyError::Auth(_) | ShellyError::WrongModel { .. })
                ) =>
        {
            warn!(%id, error=%format_args!("{error:#}"), "WebSocket unavailable, using HTTP until reconnect");
            let (http_client, state) = connect_http_with_status(device, broker, timings).await?;
            (http_client, state, true)
        }
        Err(error) => return Err(error),
    };

    // Never replay a toggle or write queued while disconnected.
    if drain_offline_commands(publisher, dropped, id, commands).await {
        return Ok(());
    }

    if fallback {
        device_notices.set_ws_fallback();
    } else {
        device_notices.set_healthy();
    }
    let mut last = None;
    report(publisher, id, &mut last, initial_state, None).await;
    if let Err(e) = publisher.publish_availability(id, true).await {
        warn!(%id,"Could not report online to homeCore: {e:#}");
    }

    let now = Instant::now();
    let mut poll_deadline = now + timings.poll_interval;
    let mut refresh_deadline = now + timings.idle_refresh_interval;
    let mut probe_deadline = now + timings.ws_probe_interval;
    const MAX_PROBE_RECHECKS: u8 = 2;
    let mut rechecks = 0;
    let mut ws_probe: Option<ProbeTask> = None;
    let mut state_epoch: u64 = 0;

    loop {
        let polling = fallback || matches!(device.transport, Transport::Http | Transport::Udp);
        let tick_deadline = if polling {
            poll_deadline
        } else {
            refresh_deadline
        };

        tokio::select! {
            _ = tokio::time::sleep_until(probe_deadline), if fallback && ws_probe.is_none() => {
                rechecks = 0;
                ws_probe = Some(ProbeTask::spawn(
                    state_epoch,
                    device.clone(),
                    broker.clone(),
                    timings,
                ));
            }
            (probe_epoch, probe_result) = await_probe(&mut ws_probe), if ws_probe.is_some() => {
                ws_probe = None;
                probe_deadline = Instant::now() + timings.ws_probe_interval;
                match probe_result {
                    Ok(Ok((mut ws, candidate_status))) => {
                        if probe_epoch != state_epoch {
                            // A slow socket may lose every race to the HTTP poll.
                            // Drop it and wait for the next scheduled probe.
                            if rechecks >= MAX_PROBE_RECHECKS {
                                warn!(%id, "WebSocket status repeatedly superseded, staying on HTTP");
                                continue;
                            }
                            rechecks += 1;
                            // HTTP advanced while the candidate was being checked. Keep
                            // serving commands while revalidating the same socket.
                            ws_probe = Some(ProbeTask {
                                epoch: state_epoch,
                                handle: tokio::spawn(async move {
                                    let fresh = ws.status().await?;
                                    Ok((ws, fresh))
                                }),
                            });
                            continue;
                        }
                        client = ws;
                        fallback = false;
                        device_notices.set_healthy();
                        refresh_deadline = Instant::now() + timings.idle_refresh_interval;
                        state_epoch = state_epoch.wrapping_add(1);
                        info!(%id, "WebSocket restored");
                        report(publisher, id, &mut last, candidate_status, None).await;
                    }
                    Ok(Err(error)) => {
                        warn!(%id, error=%format_args!("{error:#}"), "WebSocket reconnect probe failed; staying on HTTP");
                    }
                    Err(error) => {
                        warn!(%id, error=%format_args!("{error:#}"), "WebSocket reconnect probe task failed; staying on HTTP");
                    }
                }
            }
            _ = tokio::time::sleep_until(tick_deadline) => {
                if polling {
                    poll_deadline = Instant::now() + timings.poll_interval;
                } else {
                    refresh_deadline = Instant::now() + timings.idle_refresh_interval;
                }
                let state = match client.status().await {
                    Ok(state) => state,
                    Err(error)
                        if device.transport == Transport::Websocket
                            && !fallback
                            && !matches!(
                                shelly_error(&error),
                                Some(ShellyError::Auth(_) | ShellyError::WrongModel { .. })
                            ) =>
                    {
                        warn!(%id, error=%format_args!("{error:#}"), "WebSocket refresh failed, switching to HTTP fallback");
                        let (http_client, state) =
                            connect_http_with_status(device, broker, timings).await?;
                        client = http_client;
                        fallback = true;
                        device_notices.set_ws_fallback();
                        let now = Instant::now();
                        poll_deadline = now + timings.poll_interval;
                        probe_deadline = now + timings.ws_probe_interval;
                        state
                    }
                    Err(error) => return Err(error),
                };
                state_epoch = state_epoch.wrapping_add(1);
                report(publisher, id, &mut last, state, None).await;
            }
            change = client.changed() => {
                let state = match change {
                    Ok(()) => match client.status().await {
                        Ok(state) => {
                            refresh_deadline = Instant::now() + timings.idle_refresh_interval;
                            state
                        }
                        Err(error)
                            if device.transport == Transport::Websocket
                                && !fallback
                                && !matches!(
                                    shelly_error(&error),
                                    Some(ShellyError::Auth(_) | ShellyError::WrongModel { .. })
                                ) =>
                        {
                            warn!(%id, error=%format_args!("{error:#}"), "WebSocket status readback failed, switching to HTTP fallback");
                            let (http_client, state) =
                                connect_http_with_status(device, broker, timings).await?;
                            client = http_client;
                            fallback = true;
                            device_notices.set_ws_fallback();
                            let now = Instant::now();
                            poll_deadline = now + timings.poll_interval;
                            probe_deadline = now + timings.ws_probe_interval;
                            state
                        }
                        Err(error) => return Err(error),
                    },
                    Err(error) if device.transport == Transport::Websocket && !fallback => {
                        warn!(%id, error=%format_args!("{error:#}"), "WebSocket disconnected, switching to HTTP fallback");
                        let (http_client, state) =
                            connect_http_with_status(device, broker, timings).await?;
                        client = http_client;
                        fallback = true;
                        device_notices.set_ws_fallback();
                        let now = Instant::now();
                        poll_deadline = now + timings.poll_interval;
                        probe_deadline = now + timings.ws_probe_interval;
                        state
                    }
                    Err(error) => return Err(error),
                };
                state_epoch = state_epoch.wrapping_add(1);
                report(publisher, id, &mut last, state, None).await;
            }
            cmd = commands.recv() => {
                let Some(cmd) = cmd else { return Ok(()) };
                let parsed = match rpc::command(&cmd) {
                    Ok(command) => command,
                    Err(error) => {
                        warn!(%id, error=%format_args!("{error:#}"), "Invalid dimmer command");
                        let result = CommandResult::failed("invalid_params", error.to_string())
                            .for_command(&cmd);
                        if let Err(pub_err) = publisher.publish_command_result(id, &result).await {
                            warn!(%id, error = %format_args!("{pub_err:#}"), "Could not publish invalid command result");
                        }
                        continue;
                    }
                };

                if let Err(error) = client.send_command(parsed).await {
                    match shelly_error(&error) {
                        Some(ShellyError::RpcRejected { .. }) => {
                            warn!(%id, error=%format_args!("{error:#}"), "Shelly rejected dimmer command");
                            let result = CommandResult::failed("rejected", error.to_string())
                                .for_command(&cmd);
                            if let Err(pub_err) =
                                publisher.publish_command_result(id, &result).await
                            {
                                warn!(%id, error = %format_args!("{pub_err:#}"), "Could not publish rejected command result");
                            }
                            continue;
                        }
                        Some(ShellyError::Auth(_)) => {
                            let result = CommandResult::failed("auth_failed", error.to_string())
                                .for_command(&cmd);
                            let _ = publisher.publish_command_result(id, &result).await;
                            return Err(error);
                        }
                        _ => {
                            // Never retry an uncertain write; report failure to homeCore and,
                            // for WebSocket, immediately fall back to HTTP for subsequent traffic.
                            warn!(%id, error=%format_args!("{error:#}"), "Command failed with uncertain outcome; not retrying");
                            let result = CommandResult::failed(
                                "unreachable",
                                format!("Command failed with uncertain outcome and was not retried: {error}"),
                            )
                            .for_command(&cmd);
                            let _ = publisher.publish_command_result(id, &result).await;

                            if device.transport == Transport::Websocket && !fallback {
                                warn!(%id, "Switching to HTTP fallback after WebSocket command failure");
                                let (http_client, state) =
                                    connect_http_with_status(device, broker, timings).await?;
                                client = http_client;
                                fallback = true;
                                device_notices.set_ws_fallback();
                                let now = Instant::now();
                                poll_deadline = now + timings.poll_interval;
                                probe_deadline = now + timings.ws_probe_interval;
                                state_epoch = state_epoch.wrapping_add(1);
                                report(publisher, id, &mut last, state, None).await;
                                continue;
                            }
                            return Err(error);
                        }
                    }
                }

                // Write succeeded; read hardware state back.
                let state = match client.status().await {
                    Ok(state) => {
                        if !polling {
                            refresh_deadline = Instant::now() + timings.idle_refresh_interval;
                        }
                        state
                    }
                    Err(error)
                        if device.transport == Transport::Websocket
                            && !fallback
                            && !matches!(
                                shelly_error(&error),
                                Some(ShellyError::Auth(_) | ShellyError::WrongModel { .. })
                            ) =>
                    {
                        warn!(%id, error=%format_args!("{error:#}"), "WebSocket readback failed after command, switching to HTTP fallback");
                        match connect_http_with_status(device, broker, timings).await {
                            Ok((http_client, state)) => {
                                client = http_client;
                                fallback = true;
                                device_notices.set_ws_fallback();
                                let now = Instant::now();
                                poll_deadline = now + timings.poll_interval;
                                probe_deadline = now + timings.ws_probe_interval;
                                state
                            }
                            Err(http_err) => {
                                let result = CommandResult::failed(
                                    "readback_failed",
                                    format!("Command sent, but status readback failed: {http_err}"),
                                )
                                .for_command(&cmd);
                                let _ = publisher.publish_command_result(id, &result).await;
                                return Err(http_err);
                            }
                        }
                    }
                    Err(error) => {
                        let result = CommandResult::failed(
                            "readback_failed",
                            format!("Command sent, but status readback failed: {error}"),
                        )
                        .for_command(&cmd);
                        let _ = publisher.publish_command_result(id, &result).await;
                        return Err(error);
                    }
                };
                state_epoch = state_epoch.wrapping_add(1);
                report(publisher, id, &mut last, state, Some(&cmd)).await;
                if let Err(error) = publisher.publish_command_result(id, &CommandResult::ok().for_command(&cmd)).await {
                    warn!(%id,"Could not confirm command to homeCore: {error:#}");
                }
            }
        }
    }
}

#[cfg(test)]
mod conformance_tests {
    use serde_json::json;

    #[test]
    fn the_declaration_follows_the_rules() {
        plugin_sdk_rs::conformance::check_all(&super::device_schema(), &super::capabilities())
            .assert_ok();
        plugin_sdk_rs::conformance::check_device_schema_json(&super::device_schema_json())
            .assert_ok();
    }

    #[test]
    fn every_writable_attribute_is_applied() {
        let samples = [("on", json!(true)), ("brightness_pct", json!(40))];
        plugin_sdk_rs::conformance::check_writables(&super::device_schema(), |name| {
            let Some((_, v)) = samples.iter().find(|(n, _)| *n == name) else {
                return false;
            };
            super::rpc::command(&json!({ name: v })).is_ok()
        })
        .assert_ok();

        for action in super::device_schema_json()["actions"]
            .as_array()
            .expect("schema JSON declares actions array")
        {
            let id = action["id"].as_str().expect("action has id");
            assert!(
                super::rpc::command(&json!({ "action": id })).is_ok(),
                "declared device action `{id}` is rejected by command parser"
            );
        }
    }

    #[test]
    fn every_action_is_both_advertised_and_routed() {
        plugin_sdk_rs::conformance::check_actions_routed(&super::capabilities(), &[]).assert_ok();
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use plugin_sdk_rs::testing::{Recorder, Sent};
    use plugin_sdk_rs::types::{with_command_change_metadata, DeviceChange};
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;
    use tokio::time::{timeout, Duration};
    use tokio_tungstenite::tungstenite::Message;

    fn fast_timings() -> Timings {
        Timings {
            connect_timeout: Duration::from_millis(500),
            rpc_timeout: Duration::from_millis(500),
            poll_interval: Duration::from_millis(80),
            idle_refresh_interval: Duration::from_secs(10),
            ws_probe_interval: Duration::from_millis(80),
            reconnect_delay: Duration::from_millis(60),
        }
    }

    #[derive(Clone)]
    enum WsMode {
        Healthy,
        RejectConnect,
        FailGetStatus,
        DropOnCommand,
        SlowConnect {
            started: Arc<Notify>,
            release: Arc<Notify>,
        },
        StaleProbe {
            started: Arc<Notify>,
            release: Arc<Notify>,
            stale_snapshot: (bool, u8),
        },
    }

    struct MockState {
        on: bool,
        brightness: u8,
        gen: u64,
        app: String,
        reject_auth: bool,
        ws_mode: WsMode,
        reject_next_set: Option<(i64, String)>,
        http_sets: usize,
        http_toggles: usize,
        ws_sets: usize,
        ws_toggles: usize,
        ws_get_status: usize,
        ws_connects: usize,
        ws_push_tx: Option<mpsc::UnboundedSender<Option<String>>>,
    }

    impl Default for MockState {
        fn default() -> Self {
            Self {
                on: false,
                brightness: 50,
                gen: 3,
                app: "DimmerG3".into(),
                reject_auth: false,
                ws_mode: WsMode::Healthy,
                reject_next_set: None,
                http_sets: 0,
                http_toggles: 0,
                ws_sets: 0,
                ws_toggles: 0,
                ws_get_status: 0,
                ws_connects: 0,
                ws_push_tx: None,
            }
        }
    }

    struct MockDimmer {
        addr: String,
        state: Arc<Mutex<MockState>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockDimmer {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl MockDimmer {
        async fn start(initial: MockState) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let state = Arc::new(Mutex::new(initial));
            let shared = Arc::clone(&state);
            let server = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let st = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let _ = handle_conn(stream, st).await;
                    });
                }
            });
            Self {
                addr,
                state,
                server,
            }
        }

        fn device(&self, transport: config::Transport) -> config::DeviceEntry {
            config::DeviceEntry {
                expected_mac: None,
                id: "hall".into(),
                name: "Hall dimmer".into(),
                host: self.addr.clone(),
                password: String::new(),
                transport,
                mqtt_topic: String::new(),
                udp_port: None,
            }
        }

        fn push_ws(&self, text: &str) {
            if let Some(tx) = self.state.lock().unwrap().ws_push_tx.as_ref() {
                let _ = tx.send(Some(text.to_string()));
            }
        }

        fn close_ws(&self) {
            if let Some(tx) = self.state.lock().unwrap().ws_push_tx.as_ref() {
                let _ = tx.send(None);
            }
        }
    }

    async fn handle_conn(stream: TcpStream, state: Arc<Mutex<MockState>>) -> Result<()> {
        let mut peek_buf = [0u8; 512];
        let n = stream.peek(&mut peek_buf).await?;
        let head = String::from_utf8_lossy(&peek_buf[..n]);
        let is_ws = head.starts_with("GET /rpc ")
            || head.to_ascii_lowercase().contains("upgrade: websocket");
        if is_ws {
            handle_ws(stream, state).await
        } else {
            handle_http(stream, state).await
        }
    }

    async fn handle_http(mut stream: TcpStream, state: Arc<Mutex<MockState>>) -> Result<()> {
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        let req = String::from_utf8_lossy(&buf[..n]);
        let first_line = req.lines().next().unwrap_or("");
        let path_and_query = first_line.split_whitespace().nth(1).unwrap_or("");
        let (path, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));
        let method = path.strip_prefix("/rpc/").unwrap_or("");

        let (status_line, extra_hdr, body) = {
            let mut st = state.lock().unwrap();
            if st.reject_auth {
                (
                    "401 Unauthorized",
                    "WWW-Authenticate: Digest realm=\"shelly\", nonce=\"n1\", algorithm=SHA-256, qop=\"auth\"\r\n",
                    "{}".to_string(),
                )
            } else {
                match method {
                    "Shelly.GetDeviceInfo" => (
                        "200 OK",
                        "",
                        json!({"mac":"AB1122334455","gen": st.gen, "app": st.app}).to_string(),
                    ),
                    "Light.GetStatus" => (
                        "200 OK",
                        "",
                        json!({"output": st.on, "brightness": st.brightness}).to_string(),
                    ),
                    "Light.Set" => {
                        st.http_sets += 1;
                        if let Some((code, msg)) = st.reject_next_set.take() {
                            (
                                "400 Bad Request",
                                "",
                                json!({"code": code, "message": msg}).to_string(),
                            )
                        } else {
                            for pair in query.split('&') {
                                if let Some((k, v)) = pair.split_once('=') {
                                    if k == "on" {
                                        st.on = v == "true";
                                    } else if k == "brightness" {
                                        if let Ok(b) = v.parse::<u8>() {
                                            st.brightness = b;
                                        }
                                    }
                                }
                            }
                            ("200 OK", "", json!({"was_on": st.on}).to_string())
                        }
                    }
                    "Light.Toggle" => {
                        st.http_toggles += 1;
                        let was_on = st.on;
                        st.on = !st.on;
                        ("200 OK", "", json!({"was_on": was_on}).to_string())
                    }
                    _ => (
                        "404 Not Found",
                        "",
                        json!({"code": 404, "message": "not found"}).to_string(),
                    ),
                }
            }
        };
        let resp = format!(
            "HTTP/1.1 {status_line}\r\n{extra_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await?;
        Ok(())
    }

    async fn handle_ws(mut stream: TcpStream, state: Arc<Mutex<MockState>>) -> Result<()> {
        let mode = {
            let mut st = state.lock().unwrap();
            st.ws_connects += 1;
            st.ws_mode.clone()
        };
        if matches!(mode, WsMode::RejectConnect) {
            let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes()).await;
            return Ok(());
        }
        let mut ws = tokio_tungstenite::accept_async(stream).await?;
        let (push_tx, mut push_rx) = mpsc::unbounded_channel::<Option<String>>();
        state.lock().unwrap().ws_push_tx = Some(push_tx);

        let mut stale_used = false;
        loop {
            tokio::select! {
                push = push_rx.recv() => {
                    match push {
                        Some(Some(text)) => {
                            ws.send(Message::text(text)).await?;
                        }
                        Some(None) | None => {
                            let _ = ws.close(None).await;
                            return Ok(());
                        }
                    }
                }
                msg = ws.next() => {
                    let Some(Ok(msg)) = msg else { return Ok(()) };
                    let Message::Text(text) = msg else { continue };
                    let req: Value = serde_json::from_str(&text)?;
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or("");

                    if method == "Shelly.GetDeviceInfo" {
                        match &mode {
                            WsMode::SlowConnect { started, release }
                            | WsMode::StaleProbe { started, release, .. } => {
                                started.notify_one();
                                release.notified().await;
                            }
                            _ => {}
                        }
                    }

                    if method == "Light.GetStatus" && stale_used {
                        if let WsMode::StaleProbe { started, release, .. } = &mode {
                            started.notify_one();
                            release.notified().await;
                        }
                    }

                    if method == "Light.GetStatus" && matches!(mode, WsMode::FailGetStatus) {
                        let _ = ws.close(None).await;
                        return Ok(());
                    }

                    if matches!(method, "Light.Toggle" | "Light.Set")
                        && matches!(mode, WsMode::DropOnCommand)
                    {
                        {
                            let mut st = state.lock().unwrap();
                            if method == "Light.Toggle" {
                                st.ws_toggles += 1;
                            } else {
                                st.ws_sets += 1;
                            }
                        }
                        let _ = ws.close(None).await;
                        return Ok(());
                    }

                    let reply = {
                        let mut st = state.lock().unwrap();
                        if st.reject_auth {
                            let challenge = json!({
                                "auth_type": "digest",
                                "nonce": "ws-nonce",
                                "nc": 1,
                                "realm": "shelly",
                                "algorithm": "SHA-256"
                            });
                            json!({"id": id, "error": {"code": 401, "message": challenge.to_string()}})
                        } else {
                            match method {
                                "Shelly.GetDeviceInfo" => {
                                    json!({"id": id, "result": {"mac":"AB1122334455","gen": st.gen, "app": st.app}})
                                }
                                "Light.GetStatus" => {
                                    st.ws_get_status += 1;
                                    if let WsMode::StaleProbe { stale_snapshot, .. } = &mode {
                                        if !stale_used {
                                            stale_used = true;
                                            json!({"id": id, "result": {"output": stale_snapshot.0, "brightness": stale_snapshot.1}})
                                        } else {
                                            json!({"id": id, "result": {"output": st.on, "brightness": st.brightness}})
                                        }
                                    } else {
                                        json!({"id": id, "result": {"output": st.on, "brightness": st.brightness}})
                                    }
                                }
                                "Light.Set" => {
                                    st.ws_sets += 1;
                                    if let Some((code, msg)) = st.reject_next_set.take() {
                                        json!({"id": id, "error": {"code": code, "message": msg}})
                                    } else {
                                        if let Some(on) = req["params"]["on"].as_bool() {
                                            st.on = on;
                                        }
                                        if let Some(b) = req["params"]["brightness"].as_u64() {
                                            st.brightness = b as u8;
                                        }
                                        json!({"id": id, "result": {"was_on": st.on}})
                                    }
                                }
                                "Light.Toggle" => {
                                    st.ws_toggles += 1;
                                    let was_on = st.on;
                                    st.on = !st.on;
                                    json!({"id": id, "result": {"was_on": was_on}})
                                }
                                _ => json!({"id": id, "error": {"code": 404, "message": "unknown"}}),
                            }
                        }
                    };
                    ws.send(Message::text(reply.to_string())).await?;
                }
            }
        }
    }

    struct RecordedLog {
        recorder: Recorder,
        items: Vec<Sent>,
        cursor: usize,
    }

    impl RecordedLog {
        fn new(recorder: Recorder) -> Self {
            Self {
                recorder,
                items: Vec::new(),
                cursor: 0,
            }
        }

        fn drain(&mut self) {
            self.items.extend(self.recorder.take());
        }

        fn reset_window(&mut self) {
            self.drain();
            self.items.clear();
            self.cursor = 0;
        }

        async fn wait_next<F>(&mut self, mut predicate: F) -> Sent
        where
            F: FnMut(&Sent) -> bool,
        {
            timeout(Duration::from_secs(2), async {
                loop {
                    self.drain();
                    while self.cursor < self.items.len() {
                        let item = self.items[self.cursor].clone();
                        self.cursor += 1;
                        if predicate(&item) {
                            return item;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("timed out waiting for recorded publish")
        }
    }

    async fn wait_for_notice<F>(notices: &PluginNotices, mut predicate: F)
    where
        F: FnMut(&[PluginNotice]) -> bool,
    {
        timeout(Duration::from_secs(2), async {
            loop {
                let current = notices.current();
                if predicate(&current) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for notice condition");
    }

    #[tokio::test]
    async fn state_reports_are_deltas_and_ignore_repeated_readings() {
        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let mut last = None;
        for level in [35, 35, 70, 70] {
            report(
                &publisher,
                "shelly.hall",
                &mut last,
                json!({"on":true,"brightness_pct":level}),
                None,
            )
            .await;
        }
        let sent = recorder.take();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].topic().ends_with("/state"));
        assert!(sent[1].topic().ends_with("/state/partial"));
        assert_eq!(sent[1].json().unwrap(), json!({"brightness_pct":70}));
    }

    #[tokio::test]
    async fn discovery_locks_identity_to_the_hardware() {
        let dimmer = MockDimmer::start(MockState::default()).await;
        let mut device = discover(
            dimmer.device(config::Transport::Http),
            config::Mqtt::default(),
            PluginNotices::test_instance(),
            fast_timings(),
        )
        .await
        .unwrap();
        assert_eq!(device.expected_mac.as_deref(), Some("ab1122334455"));
        device.expected_mac = Some("123456789abc".into());
        let error = connect_primary_with_status(&device, &config::Mqtt::default(), fast_timings())
            .await
            .err()
            .unwrap();
        assert!(permanent(&error));
    }

    #[tokio::test]
    async fn command_provenance_unsolicited_separation_and_rejected_commands() {
        let dimmer = MockDimmer::start(MockState::default()).await;
        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let notices = PluginNotices::test_instance();
        let dropped = DroppedCommands::test_instance();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let dev = dimmer.device(config::Transport::Websocket);
        let handle = tokio::spawn(worker(
            "shelly.hall".into(),
            dev,
            config::Mqtt::default(),
            publisher,
            notices.clone(),
            dropped,
            cmd_rx,
            fast_timings(),
        ));

        let mut log = RecordedLog::new(recorder);
        // Wait for initial unsolicited state + online.
        let initial_state = log
            .wait_next(|s| s.topic() == "homecore/devices/shelly/hall/state")
            .await
            .json()
            .unwrap();
        assert!(initial_state.get("_hc").is_none());
        log.wait_next(|s| {
            matches!(s, Sent::Publish { topic, payload, .. } if topic == "homecore/devices/shelly/hall/availability" && payload == b"online")
        })
        .await;

        // Send a homeCore command carrying provenance + correlation_id.
        let change = DeviceChange::homecore("rule")
            .with_actor(Some("rule-7".into()), Some("Evening lights".into()))
            .with_correlation_id(Some("corr-123".into()));
        let cmd = with_command_change_metadata(json!({"on": true, "brightness_pct": 75}), &change);
        cmd_tx.send(cmd).await.unwrap();

        let cmd_state = log
            .wait_next(|s| {
                s.topic() == "homecore/devices/shelly/hall/state/partial"
                    && s.json()
                        .is_some_and(|v| v["on"] == true && v["brightness_pct"] == 75)
            })
            .await
            .json()
            .unwrap();
        assert_eq!(cmd_state["correlation_id"], "corr-123");
        assert_eq!(cmd_state["_hc"]["change"]["source"], "rule");
        assert_eq!(cmd_state["_hc"]["change"]["actor_id"], "rule-7");

        cmd_tx
            .send(json!({"on":true,"_hc":{"command_id":"noop"}}))
            .await
            .unwrap();
        log.wait_next(|s| {
            s.topic().ends_with("/cmd/result")
                && s.json()
                    .is_some_and(|v| v["ok"] == true && v["command_id"] == "noop")
        })
        .await;
        // Trigger physical change over WS -> unsolicited state must NOT inherit command provenance.
        {
            let mut st = dimmer.state.lock().unwrap();
            st.on = false;
            st.brightness = 75;
        }
        dimmer.push_ws(r#"{"method":"NotifyStatus","params":{"light:0":{"output":false}}}"#);
        let unsolicited = log
            .wait_next(|s| {
                s.topic() == "homecore/devices/shelly/hall/state/partial"
                    && s.json().is_some_and(|v| v["on"] == false)
            })
            .await
            .json()
            .unwrap();
        assert!(unsolicited.get("_hc").is_none());
        assert!(unsolicited.get("correlation_id").is_none());

        // Invalid command publishes cmd/result invalid_params and keeps session alive.
        cmd_tx
            .send(json!({"brightness_pct": 150, "_hc": {"command_id": "cmd-bad"}}))
            .await
            .unwrap();
        let bad_res = log
            .wait_next(|s| {
                s.topic() == "homecore/devices/shelly/hall/cmd/result"
                    && s.json().is_some_and(|v| v["command_id"] == "cmd-bad")
            })
            .await
            .json()
            .unwrap();
        assert_eq!(bad_res["ok"], false);
        assert_eq!(bad_res["code"], "invalid_params");

        // Device RPC rejection (-109) publishes cmd/result rejected with safe message, keeps session alive.
        dimmer.state.lock().unwrap().reject_next_set = Some((-109, "Output not calibrated".into()));
        cmd_tx
            .send(json!({"on": true, "_hc": {"command_id": "cmd-rej"}}))
            .await
            .unwrap();
        let rej_res = log
            .wait_next(|s| {
                s.topic() == "homecore/devices/shelly/hall/cmd/result"
                    && s.json().is_some_and(|v| v["command_id"] == "cmd-rej")
            })
            .await
            .json()
            .unwrap();
        assert_eq!(rej_res["ok"], false);
        assert_eq!(rej_res["code"], "rejected");
        assert!(rej_res["message"]
            .as_str()
            .unwrap()
            .contains("Output not calibrated"));

        // Follow-up command still works on the same healthy session (no offline emitted).
        cmd_tx.send(json!({"on": true})).await.unwrap();
        log.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["on"] == true)
        })
        .await;
        log.drain();
        assert!(!log.items.iter().any(|s| matches!(
            s,
            Sent::Publish { topic, payload, .. }
            if topic == "homecore/devices/shelly/hall/availability" && payload == b"offline"
        )));

        drop(cmd_tx);
        timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn offline_commands_are_discarded_and_reported_without_replay() {
        // Reserve an unused port so initial connect immediately fails (unreachable).
        let temp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = temp_listener.local_addr().unwrap();
        drop(temp_listener);

        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let notices = PluginNotices::test_instance();
        let dropped = DroppedCommands::test_instance();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let dev = config::DeviceEntry {
            expected_mac: None,
            id: "hall".into(),
            name: "Hall dimmer".into(),
            host: addr.to_string(),
            password: String::new(),
            transport: config::Transport::Http,
            mqtt_topic: String::new(),
            udp_port: None,
        };
        let handle = tokio::spawn(worker(
            "shelly.hall".into(),
            dev,
            config::Mqtt::default(),
            publisher,
            notices.clone(),
            dropped.clone(),
            cmd_rx,
            fast_timings(),
        ));

        let mut log = RecordedLog::new(recorder);
        wait_for_notice(&notices, |ns| {
            ns.iter()
                .any(|n| n.code == "shelly_unreachable_hall" && n.remedy.is_some())
        })
        .await;

        cmd_tx
            .send(json!({"action": "toggle", "_hc": {"command_id": "offline-1"}}))
            .await
            .unwrap();
        let res = log
            .wait_next(|s| {
                s.topic() == "homecore/devices/shelly/hall/cmd/result"
                    && s.json().is_some_and(|v| v["command_id"] == "offline-1")
            })
            .await
            .json()
            .unwrap();
        assert_eq!(res["ok"], false);
        assert_eq!(res["code"], "offline");
        assert!(dropped.count() >= 1);

        // Bind a healthy server on the same port and confirm recovery clears notice without replaying toggle.
        let listener = TcpListener::bind(addr).await.unwrap();
        let state = Arc::new(Mutex::new(MockState::default()));
        let shared = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&shared);
                tokio::spawn(async move {
                    let _ = handle_conn(stream, st).await;
                });
            }
        });

        log.wait_next(|s| {
            matches!(s, Sent::Publish { topic, payload, .. } if topic == "homecore/devices/shelly/hall/availability" && payload == b"online")
        })
        .await;
        wait_for_notice(&notices, |ns| {
            !ns.iter().any(|n| n.code == "shelly_unreachable_hall")
        })
        .await;
        assert_eq!(state.lock().unwrap().http_toggles, 0);

        drop(cmd_tx);
        timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        srv.abort();
    }

    #[tokio::test]
    async fn dispatch_command_reports_busy_not_found_and_closed() {
        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let dropped = DroppedCommands::test_instance();
        let (tx_full, _rx_full) = mpsc::channel(1);
        tx_full.try_send(json!({"on": true})).unwrap();
        let (tx_closed, rx_closed) = mpsc::channel(1);
        drop(rx_closed);

        let mut routes = HashMap::new();
        routes.insert("shelly.busy".into(), tx_full);
        routes.insert("shelly.closed".into(), tx_closed);

        dispatch_command(
            &routes,
            &publisher,
            &dropped,
            "shelly.busy",
            json!({"on": false, "_hc": {"command_id": "c-busy"}}),
        )
        .await;
        dispatch_command(
            &routes,
            &publisher,
            &dropped,
            "shelly.missing",
            json!({"on": false, "_hc": {"command_id": "c-missing"}}),
        )
        .await;
        dispatch_command(
            &routes,
            &publisher,
            &dropped,
            "shelly.closed",
            json!({"on": false, "_hc": {"command_id": "c-closed"}}),
        )
        .await;

        assert_eq!(dropped.count(), 3);
        let mut log = RecordedLog::new(recorder);
        let busy_res = log
            .wait_next(|s| s.topic() == "homecore/devices/shelly/busy/cmd/result")
            .await
            .json()
            .unwrap();
        assert_eq!(busy_res["code"], "busy");
        assert_eq!(busy_res["command_id"], "c-busy");

        log.drain();
        assert!(log.items.iter().any(|s| {
            s.topic() == "homecore/devices/shelly/missing/cmd/result"
                && s.json()
                    .is_some_and(|v| v["code"] == "not_found" && v["command_id"] == "c-missing")
        }));
        assert!(log.items.iter().any(|s| {
            s.topic() == "homecore/devices/shelly/closed/cmd/result"
                && s.json()
                    .is_some_and(|v| v["code"] == "offline" && v["command_id"] == "c-closed")
        }));
    }

    #[tokio::test]
    async fn ws_initial_get_status_failure_falls_back_to_http_without_offline() {
        let dimmer = MockDimmer::start(MockState {
            ws_mode: WsMode::FailGetStatus,
            ..Default::default()
        })
        .await;
        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let notices = PluginNotices::test_instance();
        let dropped = DroppedCommands::test_instance();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let handle = tokio::spawn(worker(
            "shelly.hall".into(),
            dimmer.device(config::Transport::Websocket),
            config::Mqtt::default(),
            publisher,
            notices.clone(),
            dropped,
            cmd_rx,
            fast_timings(),
        ));

        let mut log = RecordedLog::new(recorder);
        log.wait_next(|s| {
            matches!(s, Sent::Publish { topic, payload, .. } if topic == "homecore/devices/shelly/hall/availability" && payload == b"online")
        })
        .await;
        wait_for_notice(&notices, |ns| {
            ns.iter()
                .any(|n| n.code == "shelly_ws_fallback_hall" && n.remedy.is_some())
        })
        .await;

        cmd_tx.send(json!({"brightness_pct": 40})).await.unwrap();
        log.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["brightness_pct"] == 40)
        })
        .await;
        log.drain();
        assert!(!log.items.iter().any(|s| matches!(
            s,
            Sent::Publish { topic, payload, .. }
            if topic == "homecore/devices/shelly/hall/availability" && payload == b"offline"
        )));

        drop(cmd_tx);
        timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn established_ws_disconnect_and_uncertain_command_fallback_without_retry_or_offline() {
        // Part 1: established WS disconnects while idle -> immediate HTTP fallback without offline.
        let dimmer = MockDimmer::start(MockState::default()).await;
        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let notices = PluginNotices::test_instance();
        let dropped = DroppedCommands::test_instance();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let mut timings = fast_timings();
        timings.ws_probe_interval = Duration::from_secs(10); // stay on HTTP while checking
        let handle = tokio::spawn(worker(
            "shelly.hall".into(),
            dimmer.device(config::Transport::Websocket),
            config::Mqtt::default(),
            publisher,
            notices.clone(),
            dropped,
            cmd_rx,
            timings,
        ));

        let mut log = RecordedLog::new(recorder);
        log.wait_next(|s| {
            matches!(s, Sent::Publish { topic, payload, .. } if topic == "homecore/devices/shelly/hall/availability" && payload == b"online")
        })
        .await;
        assert!(notices.current().is_empty());

        dimmer.state.lock().unwrap().ws_mode = WsMode::RejectConnect;
        dimmer.close_ws();

        wait_for_notice(&notices, |ns| {
            ns.iter().any(|n| n.code == "shelly_ws_fallback_hall")
        })
        .await;
        cmd_tx.send(json!({"on": true})).await.unwrap();
        log.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["on"] == true)
        })
        .await;
        log.drain();
        assert!(!log.items.iter().any(|s| matches!(
            s,
            Sent::Publish { topic, payload, .. }
            if topic == "homecore/devices/shelly/hall/availability" && payload == b"offline"
        )));
        assert_eq!(dimmer.state.lock().unwrap().http_sets, 1);
        drop(cmd_tx);
        timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        // Part 2: WS drops during Light.Toggle -> uncertain write is NEVER retried over HTTP.
        let dimmer2 = MockDimmer::start(MockState {
            ws_mode: WsMode::DropOnCommand,
            ..Default::default()
        })
        .await;
        let (publisher2, recorder2) = DevicePublisher::recording("plugin.shelly");
        let notices2 = PluginNotices::test_instance();
        let dropped2 = DroppedCommands::test_instance();
        let (cmd_tx2, cmd_rx2) = mpsc::channel(16);
        let handle2 = tokio::spawn(worker(
            "shelly.hall".into(),
            dimmer2.device(config::Transport::Websocket),
            config::Mqtt::default(),
            publisher2,
            notices2.clone(),
            dropped2,
            cmd_rx2,
            timings,
        ));

        let mut log2 = RecordedLog::new(recorder2);
        log2.wait_next(|s| {
            matches!(s, Sent::Publish { topic, payload, .. } if topic == "homecore/devices/shelly/hall/availability" && payload == b"online")
        })
        .await;
        cmd_tx2
            .send(json!({"action": "toggle", "_hc": {"command_id": "uncertain-toggle"}}))
            .await
            .unwrap();

        let fail_res = log2
            .wait_next(|s| {
                s.topic() == "homecore/devices/shelly/hall/cmd/result"
                    && s.json()
                        .is_some_and(|v| v["command_id"] == "uncertain-toggle")
            })
            .await
            .json()
            .unwrap();
        assert_eq!(fail_res["ok"], false);
        wait_for_notice(&notices2, |ns| {
            ns.iter().any(|n| n.code == "shelly_ws_fallback_hall")
        })
        .await;

        // Follow-up HTTP command succeeds; uncertain toggle was NEVER sent over HTTP.
        cmd_tx2.send(json!({"brightness_pct": 80})).await.unwrap();
        log2.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["brightness_pct"] == 80)
        })
        .await;
        assert_eq!(dimmer2.state.lock().unwrap().ws_toggles, 1);
        assert_eq!(dimmer2.state.lock().unwrap().http_toggles, 0);
        log2.drain();
        assert!(!log2.items.iter().any(|s| matches!(
            s,
            Sent::Publish { topic, payload, .. }
            if topic == "homecore/devices/shelly/hall/availability" && payload == b"offline"
        )));

        drop(cmd_tx2);
        timeout(Duration::from_secs(2), handle2)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn ws_probe_nonblocking_validates_status_avoids_stale_state_and_recovers() {
        let slow_started = Arc::new(Notify::new());
        let slow_release = Arc::new(Notify::new());
        let dimmer = MockDimmer::start(MockState {
            on: false,
            brightness: 20,
            ws_mode: WsMode::RejectConnect,
            ..Default::default()
        })
        .await;
        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let notices = PluginNotices::test_instance();
        let dropped = DroppedCommands::test_instance();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let mut timings = fast_timings();
        timings.ws_probe_interval = Duration::from_millis(60);
        timings.poll_interval = Duration::from_secs(5);
        timings.connect_timeout = Duration::from_secs(2);
        timings.rpc_timeout = Duration::from_secs(2);

        let handle = tokio::spawn(worker(
            "shelly.hall".into(),
            dimmer.device(config::Transport::Websocket),
            config::Mqtt::default(),
            publisher,
            notices.clone(),
            dropped,
            cmd_rx,
            timings,
        ));

        let mut log = RecordedLog::new(recorder);
        log.wait_next(|s| {
            matches!(s, Sent::Publish { topic, payload, .. } if topic == "homecore/devices/shelly/hall/availability" && payload == b"online")
        })
        .await;
        wait_for_notice(&notices, |ns| {
            ns.iter().any(|n| n.code == "shelly_ws_fallback_hall")
        })
        .await;

        // 1. Slow WS probe must NOT block HTTP commands AND must fire even under steady traffic.
        dimmer.state.lock().unwrap().ws_mode = WsMode::SlowConnect {
            started: Arc::clone(&slow_started),
            release: Arc::clone(&slow_release),
        };
        // Send commands faster than ws_probe_interval (every 20ms) until the probe starts!
        timeout(Duration::from_secs(2), async {
            let mut b = 21u64;
            loop {
                tokio::select! {
                    _ = slow_started.notified() => break,
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        let _ = cmd_tx.send(json!({"brightness_pct": b})).await;
                        b = if b < 30 { b + 1 } else { 21 };
                    }
                }
            }
        })
        .await
        .expect("WS probe should fire independently of command traffic");

        // While slow WS probe is stalled, an HTTP command must complete quickly.
        let started_cmd = Instant::now();
        cmd_tx.send(json!({"brightness_pct": 55})).await.unwrap();
        log.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["brightness_pct"] == 55)
        })
        .await;
        assert!(
            started_cmd.elapsed() < Duration::from_millis(300),
            "HTTP command was blocked by in-flight WS probe"
        );

        // Close the slow probe so it fails, and test FailGetStatus before StaleProbe.
        dimmer.state.lock().unwrap().ws_mode = WsMode::FailGetStatus;
        dimmer.close_ws();
        slow_release.notify_one();

        // Wait for at least one FailGetStatus probe attempt, confirm still on HTTP fallback.
        let before_connects = dimmer.state.lock().unwrap().ws_connects;
        timeout(Duration::from_secs(2), async {
            loop {
                if dimmer.state.lock().unwrap().ws_connects > before_connects {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(notices
            .current()
            .iter()
            .any(|n| n.code == "shelly_ws_fallback_hall"));

        // 2. StaleProbe: probe starts while state is old, HTTP command updates state to on=true, brightness=85,
        // then probe completes returning stale (false, 20) on its first Light.GetStatus -> worker MUST
        // re-read Light.GetStatus on WS and NEVER publish stale (false, 20)!
        let stale_started = Arc::new(Notify::new());
        let stale_release = Arc::new(Notify::new());
        {
            let mut st = dimmer.state.lock().unwrap();
            st.ws_get_status = 0;
            st.ws_mode = WsMode::StaleProbe {
                started: Arc::clone(&stale_started),
                release: Arc::clone(&stale_release),
                stale_snapshot: (false, 20),
            };
        }
        timeout(Duration::from_secs(2), stale_started.notified())
            .await
            .expect("stale probe started");

        // Run HTTP command while candidate WS probe is in flight.
        log.reset_window();
        cmd_tx
            .send(json!({"on": true, "brightness_pct": 85}))
            .await
            .unwrap();
        log.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["brightness_pct"] == 85)
        })
        .await;

        // Release the probe so it finishes with its stale candidate status -> worker must re-read fresh status.
        stale_release.notify_one();
        timeout(Duration::from_secs(2), stale_started.notified())
            .await
            .expect("candidate status recheck started");
        cmd_tx.send(json!({"brightness_pct": 87})).await.unwrap();
        timeout(
            Duration::from_millis(750),
            log.wait_next(|s| {
                s.topic() == "homecore/devices/shelly/hall/state/partial"
                    && s.json().is_some_and(|v| v["brightness_pct"] == 87)
            }),
        )
        .await
        .expect("candidate recheck blocked HTTP command");
        stale_release.notify_one();
        // Supersede the second recheck too. The worker must retire this
        // socket and recover on a new connection instead of polling forever.
        timeout(Duration::from_secs(2), stale_started.notified())
            .await
            .expect("second recheck started");
        cmd_tx.send(json!({"brightness_pct": 89})).await.unwrap();
        log.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["brightness_pct"] == 89)
        })
        .await;
        let previous_connections = {
            let mut st = dimmer.state.lock().unwrap();
            st.ws_mode = WsMode::Healthy;
            st.ws_connects
        };
        let released = Instant::now();
        stale_release.notify_one();
        wait_for_notice(&notices, |ns| {
            !ns.iter().any(|n| n.code == "shelly_ws_fallback_hall")
        })
        .await;
        log.drain();

        assert!(dimmer.state.lock().unwrap().ws_connects > previous_connections);
        assert!(released.elapsed() >= timings.ws_probe_interval);

        // Verify stale state (on: false, brightness_pct: 20) was NEVER published after the HTTP command!
        for item in &log.items {
            if item.topic() == "homecore/devices/shelly/hall/state/partial" {
                let v = item.json().unwrap();
                assert!(
                    !(v["on"] == false && v["brightness_pct"] == 20),
                    "published stale candidate state on promotion: {v}"
                );
            }
        }
        assert!(
            dimmer.state.lock().unwrap().ws_get_status >= 2,
            "worker must re-read Light.GetStatus on candidate WS after concurrent HTTP state change"
        );

        // Verify WS push notifications work on the restored WS session.
        dimmer.state.lock().unwrap().brightness = 90;
        dimmer.push_ws(r#"{"method":"NotifyStatus","params":{"light:0":{"brightness":90}}}"#);
        log.wait_next(|s| {
            s.topic() == "homecore/devices/shelly/hall/state/partial"
                && s.json().is_some_and(|v| v["brightness_pct"] == 90)
        })
        .await;

        drop(cmd_tx);
        timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn notices_raise_and_clear_for_auth_and_wrong_model_without_leaking_secrets() {
        let dimmer = MockDimmer::start(MockState {
            gen: 2,
            app: "Plus1".into(),
            ..Default::default()
        })
        .await;
        let (publisher, _recorder) = DevicePublisher::recording("plugin.shelly");
        let notices = PluginNotices::test_instance();
        let dropped = DroppedCommands::test_instance();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let mut dev = dimmer.device(config::Transport::Websocket);
        dev.password = "super-secret-device-pw".into();

        let handle = tokio::spawn(worker(
            "shelly.hall".into(),
            dev,
            config::Mqtt::default(),
            publisher,
            notices.clone(),
            dropped,
            cmd_rx,
            fast_timings(),
        ));

        // 1. Wrong model raises wrong_model notice with remedy.
        wait_for_notice(&notices, |ns| {
            ns.iter()
                .any(|n| n.code == "shelly_wrong_model_hall" && n.remedy.is_some())
        })
        .await;

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(dimmer.state.lock().unwrap().ws_connects, 1);
        drop(cmd_tx);
        handle.await.unwrap();
        let restart = || {
            let (tx, rx) = mpsc::channel(16);
            let (publisher, _recorder) = DevicePublisher::recording("plugin.shelly");
            let mut device = dimmer.device(config::Transport::Websocket);
            device.password = "super-secret-device-pw".into();
            let task = tokio::spawn(worker(
                "shelly.hall".into(),
                device,
                config::Mqtt::default(),
                publisher,
                notices.clone(),
                DroppedCommands::test_instance(),
                rx,
                fast_timings(),
            ));
            (tx, task)
        };
        // 2. Switch to auth failure -> replaces wrong_model notice with auth_failed, never leaks password.
        {
            let mut st = dimmer.state.lock().unwrap();
            st.gen = 3;
            st.app = "DimmerG3".into();
            st.reject_auth = true;
        }
        let (cmd_tx, handle) = restart();
        wait_for_notice(&notices, |ns| {
            ns.iter()
                .any(|n| n.code == "shelly_auth_failed_hall" && n.remedy.is_some())
                && !ns.iter().any(|n| n.code == "shelly_wrong_model_hall")
        })
        .await;
        let serialized_notices = serde_json::to_string(&notices.current()).unwrap();
        assert!(
            !serialized_notices.contains("super-secret-device-pw"),
            "notice leaked password: {serialized_notices}"
        );

        // 3. Fix auth -> clears all notices.
        drop(cmd_tx);
        handle.await.unwrap();
        dimmer.state.lock().unwrap().reject_auth = false;
        let (cmd_tx, handle) = restart();
        wait_for_notice(&notices, |ns| ns.is_empty()).await;

        drop(cmd_tx);
        timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stopping_worker_aborts_in_flight_ws_probe_without_orphan_task() {
        let slow_started = Arc::new(Notify::new());
        let slow_release = Arc::new(Notify::new());
        let dimmer = MockDimmer::start(MockState {
            ws_mode: WsMode::RejectConnect,
            ..Default::default()
        })
        .await;
        let (publisher, recorder) = DevicePublisher::recording("plugin.shelly");
        let notices = PluginNotices::test_instance();
        let dropped = DroppedCommands::test_instance();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let mut timings = fast_timings();
        timings.ws_probe_interval = Duration::from_millis(40);
        timings.connect_timeout = Duration::from_secs(5);
        timings.rpc_timeout = Duration::from_secs(5);

        let handle = tokio::spawn(worker(
            "shelly.hall".into(),
            dimmer.device(config::Transport::Websocket),
            config::Mqtt::default(),
            publisher,
            notices.clone(),
            dropped,
            cmd_rx,
            timings,
        ));

        let mut log = RecordedLog::new(recorder);
        log.wait_next(|s| {
            matches!(s, Sent::Publish { topic, payload, .. } if topic == "homecore/devices/shelly/hall/availability" && payload == b"online")
        })
        .await;

        dimmer.state.lock().unwrap().ws_mode = WsMode::SlowConnect {
            started: Arc::clone(&slow_started),
            release: Arc::clone(&slow_release),
        };
        timeout(Duration::from_secs(2), slow_started.notified())
            .await
            .expect("probe should be in flight");

        // Closing the command channel while the probe is stalled must abort the probe
        // immediately rather than waiting for the 5s RPC timeout or leaking the task.
        let stop_started = Instant::now();
        drop(cmd_tx);
        timeout(Duration::from_millis(500), handle)
            .await
            .expect("worker must exit promptly without waiting for stalled WS probe")
            .unwrap();
        assert!(stop_started.elapsed() < Duration::from_millis(300));
    }
}
