//! Bridge between zwave-js-server and homeCore.
//!
//! # Flow
//!
//! 1. Connect ([`ZwClient::open`]) → `set_api_schema` → `start_listening`.
//! 2. Register and publish every node in the result.
//! 3. Handle events as they come: values, notifications, statistics, a node
//!    waking, sleeping, dying or coming back, a node ready after its
//!    interview, nodes added and removed.
//! 4. Device commands go out as `node.set_value`, one node's one at a time
//!    in order, each waiting for its own answer and, if the device did not
//!    confirm it itself, checked against the device ([`crate::confirm`]);
//!    a failure is said on the device (`last_command_error`) and as a
//!    `plugin_command_result` event.
//! 5. When the connection goes, every device is marked offline; on the next
//!    connection everything is published again, online.
//!
//! **Devices are removed only when the network says so** — a `node removed`
//! event (excluded, or removed as failed) — or when someone asks
//! (`forget_device`). They used to be removed by difference: whatever was
//! missing from `start_listening` was deleted from homeCore, so one node that
//! failed to parse, or a result with no node list, deleted devices with their
//! rooms and their place in every automation.
//!
//! **Commands are never queued for later.** One that arrives while Z-Wave JS
//! is unreachable waits [`COMMAND_TTL`] for the connection and otherwise fails
//! and says so. It used to sit in a channel and be sent whenever the
//! connection came back — an unlock an hour late.

use crate::battery;
use crate::config::Config;
use crate::inclusion::{decode_controller_event, ControllerEvent};
use crate::lock::{self, CodeNames, LockEvent};
use crate::network::Network;
use crate::translator::{self, property_key_str, Translator};
use crate::types::{NodeState, NodeValue, RawEvent, ValueUpdatedArgs};
use crate::zwclient::{self, Incoming, ZwClient, ZwError, REQUEST_TIMEOUT};
use anyhow::{bail, Result};
use chrono::Utc;
use plugin_sdk_rs::types::{PluginAlert, PluginNotice};
use plugin_sdk_rs::{DevicePublisher, PluginNotices};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

/// How long a device command waits for the connection before it fails.
pub const COMMAND_TTL: Duration = Duration::from_secs(5);
/// How long a `node.set_value` may take: a lock is battery-powered and
/// answers slowly.
pub const SET_VALUE_TIMEOUT: Duration = Duration::from_secs(25);
/// Gap between startup polls, so they don't crowd the radio.
const POLL_DELAY: Duration = Duration::from_millis(200);

// ---------------------------------------------------------------------------
// Ids
// ---------------------------------------------------------------------------

/// A node's local id: its node number (`46`). One instance talks to one
/// controller, so the number alone is unique; a second stick is a second
/// instance (`zwave-2`).
pub fn node_local_id(node_id: u32) -> String {
    node_id.to_string()
}

/// A node's device id: the instance and its node number (`zwave.46`).
///
/// A node number is always a valid local id, so this fails only for an
/// instance that can't carry device ids, which [`check_instance`] refuses at
/// startup; it is then empty rather than an id another device could have.
pub fn node_device_id(publisher: &DevicePublisher, node_id: u32) -> String {
    publisher
        .device_id(&node_local_id(node_id))
        .unwrap_or_default()
}

/// The node a device id names, when it is one of this instance's
/// (`zwave.46` → 46). Anything else — another instance's, an old-style id, a
/// number written another way (`zwave.046`) — is `None`.
pub fn node_of_device(publisher: &DevicePublisher, device_id: &str) -> Option<u32> {
    let (_, local) = device_id.split_once('.')?;
    let node_id: u32 = local.parse().ok()?;
    (node_device_id(publisher, node_id) == device_id).then_some(node_id)
}

/// Refuse to start under an instance that can't carry device ids.
pub fn check_instance(publisher: &DevicePublisher) -> Result<()> {
    publisher.device_id(&node_local_id(1)).map(|_| ())
}

// ---------------------------------------------------------------------------
// What every part of the plugin shares
// ---------------------------------------------------------------------------

/// A controller backup waiting to be downloaded.
pub struct Backup {
    pub id: String,
    /// Base64, as zwave-js sent it.
    pub data: String,
    pub size: usize,
    pub made: Instant,
}

pub struct Shared {
    pub cfg: Config,
    pub client: ZwClient,
    pub publisher: DevicePublisher,
    pub notices: PluginNotices,
    pub translator: Translator,
    pub net: Mutex<Network>,
    pub names: CodeNames,
    /// Controller-scope events, for the streaming actions.
    pub events: broadcast::Sender<ControllerEvent>,
    /// Nodes whose retired attribute names were cleared this run.
    cleaned: Mutex<HashSet<u32>>,
    /// The last command error said on each device.
    last_errors: Mutex<HashMap<String, Option<String>>>,
    /// A v1 lock alarm's type or level, waiting for the other half.
    alarm_types: Mutex<HashMap<u32, V1Halves>>,
    /// When each lock last said what happened by a Notification event, so
    /// the same report's v1 alarm does not say it again.
    notified: Mutex<HashMap<u32, Instant>>,
    /// Alerts said on each device, so they are only said again when they
    /// change.
    alerts: Mutex<HashMap<String, Vec<String>>>,
    pub backup: Mutex<Option<Backup>>,
    /// The last command sent to each node, with the attributes it wrote and
    /// when — so the change it causes is credited to whoever asked.
    recent: Mutex<HashMap<u32, Sent>>,
    /// Each node's turn: whoever writes to a node holds it, so writes to one
    /// node never overlap.
    turns: Mutex<HashMap<u32, Arc<tokio::sync::Mutex<()>>>>,
}

/// A command sent to a node: its payload, the attributes it wrote, and when.
type Sent = (Value, Vec<String>, Instant);

/// How long after a command the changes it causes are credited to it.
const CREDIT_WINDOW: Duration = Duration::from_secs(30);

impl Shared {
    pub fn new(
        cfg: Config,
        config_path: &str,
        publisher: DevicePublisher,
        notices: PluginNotices,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(256);
        let names = CodeNames::load(CodeNames::path_for(config_path, publisher.plugin_id()));
        if let Some(why) = names.problem() {
            notices.raise(
                PluginNotice::warning("code_names_unreadable", why.to_string()).with_remedy(
                    "Who each lock code is for has to be named again on the Codes tab. The \
                     codes themselves are on the locks and unaffected.",
                ),
            );
        }
        Arc::new(Self {
            cfg,
            client: ZwClient::new(),
            publisher,
            notices,
            translator: Translator::new(),
            net: Mutex::new(Network::default()),
            names,
            events,
            cleaned: Mutex::new(HashSet::new()),
            last_errors: Mutex::new(HashMap::new()),
            alarm_types: Mutex::new(HashMap::new()),
            notified: Mutex::new(HashMap::new()),
            alerts: Mutex::new(HashMap::new()),
            backup: Mutex::new(None),
            recent: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
        })
    }

    /// Wait for a node's turn: device commands and actions that write to the
    /// node take turns, first come first served.
    pub async fn node_turn(&self, node_id: u32) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(node_id)
            .or_default()
            .clone();
        turn.lock_owned().await
    }

    /// A node's device id (`zwave.46`).
    pub fn device_id(&self, node_id: u32) -> String {
        node_device_id(&self.publisher, node_id)
    }

    /// The node one of this instance's device ids names.
    pub fn node_of(&self, device_id: &str) -> Option<u32> {
        node_of_device(&self.publisher, device_id)
    }

    /// The command that caused a change to these attributes, if one was
    /// sent moments ago.
    fn cause(&self, node_id: u32, attrs: &[&str], any: bool) -> Option<Value> {
        let held = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let (cmd, wrote, at) = held.get(&node_id)?;
        let matches = any || attrs.iter().any(|a| wrote.iter().any(|w| w == a));
        (matches && at.elapsed() < CREDIT_WINDOW).then(|| cmd.clone())
    }

    /// Publish a partial, credited to the command that caused it if there
    /// was one.
    async fn publish_caused(
        &self,
        node_id: u32,
        patch: &Value,
        cause: Option<Value>,
    ) -> Result<()> {
        let device_id = self.device_id(node_id);
        match cause {
            Some(cmd) => {
                self.publisher
                    .publish_state_partial_for_command(
                        &device_id,
                        patch,
                        &cmd,
                        self.publisher.plugin_id(),
                    )
                    .await
            }
            None => {
                self.publisher
                    .publish_state_partial(&device_id, patch)
                    .await
            }
        }
    }

    pub fn net(&self) -> std::sync::MutexGuard<'_, Network> {
        self.net.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A copy of one node as last heard.
    pub fn node(&self, node_id: u32) -> Option<NodeState> {
        self.net().nodes.get(&node_id).cloned()
    }
}

// ---------------------------------------------------------------------------
// Node state → homeCore
// ---------------------------------------------------------------------------

/// What kind of thing this node is, in homeCore's words.
///
/// **Every Z-Wave node used to register as `device_type: "zwave"`**, which is
/// the protocol rather than the device. zwave-js has known the answer all
/// along and sends it on every node: `deviceClass.generic` / `.specific`,
/// filled in once the interview completes.
///
/// **Where the class is decisive, it decides.** Where it is not, what the node
/// *reports* does — "Notification Sensor" is the generic and the specific class
/// of both a door sensor and a motion sensor, and the only thing telling them
/// apart is that one publishes `open` and the other `motion`.
///
/// `None` means "say nothing" rather than "unknown": an uninterviewed node has
/// no class yet, and a registration that omits `device_type` leaves whatever
/// core already stored alone.
fn device_type_for(node: &NodeState, state: &Value) -> Option<&'static str> {
    let has = |name: &str| state.get(name).is_some();

    let by_reading = || -> Option<&'static str> {
        if has("motion") {
            Some("motion_sensor")
        } else if has("open") && !has("locked") {
            Some("contact_sensor")
        } else if has("water_detected") || has("leak") {
            Some("water_sensor")
        } else if has("smoke") {
            Some("smoke_sensor")
        } else if has("locked") {
            Some("lock")
        } else if has("temperature") {
            Some("temperature_sensor")
        } else {
            None
        }
    };

    if node.is_controller_node == Some(true) {
        return Some("gateway");
    }
    let class = node.device_class.as_ref();
    let generic = class.and_then(|c| c.generic_label()).unwrap_or_default();
    let specific = class.and_then(|c| c.specific_label()).unwrap_or_default();

    match generic {
        "Binary Switch" => Some("switch"),
        "Multilevel Switch" if translator::is_cover_class(generic, specific) => Some("cover"),
        "Multilevel Switch" => Some("light"),
        "Entry Control" if specific.contains("Barrier") => Some("cover"),
        "Entry Control" => Some("lock"),
        "Window Covering" => Some("cover"),
        "Thermostat" => Some("thermostat"),
        "Binary Sensor" | "Notification Sensor" | "Multilevel Sensor" | "Alarm Sensor" => {
            by_reading().or(Some("sensor"))
        }
        "Static Controller" => Some("gateway"),
        _ => by_reading(),
    }
}

/// The node's state, translated. Its name and room are its registration's,
/// not state: published as attributes, core copied `name` over the device's
/// own on every update.
fn build_state(node: &NodeState, translator: &Translator) -> Value {
    let mut map = Map::new();
    for v in &node.values {
        translate_node_value(node.node_id, v, translator, &mut map);
    }
    let mut state = Value::Object(map);
    if let Some(low) = battery_low(node, &state) {
        state["battery_low"] = Value::Bool(low);
    }
    state
}

/// Whether the battery is low, from what the node holds and what it is.
fn battery_low(node: &NodeState, state: &Value) -> Option<bool> {
    battery::low(node, device_type_for(node, state) == Some("lock"))
}

/// One value's attributes, or none.
fn value_pairs(
    node_id: u32,
    cc: u32,
    endpoint: u32,
    property: &str,
    pk: Option<&str>,
    raw: &Value,
    translator: &Translator,
) -> Vec<(String, Value)> {
    if raw.is_null() || translator.is_unpublished(cc, property, pk) {
        return Vec::new();
    }
    match translator.translate(node_id, cc, endpoint, property, pk, raw) {
        Some(pairs) => pairs,
        None => vec![translator.synthetic_pair(node_id, cc, endpoint, property, pk, raw)],
    }
}

fn translate_node_value(
    node_id: u32,
    v: &NodeValue,
    translator: &Translator,
    map: &mut Map<String, Value>,
) {
    let Some(raw) = v.value.as_ref() else {
        return;
    };
    let pk = v.property_key.as_ref().and_then(property_key_str);
    for (k, val) in value_pairs(
        node_id,
        v.command_class,
        v.endpoint,
        &v.property,
        pk.as_deref(),
        raw,
        translator,
    ) {
        // "Unknown" (a lock mode of 254) on a full publish is simply absent.
        if !val.is_null() {
            map.insert(k, val);
        }
    }
}

/// Names published before, replaced or retired: the device vocabulary's old
/// spellings, the node's name and room (registration now), and the lock
/// attributes that said the same as another.
const RETIRED_NAMES: &[&str] = &[
    "brightness",
    "contact_open",
    "tamper",
    "battery",
    "co2_ppm",
    "target_temp",
    "mode",
    "name",
    "location",
    "bolt_status",
    "latch_status",
    "door_status",
    // A CO alarm's reading, now the vocabulary's `co_detected`.
    "co",
];

/// The partial of `null`s that clears from homeCore's stored state every
/// attribute this node used to publish and no longer does:
///
/// - [`RETIRED_NAMES`];
/// - the raw `cc…` name of any value that now publishes under a shared name
///   or is never published (a write target, a lock's code slots, a
///   configuration parameter, identity).
///
/// Anything the node publishes now is left alone. Sent once per node per run
/// — it used to go out on every publish.
fn retired_state(node: &NodeState, translator: &Translator, state: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for name in RETIRED_NAMES {
        out.insert((*name).to_string(), Value::Null);
    }
    for v in &node.values {
        let pk = v.property_key.as_ref().and_then(property_key_str);
        let pk = pk.as_deref();
        let gone = translator.is_unpublished(v.command_class, &v.property, pk)
            || v.value.as_ref().is_some_and(|raw| {
                !raw.is_null()
                    && translator
                        .translate(
                            node.node_id,
                            v.command_class,
                            v.endpoint,
                            &v.property,
                            pk,
                            raw,
                        )
                        .is_some()
            });
        if gone {
            let attr =
                translator::synthetic_attr_name(v.command_class, v.endpoint, &v.property, pk);
            out.insert(attr, Value::Null);
        }
    }
    if let Some(current) = state.as_object() {
        out.retain(|k, _| !current.contains_key(k));
    }
    out
}

/// The name a node registers under: what zwave-js calls it, else its model,
/// else its id.
fn display_name(node: &NodeState) -> String {
    node.name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .or_else(|| node.model_name())
        .unwrap_or_else(|| format!("Node {}", node.node_id))
}

/// Register a node, describe it and publish its state and availability.
pub async fn publish_node(s: &Shared, node: &NodeState) -> Result<()> {
    let device_id = s.device_id(node.node_id);
    let mut hardware = plugin_sdk_rs::DeviceHardware::new();
    if let Some(v) = node.manufacturer_name() {
        hardware = hardware.manufacturer(v);
    }
    if let Some(v) = node.model_name() {
        hardware = hardware.model(v);
    }
    if let Some(v) = node.firmware_version.as_deref().filter(|s| !s.is_empty()) {
        hardware = hardware.sw_version(v);
    }

    // What the node is decides what some of its values mean, so learn it
    // before translating anything.
    s.translator.learn_node(node);
    let state = build_state(node, &s.translator);
    // zwave-js's location is the room the include flow put it in; core keeps
    // a room someone chose in homeCore over it.
    let area = node.location.as_deref().filter(|l| !l.trim().is_empty());
    s.publisher
        .register_device_detailed(
            &device_id,
            &display_name(node),
            device_type_for(node, &state),
            area,
            None,
            Some(&hardware),
        )
        .await?;

    publish_schema(s, node, &state).await?;
    // Partial-merge, not full replace: a node mid-interview reports sparsely,
    // and a full replace would wipe what it reported before.
    if state.as_object().is_some_and(|o| !o.is_empty()) {
        s.publisher
            .publish_state_partial(&device_id, &state)
            .await?;
    }
    let first = s
        .cleaned
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(node.node_id);
    if first {
        let retired = retired_state(node, &s.translator, &state);
        if !retired.is_empty() {
            s.publisher
                .publish_state_partial(&device_id, &Value::Object(retired))
                .await?;
        }
    }
    s.publisher
        .publish_availability(&device_id, node.is_available())
        .await?;
    s.publisher.subscribe_commands(&device_id).await?;
    say_alerts(s, &device_id, &state, first).await;
    debug!(node_id = node.node_id, device_id, "Published node");
    Ok(())
}

/// Describe a node (its schema, with a lock's actions and named slots).
pub async fn publish_schema(s: &Shared, node: &NodeState, state: &Value) -> Result<()> {
    let names = s.names.of(node.node_id);
    if let Some(schema) = crate::schema::node_schema(node, state, &s.translator, &names) {
        s.publisher
            .register_device_schema_json(&s.device_id(node.node_id), &schema)
            .await?;
    }
    Ok(())
}

/// Describe a node again, from what is known of it now.
pub async fn republish_schema(s: &Shared, node_id: u32) {
    let Some(node) = s.node(node_id) else {
        return;
    };
    let state = build_state(&node, &s.translator);
    if let Err(e) = publish_schema(s, &node, &state).await {
        warn!(
            node_id,
            error = %e,
            "Could not send Z-Wave node {node_id}'s updated description (schema) to homeCore: {e}. Clients keep the old one until the node is published again"
        );
    }
}

/// The plugin's alerts on a device, from its state: an overload. (A jammed
/// lock is homeCore's own alert, from `jammed`.) Said again only when they
/// change.
async fn update_alerts(s: &Shared, device_id: &str, patch: &Value) {
    say_alerts(s, device_id, patch, false).await;
}

/// `force`: say the list even if nothing changed — the first time a device is
/// published in a run, so an alert left from before (retained) is cleared.
async fn say_alerts(s: &Shared, device_id: &str, patch: &Value, force: bool) {
    let Some(obj) = patch.as_object() else {
        return;
    };
    let watched = ["overload", "overcurrent"];
    if !force && !watched.iter().any(|k| obj.contains_key(*k)) {
        return;
    }
    let mut now: Vec<String> = s
        .alerts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(device_id)
        .cloned()
        .unwrap_or_default();
    for k in watched {
        match obj.get(k).and_then(Value::as_bool) {
            Some(true) if !now.iter().any(|x| x == k) => now.push(k.to_string()),
            Some(false) => now.retain(|x| x != k),
            _ => {}
        }
    }
    let changed = {
        let mut held = s.alerts.lock().unwrap_or_else(|e| e.into_inner());
        let before = held.get(device_id).cloned().unwrap_or_default();
        held.insert(device_id.to_string(), now.clone());
        before != now
    };
    if !changed && !force {
        return;
    }
    let alerts: Vec<PluginAlert> = now
        .iter()
        .map(|k| match k.as_str() {
            "overload" => PluginAlert::new("overload", "Overloaded — it may have switched off"),
            _ => PluginAlert::new("overload", "Drawing too much current").key("overcurrent"),
        })
        .collect();
    if let Err(e) = s.publisher.set_alerts(device_id, &alerts).await {
        warn!(
            device_id,
            alerts = ?now,
            error = %e,
            "Could not send {device_id}'s alerts ({}) to homeCore: {e}. They are sent again when they next change",
            if now.is_empty() { "none".to_string() } else { now.join(", ") }
        );
    }
}

// ---------------------------------------------------------------------------
// The connection's life
// ---------------------------------------------------------------------------

/// Run forever: connect, keep the network current, reconnect with back-off.
pub async fn run(s: Arc<Shared>, cmd_rx: mpsc::Receiver<(String, Value)>) {
    tokio::spawn(command_intake(s.clone(), cmd_rx));
    if s.cfg.server.url.trim().is_empty() {
        // Nothing to dial: wait for an address, without a failed connection
        // every few seconds. The notice on the plugin's page says the same.
        s.net().connection.state = "not configured";
        warn!(
            "No zwave-js-server address is set, so nothing is connected and no Z-Wave device \
             will appear. Set the server address in the plugin's Settings"
        );
        std::future::pending::<()>().await;
    }
    let mut backoff = 2u64;
    let mut polled = false;
    loop {
        s.net().connection.state = "connecting";
        match session(&s, &mut polled).await {
            Ok(why) => {
                warn!(
                    reason = %why,
                    "Lost the connection to zwave-js-server at {}: {why}. Every Z-Wave device is marked unavailable; reconnecting in 2 s",
                    crate::network::redact_url(&s.cfg.server.url)
                );
                backoff = 2;
                went_offline(&s, &why).await;
                // A pause even after a good session: a server that closes
                // each connection right after start_listening would
                // otherwise be reconnected to in a tight loop.
                tokio::time::sleep(Duration::from_secs(backoff)).await;
            }
            Err(e) => {
                let why = format!("{e:#}");
                warn!(
                    error = %why,
                    backoff_secs = backoff,
                    "Cannot reach zwave-js-server at {}: {why}. Every Z-Wave device stays unavailable; trying again in {backoff} s. Check that zwave-js-server is running and [server].url is right",
                    crate::network::redact_url(&s.cfg.server.url)
                );
                // A handshake that failed after the socket opened (a refused
                // set_api_schema, a start_listening with no nodes) leaves the
                // connection up; end it rather than keep it through the wait.
                s.client.close();
                went_offline(&s, &why).await;
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(60);
            }
        }
    }
}

/// One connection, from connecting to its end. `Ok` with why it ended, once
/// it was up; `Err` if it never came up.
async fn session(s: &Arc<Shared>, polled: &mut bool) -> Result<String> {
    let url = s.cfg.server.url.clone();
    let mut session = s.client.open(&url).await?;
    let v = session.version.clone();
    info!(
        server_version = %v.server_version,
        driver_version = %v.driver_version,
        min_schema = v.min_schema_version,
        max_schema = v.max_schema_version,
        "Connected to zwave-js-server {} (driver {}) at {}; it speaks API schema {} to {}. Setting the schema and asking for the network next",
        v.server_version,
        v.driver_version,
        crate::network::redact_url(&url),
        v.min_schema_version,
        v.max_schema_version
    );
    let schema = s.cfg.server.schema_version.clamp(
        v.min_schema_version,
        v.max_schema_version.max(v.min_schema_version),
    );
    s.client
        .request_raw(
            json!({ "command": "set_api_schema", "schemaVersion": schema }),
            REQUEST_TIMEOUT,
        )
        .await?;
    let answer = s
        .client
        .request_raw(
            json!({ "command": "start_listening" }),
            Duration::from_secs(60),
        )
        .await?;
    let nodes = apply_state(s, &answer)?;
    {
        let mut net = s.net();
        net.connection.state = "connected";
        net.connection.since = Utc::now();
        net.connection.last_error = None;
        net.connection.server_version = Some(v.server_version.clone());
        net.connection.driver_version = Some(v.driver_version.clone());
        net.connection.schema = Some(schema);
    }
    s.client.set_ready(true);
    s.notices.clear("server_unreachable");
    info!(
        nodes = nodes.len(),
        schema,
        "Z-Wave network ready: zwave-js-server listed {} nodes (API schema {schema}); publishing them to homeCore",
        nodes.len()
    );
    for node in &nodes {
        if let Err(e) = publish_node(s, node).await {
            warn!(
                node_id = node.node_id,
                error = %e,
                "Could not publish Z-Wave node {} ({}) to homeCore after connecting: {e}. It is published again on its next ready event, a rescan or a reconnect",
                node.node_id,
                display_name(node)
            );
        }
    }
    if !*polled {
        *polled = true;
        tokio::spawn(refresh_primary_state(s.clone(), nodes));
    }

    loop {
        match session.incoming.recv().await {
            Some(Incoming::Event(ev)) => on_event(s, ev).await,
            Some(Incoming::Closed(why)) => return Ok(why),
            // Whoever asked has gone if this fails (it gave up waiting):
            // nothing to tell.
            Some(Incoming::Barrier(done)) => {
                let _ = done.send(());
            }
            None => return Ok("the connection ended".into()),
        }
    }
}

/// The connection is gone: every device offline, and the page says why.
async fn went_offline(s: &Shared, why: &str) {
    s.client.set_ready(false);
    let ids: Vec<u32> = {
        let mut net = s.net();
        net.connection.state = "disconnected";
        net.connection.since = Utc::now();
        net.connection.last_error = Some(why.to_string());
        net.nodes.keys().copied().collect()
    };
    for id in ids {
        let device_id = s.device_id(id);
        if let Err(e) = s.publisher.publish_availability(&device_id, false).await {
            warn!(
                device_id,
                error = %e,
                "Could not mark {device_id} unavailable in homeCore after losing zwave-js-server: {e}. It may show as online until the connection is back"
            );
        }
    }
    s.notices.raise(
        PluginNotice::error(
            "server_unreachable",
            format!(
                "Cannot reach zwave-js-server at {} — {why}. Every Z-Wave device is \
                 unavailable until it comes back.",
                crate::network::redact_url(&s.cfg.server.url)
            ),
        )
        .with_remedy(
            "Check that zwave-js-server is running and that [server].url points at its \
             WebSocket address (ws://host:3000 by default). It is a separate service from \
             homeCore and has to be started on its own.",
        ),
    );
}

/// Take a `start_listening` answer: the controller and the nodes. A result
/// without a node list is refused — it would otherwise read as "no nodes".
fn apply_state(s: &Shared, answer: &Value) -> Result<Vec<NodeState>> {
    let state = answer.get("state");
    let Some(raw_nodes) = state
        .and_then(|st| st.get("nodes"))
        .and_then(Value::as_array)
    else {
        bail!("Z-Wave JS sent a start_listening result with no node list; nothing was changed");
    };
    let mut nodes = Vec::with_capacity(raw_nodes.len());
    for raw in raw_nodes {
        match NodeState::from_value(raw) {
            Some(n) => nodes.push(n),
            None => warn!(
                node_id = ?raw.get("nodeId"),
                "Z-Wave node {} in zwave-js-server's node list did not parse; what was known of it before is kept and it is not published again now",
                raw.get("nodeId").map_or_else(|| "(no id)".to_string(), |v| v.to_string())
            ),
        }
    }
    let mut net = s.net();
    if let Some(c) = state.and_then(|st| st.get("controller")) {
        net.controller = c.clone();
        net.rebuilding = c
            .get("isRebuildingRoutes")
            .or_else(|| c.get("isHealNetworkActive"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // What the snapshot says it is doing, until an event says otherwise.
        net.inclusion = None;
    }
    // A node the network no longer has (removed while the connection was
    // down) is no longer known. Its homeCore device stays until someone
    // removes it; only what the plugin knows of the network changes.
    let listed: HashSet<u64> = raw_nodes
        .iter()
        .filter_map(|n| n.get("nodeId").and_then(Value::as_u64))
        .collect();
    net.nodes.retain(|id, _| listed.contains(&u64::from(*id)));
    // Nodes that did not parse keep what was known of them.
    for n in &nodes {
        net.nodes.insert(n.node_id, n.clone());
    }
    Ok(nodes)
}

/// `start_listening` again, and publish everything from it.
pub async fn rescan(s: &Shared) -> Result<usize, ZwError> {
    let answer = s
        .client
        .request(
            json!({ "command": "start_listening" }),
            Duration::from_secs(60),
        )
        .await?;
    let nodes = apply_state(s, &answer).map_err(|e| ZwError::new("malformed", e.to_string()))?;
    for node in &nodes {
        if let Err(e) = publish_node(s, node).await {
            warn!(
                node_id = node.node_id,
                error = %e,
                "Rescan: could not publish Z-Wave node {} ({}) to homeCore: {e}. The rescan carries on with the rest; run it again to retry",
                node.node_id,
                display_name(node)
            );
        }
    }
    Ok(nodes.len())
}

/// Ask zwave-js for one node afresh and publish it.
pub async fn refresh_node(s: &Shared, node_id: u32) -> Result<NodeState, ZwError> {
    let answer = s
        .client
        .request(
            json!({ "command": "node.get_state", "nodeId": node_id }),
            REQUEST_TIMEOUT,
        )
        .await?;
    let node = answer
        .get("state")
        .and_then(NodeState::from_value)
        .ok_or_else(|| ZwError::new("malformed", "Z-Wave JS sent no node"))?;
    s.net().nodes.insert(node_id, node.clone());
    if let Err(e) = publish_node(s, &node).await {
        warn!(
            node_id,
            error = %e,
            "Read Z-Wave node {node_id} ({}) afresh from zwave-js-server, but could not publish it to homeCore: {e}. homeCore keeps the old state until it next reports",
            display_name(&node)
        );
    }
    Ok(node)
}

// ---------------------------------------------------------------------------
// Startup value refresh
// ---------------------------------------------------------------------------

/// One value to refresh on a node: `(commandClass, endpoint, property)`.
type PollTarget = (u32, u32, String);

/// Primary-state value IDs to refresh at startup: zwave-js's cache can be
/// stale for actuators that don't report local changes.
fn primary_state_values_to_poll(node: &NodeState) -> Vec<PollTarget> {
    const TARGETS: &[(u32, &str)] = &[
        (37, "currentValue"),
        (38, "currentValue"),
        (64, "mode"),
        (66, "state"),
        (67, "setpoint"),
        (68, "mode"),
        (98, "currentMode"),
        (102, "currentState"),
        (51, "currentColor"),
    ];
    let mut out = Vec::new();
    for v in &node.values {
        if TARGETS
            .iter()
            .any(|(cc, prop)| v.command_class == *cc && v.property == *prop)
        {
            let t = (v.command_class, v.endpoint, v.property.clone());
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

/// Which nodes are polled at startup: mains-powered ones. A lock (FLiRS)
/// answers, but costs its battery a wake-up per poll, and reports its own
/// changes anyway; a sleeping sensor can't answer at all.
fn should_poll(node: &NodeState) -> bool {
    node.is_mains() && node.is_controller_node != Some(true)
}

/// Poll each mains node's primary state, in the background, one at a time.
async fn refresh_primary_state(s: Arc<Shared>, nodes: Vec<NodeState>) {
    let mut polled = 0usize;
    let mut failed = 0usize;
    for node in nodes.iter().filter(|n| should_poll(n)) {
        for (cc, ep, prop) in primary_state_values_to_poll(node) {
            let r = s
                .client
                .request(
                    json!({
                        "command": "node.poll_value",
                        "nodeId": node.node_id,
                        "valueId": { "commandClass": cc, "endpoint": ep, "property": prop },
                    }),
                    Duration::from_secs(10),
                )
                .await;
            if let Err(e) = r {
                warn!(
                    node_id = node.node_id,
                    cc,
                    property = %prop,
                    error = %e,
                    "Startup refresh: Z-Wave node {} ({}) did not answer a read of {prop} (command class {cc}): {e}. homeCore shows its cached value, which may be old, until the node reports",
                    node.node_id,
                    display_name(node)
                );
                if e.code == "not_connected" || e.code == "disconnected" {
                    warn!(
                        polled,
                        "Startup refresh stopped after {polled} reads: the connection to zwave-js-server went. It is not run again on reconnect; the remaining nodes show their cached values"
                    );
                    return;
                }
                failed += 1;
            }
            polled += 1;
            tokio::time::sleep(POLL_DELAY).await;
        }
    }
    if failed > 0 {
        warn!(
            polled,
            failed,
            "Startup refresh done: read {polled} on/off, level, mode and similar values from mains-powered Z-Wave nodes, {failed} of them failed (each logged above). Those show cached values until the node reports"
        );
        return;
    }
    info!(
        polled,
        "Startup refresh done: read {polled} on/off, level, mode and similar values from mains-powered Z-Wave nodes, so homeCore shows what they are doing now rather than zwave-js-server's cache"
    );
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

async fn on_event(s: &Arc<Shared>, ev: RawEvent) {
    if let Some(ce) = decode_controller_event(&ev) {
        // Fails only when no stream is listening: nobody to tell.
        let _ = s.events.send(ce);
    }
    let r = match (ev.source.as_str(), ev.event.as_str()) {
        ("controller", _) | ("driver", _) => on_controller_event(s, &ev).await,
        _ => on_node_event(s, &ev).await,
    };
    if let Err(e) = r {
        warn!(
            event = %ev.event,
            source = %ev.source,
            node_id = ?ev.node_id,
            error = %e,
            "Could not handle the {} event \"{}\"{} from zwave-js-server: {e}. It is skipped; what it reported shows in homeCore when the node next reports",
            ev.source,
            ev.event,
            ev.node_id.map(|n| format!(" for node {n}")).unwrap_or_default()
        );
    }
}

async fn on_controller_event(s: &Arc<Shared>, ev: &RawEvent) -> Result<()> {
    match ev.event.as_str() {
        "node added" => {
            // Known now, published once its interview is done (`ready`).
            if let Some(node) = ev.get("node").and_then(NodeState::from_value) {
                info!(
                    node_id = node.node_id,
                    "Z-Wave node {} joined the network; zwave-js-server is interviewing it, and it is published to homeCore once that is done",
                    node.node_id
                );
                s.net().nodes.insert(node.node_id, node);
            }
        }
        "node removed" => {
            let Some(node_id) = ev
                .get("node")
                .and_then(|n| n.get("nodeId"))
                .and_then(Value::as_u64)
                .map(|n| n as u32)
            else {
                bail!("a node removed event without a node id");
            };
            // RemoveNodeReason 3/4: replaced. The new device takes the same
            // node id, so the homeCore device — its room, its automations —
            // stays for it.
            let reason = ev.get("reason").and_then(Value::as_u64);
            if matches!(reason, Some(3 | 4)) {
                info!(
                    node_id,
                    "Z-Wave node {node_id} was replaced (removal reason {}); its homeCore device, room and automations are kept for the new device on the same node id",
                    reason.unwrap_or_default()
                );
                return Ok(());
            }
            forget_node(s, node_id).await?;
        }
        "rebuild routes progress" | "heal network progress" => {
            if let Some(p) = ev.get("progress").and_then(Value::as_object) {
                let mut net = s.net();
                net.rebuilding = true;
                net.rebuild_progress = p
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("pending").to_string()))
                    .collect();
            }
        }
        "rebuild routes done" | "heal network done" => {
            let mut net = s.net();
            net.rebuilding = false;
            net.rebuild_finished = Some(Utc::now());
            if let Some(p) = ev.get("result").and_then(Value::as_object) {
                net.rebuild_progress = p
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("done").to_string()))
                    .collect();
            }
        }
        "inclusion started" => s.net().inclusion = Some("including".into()),
        "exclusion started" => s.net().inclusion = Some("excluding".into()),
        "inclusion stopped" | "exclusion stopped" | "inclusion failed" | "exclusion failed"
        | "inclusion aborted" => s.net().inclusion = Some("idle".into()),
        "statistics updated" => {
            if let Some(st) = ev.get("statistics") {
                let mut net = s.net();
                if net.controller.is_object() {
                    net.controller["statistics"] = st.clone();
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// A node that left the network: its device goes from homeCore.
pub async fn forget_node(s: &Shared, node_id: u32) -> Result<()> {
    let device_id = s.device_id(node_id);
    s.net().nodes.remove(&node_id);
    s.translator.forget_node(node_id);
    if let Err(e) = s.names.forget_node(node_id).await {
        warn!(
            node_id,
            error = %e,
            "Z-Wave node {node_id} left the network, but its lock code names could not be removed from disk: {e}. A lock later given this node number may show them"
        );
    }
    s.cleaned
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&node_id);
    // What was said and sent on it goes too: a new device given this node
    // number starts with none of it.
    s.alerts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&device_id);
    s.last_errors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&device_id);
    s.recent
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&node_id);
    s.alarm_types
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&node_id);
    s.notified
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&node_id);
    let plugin_id = s.publisher.plugin_id().to_string();
    s.publisher
        .unregister_device(&plugin_id, &device_id)
        .await?;
    info!(
        node_id,
        device_id,
        "Z-Wave node {node_id} left the network, so {device_id} was removed from homeCore"
    );
    Ok(())
}

async fn on_node_event(s: &Arc<Shared>, ev: &RawEvent) -> Result<()> {
    let Some(node_id) = ev.node_id else {
        return Ok(());
    };
    let device_id = s.device_id(node_id);
    match ev.event.as_str() {
        "value updated" | "value added" | "value notification" => {
            if let Some(args) = &ev.args {
                on_value(s, node_id, args).await?;
            }
        }
        "value removed" => {
            if let Some(args) = &ev.args {
                on_value_removed(s, node_id, args).await?;
            }
        }
        "metadata updated" => {
            if let Some(args) = &ev.args {
                on_metadata(s, node_id, args);
            }
        }
        "notification" => {
            let cc = ev.get("ccId").and_then(Value::as_u64);
            if let Some(n) = s.net().nodes.get_mut(&node_id) {
                n.last_seen = Some(json!(Utc::now().to_rfc3339()));
            }
            if let (Some(113), Some(args)) = (cc, &ev.args) {
                if let Some(e) = lock::from_notification(args) {
                    s.notified
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(node_id, Instant::now());
                    publish_lock_event(s, node_id, e).await?;
                }
            }
            // The device's own "battery low" (zwave-js 15.10+): said until it
            // reads healthy again.
            if ev
                .args
                .as_ref()
                .is_some_and(|a| battery::is_warning_event(cc, a))
            {
                info!(
                    node_id,
                    device_id,
                    "Z-Wave node {node_id} ({device_id}) reports its battery is low; battery_low is set until it reads healthy again"
                );
                s.publisher
                    .publish_state_partial(&device_id, &json!({ "battery_low": true }))
                    .await?;
            }
        }
        "statistics updated" => {
            if let Some(st) = ev.get("statistics") {
                if let Some(n) = s.net().nodes.get_mut(&node_id) {
                    if let Some(seen) = st.get("lastSeen") {
                        n.last_seen = Some(seen.clone());
                    }
                    n.statistics = Some(st.clone());
                }
            }
        }
        "dead" | "alive" | "sleep" | "wake up" => {
            let status = match ev.event.as_str() {
                "dead" => 3,
                "alive" => 4,
                "sleep" => 1,
                _ => 2,
            };
            if let Some(n) = s.net().nodes.get_mut(&node_id) {
                n.status = Some(status);
                if status != 3 {
                    n.last_seen = Some(json!(Utc::now().to_rfc3339()));
                }
            }
            // Asleep is normal for a battery device; only dead is offline.
            if status != 1 {
                s.publisher
                    .publish_availability(&device_id, status != 3)
                    .await?;
            }
            // Sleep and wake-up are a battery device's routine, many times a
            // day: debug. Dead and alive change what homeCore shows.
            match status {
                3 => warn!(
                    node_id,
                    event = %ev.event,
                    "Z-Wave node {node_id} ({device_id}) is dead: the controller could not reach it. It is marked offline in homeCore until it answers again"
                ),
                4 => info!(
                    node_id,
                    event = %ev.event,
                    "Z-Wave node {node_id} ({device_id}) is alive again: the controller reached it. It is marked online in homeCore"
                ),
                _ => debug!(
                    node_id,
                    event = %ev.event,
                    "Z-Wave node {node_id} ({device_id}) reports {}; its availability is unchanged",
                    ev.event
                ),
            }
        }
        "node status changed" => {
            let status = ev
                .args
                .as_ref()
                .and_then(|a| a.get("status"))
                .and_then(Value::as_u64);
            if let Some(n) = s.net().nodes.get_mut(&node_id) {
                n.status = status.and_then(|v| u8::try_from(v).ok());
            }
            s.publisher
                .publish_availability(&device_id, status != Some(3))
                .await?;
        }
        // The interview is done: now the node can be described (H1 — the
        // event is `ready`, not "node ready").
        "ready" => {
            let parsed = ev.node_state.as_ref().and_then(NodeState::from_value);
            let node = match parsed {
                Some(n) => n,
                None => match refresh_node(s, node_id).await {
                    Ok(n) => n,
                    Err(e) => bail!("a ready node could not be read: {e}"),
                },
            };
            s.net().nodes.insert(node_id, node.clone());
            publish_node(s, &node).await?;
            info!(
                node_id,
                device_id,
                "Z-Wave node {node_id} ({}) finished its interview; published to homeCore as {device_id}",
                display_name(&node)
            );
        }
        "interview stage completed" => {
            if let Some(stage) = ev.get("stageName") {
                if let Some(n) = s.net().nodes.get_mut(&node_id) {
                    n.interview_stage = Some(stage.clone());
                }
            }
        }
        "interview completed" => {
            if let Some(n) = s.net().nodes.get_mut(&node_id) {
                n.interview_stage = Some(json!("Complete"));
            }
        }
        _ => debug!(event = %ev.event, node_id, "Unhandled node event"),
    }
    Ok(())
}

async fn on_value(s: &Arc<Shared>, node_id: u32, args: &Value) -> Result<()> {
    // Said without the frame: it may carry a code.
    let Ok(a) = serde_json::from_value::<ValueUpdatedArgs>(args.clone()) else {
        bail!("node {node_id}: a value event that does not parse");
    };
    // A lock's code: not held, not logged, not published.
    if crate::types::is_code_value(a.command_class, &a.property) {
        return Ok(());
    }
    let pk = a.property_key.as_ref().and_then(property_key_str);
    if let Some(n) = s.net().nodes.get_mut(&node_id) {
        // It reported, so it was heard.
        n.last_seen = Some(json!(Utc::now().to_rfc3339()));
        n.upsert_value(NodeValue {
            command_class: a.command_class,
            endpoint: a.endpoint,
            property: a.property.clone(),
            property_key: a.property_key.clone(),
            value: Some(a.new_value.clone()),
            metadata: args.get("metadata").cloned(),
        });
    }
    // A v1 lock alarm: its type and its level, in either order.
    if a.command_class == 113 && matches!(a.property.as_str(), "alarmType" | "alarmLevel") {
        let Some(n) = a.new_value.as_u64() else {
            return Ok(());
        };
        // The numbering decoded is locks'; a sensor's alarm type 9 is not a
        // jam.
        let is_lock = s
            .net()
            .nodes
            .get(&node_id)
            .is_some_and(|n| n.values.iter().any(|v| v.command_class == 98));
        if !is_lock {
            return Ok(());
        }
        let now = Instant::now();
        let pair = {
            let mut held = s.alarm_types.lock().unwrap_or_else(|e| e.into_inner());
            v1_pair(&mut held, node_id, a.property == "alarmType", n, now)
        };
        if let Some(e) = pair.and_then(|(kind, level)| lock::from_v1_alarm(kind, level)) {
            // A lock with Notification v2 sends the same report as an event
            // too, decoded by number rather than by guess; wait for it, and
            // say this only if it does not come.
            let s = s.clone();
            tokio::spawn(async move {
                tokio::time::sleep(V1_DEFER).await;
                let notified = s
                    .notified
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&node_id)
                    .copied();
                if said_by_notification(notified, now) {
                    debug!(
                        node_id,
                        action = e.action,
                        "A v1 alarm the lock's Notification event already said"
                    );
                    return;
                }
                let action = e.action;
                if let Err(err) = publish_lock_event(&s, node_id, e).await {
                    warn!(
                        node_id,
                        action,
                        error = %err,
                        "Could not publish the lock on Z-Wave node {node_id}'s {} report (from its older alarm report) to homeCore: {err}. It is not sent again",
                        action
                    );
                }
            });
        }
        return Ok(());
    }
    // A slot's code switched on or off, or cleared: its name may go.
    if a.command_class == 99 && a.property == "userIdStatus" {
        if let (Some(slot), Some(0)) = (
            pk.as_deref().and_then(|p| p.parse::<u32>().ok()),
            a.new_value.as_u64(),
        ) {
            if s.names.of(node_id).contains_key(&slot) {
                if let Err(e) = s.names.set(node_id, slot, None).await {
                    warn!(
                        node_id,
                        slot,
                        error = %e,
                        "The lock on Z-Wave node {node_id} cleared code slot {slot}, but the slot's name could not be removed from disk: {e}. The name may come back after a restart"
                    );
                }
                republish_schema(s, node_id).await;
            }
        }
        return Ok(());
    }
    // Raw nulls (a value going idle, briefly unknown) are not published: a
    // null in a partial deletes the attribute. A null the translation means
    // ("a lock in an unknown state") is.
    if a.new_value.is_null() {
        return Ok(());
    }
    let mut pairs = value_pairs(
        node_id,
        a.command_class,
        a.endpoint,
        &a.property,
        pk.as_deref(),
        &a.new_value,
        &s.translator,
    );
    if battery::is_input(a.command_class, &a.property, pk.as_deref()) {
        if let Some(node) = s.node(node_id) {
            let state = build_state(&node, &s.translator);
            if let Some(low) = state.get("battery_low") {
                pairs.push(("battery_low".into(), low.clone()));
            }
        }
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let keys: Vec<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let cause = s.cause(node_id, &keys, false);
    let patch: Map<String, Value> = pairs.into_iter().collect();
    let patch = Value::Object(patch);
    let device_id = s.device_id(node_id);
    s.publish_caused(node_id, &patch, cause).await?;
    update_alerts(s, &device_id, &patch).await;
    Ok(())
}

/// Half a v1 alarm, seen at a moment: its type, its level.
#[derive(Debug, Default)]
pub struct V1Halves {
    kind: Option<(u64, Instant)>,
    level: Option<(u64, Instant)>,
}

/// How far apart a v1 alarm's type and level may arrive and still be one
/// report. They come in one frame, as two value updates.
const V1_PAIR_WINDOW: Duration = Duration::from_secs(3);
/// How long a v1 alarm waits for the same report's Notification event.
const V1_DEFER: Duration = Duration::from_millis(1500);

/// Take one half of a v1 alarm; the pair `(type, level)` once both are in.
///
/// Either half may come first, and a half left over from an earlier report
/// (one whose other half never came) is dropped rather than paired with
/// this report's. It used to be: only type-then-level paired, a level that
/// came first was lost, and a type left over paired with the next level.
fn v1_pair(
    held: &mut HashMap<u32, V1Halves>,
    node_id: u32,
    is_type: bool,
    n: u64,
    now: Instant,
) -> Option<(u64, u64)> {
    let halves = held.entry(node_id).or_default();
    let fresh = |h: Option<(u64, Instant)>| {
        h.filter(|(_, at)| now.saturating_duration_since(*at) <= V1_PAIR_WINDOW)
    };
    halves.kind = fresh(halves.kind);
    halves.level = fresh(halves.level);
    if is_type {
        halves.kind = Some((n, now));
    } else {
        halves.level = Some((n, now));
    }
    match (halves.kind, halves.level) {
        (Some((kind, _)), Some((level, _))) => {
            held.remove(&node_id);
            Some((kind, level))
        }
        _ => None,
    }
}

/// Whether the lock said this v1 alarm (paired at `paired`) as a
/// Notification event too: one that came just before it, or since.
fn said_by_notification(notified: Option<Instant>, paired: Instant) -> bool {
    notified.is_some_and(|at| at + V1_PAIR_WINDOW >= paired)
}

async fn publish_lock_event(s: &Shared, node_id: u32, e: LockEvent) -> Result<()> {
    let device_id = s.device_id(node_id);
    let mut patch = e.patch(&Utc::now().to_rfc3339());
    match e.action {
        "jammed" => patch["jammed"] = json!(true),
        "locked" | "unlocked" => patch["jammed"] = json!(false),
        _ => {}
    }
    info!(
        node_id,
        device_id,
        action = e.action,
        method = ?e.method,
        slot = ?e.slot,
        "The lock on Z-Wave node {node_id} ({device_id}) reports {} (how: {}{}); publishing it to homeCore",
        e.action,
        e.method.unwrap_or("not said"),
        e.slot.map(|n| format!(", code slot {n}")).unwrap_or_default()
    );
    // A lock or unlock "by radio" right after homeCore asked for one is
    // homeCore's: say who.
    let cause = (e.method == Some("rf"))
        .then(|| s.cause(node_id, &["locked"], false))
        .flatten();
    s.publish_caused(node_id, &patch, cause).await?;
    update_alerts(s, &device_id, &patch).await;
    Ok(())
}

async fn on_value_removed(s: &Shared, node_id: u32, args: &Value) -> Result<()> {
    // Said without the frame: it may carry a code.
    let Ok(a) = serde_json::from_value::<ValueUpdatedArgs>(args.clone()) else {
        bail!("node {node_id}: a value event that does not parse");
    };
    let key = crate::types::value_key(
        a.command_class,
        a.endpoint,
        &a.property,
        a.property_key.as_ref(),
    );
    let removed = s
        .net()
        .nodes
        .get_mut(&node_id)
        .and_then(|n| n.remove_value(&key));
    let pk = a.property_key.as_ref().and_then(property_key_str);
    let probe = removed
        .and_then(|v| v.value)
        .filter(|v| !v.is_null())
        .unwrap_or(json!(0));
    let names: Vec<String> = value_pairs(
        node_id,
        a.command_class,
        a.endpoint,
        &a.property,
        pk.as_deref(),
        &probe,
        &s.translator,
    )
    .into_iter()
    .map(|(k, _)| k)
    .collect();
    if names.is_empty() {
        return Ok(());
    }
    let patch: Map<String, Value> = names.into_iter().map(|k| (k, Value::Null)).collect();
    s.publisher
        .publish_state_partial(&s.device_id(node_id), &Value::Object(patch))
        .await?;
    Ok(())
}

fn on_metadata(s: &Shared, node_id: u32, args: &Value) {
    let cc = args.get("commandClass").and_then(Value::as_u64);
    let ep = args.get("endpoint").and_then(Value::as_u64).unwrap_or(0);
    let prop = args.get("property").map(|p| match p {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let pk = args.get("propertyKey").and_then(property_key_str);
    let (Some(cc), Some(prop), Some(meta)) = (cc, prop, args.get("metadata")) else {
        return;
    };
    s.translator
        .learn_metadata(node_id, cc as u32, ep as u32, &prop, pk.as_deref(), meta);
    if let Some(n) = s.net().nodes.get_mut(&node_id) {
        let key = crate::types::value_key(cc as u32, ep as u32, &prop, args.get("propertyKey"));
        match n.values.iter_mut().find(|v| v.key() == key) {
            Some(v) => v.metadata = Some(meta.clone()),
            None if !crate::types::is_code_value(cc as u32, &prop) => n.values.push(NodeValue {
                command_class: cc as u32,
                endpoint: ep as u32,
                property: prop,
                property_key: args.get("propertyKey").cloned(),
                value: None,
                metadata: Some(meta.clone()),
            }),
            None => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Device commands
// ---------------------------------------------------------------------------

/// How many commands may wait for one node before more are refused.
pub const NODE_QUEUE: usize = 32;

/// Take device commands as they come and hand each to its node's worker.
///
/// **One worker per node**, so a node's commands reach Z-Wave JS one at a
/// time in the order they came: "off" then "on" can't arrive as "on" then
/// "off". Each used to run on a task of its own, and two to the same node
/// raced each other. Different nodes still run side by side — a slow lock
/// does not hold up a switch.
async fn command_intake(s: Arc<Shared>, mut cmd_rx: mpsc::Receiver<(String, Value)>) {
    let mut workers: HashMap<u32, mpsc::Sender<(String, Value)>> = HashMap::new();
    while let Some((device_id, cmd)) = cmd_rx.recv().await {
        let Some(node_id) = s.node_of(&device_id) else {
            warn!(
                device_id,
                "Refused a command for {device_id}: it is not a node on this Z-Wave network (removed, or never one). Nothing was sent; the command is reported failed"
            );
            report(
                &s,
                &device_id,
                "set",
                &cmd,
                Err("this is not one of this Z-Wave network's devices".into()),
            )
            .await;
            continue;
        };
        let tx = workers.entry(node_id).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(NODE_QUEUE);
            tokio::spawn(node_worker(s.clone(), node_id, rx));
            tx
        });
        if let Err(e) = tx.try_send((device_id, cmd)) {
            let (device_id, cmd, why) = match e {
                mpsc::error::TrySendError::Full((id, cmd)) => (
                    id,
                    cmd,
                    "too many commands are waiting for this device; this one was not sent",
                ),
                // The worker never ends while its sender is held; said all
                // the same rather than dropped.
                mpsc::error::TrySendError::Closed((id, cmd)) => {
                    workers.remove(&node_id);
                    (
                        id,
                        cmd,
                        "the device's command worker stopped; this one was not sent",
                    )
                }
            };
            s.publisher.dropped_commands().record(&device_id, why);
            report(&s, &device_id, "set", &cmd, Err(why.into())).await;
        }
    }
    warn!("hc-zwave's command channel from homeCore closed (its connection to homeCore's broker ended), so no more device commands are taken. Restart hc-zwave to take commands again");
}

/// One node's commands, one after another. Each holds the node's turn
/// ([`Shared::node_turn`]) so an action writing to the same node — a code, a
/// setting — waits for it too.
async fn node_worker(s: Arc<Shared>, node_id: u32, mut rx: mpsc::Receiver<(String, Value)>) {
    while let Some((device_id, cmd)) = rx.recv().await {
        let _turn = s.node_turn(node_id).await;
        execute_command(&s, &device_id, &cmd).await;
    }
}

/// The `node.set_value` for one write.
pub fn set_value_msg(node_id: u32, w: &translator::Write) -> Value {
    let mut msg = json!({
        "command": "node.set_value",
        "nodeId": node_id,
        "valueId": value_id(w.command_class, w.endpoint, &w.property, w.property_key.as_ref()),
        "value": w.value,
    });
    if let Some(options) = &w.options {
        msg["options"] = options.clone();
    }
    msg
}

/// A zwave-js value id. A Configuration parameter's property is a number on
/// the wire.
pub fn value_id(cc: u32, endpoint: u32, property: &str, property_key: Option<&Value>) -> Value {
    let property = match (cc, property.parse::<u64>()) {
        (112, Ok(n)) => json!(n),
        _ => json!(property),
    };
    let mut id = json!({
        "commandClass": cc,
        "endpoint": endpoint,
        "property": property,
    });
    if let Some(pk) = property_key {
        id["propertyKey"] = pk.clone();
    }
    id
}

/// Send one `node.set_value` and say how it went: taken by the device, or
/// not. A code's value is never in the answer's error.
///
/// "Sent" is not "taken". A device that confirms with Supervision is
/// believed; one that doesn't (zwave-js answers "success, unsupervised") is
/// checked against what it then reports, or asked — see [`crate::confirm`].
pub async fn set_value(s: &Shared, node_id: u32, w: &translator::Write) -> Result<(), String> {
    info!(
        node_id,
        cc = w.command_class,
        endpoint = w.endpoint,
        property = %w.property,
        "Setting {} on Z-Wave node {node_id} (command class {}, endpoint {}, property {}), as a command or action asked",
        w.attribute,
        w.command_class,
        w.endpoint,
        w.property
    );
    if w.command_class != 99 {
        debug!(node_id, value = %w.value, "node.set_value value");
    }
    let answer = s
        .client
        .request(set_value_msg(node_id, w), SET_VALUE_TIMEOUT)
        .await
        .map_err(|e| e.message)?;
    zwclient::set_value_outcome(&answer)?;
    if zwclient::set_value_supervised(&answer) {
        return Ok(());
    }
    crate::confirm::confirm(s, node_id, w).await
}

async fn execute_command(s: &Shared, device_id: &str, cmd: &Value) {
    let Some(node_id) = s.node_of(device_id) else {
        report(
            s,
            device_id,
            "set",
            cmd,
            Err("this is not one of this Z-Wave network's devices".into()),
        )
        .await;
        return;
    };
    // Every command is answered: core settles a device's commands oldest
    // first by their results, so one left unanswered would be settled by
    // the next one's.
    const NOTHING: &str = "the command needs an attribute to set or an action";
    let Some(obj) = cmd.as_object() else {
        report(s, device_id, "set", cmd, Err(NOTHING.into())).await;
        return;
    };
    if let Some(action) = obj.get("action").and_then(Value::as_str) {
        let r = device_action(s, node_id, action, obj).await;
        report(s, device_id, action, cmd, r).await;
        return;
    }
    let (writes, unrecognised) = s.translator.commands(node_id, obj);
    if writes.is_empty() {
        let why = if unrecognised.is_empty() {
            NOTHING.to_string()
        } else {
            warn!(
                node_id,
                device_id,
                attributes = ?unrecognised,
                "Refused a command for {device_id} (Z-Wave node {node_id}): it has nothing it can write for {}. Nothing was sent; the command is reported failed",
                unrecognised.join(", ")
            );
            format!("this device can't be set to {}", unrecognised.join(", "))
        };
        report(s, device_id, "set", cmd, Err(why)).await;
        return;
    }
    let operation = writes
        .iter()
        .map(|w| w.attribute.as_str())
        .collect::<Vec<_>>()
        .join(",");
    // Wait a moment for a connection that is coming back — no longer.
    if !s.client.wait_ready(COMMAND_TTL).await {
        report(
            s,
            device_id,
            &operation,
            cmd,
            Err("Z-Wave JS is not connected, so it was not sent".into()),
        )
        .await;
        return;
    }
    s.recent.lock().unwrap_or_else(|e| e.into_inner()).insert(
        node_id,
        (
            cmd.clone(),
            writes.iter().map(|w| w.attribute.clone()).collect(),
            Instant::now(),
        ),
    );
    let mut failed = Vec::new();
    for w in &writes {
        if let Err(e) = set_value(s, node_id, w).await {
            failed.push(format!("{}: {e}", w.attribute));
        }
    }
    let mut result = if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    };
    if result.is_ok() && !unrecognised.is_empty() {
        result = Err(format!(
            "this device can't be set to {}",
            unrecognised.join(", ")
        ));
    }
    report(s, device_id, &operation, cmd, result).await;
}

/// A device action (`{"action": …}`) on a node.
async fn device_action(
    s: &Shared,
    node_id: u32,
    action: &str,
    obj: &Map<String, Value>,
) -> Result<(), String> {
    match action {
        "set_code_enabled" => {
            let slot =
                crate::actions::slot_of(obj.get("slot")).ok_or("set_code_enabled needs 'slot'")?;
            let enabled = obj
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("set_code_enabled needs 'enabled' (true or false)")?;
            if !s.client.wait_ready(COMMAND_TTL).await {
                return Err("Z-Wave JS is not connected, so it was not sent".into());
            }
            crate::actions::set_code_enabled(s, node_id, slot, enabled).await
        }
        other => Err(format!("unknown action \"{other}\"")),
    }
}

/// A failure's kind, for `plugin_command_result`.
pub fn error_code(e: &str) -> &'static str {
    let l = e.to_ascii_lowercase();
    if l.contains("not connected") {
        "not_connected"
    } else if l.contains("too many commands") {
        "busy"
    } else if l.contains("not one of this z-wave network") {
        "unknown_device"
    } else if l.contains("did not answer") || l.contains("closed before") {
        "no_answer"
    } else if l.contains("unknown action") {
        "unknown_action"
    } else if l.contains("needs") || l.contains("can't be set") || l.contains("does not take") {
        "invalid_params"
    } else {
        "rejected"
    }
}

/// Say how a command went: on the device (`last_command_error`, null once
/// one succeeds), as `cmd/result`, and as a `plugin_command_result` event.
/// `cmd` is the command answered: the answer names it (`_hc.command_id`).
pub async fn report(
    s: &Shared,
    device_id: &str,
    operation: &str,
    cmd: &Value,
    result: Result<(), String>,
) {
    note_on_device(s, device_id, operation, &result).await;
    // `cmd/result` first: homeCore then ignores this plugin's older
    // `plugin_command_result` events, which any plugin could send.
    let said = match &result {
        Ok(()) => plugin_sdk_rs::CommandResult::ok(),
        Err(e) => plugin_sdk_rs::CommandResult::failed(error_code(e), e.as_str()),
    }
    .for_command(cmd);
    if let Err(e) = s.publisher.publish_command_result(device_id, &said).await {
        warn!(
            device_id,
            operation,
            error = %e,
            "Couldn't tell homeCore how the command {operation} for {device_id} went: {e}. homeCore counts the command as unconfirmed unless the device's state shows the change"
        );
    }
    result_event(s, device_id, operation, &result).await;
}

/// Say how something done to a device went that was not a device command
/// (an action from the plugin's page): on the device and as an event, but
/// not as a `cmd/result`, which core would take as the answer to whatever
/// device command was waiting.
pub async fn note_result(
    s: &Shared,
    device_id: &str,
    operation: &str,
    result: &Result<(), String>,
) {
    note_on_device(s, device_id, operation, result).await;
    result_event(s, device_id, operation, result).await;
}

/// `last_command_error` on the device, when it changes.
async fn note_on_device(s: &Shared, device_id: &str, operation: &str, result: &Result<(), String>) {
    if let Err(e) = result {
        warn!(
            device_id,
            operation,
            error = %e,
            "{operation} on {device_id} failed: {e}. It is shown as the device's last_command_error and not retried"
        );
    }
    let now = result.as_ref().err().cloned();
    let changed = {
        let mut held = s.last_errors.lock().unwrap_or_else(|e| e.into_inner());
        let before = held.insert(device_id.to_string(), now.clone());
        before.flatten() != now
    };
    if changed {
        if let Err(e) = s
            .publisher
            .publish_state_partial(device_id, &json!({ "last_command_error": now }))
            .await
        {
            warn!(
                device_id,
                error = %e,
                "Could not update {device_id}'s last_command_error in homeCore after {operation}: {e}. It shows the previous value until the next command"
            );
        }
        // homeCore takes any state as a sign of life; while Z-Wave JS is
        // away, say again that the device is not reachable.
        if !s.client.is_ready() {
            if let Err(e) = s.publisher.publish_availability(device_id, false).await {
                warn!(
                    device_id,
                    error = %e,
                    "Could not mark {device_id} unavailable again while zwave-js-server is away: {e}. homeCore may show it as online until the connection is back"
                );
            }
        }
    }
}

/// The `plugin_command_result` event.
async fn result_event(s: &Shared, device_id: &str, operation: &str, result: &Result<(), String>) {
    let mut payload = json!({
        "plugin_id": s.publisher.plugin_id(),
        "device_id": device_id,
        "operation": operation,
        "success": result.is_ok(),
    });
    if let Err(e) = result {
        payload["error"] = json!(e);
        payload["error_code"] = json!(error_code(e));
    }
    if let Err(e) = s
        .publisher
        .publish_event("plugin_command_result", &payload)
        .await
    {
        warn!(
            device_id,
            operation,
            error = %e,
            "Could not publish the plugin_command_result event for {operation} on {device_id}: {e}. The command's own result was still sent; only the event is missing"
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// What other modules' tests need from here.
#[cfg(test)]
pub mod tests_support {
    use super::*;

    pub fn state_of(node: &NodeState, translator: &Translator) -> Value {
        let state = build_state(node, translator);
        let mut all = state.as_object().cloned().unwrap_or_default();
        all.extend(retired_state(node, translator, &state));
        Value::Object(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(j: Value) -> NodeState {
        NodeState::from_value(&j).expect("test fixture must parse")
    }

    fn classed(generic: &str, specific: &str) -> NodeState {
        node(json!({
            "nodeId": 1,
            "deviceClass": {
                "generic":  { "key": 0, "label": generic },
                "specific": { "key": 0, "label": specific },
            },
        }))
    }

    /// Every temperature a node publishes — named or not — is °C and says so.
    /// An unmapped setpoint (`cc67_…`) or temperature (`cc49_…`) used to go
    /// out in the device's own unit with none declared.
    #[test]
    fn every_temperature_is_published_and_declared_in_celsius() {
        let n = node(json!({
            "nodeId": 9,
            "deviceClass": {
                "generic":  { "key": 8, "label": "Thermostat" },
                "specific": { "key": 6, "label": "General Thermostat V2" },
            },
            "values": [
                { "commandClass": 49, "endpoint": 0, "property": "Air temperature",
                  "value": 68, "metadata": { "unit": "°F" } },
                // A scale the alias table does not take: the raw name, in °C.
                { "commandClass": 49, "endpoint": 0, "property": "Water temperature",
                  "value": 104, "metadata": { "unit": "°F" } },
                { "commandClass": 67, "endpoint": 0, "property": "setpoint",
                  "propertyKey": 1, "value": 68, "metadata": { "unit": "°F" } },
                { "commandClass": 67, "endpoint": 0, "property": "setpoint",
                  "propertyKey": 11, "value": 62.6, "metadata": { "unit": "°F" } },
                { "commandClass": 67, "endpoint": 0, "property": "setpoint",
                  "propertyKey": 13, "value": 18 },
                { "commandClass": 49, "endpoint": 0, "property": "Humidity",
                  "value": 40, "metadata": { "unit": "%" } },
            ],
        }));
        let t = Translator::new();
        t.learn_node(&n);
        let state = build_state(&n, &t);
        assert_eq!(state["temperature"].as_f64(), Some(20.0));
        assert_eq!(state["heat_setpoint"].as_f64(), Some(20.0));
        assert_eq!(state["cc49_water_temperature"].as_f64(), Some(40.0));
        assert_eq!(state["cc67_setpoint_pk11"].as_f64(), Some(17.0));
        assert_eq!(state["cc67_setpoint_pk13"].as_f64(), Some(18.0));
        assert_eq!(state["humidity"].as_f64(), Some(40.0));

        let schema = crate::schema::node_schema(&n, &state, &t, &Default::default()).unwrap();
        let schema: plugin_sdk_rs::types::DeviceSchema = serde_json::from_value(schema).unwrap();
        for name in [
            "temperature",
            "heat_setpoint",
            "cc49_water_temperature",
            "cc67_setpoint_pk11",
            "cc67_setpoint_pk13",
        ] {
            assert_eq!(
                schema.attributes[name].unit.as_deref(),
                Some("°C"),
                "{name}"
            );
        }
        plugin_sdk_rs::conformance::check_temperatures(&schema).assert_ok();
    }

    #[test]
    fn the_class_decides_where_it_is_decisive() {
        assert_eq!(
            device_type_for(&classed("Binary Switch", "Binary Power Switch"), &json!({})),
            Some("switch")
        );
        assert_eq!(
            device_type_for(
                &classed("Entry Control", "Secure Keypad Door Lock"),
                &json!({})
            ),
            Some("lock")
        );
        assert_eq!(
            device_type_for(&classed("Static Controller", "PC Controller"), &json!({})),
            Some("gateway")
        );
        assert_eq!(
            device_type_for(
                &classed("Entry Control", "Secure Barrier Add-on"),
                &json!({})
            ),
            Some("cover")
        );
        assert_eq!(
            device_type_for(
                &classed("Multilevel Switch", "Motor Control Class C"),
                &json!({})
            ),
            Some("cover")
        );
    }

    #[test]
    fn what_the_node_reports_breaks_the_tie_the_class_cannot() {
        let sensor = classed("Notification Sensor", "Notification Sensor");
        assert_eq!(
            device_type_for(&sensor, &json!({ "open": true })),
            Some("contact_sensor")
        );
        assert_eq!(
            device_type_for(&sensor, &json!({ "motion": false, "tampered": false })),
            Some("motion_sensor")
        );
        assert_eq!(
            device_type_for(&sensor, &json!({ "illuminance": 40 })),
            Some("sensor")
        );
        // A lock reports its door too, and is still a lock.
        let bare = node(json!({ "nodeId": 7 }));
        assert_eq!(
            device_type_for(&bare, &json!({ "locked": true, "open": false })),
            Some("lock")
        );
    }

    #[test]
    fn a_node_that_has_not_been_interviewed_claims_nothing() {
        let bare = node(json!({ "nodeId": 7 }));
        assert_eq!(device_type_for(&bare, &json!({})), None);
    }

    /// Every retired spelling is cleared, along with the raw names of values
    /// that now have a shared one or are not state — and nothing the node
    /// publishes now.
    #[test]
    fn retired_names_are_cleared_and_current_ones_kept() {
        let n = node(json!({
            "nodeId": 3,
            "values": [
                { "commandClass": 38, "endpoint": 0, "property": "currentValue", "value": 50 },
                { "commandClass": 68, "endpoint": 0, "property": "mode", "value": 1 },
                { "commandClass": 102, "endpoint": 0, "property": "targetState", "value": 255 },
                { "commandClass": 99, "endpoint": 0, "property": "userIdStatus", "propertyKey": 1, "value": 1 },
                { "commandClass": 112, "endpoint": 0, "property": 3, "value": 7 },
                { "commandClass": 114, "endpoint": 0, "property": "manufacturerId", "value": 99 }
            ]
        }));
        let t = Translator::new();
        t.learn_node(&n);
        let state = build_state(&n, &t);
        let cleared = retired_state(&n, &t, &state);
        let mut names: Vec<&str> = cleared.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                "battery",
                "bolt_status",
                "brightness",
                "cc102_targetstate",
                "cc112_3",
                "cc114_manufacturerid",
                "cc38_currentvalue",
                "cc68_mode",
                "cc99_useridstatus_pk1",
                "co",
                "co2_ppm",
                "contact_open",
                "door_status",
                "latch_status",
                "location",
                "mode",
                "name",
                "tamper",
                "target_temp",
            ]
        );
        assert!(cleared.values().all(Value::is_null));
        for kept in ["brightness_pct", "on", "fan_mode"] {
            assert!(state.get(kept).is_some(), "{kept}");
            assert!(!cleared.contains_key(kept), "{kept}");
        }
        // NOISE: none of these are state any more.
        for gone in ["cc112_3", "cc114_manufacturerid", "name"] {
            assert!(state.get(gone).is_none(), "{gone}");
        }
    }

    /// A lock at 23 % is low (homeCore's alerts see `battery_low`); a sensor
    /// at 23 % is left to homeCore's own line; new batteries clear it.
    #[test]
    fn a_locks_battery_is_low_from_thirty_percent() {
        let at = |generic: &str, specific: &str, pct: u64| {
            node(json!({
                "nodeId": 23,
                "deviceClass": {
                    "generic":  { "key": 0, "label": generic },
                    "specific": { "key": 0, "label": specific },
                },
                "values": [ { "commandClass": 128, "endpoint": 0, "property": "level", "value": pct } ]
            }))
        };
        let state = |n: &NodeState| {
            let t = Translator::new();
            t.learn_node(n);
            build_state(n, &t)
        };
        let lock = state(&at("Entry Control", "Secure Keypad Door Lock", 23));
        assert_eq!(lock["battery_pct"], json!(23));
        assert_eq!(lock["battery_low"], json!(true));
        let sensor = state(&at("Notification Sensor", "Notification Sensor", 23));
        assert!(sensor.get("battery_low").is_none());
        let fresh = state(&at("Entry Control", "Secure Keypad Door Lock", 100));
        assert_eq!(fresh["battery_low"], json!(false));
    }

    /// M10: a node's name and room are not published as state.
    #[test]
    fn name_and_location_are_not_state() {
        let n = node(json!({
            "nodeId": 4, "name": "Plug - Office AC", "location": "Office",
            "values": [ { "commandClass": 37, "endpoint": 0, "property": "currentValue", "value": true } ]
        }));
        let t = Translator::new();
        t.learn_node(&n);
        let state = build_state(&n, &t);
        assert_eq!(state, json!({ "on": true }));
        assert_eq!(display_name(&n), "Plug - Office AC");
        let unnamed = node(json!({ "nodeId": 4, "label": "ZEN15" }));
        assert_eq!(display_name(&unnamed), "ZEN15");
        assert_eq!(display_name(&node(json!({ "nodeId": 4 }))), "Node 4");
    }

    #[test]
    fn set_value_carries_the_fade_as_options() {
        let mut w = translator::Write {
            command_class: 38,
            endpoint: 0,
            property: "targetValue".into(),
            property_key: None,
            value: json!(99),
            options: Some(json!({ "transitionDuration": "2s" })),
            attribute: "brightness_pct".into(),
        };
        let msg = set_value_msg(4, &w);
        assert_eq!(msg["command"], "node.set_value");
        assert_eq!(msg["value"], 99);
        assert_eq!(msg["options"], json!({ "transitionDuration": "2s" }));
        assert!(msg["valueId"].get("propertyKey").is_none());
        w.options = None;
        w.property_key = Some(json!(1));
        w.endpoint = 2;
        let msg = set_value_msg(4, &w);
        assert!(msg.get("options").is_none());
        assert_eq!(msg["valueId"]["propertyKey"], 1);
        assert_eq!(msg["valueId"]["endpoint"], 2);
        // A setting's property is a number on the wire.
        let p = translator::Write {
            command_class: 112,
            property: "3".into(),
            property_key: None,
            ..w
        };
        assert_eq!(set_value_msg(4, &p)["valueId"]["property"], 3);
    }

    /// M9: only mains-powered nodes are polled at startup — a lock is not.
    #[test]
    fn only_mains_nodes_are_polled() {
        let mains = node(json!({ "nodeId": 1, "isListening": true }));
        let lock =
            node(json!({ "nodeId": 2, "isListening": false, "isFrequentListening": "1000ms" }));
        let sensor =
            node(json!({ "nodeId": 3, "isListening": false, "isFrequentListening": false }));
        let controller =
            node(json!({ "nodeId": 1, "isListening": true, "isControllerNode": true }));
        assert!(should_poll(&mains));
        assert!(!should_poll(&lock));
        assert!(!should_poll(&sensor));
        assert!(!should_poll(&controller));
    }

    fn val(cc: u32, ep: u32, prop: &str) -> Value {
        json!({ "commandClass": cc, "endpoint": ep, "property": prop })
    }

    #[test]
    fn polls_cover_every_endpoint_and_only_primary_values() {
        let n = node(json!({
            "nodeId": 1, "isListening": true,
            "values": [
                val(37, 1, "currentValue"), val(37, 2, "currentValue"),
                val(37, 0, "targetValue"), val(50, 0, "value"), val(98, 0, "currentMode")
            ]
        }));
        assert_eq!(
            primary_state_values_to_poll(&n),
            vec![
                (37, 1, "currentValue".into()),
                (37, 2, "currentValue".into()),
                (98, 0, "currentMode".into()),
            ]
        );
    }

    #[test]
    fn device_ids_round_trip() {
        let p = DevicePublisher::test_instance("plugin.zwave");
        // House nodes: the controller (ZST39 LR), the living-room lock and the
        // test motion sensor.
        for (node, new) in [(1, "zwave.1"), (23, "zwave.23"), (46, "zwave.46")] {
            assert_eq!(node_local_id(node), node.to_string());
            assert_eq!(node_device_id(&p, node), new);
            assert_eq!(node_of_device(&p, new), Some(node));
        }
        // Ids without an instance, another instance's, and numbers written another way are
        // not this instance's nodes.
        for other in [
            "zwave_5",
            "zwave-2.5",
            "hue.5",
            "zwave.x",
            "zwave.05",
            "zwave.",
            "5",
        ] {
            assert_eq!(node_of_device(&p, other), None, "{other}");
        }
        // A second stick is a second instance with the same node numbers.
        let second = DevicePublisher::test_instance("plugin.zwave-2");
        assert_eq!(node_device_id(&second, 5), "zwave-2.5");
        assert_eq!(node_of_device(&second, "zwave-2.5"), Some(5));
        assert_eq!(node_of_device(&second, "zwave.5"), None);
        assert!(check_instance(&p).is_ok());
        assert!(check_instance(&DevicePublisher::test_instance("plugin.bad_name")).is_err());
    }

    #[test]
    fn errors_have_kinds() {
        assert_eq!(
            error_code("Z-Wave JS is not connected, so it was not sent"),
            "not_connected"
        );
        assert_eq!(
            error_code("Z-Wave JS did not answer within 25 s"),
            "no_answer"
        );
        assert_eq!(error_code("unknown action \"x\""), "unknown_action");
        assert_eq!(error_code("on: the device did not do it"), "rejected");
    }

    /// Whether a command was answered (`report` was called for it).
    fn answered(s: &Shared, device_id: &str) -> Option<Option<String>> {
        s.last_errors.lock().unwrap().get(device_id).cloned()
    }

    /// Core settles a device's commands oldest first by their results, so a
    /// command that gets none leaves the next one's result to settle it. A
    /// command with nothing to write — only a fade, only a correlation id,
    /// not even an object — got no result at all.
    #[test]
    fn a_command_with_nothing_to_do_is_still_answered() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (device_id, cmd) in [
            ("zwave.5", json!({ "transition_ms": 500 })),
            ("zwave.6", json!({ "correlation_id": "abc" })),
            ("zwave.7", json!("on")),
        ] {
            let s = shared();
            rt.block_on(execute_command(&s, device_id, &cmd));
            let said = answered(&s, device_id);
            assert!(
                matches!(&said, Some(Some(e)) if error_code(e) == "invalid_params"),
                "{cmd}: {said:?}"
            );
        }
    }

    /// A node that leaves takes what the plugin remembered of it with it. Its
    /// alerts stayed: a new device given the same node number had the old
    /// one's "Overloaded" said on it at its first publish, and nothing it
    /// reported would ever clear it if it had no Power Management.
    #[test]
    fn a_node_that_leaves_takes_its_alerts_with_it() {
        let s = shared();
        s.net().nodes.insert(5, node(json!({ "nodeId": 5 })));
        s.alerts
            .lock()
            .unwrap()
            .insert("zwave.5".into(), vec!["overload".into()]);
        s.last_errors.lock().unwrap().insert(
            "zwave.5".into(),
            Some("on: the device did not do it".into()),
        );
        s.recent.lock().unwrap().insert(
            5,
            (json!({ "on": true }), vec!["on".into()], Instant::now()),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _ = rt.block_on(forget_node(&s, 5));
        assert!(s.net().nodes.is_empty());
        assert!(s.alerts.lock().unwrap().get("zwave.5").is_none());
        assert!(s.last_errors.lock().unwrap().get("zwave.5").is_none());
        assert!(s.recent.lock().unwrap().get(&5).is_none());
    }

    /// The connection went while the controller was adding a device, so
    /// "inclusion stopped" never came. The next `start_listening` says what
    /// the controller is doing now; the status kept saying "including" over
    /// it for as long as the plugin ran.
    #[test]
    fn a_fresh_controller_snapshot_says_what_it_is_doing() {
        let s = shared();
        s.net().inclusion = Some("including".into());
        let answer = json!({ "state": {
            "controller": { "homeId": 1, "inclusionState": 0 },
            "nodes": []
        }});
        apply_state(&s, &answer).unwrap();
        let status = s.net().status("ws://x", &s.publisher);
        assert_eq!(status["controller"]["inclusion"], "idle");
    }

    fn shared() -> Arc<Shared> {
        let dir = std::env::temp_dir().join(format!("hc-zwave-bridge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("plugin.zwave.toml");
        Shared::new(
            toml::from_str("").unwrap(),
            config_path.to_str().unwrap(),
            DevicePublisher::test_instance("plugin.zwave"),
            PluginNotices::test_instance(),
        )
    }

    /// A node excluded while the plugin was reconnecting (from Z-Wave JS UI,
    /// say) is absent from the next `start_listening`. It must not stay in
    /// what the plugin knows of the network: `status` kept listing it, the
    /// page never offered to remove its device, and `forget_device` refused
    /// for ever — "it is still in the Z-Wave network".
    #[test]
    fn a_node_missing_from_a_new_start_listening_is_no_longer_known() {
        let s = shared();
        for id in [5, 7, 9] {
            s.net().nodes.insert(id, node(json!({ "nodeId": id })));
        }
        let answer = json!({ "state": {
            "controller": { "homeId": 1 },
            "nodes": [
                { "nodeId": 5 },
                // Present, but its header does not parse: kept as it was.
                { "nodeId": 9, "name": 42 }
            ]
        }});
        let nodes = apply_state(&s, &answer).unwrap();
        assert_eq!(nodes.len(), 1);
        let known: Vec<u32> = s.net().nodes.keys().copied().collect();
        assert_eq!(known, vec![5, 9]);
    }

    /// A switch node (mains), known to the translator and the network.
    fn switch_node(s: &Shared, node_id: u32) {
        let n = node(json!({
            "nodeId": node_id, "isListening": true,
            "values": [
                { "commandClass": 37, "endpoint": 0, "property": "currentValue", "value": false },
                { "commandClass": 37, "endpoint": 0, "property": "targetValue", "value": false }
            ]
        }));
        s.translator.learn_node(&n);
        s.net().nodes.insert(node_id, n);
    }

    /// The next frame sent on a test connection, parsed.
    async fn next_sent(
        sent: &mut mpsc::UnboundedReceiver<tokio_tungstenite::tungstenite::Message>,
    ) -> Value {
        match tokio::time::timeout(Duration::from_secs(5), sent.recv()).await {
            Ok(Some(tokio_tungstenite::tungstenite::Message::Text(t))) => {
                serde_json::from_str(&t).unwrap()
            }
            other => panic!("nothing sent: {other:?}"),
        }
    }

    /// Commands to one node used to run each on a task of its own, so "on"
    /// then "off" could reach Z-Wave JS as "off" then "on". Now a node's
    /// commands go one at a time, in order — and another node's are not held
    /// up by them.
    #[tokio::test]
    async fn a_nodes_commands_go_one_at_a_time_in_the_order_they_came() {
        let s = shared();
        switch_node(&s, 5);
        switch_node(&s, 6);
        let mut sent = s.client.test_connect();
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(command_intake(s.clone(), rx));
        for on in [true, false] {
            tx.send(("zwave.5".into(), json!({ "on": on })))
                .await
                .unwrap();
        }
        let first = next_sent(&mut sent).await;
        assert_eq!(
            (first["nodeId"].as_u64(), first["value"].as_bool()),
            (Some(5), Some(true))
        );
        // The second waits for the first's answer…
        assert!(
            tokio::time::timeout(Duration::from_millis(300), sent.recv())
                .await
                .is_err(),
            "the second command went before the first was answered"
        );
        // …while another node's goes at once.
        tx.send(("zwave.6".into(), json!({ "on": true })))
            .await
            .unwrap();
        let other = next_sent(&mut sent).await;
        assert_eq!(other["nodeId"], 6);
        s.client.test_answer(
            first["messageId"].as_str().unwrap(),
            Ok(json!({ "result": { "status": 255 } })),
        );
        let second = next_sent(&mut sent).await;
        assert_eq!(
            (second["nodeId"].as_u64(), second["value"].as_bool()),
            (Some(5), Some(false))
        );
    }

    /// A v1 alarm's type and level pair in either order; a half left over
    /// from an earlier report is never paired with this one's.
    #[test]
    fn v1_alarm_halves_pair_in_either_order_and_never_across_reports() {
        let mut held = HashMap::new();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Type, then level.
        assert_eq!(v1_pair(&mut held, 4, true, 19, at(0)), None);
        assert_eq!(v1_pair(&mut held, 4, false, 2, at(5)), Some((19, 2)));
        // Level, then type: it used to be lost.
        assert_eq!(v1_pair(&mut held, 4, false, 3, at(100)), None);
        assert_eq!(v1_pair(&mut held, 4, true, 19, at(105)), Some((19, 3)));
        // A type whose level never came is not this report's.
        assert_eq!(v1_pair(&mut held, 4, true, 21, at(200)), None);
        assert_eq!(v1_pair(&mut held, 4, false, 5, at(10_000)), None);
        assert_eq!(v1_pair(&mut held, 4, true, 18, at(10_002)), Some((18, 5)));
        // Nodes don't mix.
        assert_eq!(v1_pair(&mut held, 4, true, 19, at(20_000)), None);
        assert_eq!(v1_pair(&mut held, 7, false, 1, at(20_001)), None);
        assert_eq!(v1_pair(&mut held, 4, false, 2, at(20_002)), Some((19, 2)));
    }

    /// A lock that sends a Notification event and a v1 alarm for the same
    /// thing says it once.
    #[test]
    fn a_v1_alarm_the_notification_event_said_is_not_said_again() {
        let paired = Instant::now() + Duration::from_secs(10);
        assert!(!said_by_notification(None, paired));
        assert!(said_by_notification(Some(paired), paired));
        assert!(said_by_notification(
            Some(paired - Duration::from_secs(1)),
            paired
        ));
        assert!(said_by_notification(
            Some(paired + Duration::from_secs(1)),
            paired
        ));
        assert!(!said_by_notification(
            Some(paired - Duration::from_secs(9)),
            paired
        ));
    }

    /// An unsupervised write ("success" from the controller only) is
    /// checked against the device. A switch already reporting what was asked
    /// for is taken without asking; a thermostat that says another mode when
    /// asked fails the command, with what it says.
    #[tokio::test]
    async fn an_unsupervised_write_is_checked_against_the_device() {
        let s = shared();
        switch_node(&s, 5);
        s.net().nodes.get_mut(&5).unwrap().upsert_value(NodeValue {
            command_class: 37,
            endpoint: 0,
            property: "currentValue".into(),
            property_key: None,
            value: Some(json!(true)),
            metadata: None,
        });
        let mut sent = s.client.test_connect();
        let on = translator::Write {
            command_class: 37,
            endpoint: 0,
            property: "targetValue".into(),
            property_key: None,
            value: json!(true),
            options: None,
            attribute: "on".into(),
        };
        let s2 = s.clone();
        let task = tokio::spawn(async move { set_value(&s2, 5, &on).await });
        let msg = next_sent(&mut sent).await;
        s.client.test_answer(
            msg["messageId"].as_str().unwrap(),
            Ok(json!({ "result": { "status": 254 } })),
        );
        assert_eq!(task.await.unwrap(), Ok(()));
        assert!(sent.try_recv().is_err(), "nothing more was asked");

        // A mode: zwave-js shows the new one either way, so the device is
        // asked — and says it is still heating.
        let mode = translator::Write {
            command_class: 64,
            endpoint: 0,
            property: "mode".into(),
            property_key: None,
            value: json!(2),
            options: None,
            attribute: "hvac_mode".into(),
        };
        let s2 = s.clone();
        let task = tokio::spawn(async move { set_value(&s2, 5, &mode).await });
        let msg = next_sent(&mut sent).await;
        s.client.test_answer(
            msg["messageId"].as_str().unwrap(),
            Ok(json!({ "result": { "status": 254 } })),
        );
        let poll = next_sent(&mut sent).await;
        assert_eq!(poll["command"], "node.poll_value");
        assert_eq!(poll["valueId"]["property"], "mode");
        s.client.test_answer(
            poll["messageId"].as_str().unwrap(),
            Ok(json!({ "value": 1 })),
        );
        let e = task.await.unwrap().unwrap_err();
        assert!(e.contains("did not take it") && e.contains('1'), "{e}");

        // Supervised: the device said so itself, nothing is asked.
        let mode = translator::Write {
            command_class: 64,
            endpoint: 0,
            property: "mode".into(),
            property_key: None,
            value: json!(2),
            options: None,
            attribute: "hvac_mode".into(),
        };
        let s2 = s.clone();
        let task = tokio::spawn(async move { set_value(&s2, 5, &mode).await });
        let msg = next_sent(&mut sent).await;
        s.client.test_answer(
            msg["messageId"].as_str().unwrap(),
            Ok(json!({ "result": { "status": 255 } })),
        );
        assert_eq!(task.await.unwrap(), Ok(()));
        assert!(sent.try_recv().is_err(), "nothing more was asked");
    }

    /// A command for a device that is not this network's is answered, not
    /// dropped.
    #[tokio::test]
    async fn a_command_for_a_device_not_ours_is_answered() {
        let s = shared();
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(command_intake(s.clone(), rx));
        tx.send(("zwave.046".into(), json!({ "on": true })))
            .await
            .unwrap();
        for _ in 0..50 {
            if answered(&s, "zwave.046").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let said = answered(&s, "zwave.046").flatten().unwrap();
        assert_eq!(error_code(&said), "unknown_device");
    }
}
