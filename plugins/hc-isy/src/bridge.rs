//! Bridge between the ISY/IoX controller and homeCore MQTT.
//!
//! # Flow
//!
//! 1. SDK handles MQTT connection; commands arrive via `mpsc` channel
//! 2. Fetch all ISY nodes + full status via REST
//! 3. Register every enabled node with homeCore, publish initial state
//! 4. Connect WebSocket to ISY `/rest/subscribe`
//! 5. Event loop:
//!    - ISY WS event → translate → `DevicePublisher::publish_state_partial`
//!    - homeCore cmd  → translate → ISY REST command (via reqwest)
//! 6. When the connection drops or cannot be made, mark every device
//!    unavailable, raise a notice, and reconnect in this process with
//!    exponential backoff (see [`Backoff`]). A reconnect runs steps 2 to 4
//!    again, which resyncs every device's state.
//!
//! The one failure that is not retried here is a refused login: the same
//! credentials will be refused again, so [`Bridge::run`] returns an error and
//! the plugin exits non-zero for core to restart it with its own backoff.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{CommandResult, DevicePublisher, PluginNotices};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue},
};
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::device::{
    classify_node, cmd_to_isy, event_to_patch, node_to_state, thermostat_problem, DeviceKind,
    IsyCmd, NodeContext,
};
use crate::isy::{
    addr_to_local_id, is_auth_refused, is_auth_status, parse_event_xml, AuthRefused, IsyClient,
};

/// First wait before reconnecting.
pub const BASE_BACKOFF: Duration = Duration::from_secs(2);
/// Longest wait between attempts.
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How long a connection must stay up before the next drop is treated as a
/// fresh problem and the wait starts over at [`BASE_BACKOFF`].
pub const STABLE_AFTER: Duration = Duration::from_secs(60);

/// How long a WebSocket may stay silent before it is treated as dropped,
/// when the controller has not yet said how often it sends heartbeats.
pub const DEFAULT_SILENCE: Duration = Duration::from_secs(300);
/// Heartbeats that may go missing in a row before the connection is
/// treated as dropped, once the interval is known.
pub const MISSED_HEARTBEATS: u32 = 3;
/// Bounds on the silence window, whatever interval the controller reports.
pub const MIN_SILENCE: Duration = Duration::from_secs(60);
pub const MAX_SILENCE: Duration = Duration::from_secs(900);
/// How long connecting and the WebSocket upgrade may take. A controller that
/// accepts the connection and never answers the upgrade otherwise holds the
/// session there for ever, with no liveness deadline running yet.
pub const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Liveness: a WebSocket can stay open while nothing comes over it
// ---------------------------------------------------------------------------

/// When the subscription last said anything, and how long it may stay quiet.
///
/// The ISY sends a heartbeat (`_0`) whose action is the seconds until the
/// next one. A socket that stays open but goes quiet would otherwise leave
/// every device showing stale state with nothing said about it.
#[derive(Debug, Clone)]
pub struct Liveness {
    last_heard: Instant,
    heartbeat: Option<Duration>,
}

impl Liveness {
    pub fn new(now: Instant) -> Self {
        Self {
            last_heard: now,
            heartbeat: None,
        }
    }

    /// Anything arrived (an event, a heartbeat, a ping).
    pub fn heard(&mut self, now: Instant) {
        self.last_heard = now;
    }

    /// The controller said how long until its next heartbeat.
    pub fn heartbeat_every(&mut self, interval: Duration) {
        self.heartbeat = Some(interval);
    }

    /// How long the socket may stay silent: [`MISSED_HEARTBEATS`] heartbeat
    /// intervals within [`MIN_SILENCE`] and [`MAX_SILENCE`], or
    /// [`DEFAULT_SILENCE`] while the interval is unknown.
    pub fn window(&self) -> Duration {
        match self.heartbeat {
            Some(every) => (every * MISSED_HEARTBEATS).clamp(MIN_SILENCE, MAX_SILENCE),
            None => DEFAULT_SILENCE,
        }
    }

    /// When the socket counts as dropped if nothing arrives first.
    pub fn deadline(&self) -> Instant {
        self.last_heard + self.window()
    }

    /// True once the socket has been silent for longer than the window.
    pub fn is_silent(&self, now: Instant) -> bool {
        now >= self.deadline()
    }
}

// ---------------------------------------------------------------------------
// Reconnect backoff
// ---------------------------------------------------------------------------

/// Exponential backoff between connection attempts: `base`, doubling up to
/// `max`, back to `base` once a connection has stayed up for `stable`.
#[derive(Debug, Clone)]
pub struct Backoff {
    base: Duration,
    max: Duration,
    stable: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(base: Duration, max: Duration, stable: Duration) -> Self {
        Self {
            base,
            max: max.max(base),
            stable,
            next: base,
        }
    }

    /// The wait before the next attempt, given how long the connection that
    /// just ended was up (`None` if it never came up). Advances the backoff.
    pub fn after_session(&mut self, up_for: Option<Duration>) -> Duration {
        if up_for.is_some_and(|d| d >= self.stable) {
            self.next = self.base;
        }
        let wait = self.next;
        self.next = (self.next * 2).min(self.max);
        wait
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(BASE_BACKOFF, MAX_BACKOFF, STABLE_AFTER)
    }
}

// ---------------------------------------------------------------------------
// Device registry
// ---------------------------------------------------------------------------

/// The device id for an ISY address: `isy.13_a6_99_1`. `None` for an address
/// that makes no valid local id.
fn device_id_of(publisher: &DevicePublisher, addr: &str) -> Option<String> {
    publisher.device_id(&addr_to_local_id(addr)?).ok()
}

/// Everything needed to translate between homeCore device IDs and ISY.
struct Registry {
    /// device_id → device kind
    kinds: HashMap<String, DeviceKind>,
    /// device_id → original ISY address (for REST commands)
    addrs: HashMap<String, String>,
    /// device_id → the scales its values arrive in and its last level, kept
    /// current from its events (commands need them).
    ctxs: HashMap<String, NodeContext>,
}

// ---------------------------------------------------------------------------
// Public struct
// ---------------------------------------------------------------------------

pub struct Bridge {
    pub config: Config,
    pub publisher: DevicePublisher,
    pub cmd_rx: mpsc::Receiver<(String, Value)>,
    /// What the operator sees on the plugin page when the controller is not
    /// answering, so an outage shows there and not only in the log.
    pub notices: PluginNotices,
}

/// What [`run_once`] learned about the session, whatever way it ended.
#[derive(Default)]
struct Session {
    /// When the WebSocket came up, if it did.
    connected_at: Option<Instant>,
}

impl Bridge {
    /// Run until the plugin cannot continue. Dropped and failed connections
    /// are retried here, forever, with backoff. Returns `Ok` only when
    /// homeCore's command channel closes (the plugin is stopping) and `Err`
    /// when the controller refuses the login.
    pub async fn run(mut self) -> Result<()> {
        // No address: nothing to connect to. The notice raised at startup
        // says so; wait here rather than retry a host of "" forever.
        if self.config.isy.host.trim().is_empty() {
            while let Some((device_id, _)) = self.cmd_rx.recv().await {
                warn!(
                    device_id,
                    "Dropped a command for {device_id}: no ISY/IoX controller address is set ([isy].host is empty), so there is nowhere to send it. Set the address in this plugin's configuration"
                );
                report(
                    &self.publisher,
                    &device_id,
                    &CommandResult::failed(
                        "not_configured",
                        "No ISY/IoX controller address is set, so the command wasn't sent.",
                    ),
                )
                .await;
            }
            return Ok(());
        }

        // Every device registered so far, so a drop can mark them all
        // unavailable. Kept across sessions.
        let mut known: Vec<String> = Vec::new();
        let mut backoff = Backoff::default();
        loop {
            let mut session = Session::default();
            let ended = run_once(
                &self.config,
                &self.publisher,
                &mut self.cmd_rx,
                &self.notices,
                &mut known,
                &mut session,
            )
            .await;
            let up_for = session.connected_at.map(|at| at.elapsed());

            let why = match ended {
                Ok(SessionEnd::Stopping) => {
                    info!(
                        host = %self.config.isy.host,
                        "Stopping the bridge to the ISY/IoX controller at {}: homeCore's command channel closed. Its {} devices are marked unavailable",
                        self.config.isy.host,
                        known.len()
                    );
                    self.mark_unavailable(&known).await;
                    return Ok(());
                }
                Ok(SessionEnd::Dropped(why)) => anyhow!(why),
                Err(e) => e,
            };

            self.mark_unavailable(&known).await;

            if is_auth_refused(&why) {
                error!(
                    error = %why,
                    host = %self.config.isy.host,
                    "The ISY/IoX controller at {} refused the username and password: {why:#}. \
                     Its devices are marked unavailable and hc-isy exits so homeCore restarts it; \
                     check [isy].username and [isy].password",
                    self.config.isy.host
                );
                self.notices.clear("controller_unreachable");
                self.notices.raise(
                    PluginNotice::error(
                        "auth_refused",
                        format!(
                            "The ISY/IoX controller at {} refused the username and \
                             password, so every Insteon and Z-Wave device it serves is \
                             unavailable.",
                            self.config.isy.host
                        ),
                    )
                    .with_remedy(
                        "Check [isy].username and [isy].password under Configuration. \
                         The account needs REST access on the controller. homeCore \
                         restarts the plugin and tries again.",
                    ),
                );
                return Err(why);
            }

            let wait = backoff.after_session(up_for);
            match up_for {
                Some(up) => warn!(
                    reason = %format!("{why:#}"),
                    up_secs = up.as_secs(),
                    retry_secs = wait.as_secs(),
                    host = %self.config.isy.host,
                    "Lost the connection to the ISY/IoX controller at {} after {} s: {why:#}. \
                     Its devices are marked unavailable; reconnecting in {} s",
                    self.config.isy.host,
                    up.as_secs(),
                    wait.as_secs()
                ),
                None => error!(
                    error = %format!("{why:#}"),
                    retry_secs = wait.as_secs(),
                    host = %self.config.isy.host,
                    "Cannot reach the ISY/IoX controller at {}: {why:#}. Its devices stay \
                     unavailable; trying again in {} s. Check it is powered and on the network, \
                     and that [isy].host and port are right",
                    self.config.isy.host,
                    wait.as_secs()
                ),
            }
            let what = if up_for.is_some() {
                "Lost the connection to"
            } else {
                "Cannot reach"
            };
            self.notices.raise(
                PluginNotice::error(
                    "controller_unreachable",
                    format!(
                        "{what} the ISY/IoX controller at {} ({why}). Every Insteon and \
                         Z-Wave device it serves is unavailable until it comes back. \
                         Trying again in {} s.",
                        self.config.isy.host,
                        wait.as_secs()
                    ),
                )
                .with_remedy(
                    "Check the controller is powered and on the network, and that \
                     [isy].host and port are right.",
                ),
            );

            if self.wait(wait).await {
                info!(
                    host = %self.config.isy.host,
                    "Stopping the bridge to the ISY/IoX controller at {}: homeCore's command channel closed while waiting to reconnect",
                    self.config.isy.host
                );
                return Ok(());
            }
        }
    }

    /// Wait out a backoff, dropping (and saying so) every command that
    /// arrives meanwhile. True when homeCore's command channel closed.
    async fn wait(&mut self, delay: Duration) -> bool {
        let until = tokio::time::sleep(delay);
        tokio::pin!(until);
        loop {
            tokio::select! {
                _ = &mut until => return false,
                cmd = self.cmd_rx.recv() => match cmd {
                    Some((device_id, _)) => {
                        warn!(
                            device_id,
                            "Dropped a command for {device_id}: the ISY/IoX controller isn't answering and the bridge is waiting to reconnect. The command is not retried; send it again once the controller is back"
                        );
                        report(
                            &self.publisher,
                            &device_id,
                            &CommandResult::failed(
                                "not_connected",
                                "The ISY/IoX controller isn't answering, so the command \
                                 wasn't sent. It is reconnecting.",
                            ),
                        )
                        .await;
                    }
                    None => return true,
                },
            }
        }
    }

    async fn mark_unavailable(&self, ids: &[String]) {
        for id in ids {
            if let Err(e) = self.publisher.publish_availability(id, false).await {
                debug!(device_id = %id, error = %e, "Could not mark device unavailable");
            }
        }
    }
}

/// How a session that came up ended without an error of its own.
enum SessionEnd {
    /// The WebSocket closed or failed; reconnect.
    Dropped(String),
    /// homeCore's command channel closed; stop.
    Stopping,
}

async fn run_once(
    cfg: &Config,
    publisher: &DevicePublisher,
    cmd_rx: &mut mpsc::Receiver<(String, Value)>,
    notices: &PluginNotices,
    known: &mut Vec<String>,
    session: &mut Session,
) -> Result<SessionEnd> {
    // ── ISY REST: load nodes + full status ───────────────────────────
    let isy = Arc::new(
        IsyClient::new(
            &cfg.isy.host,
            cfg.isy.port,
            &cfg.isy.username,
            &cfg.isy.password,
            cfg.isy.tls,
        )
        .context("create ISY client")?,
    );

    let mut nodes = isy.get_nodes().await.context("GET /rest/nodes")?;
    let status = isy.get_status().await.context("GET /rest/status")?;

    // Merge full property status into each node
    for node in &mut nodes {
        if let Some(props) = status.get(&node.address) {
            for (id, prop) in props {
                node.properties.insert(id.clone(), prop.clone());
            }
        }
    }
    info!(
        total = nodes.len(),
        host = %cfg.isy.host,
        "Read {} nodes and their status from the ISY/IoX controller at {}; registering them with homeCore",
        nodes.len(),
        cfg.isy.host
    );
    // The login worked, so any earlier refusal is over.
    notices.clear("auth_refused");

    // ── Register devices and build registry ───────────────────────────
    let current_ids: std::collections::HashSet<String> = nodes
        .iter()
        .filter(|node| node.enabled)
        .filter_map(|node| device_id_of(publisher, &node.address))
        .collect();

    // SDK reconcile against the persisted set: anything from a prior
    // session that isn't in `current_ids` gets unregistered.
    if let Err(e) = publisher.reconcile_devices(current_ids.clone()).await {
        warn!(
            error = %e,
            "Could not remove devices the ISY/IoX controller no longer has from homeCore: {e}. They stay until the next reconnect tries again"
        );
    }

    let mut kinds: HashMap<String, DeviceKind> = HashMap::new();
    let mut addrs: HashMap<String, String> = HashMap::new();
    let mut ctxs: HashMap<String, NodeContext> = HashMap::new();

    for node in &nodes {
        if !node.enabled {
            debug!(addr = %node.address, "Skipping disabled node");
            continue;
        }
        let kind = classify_node(node);
        let Some(device_id) = device_id_of(publisher, &node.address) else {
            warn!(
                addr = %node.address,
                name = %node.name,
                "Skipped the ISY node {} at address {}: no valid homeCore device id can be built from that address, so it is not published",
                node.name,
                node.address
            );
            continue;
        };

        publisher
            .register_device_full(&device_id, &node.name, Some(kind.as_str()), None, None)
            .await?;
        // Retained, so a client connecting later still knows what this
        // device's attributes mean rather than inferring them.
        let ctx = NodeContext::from_node(node);
        crate::schema::publish(publisher, &device_id, &kind, &ctx).await?;
        let state = node_to_state(node, &kind);
        publisher.publish_state(&device_id, &state).await?;
        publisher.publish_availability(&device_id, true).await?;
        publisher.subscribe_commands(&device_id).await?;

        debug!(device_id, kind = kind.as_str(), "Registered");
        addrs.insert(device_id.clone(), node.address.clone());
        ctxs.insert(device_id.clone(), ctx);
        kinds.insert(device_id, kind);
    }
    info!(
        registered = kinds.len(),
        "Registered {} devices from the ISY/IoX controller at {} with homeCore (disabled nodes skipped); subscribing to its event stream next",
        kinds.len(),
        cfg.isy.host
    );
    *known = kinds.keys().cloned().collect();

    let mut registry = Registry { kinds, addrs, ctxs };

    // ── ISY WebSocket subscription ────────────────────────────────────
    let ws_url = isy.ws_url();
    let mut ws_req = ws_url
        .parse::<tokio_tungstenite::tungstenite::http::Uri>()
        .with_context(|| format!("parse WS URL {ws_url}"))?
        .into_client_request()
        .context("build WS request")?;
    {
        let h = ws_req.headers_mut();
        h.insert(
            "Authorization",
            HeaderValue::from_str(&isy.basic_auth_header()).context("auth header")?,
        );
        h.insert("Sec-WebSocket-Protocol", HeaderValue::from_static("ISYSUB"));
        h.insert(
            "Origin",
            HeaderValue::from_static("com.universal-devices.websockets.isy"),
        );
    }
    let connected = tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_async(ws_req))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "WebSocket connect to {ws_url}: no answer within {} s",
                WS_CONNECT_TIMEOUT.as_secs()
            )
        })?;
    let ws_stream = match connected {
        Ok((stream, _)) => stream,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp))
            if is_auth_status(resp.status().as_u16()) =>
        {
            return Err(anyhow::Error::new(AuthRefused {
                status: resp.status().to_string(),
            })
            .context(format!("WebSocket connect to {ws_url}")));
        }
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!("WebSocket connect to {ws_url}")))
        }
    };
    let (_ws_tx, mut ws_rx) = ws_stream.split();
    info!(
        url = %ws_url,
        "Connected to the ISY/IoX controller's event WebSocket at {ws_url}; device changes now reach homeCore as they happen"
    );
    session.connected_at = Some(Instant::now());
    // Connected and resynced: the controller is answering again.
    notices.clear("controller_unreachable");

    // ── Event loop: WS events + homeCore commands ─────────────────────
    use tokio_tungstenite::tungstenite::Message;
    let mut live = Liveness::new(Instant::now());
    info!(
        silence_secs = live.window().as_secs(),
        "Watching the ISY WebSocket for silence; a socket quiet this long is treated as dropped \
         (narrowed to {MISSED_HEARTBEATS} heartbeats once the controller reports its interval)"
    );
    loop {
        tokio::select! {
            ws_msg = ws_rx.next() => {
                if matches!(ws_msg, Some(Ok(_))) {
                    live.heard(Instant::now());
                }
                match ws_msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(every) = handle_ws_event(&text, publisher, &mut registry).await {
                            let before = live.window();
                            live.heartbeat_every(every);
                            if live.window() != before {
                                info!(
                                    heartbeat_secs = every.as_secs(),
                                    silence_secs = live.window().as_secs(),
                                    "The ISY/IoX controller reports a heartbeat every {} s, so its WebSocket is now treated as dropped after {} s of silence",
                                    every.as_secs(),
                                    live.window().as_secs()
                                );
                            }
                        }
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) => {
                        return Ok(SessionEnd::Dropped("the controller closed the WebSocket".into()));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        return Ok(SessionEnd::Dropped(format!("WebSocket read error: {e}")));
                    }
                    None => {
                        return Ok(SessionEnd::Dropped("the WebSocket stream ended".into()));
                    }
                }
            }
            _ = tokio::time::sleep_until(live.deadline().into()) => {
                if live.is_silent(Instant::now()) {
                    let secs = live.window().as_secs();
                    warn!(
                        silence_secs = secs,
                        "Nothing from the ISY/IoX controller's WebSocket for {secs} s, not even a heartbeat; treating the connection as dropped and reconnecting"
                    );
                    return Ok(SessionEnd::Dropped(format!(
                        "nothing arrived on the WebSocket for {secs} s, not even a heartbeat"
                    )));
                }
            }
            cmd = cmd_rx.recv() => match cmd {
                Some((device_id, payload)) => {
                    handle_command(&device_id, &payload, &isy, &registry, publisher).await;
                }
                None => return Ok(SessionEnd::Stopping),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Command handler
// ---------------------------------------------------------------------------

/// What a command becomes: the node's ISY address and the ISY commands to
/// send it, or — when there is nothing to send — the failed `cmd/result`
/// saying why.
fn plan_command<'a>(
    device_id: &str,
    payload: &Value,
    registry: &'a Registry,
) -> std::result::Result<(&'a str, Vec<IsyCmd>), CommandResult> {
    let (Some(kind), Some(addr)) = (registry.kinds.get(device_id), registry.addrs.get(device_id))
    else {
        return Err(CommandResult::failed(
            "not_found",
            "The ISY/IoX controller doesn't have this device (any more), so the command \
             wasn't sent.",
        ));
    };
    if *kind == DeviceKind::Thermostat {
        if let Some(problem) = thermostat_problem(payload) {
            return Err(CommandResult::failed(
                "invalid_params",
                format!("Not sent: {problem}."),
            ));
        }
    }
    let ctx = registry.ctxs.get(device_id).cloned().unwrap_or_default();
    let cmds = cmd_to_isy(payload, kind, &ctx);
    if !cmds.is_empty() {
        return Ok((addr.as_str(), cmds));
    }
    let read_only = matches!(
        kind,
        DeviceKind::ContactSensor
            | DeviceKind::MotionSensor
            | DeviceKind::WaterSensor
            | DeviceKind::BinarySensor
            | DeviceKind::Sensor
    );
    Err(if read_only {
        CommandResult::failed(
            "unsupported",
            format!(
                "An ISY {} only reports; it takes no commands.",
                kind.as_str()
            ),
        )
    } else {
        let asked: Vec<&str> = payload
            .as_object()
            .map(|o| {
                o.keys()
                    .map(String::as_str)
                    .filter(|k| !k.starts_with('_') && *k != "correlation_id")
                    .collect()
            })
            .unwrap_or_default();
        CommandResult::failed(
            "invalid_params",
            format!(
                "Nothing in {{{}}} is something an ISY {} can do, or a value isn't one it \
                 takes.",
                asked.join(", "),
                kind.as_str()
            ),
        )
    })
}

async fn handle_command(
    device_id: &str,
    payload: &Value,
    isy: &IsyClient,
    registry: &Registry,
    publisher: &DevicePublisher,
) {
    let result = match plan_command(device_id, payload, registry) {
        Err(refused) => {
            debug!(device_id = %device_id, reason = ?refused.message, "Command not sent");
            refused
        }
        Ok((addr, cmds)) => {
            let mut failed = None;
            for ic in &cmds {
                if let Err(e) = isy.send_cmd(addr, ic.cmd, ic.value).await {
                    warn!(
                        device_id = %device_id,
                        addr = %addr,
                        cmd = ic.cmd,
                        error = %e,
                        "The ISY/IoX controller didn't carry out {} for {device_id} (node {addr}): {e:#}. The command is reported failed to homeCore and not retried",
                        ic.cmd
                    );
                    failed.get_or_insert(format!(
                        "The ISY/IoX controller didn't carry out {}: {e:#}",
                        ic.cmd
                    ));
                } else {
                    info!(
                        device_id = %device_id,
                        addr = %addr,
                        cmd = ic.cmd,
                        value = ?ic.value,
                        "Sent {} (value {:?}) to ISY node {addr} for {device_id}, as homeCore asked",
                        ic.cmd,
                        ic.value
                    );
                }
            }
            match failed {
                Some(m) => CommandResult::failed("rejected", m),
                None => CommandResult::ok(),
            }
        }
    };
    report(publisher, device_id, &result.for_command(payload)).await;
}

/// Say how a command went on the device's `cmd/result`.
async fn report(publisher: &DevicePublisher, device_id: &str, result: &CommandResult) {
    if let Err(e) = publisher.publish_command_result(device_id, result).await {
        warn!(
            device_id,
            error = %e,
            "Couldn't tell homeCore how the command for {device_id} went ({}): {e}. homeCore counts the command as unconfirmed unless the device's state shows the change",
            result.code.as_deref().unwrap_or("ok")
        );
    }
}

// ---------------------------------------------------------------------------
// WebSocket event handler
// ---------------------------------------------------------------------------

/// Apply a frame's events. Returns the heartbeat interval if the frame
/// carried a heartbeat that reported one.
async fn handle_ws_event(
    text: &str,
    publisher: &DevicePublisher,
    reg: &mut Registry,
) -> Option<Duration> {
    let mut heartbeat = None;
    // The ISY may batch multiple XML events in one frame; split on </Event>
    for part in text.split("</Event>") {
        if part.trim().is_empty() {
            continue;
        }
        let xml = format!("{part}</Event>");

        let Some(event) = parse_event_xml(&xml) else {
            continue;
        };

        if let Some(every) = event.heartbeat_interval() {
            heartbeat = Some(every);
        }
        if event.is_system() {
            debug!(control = %event.control, "ISY system/heartbeat event");
            continue;
        }

        let Some(device_id) = device_id_of(publisher, &event.node_addr) else {
            debug!(addr = %event.node_addr, control = %event.control, "Event for an address with no device id ignored");
            continue;
        };
        let Some(kind) = reg.kinds.get(&device_id) else {
            debug!(device_id, control = %event.control, "Event for unknown device ignored");
            continue;
        };
        let ctx = reg.ctxs.entry(device_id.clone()).or_default();
        ctx.observe(&event);

        if let Some(patch) = event_to_patch(&event, kind, ctx) {
            if let Err(e) = publisher.publish_state_partial(&device_id, &patch).await {
                warn!(
                    device_id,
                    control = %event.control,
                    error = %e,
                    "Could not send {device_id}'s change of {} to homeCore: {e}. homeCore shows the old value until the next change or reconnect",
                    event.control
                );
            } else {
                debug!(device_id, control = %event.control, value = event.value,
                       "Published state patch");
            }
        }
    }
    heartbeat
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn backoff_doubles_from_two_seconds_to_a_minute() {
        let mut b = Backoff::default();
        let waits: Vec<u64> = (0..8).map(|_| b.after_session(None).as_secs()).collect();
        assert_eq!(waits, vec![2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn a_short_lived_connection_does_not_reset_the_backoff() {
        let mut b = Backoff::default();
        assert_eq!(b.after_session(None), secs(2));
        assert_eq!(b.after_session(None), secs(4));
        // Up for a few seconds, then dropped again: keep backing off.
        assert_eq!(b.after_session(Some(secs(5))), secs(8));
        assert_eq!(b.after_session(Some(STABLE_AFTER - secs(1))), secs(16));
    }

    #[test]
    fn a_connection_that_stayed_up_resets_the_backoff() {
        let mut b = Backoff::default();
        for _ in 0..10 {
            b.after_session(None);
        }
        assert_eq!(b.after_session(None), MAX_BACKOFF);
        // Up for a minute: the next drop is a fresh problem.
        assert_eq!(b.after_session(Some(STABLE_AFTER)), BASE_BACKOFF);
        assert_eq!(b.after_session(None), secs(4));
        assert_eq!(b.after_session(Some(secs(3600))), BASE_BACKOFF);
    }

    #[test]
    fn silence_without_a_known_heartbeat_uses_the_default_window() {
        let t0 = Instant::now();
        let live = Liveness::new(t0);
        assert_eq!(live.window(), DEFAULT_SILENCE);
        assert!(!live.is_silent(t0 + DEFAULT_SILENCE - secs(1)));
        assert!(live.is_silent(t0 + DEFAULT_SILENCE));
    }

    #[test]
    fn anything_heard_pushes_the_deadline_out() {
        let t0 = Instant::now();
        let mut live = Liveness::new(t0);
        live.heard(t0 + secs(200));
        assert!(!live.is_silent(t0 + secs(400)));
        assert!(live.is_silent(t0 + secs(200) + DEFAULT_SILENCE));
    }

    #[test]
    fn a_known_heartbeat_allows_three_missed_within_bounds() {
        let t0 = Instant::now();
        let mut live = Liveness::new(t0);
        live.heartbeat_every(secs(120));
        assert_eq!(live.window(), secs(360));
        assert!(!live.is_silent(t0 + secs(359)));
        assert!(live.is_silent(t0 + secs(360)));

        // A very short or very long interval is held to the bounds.
        live.heartbeat_every(secs(5));
        assert_eq!(live.window(), MIN_SILENCE);
        live.heartbeat_every(secs(3600));
        assert_eq!(live.window(), MAX_SILENCE);
    }

    fn registry() -> Registry {
        let mut r = Registry {
            kinds: HashMap::new(),
            addrs: HashMap::new(),
            ctxs: HashMap::new(),
        };
        for (id, addr, kind) in [
            ("isy.13_a6_99_1", "13 A6 99 1", DeviceKind::Light),
            ("isy.13_a6_99_2", "13 A6 99 2", DeviceKind::MotionSensor),
            ("isy.13_a6_99_3", "13 A6 99 3", DeviceKind::Thermostat),
        ] {
            r.kinds.insert(id.into(), kind);
            r.addrs.insert(id.into(), addr.into());
        }
        r
    }

    /// A command that can't become an ISY command is answered with a failed
    /// `cmd/result` saying why, not dropped in silence for core to time out.
    #[test]
    fn a_command_that_cannot_be_sent_says_why() {
        let r = registry();
        let (addr, cmds) =
            plan_command("isy.13_a6_99_1", &serde_json::json!({"on": false}), &r).unwrap();
        assert_eq!(addr, "13 A6 99 1");
        assert_eq!(cmds.len(), 1);

        let refused = |id: &str, p: Value| plan_command(id, &p, &r).unwrap_err();
        let e = refused("isy.13_a6_99_1", serde_json::json!({"brightness": 50}));
        assert!(!e.ok);
        assert_eq!(e.code.as_deref(), Some("invalid_params"));
        assert!(e.message.unwrap().contains("brightness"));

        let e = refused("isy.13_a6_99_2", serde_json::json!({"motion": true}));
        assert_eq!(e.code.as_deref(), Some("unsupported"));

        let e = refused("isy.gone", serde_json::json!({"on": true}));
        assert_eq!(e.code.as_deref(), Some("not_found"));
    }

    /// Setpoints are °C. A number that is really °F (68) would be written as
    /// 154 °F and run the heat flat out; it is refused, and so is a heat
    /// setpoint above the cool one. Nothing of such a command is sent.
    #[test]
    fn an_impossible_setpoint_is_refused() {
        let r = registry();
        let t = "isy.13_a6_99_3";
        let refused = |p: Value| plan_command(t, &p, &r).unwrap_err();
        let e = refused(serde_json::json!({"heat_setpoint": 68, "hvac_mode": "heat"}));
        assert_eq!(e.code.as_deref(), Some("invalid_params"));
        assert!(e.message.unwrap().contains("°F"));
        let e = refused(serde_json::json!({"heat_setpoint": 24, "cool_setpoint": 20}));
        assert_eq!(e.code.as_deref(), Some("invalid_params"));
        let e = refused(serde_json::json!({"cool_setpoint": -60}));
        assert_eq!(e.code.as_deref(), Some("invalid_params"));

        let (_, cmds) = plan_command(
            t,
            &serde_json::json!({"heat_setpoint": 20, "cool_setpoint": 24}),
            &r,
        )
        .unwrap();
        assert_eq!(cmds.len(), 2);
    }

    /// A mode the thermostat hasn't got is refused, not dropped while the
    /// rest of the command goes out and is answered ok.
    #[test]
    fn an_unknown_mode_is_refused_with_the_rest() {
        let r = registry();
        let t = "isy.13_a6_99_3";
        for p in [
            serde_json::json!({"hvac_mode": "dry", "heat_setpoint": 20}),
            serde_json::json!({"fan_mode": "high", "cool_setpoint": 24}),
        ] {
            let e = plan_command(t, &p, &r).unwrap_err();
            assert_eq!(e.code.as_deref(), Some("invalid_params"), "{p}");
        }
    }

    #[test]
    fn a_max_below_the_base_is_raised_to_it() {
        let mut b = Backoff::new(secs(10), secs(5), secs(60));
        assert_eq!(b.after_session(None), secs(10));
        assert_eq!(b.after_session(None), secs(10));
    }
}
