//! MQTT → state bridge.
//!
//! Subscribes to the event bus, processes `Event::MqttMessage` events, updates
//! the state store, and re-emits typed `Event::DeviceStateChanged` /
//! `Event::DeviceAvailabilityChanged` events for the rule engine and WebSocket
//! clients.
//!
//! Topic patterns handled directly (canonical homeCore schema):
//! - `homecore/devices/{instance}/{local}/state`         → full state replace
//! - `homecore/devices/{instance}/{local}/state/partial`  → JSON merge-patch
//! - `homecore/devices/{instance}/{local}/availability`   → "online" | "offline"
//! - `homecore/plugins/{id}/register`       → plugin registration
//! - `homecore/plugins/{id}/unregister`     → plugin device retirement
//!
//! Ecosystem-mapped topics:
//! - Any topic matched by the `EcosystemRouter` is translated before processing.
//! - `homecore/devices/{instance}/{local}/cmd` on a mapped device is relayed to the native
//!   device command topic via the router's outbound path.

use crate::{
    device_naming::{ensure_unique_canonical_name, normalize_name_segment},
    unit_ingest::{self, Conversions, DeviceUnits, UnitCache},
    EventBus, ManagementResponses,
};
use anyhow::Result;
use chrono::Utc;
use dashmap::DashMap;
use hc_mqtt_client::PublishHandle;
use hc_state::StateStore;
use hc_topic_map::{
    canonical_device_type_name, DeviceTypeRegistry, EcosystemRouter, InboundResult,
};
use hc_types::device::{
    extract_change_from_command_payload, extract_change_from_state_payload, DeviceChange,
    DeviceState,
};
use hc_types::device_id::{instance_of, owning_instance, parse_device_topic};
use hc_types::event::Event;
use hc_types::LogLine;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

/// How long one MQTT message may take the bridge before it says so.
const SLOW_MESSAGE: std::time::Duration = std::time::Duration::from_millis(250);

/// Whether `topic` is a plugin talking about itself rather than its devices:
/// `homecore/plugins/{id}/` `heartbeat`, `logs`, `capabilities`, `status`,
/// `alerts` or `manage/response`. See [`StateBridge::plugin_control`].
fn is_plugin_control(topic: &str) -> bool {
    let parts: Vec<&str> = topic.split('/').collect();
    if parts.len() < 4 || parts[0] != "homecore" || parts[1] != "plugins" {
        return false;
    }
    match parts[3] {
        "heartbeat" | "logs" | "capabilities" => true,
        "status" | "alerts" => parts.len() == 4,
        "manage" => parts.get(4) == Some(&"response"),
        _ => false,
    }
}

/// Aborts the task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct StateBridge {
    bus: EventBus,
    pub_bus: EventBus,
    store: StateStore,
    router: Option<Arc<EcosystemRouter>>,
    publish: Option<PublishHandle>,
    device_types: Option<Arc<DeviceTypeRegistry>>,
    /// The profiles in use, when they can change while homeCore runs. Then
    /// the router and the catalog come from here, not the two fields above.
    profiles: Option<Arc<crate::profiles::ProfileSet>>,
    pending_command_changes: DashMap<String, DeviceChange>,
    /// Track which plugins have already emitted a PluginRegistered event
    /// this session, so we only emit once per plugin (not once per device).
    registered_plugins: Mutex<HashSet<String>>,
    /// Track which plugin_ids we've already inspected for SDK-version
    /// mismatch. The check fires once per plugin per session — heartbeats
    /// arrive every 30s and we don't want a periodic warn-spam if a
    /// plugin is on a divergent SDK. Component versioning plan, Phase B.
    seen_sdk_versions: Mutex<HashSet<String>>,
    /// The copies of each plugin heard from, by instance (`hue`), as the
    /// device loop read their heartbeats: a copy that says it is stopping
    /// marks its devices offline next, and with another copy still running
    /// those are not the devices going offline. See
    /// [`note_copies`](Self::note_copies).
    copies: Mutex<HashMap<String, crate::plugin_identity::Copies>>,
    /// Topics under `homecore/devices/` that are no device topic, already
    /// warned of (once each). See [`handle_mqtt`](Self::handle_mqtt).
    not_device_topics: Mutex<HashSet<String>>,
    /// What each profile device was last described as this session (its
    /// type and name from the profile), so a device sending a reading a
    /// minute is registered once, not on every message.
    described_profile_devices: Mutex<HashMap<String, hc_topic_map::profile::DeviceConfig>>,
    /// Broadcast sender for the log stream WebSocket — used to inject plugin
    /// log lines received over MQTT into the core's log stream.
    log_tx: Option<broadcast::Sender<LogLine>>,
    /// Ring buffer backing the log stream history replay.
    log_ring: Option<Arc<Mutex<VecDeque<LogLine>>>>,
    /// Also given each plugin log line (core keeps plugins' warnings on disk).
    plugin_log_sink: Option<PluginLogSink>,
    /// Each device's declared temperature units, read once from its schema.
    units: UnitCache,
    /// The temperatures converted to °C as they arrived. Shared with the API.
    conversions: Conversions,
    /// Private channel for plugin management replies. They can hold a
    /// plugin's config and its secrets, so they never go on `pub_bus`.
    management_responses: Option<ManagementResponses>,
    /// Commands awaiting confirmation, told of state reports and results.
    commands: Option<crate::command_confirm::CommandConfirm>,
}

impl StateBridge {
    pub fn new(bus: EventBus, pub_bus: EventBus, store: StateStore) -> Self {
        Self {
            bus,
            pub_bus,
            store,
            router: None,
            publish: None,
            profiles: None,
            device_types: None,
            pending_command_changes: DashMap::new(),
            registered_plugins: Mutex::new(HashSet::new()),
            seen_sdk_versions: Mutex::new(HashSet::new()),
            copies: Mutex::new(HashMap::new()),
            not_device_topics: Mutex::new(HashSet::new()),
            described_profile_devices: Mutex::new(HashMap::new()),
            log_tx: None,
            log_ring: None,
            plugin_log_sink: None,
            units: UnitCache::default(),
            conversions: Conversions::default(),
            management_responses: None,
            commands: None,
        }
    }

    /// Tell `commands` of each state report and command result, so the
    /// commands sent to a device settle (see [`crate::command_confirm`]).
    pub fn with_commands(mut self, commands: crate::command_confirm::CommandConfirm) -> Self {
        self.commands = Some(commands);
        self
    }

    /// Send plugin management replies to the management RPC's private
    /// channel. Without one they are dropped.
    pub fn with_management_responses(mut self, responses: ManagementResponses) -> Self {
        self.management_responses = Some(responses);
        self
    }

    /// Record temperature conversions here, where the API can read them.
    pub fn with_conversions(mut self, conversions: Conversions) -> Self {
        self.conversions = conversions;
        self
    }

    pub fn with_router(mut self, router: Arc<EcosystemRouter>) -> Self {
        self.router = Some(router);
        self
    }

    pub fn with_publish(mut self, publish: PublishHandle) -> Self {
        self.publish = Some(publish);
        self
    }

    pub fn with_device_types(mut self, device_types: Arc<DeviceTypeRegistry>) -> Self {
        self.device_types = Some(device_types);
        self
    }

    /// Take the router and catalog from a set that can change while homeCore
    /// runs, and record what it needs to know (unmatched topics, which
    /// profile a device came through, suggestions).
    pub fn with_profiles(mut self, profiles: Arc<crate::profiles::ProfileSet>) -> Self {
        self.profiles = Some(profiles);
        self
    }

    fn router(&self) -> Option<Arc<EcosystemRouter>> {
        match &self.profiles {
            Some(p) => p.router(),
            None => self.router.clone(),
        }
    }

    fn device_types(&self) -> Option<Arc<DeviceTypeRegistry>> {
        match &self.profiles {
            Some(p) => p.catalog(),
            None => self.device_types.clone(),
        }
    }

    /// Attach the log stream broadcast channel so plugin logs received over
    /// MQTT are injected into the core's `/logs/stream` WebSocket.
    pub fn with_log_stream(
        mut self,
        tx: broadcast::Sender<LogLine>,
        ring: Arc<Mutex<VecDeque<LogLine>>>,
    ) -> Self {
        self.log_tx = Some(tx);
        self.log_ring = Some(ring);
        self
    }

    /// Also hand each plugin log line received over MQTT to `sink`.
    pub fn with_plugin_log_sink(mut self, sink: PluginLogSink) -> Self {
        self.plugin_log_sink = Some(sink);
        self
    }

    /// Drive the bridge until the event bus closes. Spawn in a `tokio::task`.
    ///
    /// Two loops, each with its own place on the bus. Device reports and
    /// registrations go through one, in the order they came, since a report
    /// can only be read once its device is registered. A plugin talking about
    /// itself ([`plugin_control`](Self::plugin_control)) goes through the
    /// other: on one loop, the 0.3.0 upgrade's renames held a plugin's reply
    /// to core long enough that it never got its REST key.
    pub async fn run(self) {
        let bridge = Arc::new(self);
        let mut rx = bridge.bus.subscribe();
        let mut control_rx = bridge.bus.subscribe();
        let mut profile_changes = bridge.profiles.as_ref().map(|p| p.subscribe());
        let control = {
            let bridge = Arc::clone(&bridge);
            tokio::spawn(async move {
                loop {
                    match control_rx.recv().await {
                        Ok(Event::MqttMessage { topic, payload, .. }) => {
                            bridge.plugin_control(&topic, &payload);
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!(skipped = n, "State bridge fell behind and skipped {n} plugin messages (heartbeats, manifests, alerts, replies); those are lost, and plugins send fresh ones on their next beat. The system may be overloaded");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        };
        // Stopped with this loop, however it ends, so a restarted bridge
        // doesn't leave the old one handling plugin messages too.
        let _control = AbortOnDrop(control);
        let bridge = &*bridge;
        info!("State bridge started; it now takes in device reports and plugin messages from the broker");
        loop {
            let received = tokio::select! {
                r = rx.recv() => r,
                Some(()) = async {
                    match profile_changes.as_mut() {
                        Some(c) => c.changed().await.ok(),
                        None => std::future::pending().await,
                    }
                } => {
                    bridge.profiles_changed().await;
                    continue;
                }
            };
            match received {
                // The other loop's. Read here only for which copies of a
                // plugin are running, in step with the device reports.
                Ok(Event::MqttMessage { topic, payload, .. }) if is_plugin_control(&topic) => {
                    bridge.note_copies(&topic, &payload);
                }
                Ok(Event::MqttMessage {
                    topic,
                    payload,
                    retain,
                    ..
                }) => {
                    let started = std::time::Instant::now();
                    if let Err(e) = bridge.handle_message(&topic, &payload, retain).await {
                        warn!(topic, error = %e, "State bridge could not handle a message on {topic}: {e}. The message is dropped; the bridge carries on with the next one");
                    }
                    // Messages are handled one at a time, and the bus holds
                    // only so many: one that takes this long is how reports
                    // pile up and are lost ("lagged").
                    let took = started.elapsed();
                    if took >= SLOW_MESSAGE {
                        warn!(
                            topic,
                            took_ms = took.as_millis() as u64,
                            "State bridge took {} ms to handle a message on {topic} (over {} ms); while one message is slow, later reports queue and may be skipped. The state store may be slow or busy",
                            took.as_millis(),
                            SLOW_MESSAGE.as_millis()
                        );
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!(skipped = n, "State bridge fell behind and skipped {n} broker messages; device reports among them are lost until each device reports again. The system may be overloaded");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    /// One message, as if heard live (not one the broker had retained).
    async fn handle_mqtt(&self, topic: &str, payload: &[u8]) -> Result<()> {
        self.handle_message(topic, payload, false).await
    }

    /// Keep up with which copies of a plugin are running, from its
    /// heartbeats and its `offline`, on the loop that reads device reports.
    ///
    /// A stopping copy says so in a heartbeat first, then marks each of its
    /// devices offline, then the plugin. The heartbeat is the other loop's
    /// to handle, and the two loops are not in step: read there alone, a
    /// device's `offline` could be handled before the heartbeat that
    /// explains it.
    fn note_copies(&self, topic: &str, payload: &[u8]) {
        let parts: Vec<&str> = topic.split('/').collect();
        let [_, _, plugin_id, kind] = parts[..] else {
            return;
        };
        let instance = hc_types::device_id::instance_of(plugin_id);
        let now = Utc::now();
        match kind {
            "heartbeat" => {
                let Ok(hb) = serde_json::from_slice::<serde_json::Value>(payload) else {
                    return; // said by the loop that handles heartbeats
                };
                self.copies
                    .lock()
                    .unwrap()
                    .entry(instance.to_string())
                    .or_default()
                    .beat(
                        &hc_types::plugin_instance::PluginInstance::from_heartbeat(&hb),
                        now,
                        hb["stopping"].as_bool().unwrap_or(false),
                    );
            }
            // The end of a copy's goodbyes, or the plugin's own.
            "status" if payload == b"offline" => {
                if let Some(c) = self.copies.lock().unwrap().get_mut(instance) {
                    c.goodbye(now);
                }
            }
            _ => {}
        }
    }

    /// Whether `device_id`'s plugin has a copy saying its goodbyes right now
    /// while another copy of it still runs.
    fn a_copy_is_leaving(&self, device_id: &str) -> bool {
        hc_types::device_id::owning_instance(device_id).is_some_and(|instance| {
            self.copies
                .lock()
                .unwrap()
                .get(instance)
                .is_some_and(|c| c.a_copy_is_leaving(Utc::now()))
        })
    }

    /// One message; `retain` when the broker kept it and handed it over as
    /// core subscribed.
    async fn handle_message(&self, topic: &str, payload: &[u8], retain: bool) -> Result<()> {
        if is_plugin_control(topic) {
            self.note_copies(topic, payload);
        }
        if self.plugin_control(topic, payload) {
            return Ok(());
        }
        let dev = parse_device_topic(topic);
        let cmd = dev.as_ref().filter(|t| t.kind == "cmd");
        if let Some(t) = cmd {
            self.record_pending_command_change(&t.device_id(), payload);
        }
        // Core's own devices' state, availability and schema, as core
        // published them (`core_mqtt`): core is their source, so taking them
        // in again would write each change twice. A plugin can't write on
        // core's branch (the broker's topic rules). Their `cmd/result` goes
        // on: it is how a command to a core device is confirmed.
        if let Some(t) = dev.as_ref().filter(|t| {
            t.instance == crate::core_ids::CORE
                && matches!(
                    t.kind,
                    "state" | "state/partial" | "availability" | "schema"
                )
        }) {
            return self.core_echo(&t.device_id(), topic, payload, retain).await;
        }

        // --- Outbound: relay mapped cmd topics to native device topics ---
        let router = self.router();
        if cmd.is_some() {
            if let Some(router) = &router {
                match router.route_outbound(topic, payload) {
                    Ok(Some(results)) => {
                        if results.is_empty() {
                            warn!(topic, "The command on {topic} is for an ecosystem profile's device, but the profile has no native topic for anything the command sets, so nothing was sent to the device. Add a cmd_topics entry for that attribute to the profile");
                        }
                        for result in results {
                            debug!(from = topic, to = %result.target_topic, "Relaying cmd to native topic");
                            if let Some(p) = &self.profiles {
                                p.relayed(&result.target_topic);
                            }
                            if let Some(ph) = &self.publish {
                                if let Err(e) =
                                    ph.publish(&result.target_topic, result.payload).await
                                {
                                    warn!(from = topic, topic = %result.target_topic, error = %e, "Could not relay the command on {topic} to the device's native topic {}: {e}. The command is not delivered; send it again once the broker connection is back", result.target_topic);
                                }
                            } else {
                                warn!(from = topic, topic = %result.target_topic, "Could not relay the command on {topic} to the device's native topic {}: homeCore has no broker connection to publish with. The command is not delivered", result.target_topic);
                            }
                        }
                        return Ok(()); // Fully handled.
                    }
                    Ok(None) => {} // Not a mapped device; fall through.
                    Err(e) => {
                        warn!(topic, error = %e, "Ecosystem profile could not translate the command on {topic} for its device: {e}. It is handled as an ordinary homeCore command instead")
                    }
                }
            }
        }

        // --- Inbound: try ecosystem router first ---
        if let Some(p) = &self.profiles {
            p.observe(topic, payload);
        }
        if let Some(router) = &router {
            match router.route_inbound(topic, payload) {
                Ok(Some(InboundResult::State {
                    profile,
                    device_id,
                    payload: json_payload,
                    partial,
                    device,
                })) => {
                    // Nothing in it (someone cleared the topic's retained
                    // message, firmware with nothing to say): no reading,
                    // and no sign of life either. Taken as a report, an
                    // empty message made a device out of a plug long gone
                    // and marked it online.
                    if partial && json_payload.as_object().is_some_and(|m| m.is_empty()) {
                        debug!(
                            device_id,
                            topic, "Empty payload on a profile state topic; no reading"
                        );
                        return Ok(());
                    }
                    if let Some(p) = &self.profiles {
                        p.came_through(&device_id, &profile);
                    }
                    if let Some(described) = device {
                        if let Err(e) = self.describe_profile_device(&device_id, &described).await {
                            warn!(device_id, error = %e, "Could not register {device_id} with the type and name its ecosystem profile ({profile}) gives it: {e}. Its reading is still stored; registration is tried again on its next report");
                        }
                    }
                    return self
                        .handle_state(&device_id, &json_payload, partial, retain)
                        .await;
                }
                Ok(Some(InboundResult::Availability {
                    profile,
                    available,
                    covers,
                    ..
                })) => {
                    return self
                        .handle_profile_availability(&profile, &covers, available)
                        .await;
                }
                Ok(None) => {
                    debug!(
                        topic,
                        "No ecosystem profile match — falling through to canonical handling"
                    );
                    if let Some(p) = &self.profiles {
                        p.heard_unmatched(topic, payload);
                    }
                }
                Err(e) => {
                    warn!(topic, error = %e, "Ecosystem profile could not translate the message on {topic}: {e}. It is handled as an ordinary homeCore topic instead")
                }
            }
        }

        if router.is_none() {
            if let Some(p) = &self.profiles {
                p.heard_unmatched(topic, payload);
            }
        }

        // --- Canonical homeCore schema handling ---
        // NOTE: use `split` (unlimited) rather than `splitn(4, ...)`, since
        // 5-part topics like `homecore/plugins/{id}/manage/response` and
        // `/manage/cmd` need parts[4] to match correctly.
        let parts: Vec<&str> = topic.split('/').collect();

        // A device's own topics, in its instance's branch
        // (`homecore/devices/{instance}/{local}/…`).
        if let Some(dt) = dev {
            let device_id = dt.device_id();
            let device_id = device_id.as_str();
            // An empty payload clears a device's alerts.
            if dt.kind == "alerts" {
                return self.handle_device_alerts(device_id, payload).await;
            }
            if payload.is_empty() {
                debug!(
                    device_id,
                    topic, "Ignoring empty payload for canonical device topic"
                );
                return Ok(());
            }
            match dt.kind {
                "state" | "state/partial" => {
                    let json: serde_json::Value = serde_json::from_slice(payload)?;
                    return self
                        .handle_state(device_id, &json, dt.kind == "state/partial", retain)
                        .await;
                }
                "availability" => {
                    let available = matches!(
                        std::str::from_utf8(payload).unwrap_or("").trim(),
                        "online" | "Online" | "1" | "true"
                    );
                    // One of two copies of the plugin is stopping and marks
                    // the devices it had offline as it goes. The other copy
                    // still runs them, so they are not offline.
                    if !available && self.a_copy_is_leaving(device_id) {
                        info!(
                            device_id,
                            "Not marking {device_id} offline: a copy of its plugin said so while stopping, and another copy of the plugin is still running and has the device"
                        );
                        return Ok(());
                    }
                    return self.handle_availability(device_id, available).await;
                }
                "schema" => {
                    return self.handle_device_schema(device_id, payload).await;
                }
                // The plugin saying how a command went (added in 0.1.133).
                "cmd/result" => {
                    match crate::command_confirm::parse_cmd_result(payload) {
                        Some(answer) => {
                            if let Some(c) = &self.commands {
                                c.cmd_result(device_id, answer);
                            }
                        }
                        None => debug!(device_id, "Malformed cmd/result ignored"),
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        // Anything else under `homecore/devices/` is no device topic: a
        // device's topics are `homecore/devices/<instance>/<local id>/<kind>`.
        // Most likely a plugin on an SDK from before instances, writing the
        // old flat shape (`homecore/devices/<id>/state`). Said once per topic,
        // not dropped quietly. (An empty payload clears a retained message:
        // nothing to say.)
        //
        // One the broker kept (retained, handed over as core subscribes) is
        // left from before instances: a plugin's from before it moved, or
        // core's own from before its devices became `core.<id>`. Nothing
        // reads that shape now, so it is cleared, and said so: otherwise it
        // is handed over again, and warned of again, at every start.
        if dev.is_none() && !payload.is_empty() && topic.starts_with("homecore/devices/") {
            let first = self
                .not_device_topics
                .lock()
                .unwrap()
                .insert(topic.to_string());
            if retain {
                match &self.publish {
                    Some(ph) => match ph.publish_retained(topic, Vec::new()).await {
                        Ok(()) => info!(
                            topic,
                            "Cleared the old retained message on {topic}: it uses the topic shape from before device \
                             instances, which nothing reads now (homecore/devices/<instance>/<local id>/<kind>)"
                        ),
                        Err(e) => warn!(
                            topic,
                            error = %e,
                            "Could not clear the old retained message on {topic} (topic shape from before \
                             device instances): {e}. It is ignored, and seen again at the next start"
                        ),
                    },
                    None => warn!(
                        topic,
                        "Ignored the old retained message on {topic} (topic shape from before device \
                         instances); homeCore has no broker connection to clear it, so it comes back at the next start"
                    ),
                }
                return Ok(());
            }
            if first {
                warn!(
                    topic,
                    "Ignored a message on {topic}: not a device topic (homecore/devices/<instance>/<local id>/<kind>). \
                     Most likely a plugin on an SDK from before device instances; update that plugin. Said once per topic"
                );
            }
            return Ok(());
        }
        // homecore/events/plugin_command_result: the older way plugins (hc-hue,
        // hc-caseta, hc-sonos and others) say how a command went. Other
        // consumers of the event see it on the bus as before.
        if parts.len() == 3
            && parts[0] == "homecore"
            && parts[1] == "events"
            && parts[2] == "plugin_command_result"
        {
            if let (Some(c), Some((device_id, ok, code, message))) = (
                &self.commands,
                crate::command_confirm::parse_plugin_command_result(payload),
            ) {
                c.legacy_result(&device_id, ok, code, message);
            }
            return Ok(());
        }

        // homecore/plugins/{id}/register | unregister
        if parts.len() >= 4
            && parts[0] == "homecore"
            && parts[1] == "plugins"
            && (parts[3] == "register" || parts[3] == "unregister")
        {
            let plugin_id = parts[2];
            if parts[3] == "register" {
                // Only emit PluginRegistered once per plugin per session —
                // plugins send one registration message per device, which
                // would flood the event stream with duplicates.
                {
                    let mut seen = self.registered_plugins.lock().unwrap();
                    if seen.insert(plugin_id.to_string()) {
                        let _ = self.pub_bus.publish(Event::PluginRegistered {
                            timestamp: Utc::now(),
                            plugin_id: plugin_id.to_string(),
                        });
                    }
                }
                if let Err(e) = self.handle_device_registration(plugin_id, payload).await {
                    warn!(plugin_id, error = %e, "Could not register a device for plugin {plugin_id}: {e}. That device is not added or updated; the plugin registers it again at its next start");
                }
            } else if let Err(e) = self.handle_device_unregistration(plugin_id, payload).await {
                warn!(plugin_id, error = %e, "Could not unregister a device for plugin {plugin_id}: {e}. The device stays in homeCore; remove it from the app if it is gone");
            }
            return Ok(());
        }

        debug!(
            topic,
            "Topic not handled by any profile or canonical pattern — ignored"
        );
        Ok(())
    }

    /// Core's own publish of one of its devices' state, availability or
    /// schema, heard back: not taken in (core is its source). One the broker
    /// kept for a device core no longer has — removed while core was away
    /// from an external broker — is cleared, so a plugin following it
    /// doesn't go on reading a device that is gone.
    async fn core_echo(
        &self,
        device_id: &str,
        topic: &str,
        payload: &[u8],
        retain: bool,
    ) -> Result<()> {
        if !retain || payload.is_empty() {
            return Ok(());
        }
        if self.store.get_device(device_id).await?.is_some() {
            return Ok(());
        }
        match &self.publish {
            Some(ph) => match ph.publish_retained(topic, Vec::new()).await {
                Ok(()) => info!(
                    topic,
                    device_id,
                    "Cleared the retained message on {topic}: core device {device_id} no longer exists, so plugins should stop reading it"
                ),
                Err(e) => warn!(
                    topic,
                    error = %e,
                    device_id,
                    "Could not clear the retained message on {topic} for core device {device_id}, which no longer exists: {e}. Plugins following it may still read the old value"
                ),
            },
            None => warn!(
                topic,
                device_id,
                "Retained message on {topic} is for core device {device_id}, which no longer exists; homeCore has no broker connection to clear it, so plugins following it may still read the old value"
            ),
        }
        Ok(())
    }

    /// A plugin talking about itself rather than its devices: its replies to
    /// core, heartbeat, logs, manifest, status and alerts. None of it touches
    /// the store, and [`run`](Self::run) handles it in its own task, so it
    /// never waits behind device reports and registrations. Returns whether
    /// `topic` was one of these.
    fn plugin_control(&self, topic: &str, payload: &[u8]) -> bool {
        if !is_plugin_control(topic) {
            return false;
        }
        let parts: Vec<&str> = topic.split('/').collect();
        // homecore/plugins/{id}/alerts — the plugin's alerts about itself.
        if parts.len() == 4
            && parts[0] == "homecore"
            && parts[1] == "plugins"
            && parts[3] == "alerts"
        {
            let plugin_id = parts[2];
            let _ = self.pub_bus.publish(Event::PluginAlerts {
                timestamp: Utc::now(),
                plugin_id: plugin_id.to_string(),
                device_id: plugin_id.to_string(),
                alerts: parse_plugin_alerts(payload, plugin_id),
            });
            return true;
        }

        // homecore/plugins/{id}/manage/response
        if parts.len() >= 5
            && parts[0] == "homecore"
            && parts[1] == "plugins"
            && parts[3] == "manage"
            && parts[4] == "response"
        {
            // Never onto `pub_bus`: a reply can be a plugin's whole config,
            // secrets included, and the public bus feeds `/events`, the
            // event WebSocket and rule triggers.
            if let Some(ref responses) = self.management_responses {
                if let Ok(resp) = serde_json::from_slice::<serde_json::Value>(payload) {
                    responses.send(resp);
                }
            }
            return true;
        }

        // homecore/plugins/{id}/logs — forward plugin logs to the log stream
        if parts.len() >= 4 && parts[0] == "homecore" && parts[1] == "plugins" && parts[3] == "logs"
        {
            if let Ok(mut line) = serde_json::from_slice::<LogLine>(payload) {
                // The topic already says who sent this; it used to be thrown
                // away, leaving the tracing target as the only handle on a
                // plugin's logs — and that names the *module*, so a filter
                // built from it keeps hc_caseta's lines and loses the SDK's
                // and rumqttc's from the same process.
                line = normalise_plugin_line(line.with_plugin_id(parts[2]), Utc::now()).redacted();
                if let Some(sink) = &self.plugin_log_sink {
                    sink(&line);
                }
                if let Some(ref tx) = self.log_tx {
                    // Into the ring for late subscribers and out to live
                    // ones under the ring's lock, as core's own lines go: a
                    // log stream that subscribes and copies the ring under
                    // that lock then gets each line once.
                    let mut ring = self.log_ring.as_ref().and_then(|r| r.lock().ok());
                    if let Some(r) = ring.as_mut() {
                        if r.len() >= r.capacity() {
                            r.pop_front();
                        }
                        r.push_back(line.clone());
                    }
                    // No one listening is the usual case, not a failure.
                    let _ = tx.send(line);
                }
            }
            return true;
        }

        // homecore/plugins/{id}/capabilities
        if parts.len() >= 4
            && parts[0] == "homecore"
            && parts[1] == "plugins"
            && parts[3] == "capabilities"
        {
            let plugin_id = parts[2];
            // Empty retained payload = "clear manifest"; ignore.
            if payload.is_empty() {
                return true;
            }
            match serde_json::from_slice::<hc_types::Capabilities>(payload) {
                Ok(caps) => {
                    // `config_schema` and `config_descriptor` ride on the manifest
                    // JSON but are not part of the frozen `Capabilities` type;
                    // pull them from the raw payload.
                    let raw = serde_json::from_slice::<serde_json::Value>(payload).ok();
                    let pick = |key: &str| {
                        raw.as_ref()
                            .and_then(|v| v.get(key).cloned())
                            .filter(|v| !v.is_null())
                    };
                    let config_schema = pick("config_schema");
                    let config_descriptor = pick("config_descriptor");

                    let alert_kinds = parse_alert_kinds(
                        raw.as_ref().and_then(|v| v.get("alert_kinds")),
                        plugin_id,
                    );
                    let ui = parse_plugin_ui(raw.as_ref().and_then(|v| v.get("ui")), plugin_id);
                    let _ = self.pub_bus.publish(Event::PluginCapabilities {
                        timestamp: Utc::now(),
                        plugin_id: plugin_id.to_string(),
                        capabilities: caps,
                        config_schema,
                        config_descriptor,
                        alert_kinds,
                        ui,
                    });
                }
                Err(e) => warn!(
                    plugin_id,
                    error = %e,
                    "Discarded the capability manifest from plugin {plugin_id}: it does not parse ({e}). No capabilities update is sent for the plugin; it needs a fix"
                ),
            }
            return true;
        }

        // homecore/plugins/{id}/status: "offline" is a plugin saying goodbye as
        // it stops. Taken at its word rather than waiting out the heartbeat
        // timeout, so a stopped plugin stops reading as active at once. The
        // registry ignores it for a plugin it does not count as active, which
        // keeps a retained goodbye from an earlier run from overriding one
        // that is starting or was stopped on purpose.
        if parts.len() == 4
            && parts[0] == "homecore"
            && parts[1] == "plugins"
            && parts[3] == "status"
        {
            if payload == b"offline" {
                let _ = self.pub_bus.publish(Event::PluginOffline {
                    timestamp: Utc::now(),
                    plugin_id: parts[2].to_string(),
                });
            }
            return true;
        }

        // homecore/plugins/{id}/heartbeat
        if parts.len() >= 4
            && parts[0] == "homecore"
            && parts[1] == "plugins"
            && parts[3] == "heartbeat"
        {
            let plugin_id = parts[2];
            if let Ok(hb) = serde_json::from_slice::<serde_json::Value>(payload) {
                let sdk_version = hb["sdk_version"].as_str().map(str::to_string);
                let protocol_version = hb["protocol_version"].as_str();

                // First-heartbeat-per-plugin protocol check. Warn-only for
                // v0.1.x — refusing on mismatch locks operators out of
                // recoverable states (core upgraded, plugin not yet rebuilt).
                {
                    let mut seen = self.seen_sdk_versions.lock().unwrap();
                    if seen.insert(plugin_id.to_string()) {
                        match check_protocol(protocol_version, hc_types::PROTOCOL_VERSION) {
                            ProtocolCheck::Mismatch => warn!(
                                plugin_id,
                                plugin_protocol_version = protocol_version.unwrap_or("?"),
                                core_protocol_version = hc_types::PROTOCOL_VERSION,
                                plugin_sdk_version = sdk_version.as_deref().unwrap_or("?"),
                                "Plugin {plugin_id} speaks wire protocol {} but this homeCore speaks {} (plugin SDK {}); \
                                 newer protocol features may not reach it. homeCore keeps talking to it. Update or rebuild the \
                                 plugin against a matching SDK if its rules or device events misbehave",
                                protocol_version.unwrap_or("?"),
                                hc_types::PROTOCOL_VERSION,
                                sdk_version.as_deref().unwrap_or("?")
                            ),
                            ProtocolCheck::Match => debug!(
                                plugin_id,
                                plugin_protocol_version = protocol_version.unwrap_or("?"),
                                "Plugin protocol version matches core"
                            ),
                            ProtocolCheck::Unknown => debug!(
                                plugin_id,
                                plugin_sdk_version = sdk_version.as_deref().unwrap_or("?"),
                                "Plugin heartbeat carries no protocol_version — built against an \
                                 SDK older than 0.3.9, so compatibility cannot be determined"
                            ),
                        }
                    }
                }

                let notices = parse_plugin_notices(hb.get("notices"), plugin_id);

                let _ = self.pub_bus.publish(Event::PluginHeartbeat {
                    timestamp: Utc::now(),
                    plugin_id: plugin_id.to_string(),
                    version: hb["version"].as_str().map(str::to_string),
                    sdk_version,
                    uptime_secs: hb["uptime_secs"].as_u64(),
                    device_count: hb["device_count"].as_u64().map(|n| n as u32),
                    notices,
                    instance: hc_types::plugin_instance::PluginInstance::from_heartbeat(&hb),
                    // Only `true` says so; anything else is an ordinary beat.
                    stopping: hb["stopping"].as_bool().unwrap_or(false),
                });
            }
            return true;
        }
        true
    }

    async fn handle_state(
        &self,
        device_id: &str,
        incoming: &serde_json::Value,
        partial: bool,
        retained: bool,
    ) -> Result<()> {
        let attrs = match incoming.as_object() {
            Some(m) => m.clone(),
            None => {
                warn!(device_id, "Ignored a state report for {device_id}: the payload is not a JSON object of attributes. The device keeps its last state; its plugin needs a fix");
                return Ok(());
            }
        };
        if let Some(c) = &self.commands {
            c.state_seen(device_id, incoming);
        }

        let stored = self.store.get_device(device_id).await?;
        let existed = stored.is_some();
        let mut device = match stored {
            Some(d) => d,
            // Someone removed it: its plugin reporting it again doesn't bring it back.
            None if self.store.is_forgotten(device_id).await? => {
                debug!(device_id, "State for a removed device; ignoring");
                return Ok(());
            }
            None => DeviceState::new(device_id, device_id, profile_plugin_id(device_id)),
        };

        let previous = device.attributes.clone();
        let previous_name = device.name.clone();
        let had_canonical_name = device.canonical_name.is_some();
        let as_read = existed.then(|| PersonSet::of(&device));
        let change = self.resolve_state_change(device_id, incoming);
        let mut attrs = attrs;
        // Keys a partial removes, named in its envelope: a null keeps the key
        // (a value the device can't read now), so retiring a name is said.
        let removed = removed_keys(&attrs);
        // **Provenance is not a reading.** `_hc.change` is the modern
        // envelope; `origin`, `correlation_id` and `timestamp` are the legacy
        // spelling that `extract_change_from_state_payload` still recognises.
        // Reading them and then storing them as attributes gave a WLED
        // controller a `correlation_id` in its attribute map — a value a
        // person can read, nothing can label, and no schema will ever declare.
        //
        // `timestamp` only goes when `origin` is there: on its own it is a
        // plausible reading, and a device that publishes one means it.
        attrs.remove("_hc");
        let had_origin = attrs.contains_key("origin");
        attrs.remove("origin");
        attrs.remove("correlation_id");
        if had_origin {
            attrs.remove("timestamp");
        }
        // Temperatures are stored in °C, whatever the plugin sent.
        self.normalize_temperatures(device_id, &device.plugin_id, &mut attrs)
            .await;

        // Extract "name" before attrs is potentially consumed by into_iter().
        let incoming_name: Option<String> = attrs
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        if partial {
            apply_partial_merge_patch(&mut device.attributes, &attrs);
            for key in &removed {
                device.attributes.remove(key);
            }
        } else {
            device.attributes = attrs.into_iter().collect();
        }
        // Also from what is already stored. Stripping the inbound payload
        // stops new provenance arriving, but a partial publish never removes
        // a key — so a device that picked one up before this existed and
        // publishes partials, as hc-wled does, would carry it forever.
        for key in ["_hc", "origin", "correlation_id"] {
            device.attributes.remove(key);
        }
        // A report means the device is there. Say so when that is news: the
        // "online" its plugin sends next then changes nothing, and without this
        // a client that saw it registered unavailable would never hear it came up.
        //
        // Not one the broker kept and handed over as core subscribed: that is
        // what the device last said, perhaps days ago. Taken as a live
        // report, it marked an offline device online whenever it came after
        // the kept "offline" (with nothing left to say otherwise if the
        // plugin was stopped), fired "came online" automations, and made
        // every device look heard from just now.
        let came_online = !retained && !device.available;
        if !retained {
            device.last_seen = Utc::now();
            device.available = true;
        }
        device.last_change = Some(change.clone());

        // Sync display name from the "name" attribute when it arrives in a state
        // update (e.g. from ZwaveJS UI nodeInfo). Keeps device.name in sync with
        // the node name set in the ecosystem controller without a full registration.
        if let Some(new_name) = incoming_name {
            device.name = new_name;
        }

        if device.canonical_name.is_none() {
            let devices = self.store.list_devices().await?;
            device.canonical_name = Some(ensure_unique_canonical_name(&device, &devices));
        }

        // Which attribute keys actually moved — added, updated, or removed.
        let mut changed: Vec<String> = device
            .attributes
            .keys()
            .filter(|k| previous.get(*k) != device.attributes.get(*k))
            .cloned()
            .collect();
        for k in previous.keys() {
            if !device.attributes.contains_key(k) && !changed.contains(k) {
                changed.push(k.clone());
            }
        }

        // When each attribute last held a different value — the question
        // `last_change.changed_at` invites and cannot answer, because that is
        // provenance and advances on every report. Recorded here, before the
        // single write, so a report that changed nothing costs nothing extra;
        // persisted, so a client that restarted does not report the whole
        // house as having just changed.
        if !changed.is_empty() {
            let now = Utc::now();
            for key in &changed {
                device.attributes_changed_at.insert(key.clone(), now);
            }
            device
                .attributes_changed_at
                .retain(|k, _| device.attributes.contains_key(k));
        }

        // A report that moved nothing but when the device was last heard is
        // most reports. Noted, not written: the disk catches up once a minute.
        let only_heard = existed
            && changed.is_empty()
            && !came_online
            && device.name == previous_name
            && had_canonical_name;
        if only_heard {
            self.store
                .note_device_seen(device_id, device.last_seen, device.last_change.clone());
        } else {
            // What a person changed while this report was being worked out
            // (a rename, a move to another room) is kept: the record goes
            // back whole, and it was read before the waits above.
            if let Some(as_read) = &as_read {
                if let Some(now) = self.store.get_device(device_id).await? {
                    as_read.keep_changes_since(&now, &mut device);
                }
            }
            if !self.write_back(&device, existed).await? {
                return Ok(());
            }
        }

        if came_online {
            let _ = self.pub_bus.publish(Event::DeviceAvailabilityChanged {
                timestamp: Utc::now(),
                device_id: device_id.to_string(),
                device_name: Some(device.effective_name().to_string()),
                available: true,
            });
        }

        // Fire DeviceNameChanged if the name attribute caused a rename.
        if device.name != previous_name {
            info!(
                device_id,
                previous_name = %previous_name,
                current_name  = %device.name,
                "{device_id} renamed from \"{previous_name}\" to \"{}\": its state report carried a new name",
                device.name
            );
            let _ = self.pub_bus.publish(Event::DeviceNameChanged {
                timestamp: Utc::now(),
                device_id: device_id.to_string(),
                previous_name,
                current_name: device.name.clone(),
            });
        }

        let current = device.attributes.clone();
        debug!(device_id, "Device state updated");

        let history_entries: Vec<(String, Value)> = current
            .iter()
            .filter(|(attr, val)| previous.get(*attr) != Some(*val))
            .map(|(attr, val)| (attr.clone(), val.clone()))
            .collect();

        // Only publish if at least one attribute value actually changed.
        if !changed.is_empty() {
            let _ = self.pub_bus.publish(Event::DeviceStateChanged {
                timestamp: Utc::now(),
                device_id: device_id.to_string(),
                device_name: Some(device.effective_name().to_string()),
                previous,
                current,
                changed,
                change,
            });
        }

        Self::persist_history_async(&self.store, device_id, history_entries);

        Ok(())
    }

    /// Convert a report's °F and K temperatures to °C, in place. See
    /// [`unit_ingest`]. The schema is read once per device, then kept.
    async fn normalize_temperatures(
        &self,
        device_id: &str,
        plugin_id: &str,
        attrs: &mut serde_json::Map<String, Value>,
    ) {
        if !self.units.contains(device_id) {
            let schema = match self.store.get_device_schema(device_id).await {
                Ok(s) => s,
                Err(e) => {
                    warn!(device_id, error = %e, "Could not read the schema of {device_id} to learn its temperature units: {e}. Its temperatures are stored as reported, unconverted, until its schema changes or homeCore restarts");
                    None
                }
            };
            self.units
                .insert(device_id, DeviceUnits::from_schema(schema.as_ref()));
        }
        let done = match self.units.get_mut(device_id) {
            Some(mut units) => units.normalize(attrs),
            None => return,
        };
        if done.is_empty() {
            return;
        }
        for name in unit_ingest::record(&self.conversions, device_id, plugin_id, &done) {
            let from = done
                .iter()
                .find(|(n, _, _)| *n == name)
                .map(|(_, s, _)| s.symbol())
                .unwrap_or_default();
            warn!(
                device_id,
                plugin_id,
                attribute = %name,
                from,
                "{device_id} reported {name} in {from} (plugin {plugin_id}); homeCore converted it and stored it in °C. The plugin should publish °C"
            );
        }
    }

    /// Parse a plugin registration payload and upsert the device record.
    ///
    /// If the device already exists and the name has changed, the stored name is
    /// updated and a [`Event::DeviceNameChanged`] event is emitted so that API
    /// clients and the WebSocket stream are notified immediately.
    ///
    /// This is the single point where registration is treated as an upsert —
    /// both new registrations and re-registrations (e.g. after a source rename)
    /// go through here.
    /// Register a device an ecosystem profile describes, with the type and
    /// name the profile gives it.
    ///
    /// A device from a profile has no plugin to register it: it is created on
    /// its first reading with no type, so no schema, and the app can show its
    /// readings but no controls. A profile that names a `device_type` gets it
    /// that type's schema from the device type catalog, through the same
    /// registration a plugin's devices go through (a removed device stays
    /// removed; a rename in the app is an override this doesn't touch).
    ///
    /// Once per device per session while the description holds, and only when
    /// the stored device differs from it: a profile device reports often.
    /// The profiles changed (someone said what a device is, or turned a
    /// profile on). Forget what was described, and apply what the profiles
    /// now say about named devices to those that exist, so a change made in
    /// the app shows at once instead of on the device's next report.
    async fn profiles_changed(&self) {
        let generation = self.profiles.as_ref().map(|p| p.generation());
        self.apply_profiles().await;
        if let (Some(p), Some(g)) = (&self.profiles, generation) {
            p.mark_applied(g);
        }
    }

    async fn apply_profiles(&self) {
        self.described_profile_devices.lock().unwrap().clear();
        // A type taken out of a profile comes off the device: it shows its
        // readings and no controls again (until a topic that names a type
        // reports for it).
        let cleared = self
            .profiles
            .as_ref()
            .map(|p| p.take_cleared())
            .unwrap_or_default();
        for device_id in cleared {
            if let Ok(Some(mut d)) = self.store.get_device(&device_id).await {
                // A plugin's device is the plugin's to describe, whatever a
                // profile once said of an id it doesn't own.
                if owned_by_plugin(&d) {
                    continue;
                }
                if d.device_type.take().is_some() {
                    if let Err(e) = self.store.upsert_device(&d).await {
                        warn!(device_id, error = %e, "Could not remove the device type from {device_id} after its ecosystem profile stopped naming one: {e}. It keeps its old type and controls for now");
                        continue;
                    }
                    let _ = self.store.delete_device_schema(&device_id).await;
                    self.units.remove(&device_id);
                    info!(
                        device_id,
                        "Removed the device type from {device_id}: its ecosystem profile no longer names one, so it shows readings without controls"
                    );
                }
            }
        }
        // An ecosystem turned off or deleted: its devices stay, and stop
        // being updated, so they are not shown as online. A command to one
        // goes nowhere now.
        let gone = self
            .profiles
            .as_ref()
            .map(|p| p.take_devices_of_gone_profiles())
            .unwrap_or_default();
        for device_id in gone {
            if let Err(e) = self.handle_availability(&device_id, false).await {
                warn!(device_id, error = %e, "Could not mark {device_id} offline after its ecosystem profile was turned off or deleted: {e}. It may still show as online");
            }
        }
        let Some(router) = self.router() else {
            return;
        };
        // What the broker already carried for a profile just turned on or
        // saved: taken in now, not on each device's next report.
        let replay = self
            .profiles
            .as_ref()
            .map(|p| p.take_heard_matching(&router))
            .unwrap_or_default();
        for (topic, payload) in replay {
            if let Err(e) = Box::pin(self.handle_mqtt(&topic, &payload)).await {
                warn!(topic, error = %e, "Could not take in the earlier message on {topic} for a profile just turned on or saved: {e}. Its device updates on its next report");
            }
        }
        for (_, device_id, described) in router.configured_devices() {
            match self.store.get_device(&device_id).await {
                Ok(Some(d)) if owned_by_plugin(&d) => {}
                Ok(Some(_)) => {
                    if let Err(e) = self.describe_profile_device(&device_id, &described).await {
                        warn!(device_id, error = %e, "Could not apply the type and name its ecosystem profile gives {device_id}: {e}. Tried again on its next report");
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(device_id, error = %e, "Could not read {device_id} from the state store to apply its ecosystem profile: {e}. Tried again on its next report")
                }
            }
        }
    }

    async fn describe_profile_device(
        &self,
        device_id: &str,
        described: &hc_topic_map::profile::DeviceConfig,
    ) -> Result<()> {
        if self
            .described_profile_devices
            .lock()
            .unwrap()
            .get(device_id)
            == Some(described)
        {
            return Ok(());
        }
        let existing = self.store.get_device(device_id).await?;
        if existing.is_none() && self.store.is_forgotten(device_id).await? {
            return Ok(());
        }
        let device_type = described
            .device_type
            .as_deref()
            .map(canonical_device_type_name);
        let needed = match &existing {
            None => true,
            Some(d) => {
                (device_type.is_some() && d.device_type != device_type)
                    || (described.name.is_some() && described.name.as_ref() != Some(&d.name))
                    || (device_type.is_some()
                        && self.store.get_device_schema(device_id).await?.is_none())
            }
        };
        if needed {
            let plugin_id = existing
                .as_ref()
                .map(|d| d.plugin_id.clone())
                .unwrap_or_else(|| profile_plugin_id(device_id).to_string());
            let name = described
                .name
                .clone()
                .or_else(|| existing.as_ref().map(|d| d.name.clone()))
                .unwrap_or_else(|| device_id.to_string());
            let mut registration = serde_json::json!({ "device_id": device_id, "name": name });
            if let Some(t) = &described.device_type {
                registration["device_type"] = serde_json::json!(t);
            }
            self.handle_device_registration(&plugin_id, &serde_json::to_vec(&registration)?)
                .await?;
        }
        self.described_profile_devices
            .lock()
            .unwrap()
            .insert(device_id.to_string(), described.clone());
        Ok(())
    }

    async fn handle_device_registration(&self, plugin_id: &str, payload: &[u8]) -> Result<()> {
        let json: serde_json::Value = serde_json::from_slice(payload)?;

        // Both old-style (capabilities) and new-style (device_type) payloads
        // carry these common fields.
        let device_id = json["device_id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("registration missing device_id"))?;
        let new_name = json["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("registration missing name"))?;
        // A device belongs to the plugin that provides it, and its id says
        // which: `<instance>.<local id>`, the instance the sender's own. The
        // register topic is the sender's (the broker checks that), so
        // `plugin_id` here is who really sent it. Anything else is refused,
        // before it can make a room or touch a record, and said so: an id
        // with no instance, or another instance's (never a silent take-over,
        // whether or not that device exists yet).
        let Some(instance) = owning_instance(device_id) else {
            warn!(
                device_id,
                plugin_id,
                "Refused plugin {plugin_id}'s registration of {device_id}: a device id must be <instance>.<local id>. The device is not added; the plugin needs an update"
            );
            let _ = self.pub_bus.publish(Event::PluginRefused {
                timestamp: Utc::now(),
                plugin_id: plugin_id.to_string(),
                what: format!("registering {device_id} (not <instance>.<local id>)"),
                owner: None,
            });
            return Ok(());
        };
        if instance != instance_of(plugin_id) {
            warn!(
                device_id,
                plugin_id,
                owner = instance,
                "Refused plugin {plugin_id}'s registration of {device_id}: that id belongs to instance {instance}, another plugin's. Nothing is changed"
            );
            let _ = self.pub_bus.publish(Event::PluginRefused {
                timestamp: Utc::now(),
                plugin_id: plugin_id.to_string(),
                what: format!("registering {device_id}"),
                owner: Some(plugin_of_instance(instance)),
            });
            return Ok(());
        }
        // Canonicalize the area exactly as `device_type` is canonicalized below.
        //
        // `device.area` holds a normalized slug (`living_room`); the UI renders a
        // pretty label from it, and `derive_areas_from_devices`,
        // `set_area_devices`, and `area_id_from_name` all key on the normalized
        // form. Plugins, though, report whatever the upstream system calls the
        // room — Z-Wave JS says "Living Room" — and that string used to be stored
        // verbatim. The same room then existed twice, as `Living Room` and
        // `living_room`, and anything grouping devices by the raw string split it
        // in two: a duplicate room appeared, and the devices landed in neither.
        //
        // Normalizing here means plugins can keep reporting the upstream label
        // and core owns the canonical form — which is the whole point of having
        // one.
        let area = json["area"]
            .as_str()
            .map(normalize_name_segment)
            .filter(|a| !a.is_empty());
        if let Some(raw) = json["area"].as_str() {
            if let Some(canonical) = area.as_deref() {
                if raw != canonical {
                    debug!(
                        device_id,
                        raw_area = raw,
                        canonical_area = canonical,
                        "Normalized plugin-reported area"
                    );
                }
            }
        }
        // Then to the room the house knows it as. A room renamed since the
        // bridge named it answers to the bridge's slug as an alias, so the
        // device lands in the renamed room rather than bringing the old one
        // back; a room nobody has made is made, spelled as the bridge spells it.
        let area = match (json["area"].as_str(), area) {
            (Some(raw), Some(normalized)) => {
                match crate::rooms::place_reported(&self.store, Some(&self.pub_bus), raw).await {
                    Ok(placed) => placed,
                    Err(e) => {
                        warn!(device_id, area = raw, error = %e, "Could not place {device_id} in the room its plugin calls \"{raw}\": {e}. It is filed under \"{normalized}\" instead");
                        Some(normalized)
                    }
                }
            }
            (_, area) => area,
        };
        // Hardware identity, when the upstream system knows it. Absent leaves
        // whatever is already stored alone: a plugin that has not been taught
        // to report these yet must not blank out what an earlier version, or
        // another code path, already learned.
        let manufacturer = hardware_field(&json, "manufacturer");
        let model = hardware_field(&json, "model");
        let sw_version = hardware_field(&json, "sw_version");
        // A device cannot sit behind itself. A plugin that says so has a bug,
        // and storing it would make anything walking parents loop forever.
        let parent_device_id = hardware_field(&json, "parent_device_id").filter(|p| p != device_id);

        let raw_device_type = json["device_type"].as_str().map(str::to_string);
        let device_type = raw_device_type.as_deref().map(canonical_device_type_name);

        if let (Some(raw), Some(canonical)) = (raw_device_type.as_deref(), device_type.as_deref()) {
            if raw != canonical {
                debug!(
                    device_id,
                    raw_device_type = raw,
                    canonical_device_type = canonical,
                    "{device_id} registered with device type alias \"{raw}\"; stored as \"{canonical}\""
                );
            }
        }

        match self.store.get_device(device_id).await? {
            Some(mut existing) => {
                let previous_name = existing.name.clone();

                // Always keep metadata in sync with what the plugin reports.
                existing.plugin_id = plugin_id.to_string();
                if area.is_some() {
                    existing.area = area;
                }
                if let Some(dt) = device_type.as_ref() {
                    existing.device_type = Some(dt.clone());
                }
                if manufacturer.is_some() {
                    existing.manufacturer = manufacturer.clone();
                }
                if model.is_some() {
                    existing.model = model.clone();
                }
                // Firmware changes under a device that is otherwise the same
                // one, so this is the field most worth keeping current.
                if sw_version.is_some() {
                    existing.sw_version = sw_version.clone();
                }
                if parent_device_id.is_some() {
                    existing.parent_device_id = parent_device_id.clone();
                }
                existing.name = new_name.to_string();
                if existing.canonical_name.is_none() {
                    let devices = self.store.list_devices().await?;
                    existing.canonical_name =
                        Some(ensure_unique_canonical_name(&existing, &devices));
                }

                // Always persist — ensures name/plugin_id/area are correct even
                // when the device was auto-created from a retained state message
                // before registration arrived.
                self.store.upsert_device(&existing).await?;

                if previous_name != new_name {
                    info!(
                        device_id,
                        previous_name = %previous_name,
                        current_name  = %new_name,
                        "{device_id} renamed from \"{previous_name}\" to \"{new_name}\": plugin {plugin_id} registered it with the new name"
                    );
                    let _ = self.pub_bus.publish(Event::DeviceNameChanged {
                        timestamp: Utc::now(),
                        device_id: device_id.to_string(),
                        previous_name,
                        current_name: new_name.to_string(),
                    });
                }
            }
            None if self.store.is_forgotten(device_id).await? => {
                debug!(
                    device_id,
                    plugin_id, "Registration for a removed device; ignoring"
                );
            }
            None => {
                // First registration — create the device record.
                let mut device = DeviceState::new(device_id, new_name, plugin_id);
                device.area = area;
                device.device_type = device_type.clone();
                device.manufacturer = manufacturer.clone();
                device.model = model.clone();
                device.sw_version = sw_version.clone();
                device.parent_device_id = parent_device_id.clone();
                let devices = self.store.list_devices().await?;
                device.canonical_name = Some(ensure_unique_canonical_name(&device, &devices));
                self.store.upsert_device(&device).await?;
                info!(device_id, name = new_name, plugin_id, "Added new device {device_id} (\"{new_name}\"): plugin {plugin_id} registered it for the first time");
            }
        }

        if let Some(device_type) = device_type.as_deref() {
            if let Some(registry) = &self.device_types() {
                match registry.get_device_schema(device_type) {
                    Some(schema) => {
                        self.store.upsert_device_schema(device_id, &schema).await?;
                        self.units.schema_changed(device_id, &schema);
                        debug!(device_id, device_type, "Typed device schema stored");
                        // The type registry writes the same slot a plugin's
                        // own schema does, so this is a schema change like any
                        // other from a client's point of view.
                        self.announce_schema(device_id, &schema);
                    }
                    // Many plugins send a schema of their own for a type the
                    // catalog doesn't know (a Lutron keypad, a Hue scene), so
                    // only a device left with none at all is worth a warning.
                    // Every plugin registers again at each start, which made
                    // this the log's loudest line for devices that were fine.
                    None if self.store.get_device_schema(device_id).await?.is_some() => {
                        debug!(
                            device_id,
                            device_type, "No catalog type; the device has its own schema"
                        );
                    }
                    None => {
                        warn!(
                            device_id,
                            device_type,
                            "{device_id} registered as device type \"{device_type}\", which the device type catalog does not know, and it has no schema of its own; the app can show its readings but no controls. Its plugin should send a schema or use a catalog type"
                        );
                    }
                }
            }
        }

        Ok(())
    }

    async fn handle_device_schema(&self, device_id: &str, payload: &[u8]) -> Result<()> {
        let schema: hc_types::DeviceSchema = serde_json::from_slice(payload)?;
        self.store.upsert_device_schema(device_id, &schema).await?;
        self.units.schema_changed(device_id, &schema);
        debug!(device_id, "Device schema stored");
        self.announce_schema(device_id, &schema);
        Ok(())
    }

    /// Tell the bus a device's declaration changed.
    ///
    /// A schema is not static: a Lutron phantom scene upgrades its own a
    /// second after the bridge connects when its LED answers, hc-ecowitt
    /// republishes when a sensor's attribute set changes, hc-hue when an
    /// auxiliary device gains a facet. A client that renders controls from the
    /// schema — which is what publishing one is for — otherwise shows a scene
    /// with no status until somebody reloads.
    ///
    /// Not deduplicated here. A plugin republishing an identical schema is
    /// already the exception rather than the rule — every plugin that
    /// republishes gates on its own attribute set having changed — and
    /// comparing stored bytes on every registration to save an event nobody
    /// is required to act on is the wrong trade.
    fn announce_schema(&self, device_id: &str, schema: &hc_types::DeviceSchema) {
        let (attributes, actions) = schema_change_payload(schema);

        let _ = self.pub_bus.publish(Event::DeviceSchemaChanged {
            timestamp: Utc::now(),
            device_id: device_id.to_string(),
            attributes,
            actions,
        });
    }

    async fn handle_device_unregistration(&self, plugin_id: &str, payload: &[u8]) -> Result<()> {
        let json: serde_json::Value = serde_json::from_slice(payload)?;
        let device_id = json["device_id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("unregister missing device_id"))?;

        // As registration: only a device in the sender's own instance, whether
        // or not core has it registered (its schema may be all core has).
        if owning_instance(device_id) != Some(instance_of(plugin_id)) {
            warn!(
                device_id,
                plugin_id,
                "Refused plugin {plugin_id}'s request to unregister {device_id}: the id is not <instance>.<local id> in the plugin's own instance. Nothing is removed"
            );
            return Ok(());
        }

        let device_removed = self.store.delete_device(device_id).await?;
        let schema_removed = self.store.delete_device_schema(device_id).await?;
        self.units.remove(device_id);
        self.conversions.forget(device_id);

        if device_removed || schema_removed {
            let _ = self.pub_bus.publish(Event::Custom {
                timestamp: Utc::now(),
                event_type: "device_deleted".to_string(),
                payload: serde_json::json!({
                    "device_id": device_id,
                    "plugin_id": plugin_id,
                    "source": "plugin_unregister",
                }),
            });
            info!(
                device_id,
                plugin_id,
                device_removed,
                schema_removed,
                "Removed device {device_id}: plugin {plugin_id} unregistered it"
            );
        } else {
            debug!(
                device_id,
                plugin_id, "Unregister ignored for unknown device"
            );
        }

        Ok(())
    }

    /// A device's alerts from its plugin. Only a registered device's, and
    /// credited to the plugin that registered it — the topic names the
    /// device, not who sent it, so a plugin can't speak for another's.
    async fn handle_device_alerts(&self, device_id: &str, payload: &[u8]) -> Result<()> {
        let Some(device) = self.store.get_device(device_id).await? else {
            debug!(device_id, "Alerts for an unknown device — ignored");
            return Ok(());
        };
        let _ = self.pub_bus.publish(Event::PluginAlerts {
            timestamp: Utc::now(),
            alerts: parse_plugin_alerts(payload, &device.plugin_id),
            plugin_id: device.plugin_id,
            device_id: device_id.to_string(),
        });
        Ok(())
    }

    /// An ecosystem's online/offline topic, for every device it speaks for
    /// that homeCore has: a Shelly's `online` is for its relays and sensors,
    /// whose ids are not the Shelly's own. It makes no device: one that
    /// hasn't reported yet arrives with its first reading, and an id no state
    /// topic makes would be a device with nothing in it.
    async fn handle_profile_availability(
        &self,
        profile: &Arc<str>,
        covers: &[String],
        available: bool,
    ) -> Result<()> {
        let ids: Vec<String> = self
            .store
            .list_devices()
            .await?
            .into_iter()
            .filter(|d| !owned_by_plugin(d))
            .map(|d| d.device_id)
            .filter(|id| {
                covers
                    .iter()
                    .any(|c| hc_topic_map::pattern::id_matches(c, id))
            })
            .collect();
        for id in ids {
            if let Some(p) = &self.profiles {
                p.came_through(&id, profile);
            }
            self.handle_availability(&id, available).await?;
        }
        Ok(())
    }

    /// Write a device a report was worked out for. One that was read from
    /// the store (`existed`) is written only if it is still there: `false`
    /// when someone removed it while the report was handled, and then
    /// nothing follows from the report. It used to be written back whole,
    /// so a device removed at the wrong moment was added again at once.
    async fn write_back(&self, device: &DeviceState, existed: bool) -> Result<bool> {
        if !existed {
            self.store.upsert_device(device).await?;
            return Ok(true);
        }
        let written = self.store.upsert_known_device(device).await?;
        if !written {
            debug!(
                device_id = %device.device_id,
                "Device removed while its report was handled; the report is dropped"
            );
        }
        Ok(written)
    }

    async fn handle_availability(&self, device_id: &str, available: bool) -> Result<()> {
        let stored = self.store.get_device(device_id).await?;
        let existed = stored.is_some();
        let mut device = match stored {
            Some(d) => d,
            None if self.store.is_forgotten(device_id).await? => return Ok(()),
            // Filed as a first report for an unknown device is: under its
            // instance, until its registration says which plugin it is.
            None => DeviceState::new(device_id, device_id, profile_plugin_id(device_id)),
        };

        let changed = device.available != available;
        device.available = available;
        device.last_seen = Utc::now();
        // Plugins repeat their availability every cycle. One that says what
        // is already known only moves when the device was last heard: noted,
        // like a report that changed nothing, not written.
        if existed && !changed && device.canonical_name.is_some() {
            self.store
                .note_device_seen(device_id, device.last_seen, device.last_change.clone());
            return Ok(());
        }
        if device.canonical_name.is_none() {
            let devices = self.store.list_devices().await?;
            device.canonical_name = Some(ensure_unique_canonical_name(&device, &devices));
        }
        if !self.write_back(&device, existed).await? {
            return Ok(());
        }

        // Only emit an event when availability actually changes — plugins
        // re-publish availability on every refresh cycle, and emitting an
        // event each time floods the activity stream with no-op updates.
        if changed {
            let _ = self.pub_bus.publish(Event::DeviceAvailabilityChanged {
                timestamp: Utc::now(),
                device_id: device_id.to_string(),
                device_name: Some(device.effective_name().to_string()),
                available,
            });
        }

        Ok(())
    }
}

impl StateBridge {
    fn persist_history_async(store: &StateStore, device_id: &str, entries: Vec<(String, Value)>) {
        // Stamped now, as the report arrives, and queued for the history
        // writer: a thread of its own, so a stalled SQLite can't fill the
        // blocking pool that redb's writes use (see `HistoryWriter`).
        store.queue_history(device_id, entries, Utc::now());
    }

    fn record_pending_command_change(&self, device_id: &str, payload: &[u8]) {
        let Ok(command) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return;
        };
        let Some(change) = extract_change_from_command_payload(&command) else {
            return;
        };
        self.pending_command_changes
            .insert(device_id.to_string(), change);
    }

    fn resolve_state_change(&self, device_id: &str, incoming: &serde_json::Value) -> DeviceChange {
        // Take ownership of any pending command provenance up front so we do
        // not hold a DashMap guard while deciding whether to discard it.
        if let Some((_, pending)) = self.pending_command_changes.remove(device_id) {
            if (Utc::now() - pending.changed_at).num_seconds() <= 5 {
                if let Some(explicit) = extract_change_from_state_payload(incoming) {
                    if is_generic_plugin_external_change(&explicit) {
                        return pending;
                    }
                    return explicit;
                }

                return pending;
            }
        }

        if let Some(change) = extract_change_from_state_payload(incoming) {
            return change;
        }

        DeviceChange::unknown()
    }
}

/// What a person sets on a device in the app, as it was when a report began
/// to be handled.
struct PersonSet {
    canonical_name: Option<String>,
    name_override: Option<String>,
    area: Option<String>,
    area_override: Option<String>,
    ui_hint: Option<String>,
    status_icon: Option<String>,
    security: Option<bool>,
}

impl PersonSet {
    fn of(d: &DeviceState) -> Self {
        Self {
            canonical_name: d.canonical_name.clone(),
            name_override: d.name_override.clone(),
            area: d.area.clone(),
            area_override: d.area_override.clone(),
            ui_hint: d.ui_hint.clone(),
            status_icon: d.status_icon.clone(),
            security: d.security,
        }
    }

    /// Carry into `device` each of these that `now` (the record as it
    /// stands) holds differently from when it was read: someone changed it
    /// since, and that is not this report's to undo.
    fn keep_changes_since(&self, now: &DeviceState, device: &mut DeviceState) {
        macro_rules! keep {
            ($($f:ident),*) => {$(
                if now.$f != self.$f {
                    device.$f.clone_from(&now.$f);
                }
            )*};
        }
        keep!(
            canonical_name,
            name_override,
            area,
            area_override,
            ui_hint,
            status_icon,
            security
        );
    }
}

/// A device a plugin (or core itself) owns, not one an ecosystem profile made:
/// a profile's device is filed under the start of its id ([`profile_plugin_id`]).
fn owned_by_plugin(d: &DeviceState) -> bool {
    d.plugin_id.starts_with("plugin.")
        || d.plugin_id.starts_with("core.")
        || d.plugin_id != profile_plugin_id(&d.device_id)
}

/// The plugin a device with no plugin of its own (one a profile maps, or
/// any state for an unknown device) is filed under: its instance, so
/// `tasmota.plug` belongs to `tasmota`.
fn profile_plugin_id(device_id: &str) -> &str {
    owning_instance(device_id).unwrap_or(device_id)
}

fn is_generic_plugin_external_change(change: &DeviceChange) -> bool {
    change.kind == hc_types::device::DeviceChangeKind::External
        && change.correlation_id.is_none()
        && change.actor_id.is_none()
        && change.actor_name.is_none()
}

/// Decode a published alert list. Empty or `null` is no alerts; an entry that
/// doesn't parse is dropped on its own, so one bad alert can't hide the rest.
fn parse_plugin_alerts(payload: &[u8], plugin_id: &str) -> Vec<hc_types::alert::PluginAlert> {
    if payload.iter().all(u8::is_ascii_whitespace) {
        return Vec::new();
    }
    match serde_json::from_slice::<serde_json::Value>(payload) {
        Ok(serde_json::Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| {
                serde_json::from_value(v)
                    .map_err(
                        |e| warn!(plugin_id, error = %e, "Dropped one alert from plugin {plugin_id}: it does not parse ({e}). Its other alerts are kept; the plugin needs a fix"),
                    )
                    .ok()
            })
            .collect(),
        Ok(serde_json::Value::Null) => Vec::new(),
        Ok(_) | Err(_) => {
            warn!(plugin_id, "Alerts from plugin {plugin_id} are not a JSON array, so none are taken; its alert list is treated as empty. The plugin needs a fix");
            Vec::new()
        }
    }
}

/// Decode the manifest's `ui`: `None` when absent, or when nothing in it can
/// be offered (said in the log, so a plugin author sees why).
fn parse_plugin_ui(
    raw: Option<&serde_json::Value>,
    plugin_id: &str,
) -> Option<hc_types::plugin_ui::PluginUi> {
    let raw = raw.filter(|v| !v.is_null())?;
    match serde_json::from_value::<hc_types::plugin_ui::PluginUi>(raw.clone()) {
        Ok(ui) => {
            let ui = ui.validated();
            if ui.is_none() {
                warn!(
                    plugin_id,
                    "Ignored the UI declaration in plugin {plugin_id}'s manifest: it declares nothing the app can load, so the app shows no plugin UI for it"
                );
            }
            ui
        }
        Err(e) => {
            warn!(plugin_id, error = %e, "Ignored the UI declaration in plugin {plugin_id}'s manifest: it does not parse ({e}). The app shows no plugin UI for it; the plugin needs a fix");
            None
        }
    }
}

/// Decode the manifest's `alert_kinds`, dropping what doesn't parse.
fn parse_alert_kinds(
    raw: Option<&serde_json::Value>,
    plugin_id: &str,
) -> Vec<hc_types::alert::PluginAlertKind> {
    raw.and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| {
                    serde_json::from_value(v.clone())
                        .map_err(|e| {
                            warn!(plugin_id, error = %e, "Dropped one alert kind from plugin {plugin_id}'s manifest: it does not parse ({e}). Its other alert kinds are kept")
                        })
                        .ok()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Decode the `notices` array from a plugin heartbeat.
///
/// Tolerant on purpose, in two directions. A missing or non-array field yields
/// an empty list — that is every plugin built against an SDK without notices,
/// and it is indistinguishable from "nothing to report", which is the correct
/// reading. And a single malformed entry is dropped rather than failing the
/// batch: notices are advisory, while the heartbeat carrying them is how core
/// knows the plugin is alive. Refusing the whole beat over a bad diagnostic
/// would mark a healthy plugin offline — the diagnostic causing an outage it
/// was meant to describe.
fn parse_plugin_notices(
    raw: Option<&serde_json::Value>,
    plugin_id: &str,
) -> Vec<hc_types::PluginNotice> {
    let Some(serde_json::Value::Array(items)) = raw else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| {
            serde_json::from_value::<hc_types::PluginNotice>(v.clone())
                .map_err(
                    |e| warn!(plugin_id, error = %e, "Dropped one notice from plugin {plugin_id}'s heartbeat: it does not parse ({e}). The heartbeat and its other notices are kept"),
                )
                .ok()
        })
        .collect()
}

/// Outcome of comparing a plugin's wire protocol against core's.
#[derive(Debug, PartialEq, Eq)]
enum ProtocolCheck {
    /// Same protocol — safe to talk.
    Match,
    /// Divergent protocol; the plugin may not see everything core sends.
    Mismatch,
    /// The plugin did not say, so there is nothing to compare.
    Unknown,
}

/// Decide whether a plugin's wire protocol matches core's.
///
/// **Both sides must be the same version line.** This used to compare the
/// plugin's `plugin-sdk-rs` version against `hc_types::PROTOCOL_VERSION` —
/// two crates versioned independently, so 0.3.x was measured against 0.1.x and,
/// with MINOR breaking below 1.0, the check could never pass. It warned on every
/// heartbeat from every plugin, including ones working perfectly, which is worse
/// than not checking: a warning that is always on carries no information and
/// trains you to ignore the one that matters.
///
/// The plugin now reports the `hc-types` version it was compiled against, which
/// is the thing that actually defines the wire format, and core compares that
/// against its own.
///
/// `None` means the plugin is on an SDK older than 0.3.9 and did not send the
/// field. That is [`ProtocolCheck::Unknown`], not a mismatch — we genuinely
/// cannot tell, and guessing "broken" would recreate the false positive this
/// replaces.
fn check_protocol(plugin: Option<&str>, core: &str) -> ProtocolCheck {
    match plugin {
        None => ProtocolCheck::Unknown,
        Some(v) if sdk_versions_compatible(v, core) => ProtocolCheck::Match,
        Some(_) => ProtocolCheck::Mismatch,
    }
}

/// Compare two SemVer-shaped strings for wire-protocol compatibility.
///
/// Pre-1.0 (`0.x.y`) treats MINOR as the breaking position — a 0.1.x →
/// 0.2.x bump is a wire-protocol change, but 0.1.2 → 0.1.5 stays
/// compatible. Once on 1.0+, MAJOR is the breaking position.
///
/// Returns `true` if the two versions can talk to each other safely.
/// Unparseable versions return `true` (don't refuse on garbage — the
/// caller already treats this as warn-only). Component versioning Phase B.
/// What a schema-changed event carries: the names, sorted.
///
/// Sorted because `attributes` is a `HashMap` — an unsorted list would differ
/// between two events describing an identical schema, and a client diffing
/// them to decide whether to refetch would refetch every time.
fn schema_change_payload(schema: &hc_types::DeviceSchema) -> (Vec<String>, Vec<String>) {
    let mut attributes: Vec<String> = schema.attributes.keys().cloned().collect();
    attributes.sort();
    let mut actions: Vec<String> = schema.actions.iter().map(|a| a.id.clone()).collect();
    actions.sort();
    (attributes, actions)
}

fn sdk_versions_compatible(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Option<(u64, u64)> {
        let mut parts = s.split('.');
        let major: u64 = parts.next()?.parse().ok()?;
        let minor: u64 = parts.next()?.parse().ok()?;
        Some((major, minor))
    };
    let Some((a_major, a_minor)) = parse(a) else {
        return true;
    };
    let Some((b_major, b_minor)) = parse(b) else {
        return true;
    };
    if a_major == 0 || b_major == 0 {
        // 0.x: minor is the breaking position. Both must match major + minor.
        a_major == b_major && a_minor == b_minor
    } else {
        // 1.0+: only major matters.
        a_major == b_major
    }
}

/// Where plugin log lines received over MQTT also go: see
/// [`StateBridge::with_plugin_log_sink`].
pub type PluginLogSink = Arc<dyn Fn(&LogLine) + Send + Sync>;

/// How far a plugin's clock may be from core's before its line is stamped
/// with the time core received it instead.
const PLUGIN_CLOCK_SLACK: chrono::Duration = chrono::Duration::seconds(60);

/// A plugin's log line in core's terms, so it is filtered, counted and kept
/// like core's own:
///
/// - Its level in core's names. The SDKs pass their language's own: Python
///   says `WARNING` and `CRITICAL`, .NET may say `Warning`. Unrecognised,
///   those counted as info and were never kept or counted as warnings.
/// - A time core can order by. A plugin on another machine may have a clock
///   that is off (a Pi before NTP has set it); its own time is kept as
///   `sent_at` and the line is stamped with when core received it.
pub fn normalise_plugin_line(mut line: LogLine, received: chrono::DateTime<Utc>) -> LogLine {
    line.level = match line.level.trim().to_ascii_uppercase().as_str() {
        "WARNING" | "WARN" => "WARN",
        "CRITICAL" | "FATAL" | "ERR" | "ERROR" | "EMERGENCY" | "ALERT" => "ERROR",
        "INFORMATION" | "INFO" | "NOTICE" => "INFO",
        "DEBUG" => "DEBUG",
        "TRACE" | "VERBOSE" => "TRACE",
        _ => "INFO",
    }
    .to_string();
    let skew = line.timestamp - received;
    if skew > PLUGIN_CLOCK_SLACK || -skew > PLUGIN_CLOCK_SLACK {
        if let Some(fields) = line.fields.as_object_mut() {
            fields.insert("sent_at".into(), serde_json::json!(line.timestamp));
        }
        line.timestamp = received;
    }
    line
}

/// The plugin id an instance belongs to (the inverse of [`instance_of`]):
/// `hue` → `plugin.hue`, `core` → `core`.
fn plugin_of_instance(instance: &str) -> String {
    if instance == "core" {
        instance.to_string()
    } else {
        format!("plugin.{instance}")
    }
}

/// A partial's keys over the stored state. Unlike a JSON merge patch, a null
/// is kept as a null: it says the device can't read that value now, and the
/// key stays so screens and automations still know the device has it. A key
/// is removed only when the partial names it in `_hc.remove`
/// ([`removed_keys`]).
fn apply_partial_merge_patch(
    target: &mut HashMap<String, Value>,
    patch: &serde_json::Map<String, Value>,
) {
    for (key, value) in patch {
        target.insert(key.clone(), value.clone());
    }
}

/// The keys a state payload's envelope removes: `{"_hc": {"remove": ["old", …]}}`.
/// For a plugin retiring names it no longer publishes, whose last values a
/// partial would otherwise leave in the stored state for good.
fn removed_keys(payload: &serde_json::Map<String, Value>) -> Vec<String> {
    payload
        .get("_hc")
        .and_then(|h| h.get("remove"))
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// One hardware-identity field from a registration payload.
///
/// Absent, null, empty and whitespace all mean *the plugin did not say*, and
/// the caller leaves whatever core already stored alone. A plugin that learns
/// its firmware only after the first poll re-registers with it later; treating
/// "" as an answer would blank the field it is about to fill.
fn hardware_field(json: &serde_json::Value, key: &str) -> Option<String> {
    json[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::{
        apply_partial_merge_patch, check_protocol, is_generic_plugin_external_change,
        parse_plugin_notices, removed_keys, schema_change_payload, sdk_versions_compatible,
        ProtocolCheck,
    };
    use hc_types::device::{DeviceChange, DeviceChangeKind};
    use serde_json::json;
    use std::collections::HashMap;

    fn plugin_line(level: &str, at: chrono::DateTime<chrono::Utc>) -> hc_types::LogLine {
        hc_types::LogLine {
            timestamp: at,
            level: level.into(),
            target: "hc_plugin".into(),
            message: "lost the hub".into(),
            fields: json!({}),
        }
        .with_plugin_id("plugin.py")
    }

    /// Python says WARNING and CRITICAL, .NET may say Warning: in core's
    /// names they are filtered, counted and kept like core's own.
    #[test]
    fn a_plugin_s_own_level_names_become_core_s() {
        let now = chrono::Utc::now();
        for (given, want) in [
            ("WARNING", "WARN"),
            ("Warning", "WARN"),
            ("warn", "WARN"),
            ("CRITICAL", "ERROR"),
            ("Fatal", "ERROR"),
            ("Information", "INFO"),
            ("DEBUG", "DEBUG"),
            ("Verbose", "TRACE"),
            ("chatty", "INFO"),
        ] {
            let line = super::normalise_plugin_line(plugin_line(given, now), now);
            assert_eq!(line.level, want, "{given}");
        }
    }

    /// A plugin whose clock is off is stamped with when core received the
    /// line, keeping its own time as `sent_at`; a close one keeps its time.
    #[test]
    fn a_plugin_with_a_wrong_clock_is_stamped_with_core_s_time() {
        let now = chrono::Utc::now();
        let close = now - chrono::Duration::seconds(5);
        let line = super::normalise_plugin_line(plugin_line("INFO", close), now);
        assert_eq!(line.timestamp, close);
        assert!(line.fields.get("sent_at").is_none());

        let ahead = now + chrono::Duration::minutes(10);
        let line = super::normalise_plugin_line(plugin_line("INFO", ahead), now);
        assert_eq!(line.timestamp, now);
        assert_eq!(line.fields["sent_at"], json!(ahead));
        assert_eq!(line.plugin_id(), Some("plugin.py"));

        let years_behind = now - chrono::Duration::days(2000);
        let line = super::normalise_plugin_line(plugin_line("INFO", years_behind), now);
        assert_eq!(line.timestamp, now);
    }

    /// **Provenance is not a reading.** A WLED controller carried a
    /// `correlation_id` in its attribute map: homeCore's own concept, stored
    /// as if the strip had reported it, and no schema would ever declare it.
    #[test]
    fn provenance_keys_never_become_attributes() {
        let strip = |payload: serde_json::Value| -> Vec<String> {
            let mut attrs = payload.as_object().unwrap().clone();
            attrs.remove("_hc");
            let had_origin = attrs.contains_key("origin");
            attrs.remove("origin");
            attrs.remove("correlation_id");
            if had_origin {
                attrs.remove("timestamp");
            }
            let mut names: Vec<String> = attrs.keys().cloned().collect();
            names.sort();
            names
        };

        assert_eq!(
            strip(json!({
                "on": true,
                "_hc": { "change": {} },
                "origin": "api",
                "correlation_id": "abc",
                "timestamp": "2026-09-10T00:00:00Z",
            })),
            ["on"]
        );

        // A `timestamp` with no `origin` beside it is a device's own reading.
        assert_eq!(
            strip(json!({ "temperature": 21.5, "timestamp": "2026-09-10T00:00:00Z" })),
            ["temperature", "timestamp"]
        );
    }

    /// **Stripping the inbound payload is not enough.** A partial publish
    /// never removes a key, so a device that picked up a `correlation_id`
    /// before the strip existed — and publishes partials, as hc-wled does —
    /// carried it forever. One WLED controller still had it after the fix.
    #[test]
    fn provenance_already_stored_is_cleaned_out_too() {
        let mut stored: HashMap<String, serde_json::Value> = HashMap::new();
        stored.insert("on".into(), json!(true));
        stored.insert("correlation_id".into(), json!("92223c02"));

        let incoming: HashMap<String, serde_json::Value> =
            [("on".to_string(), json!(false))].into_iter().collect();
        apply_partial_merge_patch(&mut stored, &incoming.clone().into_iter().collect());
        for key in ["_hc", "origin", "correlation_id"] {
            stored.remove(key);
        }

        let mut names: Vec<&String> = stored.keys().collect();
        names.sort();
        assert_eq!(names, ["on"]);
    }

    /// The event exists so a client can decide whether to refetch. Two events
    /// describing the same schema must therefore look the same — and
    /// `attributes` is a `HashMap`, so an unsorted list would differ between
    /// reads and a client diffing them would refetch every time.
    #[test]
    fn the_payload_is_the_same_for_the_same_schema() {
        use hc_types::schema::{AttributeKind, AttributeSchema, DeviceSchema};

        let build = |order: &[&str]| {
            let mut attributes = std::collections::HashMap::new();
            for name in order {
                attributes.insert(
                    (*name).to_string(),
                    AttributeSchema::read_only(AttributeKind::Bool),
                );
            }
            DeviceSchema {
                attributes,
                ..Default::default()
            }
        };

        let a = schema_change_payload(&build(&["on", "battery", "motion"]));
        let b = schema_change_payload(&build(&["motion", "on", "battery"]));
        assert_eq!(a, b);
        assert_eq!(a.0, ["battery", "motion", "on"]);
    }

    #[test]
    fn notices_absent_or_wrong_shape_yields_empty() {
        // Every plugin on an SDK without notices lands here. "No field" and
        // "nothing to report" must be the same thing, with no warning noise.
        assert!(parse_plugin_notices(None, "p").is_empty());
        assert!(parse_plugin_notices(Some(&json!("not-an-array")), "p").is_empty());
        assert!(parse_plugin_notices(Some(&json!({})), "p").is_empty());
        assert!(parse_plugin_notices(Some(&json!([])), "p").is_empty());
    }

    #[test]
    fn notices_decode_with_and_without_remedy() {
        let got = parse_plugin_notices(
            Some(&json!([
                {"level": "warning", "code": "a", "message": "m1", "remedy": "do x"},
                {"level": "error",   "code": "b", "message": "m2"}
            ])),
            "p",
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].code, "a");
        assert_eq!(got[0].remedy.as_deref(), Some("do x"));
        assert_eq!(got[1].level, hc_types::NoticeLevel::Error);
        assert!(got[1].remedy.is_none());
    }

    #[test]
    fn one_bad_notice_does_not_discard_the_others() {
        // The heartbeat is how core knows the plugin is alive. Failing the
        // batch over a malformed diagnostic would mark a healthy plugin
        // offline — the notice causing the outage it was meant to report.
        let got = parse_plugin_notices(
            Some(&json!([
                {"level": "warning", "code": "good", "message": "m"},
                {"level": "nonsense", "code": "bad", "message": "m"},
                {"code": "missing-level", "message": "m"},
                {"level": "info", "code": "also_good", "message": "m"}
            ])),
            "p",
        );
        let codes: Vec<&str> = got.iter().map(|n| n.code.as_str()).collect();
        assert_eq!(codes, vec!["good", "also_good"]);
    }

    #[test]
    fn protocol_check_compares_like_against_like() {
        // The bug this replaces: the plugin's plugin-sdk-rs version (0.3.x) was
        // compared against hc_types::PROTOCOL_VERSION (0.1.x). Independent
        // version lines, MINOR breaking below 1.0 — so it never passed, and
        // warned on every heartbeat from every plugin, including hc-caseta
        // while it drove nine devices correctly.
        assert_eq!(check_protocol(Some("0.1.5"), "0.1.5"), ProtocolCheck::Match);
        assert_eq!(check_protocol(Some("0.1.2"), "0.1.5"), ProtocolCheck::Match);
        // An SDK version in the old namespace is a genuine mismatch now, not a
        // permanent false alarm.
        assert_eq!(
            check_protocol(Some("0.3.8"), "0.1.5"),
            ProtocolCheck::Mismatch
        );
        assert_eq!(
            check_protocol(Some("0.2.0"), "0.1.5"),
            ProtocolCheck::Mismatch
        );
    }

    #[test]
    fn protocol_check_is_silent_when_the_plugin_did_not_say() {
        // Every plugin on an SDK older than 0.3.9. We cannot tell, and calling
        // that "broken" would recreate the false positive being removed.
        assert_eq!(check_protocol(None, "0.1.5"), ProtocolCheck::Unknown);
    }

    #[test]
    fn protocol_check_tolerates_garbage() {
        // sdk_versions_compatible returns true on unparseable input by design —
        // do not refuse on garbage. Confirm that path lands on Match, not a
        // spurious warning.
        assert_eq!(
            check_protocol(Some("not-a-version"), "0.1.5"),
            ProtocolCheck::Match
        );
        assert_eq!(check_protocol(Some(""), "0.1.5"), ProtocolCheck::Match);
    }

    #[test]
    fn sdk_compat_pre_1_0_minor_is_breaking() {
        assert!(sdk_versions_compatible("0.1.2", "0.1.5")); // patch ok
        assert!(sdk_versions_compatible("0.1.0", "0.1.0")); // identical
        assert!(!sdk_versions_compatible("0.1.2", "0.2.0")); // minor breaks
        assert!(!sdk_versions_compatible("0.1.2", "0.0.9")); // minor breaks
    }

    #[test]
    fn sdk_compat_post_1_0_only_major_matters() {
        assert!(sdk_versions_compatible("1.4.2", "1.7.0")); // minor ok at 1.x
        assert!(!sdk_versions_compatible("1.4.2", "2.0.0")); // major breaks
        assert!(!sdk_versions_compatible("1.4.2", "0.9.0")); // major breaks (one is 0.x)
    }

    #[test]
    fn sdk_compat_unparseable_is_lenient() {
        // Don't refuse on garbage — caller treats this as warn-only,
        // and we'd rather not fire spurious warnings on malformed input.
        assert!(sdk_versions_compatible("garbage", "0.1.2"));
        assert!(sdk_versions_compatible("0.1.2", ""));
        assert!(sdk_versions_compatible("", ""));
    }

    #[test]
    fn partial_keeps_a_null_as_a_null() {
        let mut target = HashMap::new();
        target.insert("motion".to_string(), json!(true));
        target.insert("temperature".to_string(), json!(72.5));
        target.insert("message".to_string(), json!("hello"));

        let mut patch = serde_json::Map::new();
        patch.insert("temperature".to_string(), json!(70.0));
        patch.insert("message".to_string(), serde_json::Value::Null);
        patch.insert("illuminance".to_string(), json!(145.0));

        apply_partial_merge_patch(&mut target, &patch);

        assert_eq!(target.get("motion"), Some(&json!(true)));
        assert_eq!(target.get("temperature"), Some(&json!(70.0)));
        assert_eq!(target.get("illuminance"), Some(&json!(145.0)));
        assert_eq!(target.get("message"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn the_envelope_names_the_keys_a_partial_removes() {
        let payload = json!({ "_hc": { "remove": ["brightness", "cct", 7] }, "on": true });
        assert_eq!(
            removed_keys(payload.as_object().unwrap()),
            vec!["brightness".to_string(), "cct".to_string()]
        );
        assert!(removed_keys(json!({ "on": true }).as_object().unwrap()).is_empty());
        assert!(removed_keys(json!({ "_hc": { "change": {} } }).as_object().unwrap()).is_empty());
    }

    #[test]
    fn generic_external_plugin_change_is_detected() {
        let change = DeviceChange::external("plugin.hue");
        assert!(is_generic_plugin_external_change(&change));
    }

    #[test]
    fn homecore_change_is_not_treated_as_generic_external() {
        let change = DeviceChange {
            kind: DeviceChangeKind::Homecore,
            ..DeviceChange::unknown()
        };
        assert!(!is_generic_plugin_external_change(&change));
    }
}

#[cfg(test)]
mod hardware_tests {
    use super::hardware_field;
    use serde_json::json;

    /// Absent must not read as "clear it". A plugin learns manufacturer at
    /// discovery and firmware only after the first poll, so most registrations
    /// carry some fields and not others — and the missing ones are silence, not
    /// an instruction.
    #[test]
    fn absent_null_and_blank_are_all_silence() {
        let payload = json!({
            "manufacturer": "Acme",
            "model": null,
            "sw_version": "   ",
        });
        assert_eq!(
            hardware_field(&payload, "manufacturer").as_deref(),
            Some("Acme")
        );
        assert!(hardware_field(&payload, "model").is_none());
        assert!(hardware_field(&payload, "sw_version").is_none());
        assert!(hardware_field(&payload, "missing").is_none());
    }

    /// Trimmed, because these are labels an operator reads beside each other
    /// and a stray space makes two identical models look like two models.
    #[test]
    fn values_are_trimmed() {
        let payload = json!({ "model": "  A1  " });
        assert_eq!(hardware_field(&payload, "model").as_deref(), Some("A1"));
    }

    /// A device cannot sit behind itself, and storing it would make anything
    /// walking parents loop forever. The guard lives at the parse, so no
    /// consumer has to remember it.
    #[test]
    fn a_device_cannot_be_its_own_parent() {
        let payload = json!({ "parent_device_id": "dev1" });
        let parsed = hardware_field(&payload, "parent_device_id").filter(|p| p != "dev1");
        assert!(parsed.is_none());
        let other = json!({ "parent_device_id": "bridge1" });
        assert_eq!(
            hardware_field(&other, "parent_device_id")
                .filter(|p| p != "dev1")
                .as_deref(),
            Some("bridge1")
        );
    }

    /// A number is not a version string. Anything non-string is silence rather
    /// than a stringified surprise.
    #[test]
    fn a_non_string_is_silence() {
        let payload = json!({ "sw_version": 2 });
        assert!(hardware_field(&payload, "sw_version").is_none());
    }
}

#[cfg(test)]
mod alert_tests {
    use super::*;
    use hc_types::device::DeviceState;
    use serde_json::json;

    #[test]
    fn a_published_alert_list_is_read_entry_by_entry() {
        let p = br#"[{"topic":"firmware_update","key":"17.0.0","reason":"Firmware 17.0.0 is out"},
                     {"topic":"broken"},
                     {"topic":"restarted","reason":"Restarted","severity":"error"}]"#;
        let alerts = parse_plugin_alerts(p, "plugin.wled");
        // The one with no reason is dropped; the others stand.
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0].key.as_deref(), Some("17.0.0"));
        assert!(parse_plugin_alerts(b"", "p").is_empty());
        assert!(parse_plugin_alerts(b"null", "p").is_empty());
        assert!(parse_plugin_alerts(b"{\"topic\":\"x\"}", "p").is_empty());
    }

    #[test]
    fn a_manifest_s_alert_kinds_are_read_and_a_bad_one_dropped() {
        let raw = json!([
            {"topic":"firmware_update","label":"Firmware update available","severity":"info","default_on":false},
            {"label":"no topic"}
        ]);
        let kinds = parse_alert_kinds(Some(&raw), "plugin.wled");
        assert_eq!(kinds.len(), 1);
        assert!(!kinds[0].default_on);
        assert!(parse_alert_kinds(None, "p").is_empty());
    }

    /// The topic names a device, not its sender: the alerts are credited to
    /// the plugin that registered it, and an unknown device's are dropped.
    #[tokio::test]
    async fn device_alerts_are_credited_to_the_device_s_own_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        store
            .upsert_device(&DeviceState::new("wled.1", "Eaves", "plugin.wled"))
            .await
            .unwrap();
        let bus = EventBus::new(16);
        let pub_bus = EventBus::new(16);
        let mut rx = pub_bus.subscribe();
        let bridge = StateBridge::new(bus, pub_bus, store);
        let body = br#"[{"topic":"restarted","reason":"Restarted"}]"#;
        bridge
            .handle_mqtt("homecore/devices/wled/1/alerts", body)
            .await
            .unwrap();
        match rx.try_recv().unwrap() {
            Event::PluginAlerts {
                plugin_id,
                device_id,
                alerts,
                ..
            } => {
                assert_eq!(plugin_id, "plugin.wled");
                assert_eq!(device_id, "wled.1");
                assert_eq!(alerts.len(), 1);
            }
            e => panic!("unexpected {e:?}"),
        }
        bridge
            .handle_mqtt("homecore/devices/nobody/alerts", body)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        // An empty payload is "none now", not ignored.
        bridge
            .handle_mqtt("homecore/devices/wled/1/alerts", b"")
            .await
            .unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            Event::PluginAlerts { alerts, .. } if alerts.is_empty()
        ));
    }

    /// A rename made while a report was being handled is not put back.
    #[test]
    fn an_edit_made_while_a_report_was_handled_is_kept() {
        let read = DeviceState::new("hue.a", "Lamp", "plugin.hue");
        let as_read = PersonSet::of(&read);
        let mut now = read.clone();
        now.name_override = Some("Reading lamp".into());
        now.area_override = Some("den".into());
        // The report's copy: the old record, with what the report set.
        let mut device = read.clone();
        device.canonical_name = Some("lamp".into());
        device
            .attributes
            .insert("on".into(), serde_json::json!(true));
        as_read.keep_changes_since(&now, &mut device);
        assert_eq!(device.name_override.as_deref(), Some("Reading lamp"));
        assert_eq!(device.area_override.as_deref(), Some("den"));
        assert_eq!(device.canonical_name.as_deref(), Some("lamp"), "its own");
        assert_eq!(device.attributes["on"], serde_json::json!(true));
    }

    /// A plugin that says "offline" as it stops is taken at its word; any other
    /// status it publishes is left to its heartbeat.
    #[tokio::test]
    async fn a_plugin_saying_offline_is_marked_offline() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let pub_bus = EventBus::new(16);
        let mut rx = pub_bus.subscribe();
        let bridge = StateBridge::new(EventBus::new(16), pub_bus, store);
        bridge
            .handle_mqtt("homecore/plugins/plugin.demo/status", b"offline")
            .await
            .unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            Event::PluginOffline { plugin_id, .. } if plugin_id == "plugin.demo"
        ));
        bridge
            .handle_mqtt("homecore/plugins/plugin.demo/status", b"active")
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
    }

    /// A device with an instance: its branch topics reach it, and no other
    /// plugin can register an id in that instance's name.
    #[tokio::test]
    async fn a_device_in_its_instances_branch() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let pub_bus = EventBus::new(64);
        let mut rx = pub_bus.subscribe();
        let bridge = StateBridge::new(EventBus::new(16), pub_bus, store.clone());

        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.hue/register",
                br#"{"device_id":"hue.a","name":"Hall"}"#,
            )
            .await
            .unwrap();
        bridge
            .handle_mqtt("homecore/devices/hue/a/state", br#"{"on":true}"#)
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/devices/hue/a/state/partial",
                br#"{"brightness_pct":40}"#,
            )
            .await
            .unwrap();
        bridge
            .handle_mqtt("homecore/devices/hue/a/availability", b"offline")
            .await
            .unwrap();
        let d = store.get_device("hue.a").await.unwrap().unwrap();
        assert_eq!(d.plugin_id, "plugin.hue");
        assert_eq!(d.attributes.get("on"), Some(&serde_json::json!(true)));
        assert_eq!(
            d.attributes.get("brightness_pct"),
            Some(&serde_json::json!(40))
        );
        assert!(!d.available);

        // Another plugin can't register an id in hue's name, even a new one.
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.copycat/register",
                br#"{"device_id":"hue.b","name":"Mine"}"#,
            )
            .await
            .unwrap();
        assert!(store.get_device("hue.b").await.unwrap().is_none());
        let mut refused = None;
        while let Ok(e) = rx.try_recv() {
            if let Event::PluginRefused { what, owner, .. } = e {
                refused = Some((what, owner));
            }
        }
        assert_eq!(
            refused,
            Some(("registering hue.b".into(), Some("plugin.hue".into())))
        );
    }

    /// Over MQTT: a partial's null stays a null, and its envelope's
    /// `remove` takes a retired name out of the stored state.
    #[tokio::test]
    async fn a_partial_keeps_nulls_and_removes_what_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(64), store.clone());
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.wled/register",
                br#"{"device_id":"wled.a","name":"Strip"}"#,
            )
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/devices/wled/a/state",
                br#"{"on":true,"message":"hi","wifi_rssi":-60}"#,
            )
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/devices/wled/a/state/partial",
                br#"{"message":null,"rssi":-60,"_hc":{"remove":["wifi_rssi"]}}"#,
            )
            .await
            .unwrap();
        let d = store.get_device("wled.a").await.unwrap().unwrap();
        assert_eq!(d.attributes.get("message"), Some(&serde_json::Value::Null));
        assert_eq!(d.attributes.get("rssi"), Some(&serde_json::json!(-60)));
        assert!(!d.attributes.contains_key("wifi_rssi"));
        assert!(!d.attributes.contains_key("_hc"));
        assert_eq!(d.attributes.get("on"), Some(&serde_json::json!(true)));
    }

    /// A device belongs to the plugin that provides it: another plugin
    /// registering its id is refused and says so; a device first seen
    /// through its state (a guessed owner) is still the registering
    /// plugin's to claim.
    #[tokio::test]
    async fn a_plugin_cannot_take_another_plugins_device() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        store
            .upsert_device(&DeviceState::new("hue.1", "Hall", "plugin.hue"))
            .await
            .unwrap();
        let pub_bus = EventBus::new(64);
        let mut rx = pub_bus.subscribe();
        let bridge = StateBridge::new(EventBus::new(16), pub_bus, store.clone());

        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.copycat/register",
                br#"{"device_id":"hue.1","name":"Mine now"}"#,
            )
            .await
            .unwrap();
        let stored = store.get_device("hue.1").await.unwrap().unwrap();
        assert_eq!(stored.plugin_id, "plugin.hue");
        assert_eq!(stored.name, "Hall");
        let mut refused = None;
        while let Ok(e) = rx.try_recv() {
            if let Event::PluginRefused {
                plugin_id,
                what,
                owner,
                ..
            } = e
            {
                refused = Some((plugin_id, what, owner));
            }
        }
        assert_eq!(
            refused,
            Some((
                "plugin.copycat".to_string(),
                "registering hue.1".to_string(),
                Some("plugin.hue".to_string())
            ))
        );

        // Its own plugin registering it again is fine.
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.hue/register",
                br#"{"device_id":"hue.1","name":"Hall light"}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_device("hue.1").await.unwrap().unwrap().name,
            "Hall light"
        );

        // Seen through its state first: a guessed owner, claimed on register.
        bridge
            .handle_mqtt("homecore/devices/wled/9/state", br#"{"on":true}"#)
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.wled/register",
                br#"{"device_id":"wled.9","name":"Strip"}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_device("wled.9").await.unwrap().unwrap().plugin_id,
            "plugin.wled"
        );
    }

    /// The flat shape of before instances is gone: a registration of an id
    /// without an instance is refused and said so, and a report on a flat
    /// topic changes nothing (it is warned of, once).
    #[tokio::test]
    async fn an_id_without_an_instance_is_refused_and_a_flat_topic_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let pub_bus = EventBus::new(64);
        let mut rx = pub_bus.subscribe();
        let bridge = StateBridge::new(EventBus::new(16), pub_bus, store.clone());
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.hue/register",
                br#"{"device_id":"hue_1","name":"Hall"}"#,
            )
            .await
            .unwrap();
        assert!(store.get_device("hue_1").await.unwrap().is_none());
        let mut refused = None;
        while let Ok(e) = rx.try_recv() {
            if let Event::PluginRefused { what, owner, .. } = e {
                refused = Some((what, owner));
            }
        }
        assert_eq!(
            refused,
            Some(("registering hue_1 (not <instance>.<local id>)".into(), None))
        );

        for _ in 0..2 {
            bridge
                .handle_mqtt("homecore/devices/hue_1/state", br#"{"on":true}"#)
                .await
                .unwrap();
        }
        assert!(store.list_devices().await.unwrap().is_empty());
        assert!(bridge
            .not_device_topics
            .lock()
            .unwrap()
            .contains("homecore/devices/hue_1/state"));
    }

    /// A broker on `listener` that CONNACKs one client and returns every
    /// PUBLISH it hears within `window`: (topic, payload, retain).
    async fn broker_hearing(
        listener: tokio::net::TcpListener,
        window: std::time::Duration,
    ) -> Vec<(String, Vec<u8>, bool)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        async fn packet(sock: &mut tokio::net::TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
            let first = sock.read_u8().await?;
            let (mut len, mut shift) = (0usize, 0);
            loop {
                let b = sock.read_u8().await?;
                len |= ((b & 0x7f) as usize) << shift;
                if b & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            let mut body = vec![0; len];
            sock.read_exact(&mut body).await?;
            Ok((first, body))
        }
        let (mut sock, _) = listener.accept().await.unwrap();
        assert_eq!(packet(&mut sock).await.unwrap().0 >> 4, 1, "CONNECT");
        sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        let mut heard = Vec::new();
        let _ = tokio::time::timeout(window, async {
            while let Ok((first, body)) = packet(&mut sock).await {
                match first >> 4 {
                    3 => {
                        let qos = (first >> 1) & 3;
                        let len = u16::from_be_bytes([body[0], body[1]]) as usize;
                        let topic = String::from_utf8(body[2..2 + len].to_vec()).unwrap();
                        let mut at = 2 + len;
                        if qos > 0 {
                            // PUBACK it.
                            let _ = sock.write_all(&[0x40, 0x02, body[at], body[at + 1]]).await;
                            at += 2;
                        }
                        heard.push((topic, body[at..].to_vec(), first & 1 == 1));
                    }
                    // SUBSCRIBE: SUBACK it.
                    8 => {
                        let _ = sock.write_all(&[0x90, 0x03, body[0], body[1], 0]).await;
                    }
                    _ => {}
                }
            }
        })
        .await;
        heard
    }

    /// A retained message on a flat topic, handed over as core subscribes,
    /// is left from before instances: it is cleared, not warned of again at
    /// every start. One heard live is only ignored: it is a plugin that
    /// needs an update, and clearing would not stop it.
    #[tokio::test]
    async fn an_old_retained_flat_message_is_cleared() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (client, _rx) = hc_mqtt_client::MqttClient::new(hc_mqtt_client::MqttClientConfig {
            broker_port: port,
            client_id: "test.bridge".into(),
            ..Default::default()
        });
        let handle = client.publish_handle();
        let broker = tokio::spawn(broker_hearing(listener, std::time::Duration::from_secs(2)));
        let run = tokio::spawn(client.run());
        handle.wait_connected().await.unwrap();

        let (_dir, store, bridge) = identity_bridge().await;
        let bridge = bridge.with_publish(handle);
        bridge
            .handle_message("homecore/devices/mode_night/state", br#"{"on":true}"#, true)
            .await
            .unwrap();
        bridge
            .handle_message("homecore/devices/hue_1/state", br#"{"on":true}"#, false)
            .await
            .unwrap();
        let heard = broker.await.unwrap();
        run.abort();
        assert!(store.list_devices().await.unwrap().is_empty());
        assert_eq!(
            heard,
            [(
                "homecore/devices/mode_night/state".to_string(),
                Vec::new(),
                true
            )]
        );
    }

    /// Core's own devices' state, availability and schema, heard back from
    /// the broker (core publishes them, `core_mqtt`), are not taken in:
    /// nothing written, no change announced. One the broker kept for a core
    /// device that is gone is cleared. A `cmd/result` on core's branch still
    /// settles a command.
    #[tokio::test]
    async fn core_does_not_take_in_its_own_devices_publishes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (client, _rx) = hc_mqtt_client::MqttClient::new(hc_mqtt_client::MqttClientConfig {
            broker_port: port,
            client_id: "test.bridge".into(),
            ..Default::default()
        });
        let handle = client.publish_handle();
        let broker = tokio::spawn(broker_hearing(listener, std::time::Duration::from_secs(2)));
        let run = tokio::spawn(client.run());
        handle.wait_connected().await.unwrap();

        let (_dir, store, bridge) = identity_bridge().await;
        let mut heat = DeviceState::new("core.switch_heat", "Heat", "core.glue");
        heat.attributes
            .insert("on".into(), serde_json::json!(false));
        store.upsert_device(&heat).await.unwrap();
        let alerts = Arc::new(std::sync::RwLock::new(
            crate::alerts::PluginAlerts::default(),
        ));
        let commands = crate::command_confirm::CommandConfirm::new(
            alerts,
            Arc::new(tokio::sync::Notify::new()),
        );
        commands.set_core_answers();
        let bridge = bridge.with_publish(handle).with_commands(commands.clone());
        let mut changes = bridge.pub_bus.subscribe();

        for (topic, payload) in [
            (
                "homecore/devices/core/switch_heat/state",
                &br#"{"on":true}"#[..],
            ),
            (
                "homecore/devices/core/switch_heat/state/partial",
                br#"{"on":true}"#,
            ),
            ("homecore/devices/core/switch_heat/availability", b"offline"),
            (
                "homecore/devices/core/switch_heat/schema",
                br#"{"attributes":{}}"#,
            ),
        ] {
            bridge.handle_message(topic, payload, true).await.unwrap();
            bridge.handle_message(topic, payload, false).await.unwrap();
        }
        let now = store.get_device("core.switch_heat").await.unwrap().unwrap();
        assert_eq!(
            now.attributes["on"],
            serde_json::json!(false),
            "not written"
        );
        assert_eq!(now.available, heat.available, "availability untouched");
        assert!(store
            .get_device_schema("core.switch_heat")
            .await
            .unwrap()
            .is_none());
        assert!(changes.try_recv().is_err(), "nothing announced");

        // Kept by the broker for a device that is gone: cleared.
        bridge
            .handle_message(
                "homecore/devices/core/switch_gone/state",
                br#"{"on":true}"#,
                true,
            )
            .await
            .unwrap();
        assert!(store
            .get_device("core.switch_gone")
            .await
            .unwrap()
            .is_none());

        // An answer on core's branch settles the command it answers.
        let rx = commands
            .track(
                crate::command_confirm::Sent {
                    device_id: "core.switch_heat".into(),
                    device_name: None,
                    plugin_id: "core.glue".into(),
                    command: serde_json::json!({"action": "on"}),
                    source: "rule".into(),
                    source_id: None,
                    correlation_id: None,
                    command_id: None,
                },
                Some(&now.attributes),
            )
            .expect("held");
        bridge
            .handle_message(
                "homecore/devices/core/switch_heat/cmd/result",
                br#"{"ok":true}"#,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            rx.await.unwrap(),
            crate::command_confirm::Resolution::Confirmed
        );

        let heard = broker.await.unwrap();
        run.abort();
        assert_eq!(
            heard,
            [(
                "homecore/devices/core/switch_gone/state".to_string(),
                Vec::new(),
                true
            )]
        );
    }

    /// The security choice is a person's, like a name override: a plugin
    /// registering the device again, reporting state, or going offline and
    /// back never touches it.
    #[tokio::test]
    async fn re_registration_and_reports_keep_the_security_choice() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let mut door = DeviceState::new("zwave.7", "Pantry Door", "plugin.zwave");
        door.device_type = Some("contact_sensor".into());
        door.security = Some(false);
        store.upsert_device(&door).await.unwrap();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(16), store.clone());

        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.zwave/register",
                br#"{"device_id":"zwave.7","name":"Pantry","device_type":"contact_sensor","security":true}"#,
            )
            .await
            .unwrap();
        bridge
            .handle_mqtt("homecore/devices/zwave/7/state", br#"{"open":true}"#)
            .await
            .unwrap();
        bridge
            .handle_mqtt("homecore/devices/zwave/7/availability", b"offline")
            .await
            .unwrap();

        let stored = store.get_device("zwave.7").await.unwrap().unwrap();
        assert_eq!(stored.name, "Pantry", "the registration did land");
        assert_eq!(stored.security, Some(false));
    }

    /// A report that changes nothing is noted, not written: reads see when
    /// the device was last heard at once, and the disk at the next flush.
    #[tokio::test]
    async fn a_repeated_report_is_noted_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(16), store.clone());
        let report = |b: &'static [u8]| {
            let bridge = &bridge;
            async move {
                bridge
                    .handle_mqtt("homecore/devices/hue/scene_1/state", b)
                    .await
                    .unwrap()
            }
        };

        report(br#"{"active":false}"#).await;
        assert_eq!(
            store.flush_seen().await.unwrap(),
            0,
            "a new device is written"
        );
        let first = store
            .get_device("hue.scene_1")
            .await
            .unwrap()
            .unwrap()
            .last_seen;

        report(br#"{"active":false}"#).await;
        let heard = store
            .get_device("hue.scene_1")
            .await
            .unwrap()
            .unwrap()
            .last_seen;
        assert!(heard > first, "reads see it at once");
        assert_eq!(
            store.flush_seen().await.unwrap(),
            1,
            "it waited for the flush"
        );

        report(br#"{"active":true}"#).await;
        assert_eq!(
            store.flush_seen().await.unwrap(),
            0,
            "a change is written at once"
        );
        let stored = store.get_device("hue.scene_1").await.unwrap().unwrap();
        assert_eq!(stored.attributes["active"], serde_json::json!(true));
    }

    /// A report read the device, someone removed it, and the report wrote it
    /// back: the device was added again the moment it had been removed.
    #[tokio::test]
    async fn a_report_for_a_device_removed_meanwhile_does_not_bring_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let pub_bus = EventBus::new(16);
        let announce = pub_bus.clone();
        store.on_change(move |e| {
            let _ = announce.publish(e);
        });
        let bridge = StateBridge::new(EventBus::new(16), pub_bus.clone(), store.clone());
        let topic = "homecore/devices/yolink/door_1/state";
        bridge
            .handle_mqtt(topic, br#"{"open":false}"#)
            .await
            .unwrap();

        // As the report had it when it began, then the removal, then its write.
        let mut read = store.get_device("yolink.door_1").await.unwrap().unwrap();
        assert!(store.delete_device("yolink.door_1").await.unwrap());
        let mut rx = pub_bus.subscribe();
        read.attributes
            .insert("open".into(), serde_json::json!(true));
        assert!(!bridge.write_back(&read, true).await.unwrap());
        read.available = false;
        assert!(!bridge.write_back(&read, true).await.unwrap());
        assert!(store.get_device("yolink.door_1").await.unwrap().is_none());
        assert!(
            !matches!(rx.try_recv(), Ok(Event::DeviceAdded { .. })),
            "nothing is announced as added"
        );
        // A device still there is written as before.
        bridge
            .handle_mqtt("homecore/devices/yolink/door_2/state", br#"{"open":false}"#)
            .await
            .unwrap();
        let mut two = store.get_device("yolink.door_2").await.unwrap().unwrap();
        two.attributes
            .insert("open".into(), serde_json::json!(true));
        assert!(bridge.write_back(&two, true).await.unwrap());
        let now = store.get_device("yolink.door_2").await.unwrap().unwrap();
        assert_eq!(now.attributes["open"], serde_json::json!(true));
    }

    /// A plugin repeating "online" for a device already online is noted, not
    /// written; going offline is written at once.
    #[tokio::test]
    async fn a_repeated_availability_is_noted_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(16), store.clone());
        let topic = "homecore/devices/yolink/door_1/availability";
        bridge.handle_mqtt(topic, b"online").await.unwrap();
        assert_eq!(
            store.flush_seen().await.unwrap(),
            0,
            "a new device is written"
        );
        // Filed under its instance until it registers, as a first report
        // is: not under the id cut at its first `_` (`yolink.door`).
        assert_eq!(
            store
                .get_device("yolink.door_1")
                .await
                .unwrap()
                .unwrap()
                .plugin_id,
            "yolink"
        );

        bridge.handle_mqtt(topic, b"online").await.unwrap();
        assert_eq!(store.flush_seen().await.unwrap(), 1, "the repeat waited");

        bridge.handle_mqtt(topic, b"offline").await.unwrap();
        assert_eq!(
            store.flush_seen().await.unwrap(),
            0,
            "a change is written at once"
        );
        assert!(
            !store
                .get_device("yolink.door_1")
                .await
                .unwrap()
                .unwrap()
                .available
        );
    }

    /// A device registered unavailable that then reports is announced as
    /// available, once: its plugin's "online" after that changes nothing.
    #[tokio::test]
    async fn a_first_report_announces_the_device_available() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let mut floor = DeviceState::new("nuheat.1", "Living Room", "plugin.nuheat");
        floor.available = false;
        store.upsert_device(&floor).await.unwrap();
        let bus = EventBus::new(16);
        let pub_bus = EventBus::new(16);
        let mut rx = pub_bus.subscribe();
        let bridge = StateBridge::new(bus, pub_bus, store);
        bridge
            .handle_mqtt(
                "homecore/devices/nuheat/1/state",
                br#"{"temperature":21.9}"#,
            )
            .await
            .unwrap();
        let mut came_up = 0;
        while let Ok(e) = rx.try_recv() {
            if let Event::DeviceAvailabilityChanged { available, .. } = e {
                assert!(available);
                came_up += 1;
            }
        }
        assert_eq!(came_up, 1);
        bridge
            .handle_mqtt("homecore/devices/nuheat/1/availability", b"online")
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/devices/nuheat/1/state",
                br#"{"temperature":22.0}"#,
            )
            .await
            .unwrap();
        while let Ok(e) = rx.try_recv() {
            assert!(!matches!(e, Event::DeviceAvailabilityChanged { .. }));
        }
    }

    async fn identity_bridge() -> (tempfile::TempDir, StateStore, StateBridge) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(64), store.clone());
        (dir, store, bridge)
    }

    /// What the broker kept is what the device last said, not a sign of life.
    #[tokio::test]
    async fn a_kept_state_does_not_bring_a_device_online() {
        let (_dir, store, bridge) = identity_bridge().await;
        let state = "homecore/devices/hue/x/state";
        bridge.handle_mqtt(state, br#"{"on":true}"#).await.unwrap();
        bridge
            .handle_mqtt("homecore/devices/hue/x/availability", b"offline")
            .await
            .unwrap();
        let before = store.get_device("hue.x").await.unwrap().unwrap();
        assert!(!before.available);

        // Core subscribes again and is handed the kept state.
        bridge
            .handle_message(state, br#"{"on":false}"#, true)
            .await
            .unwrap();
        let kept = store.get_device("hue.x").await.unwrap().unwrap();
        assert_eq!(
            kept.attributes["on"],
            serde_json::json!(false),
            "still read"
        );
        assert!(!kept.available, "a kept state brought the device online");
        assert_eq!(
            kept.last_seen, before.last_seen,
            "nor was it heard just now"
        );

        // A live report does.
        bridge.handle_mqtt(state, br#"{"on":true}"#).await.unwrap();
        assert!(store.get_device("hue.x").await.unwrap().unwrap().available);
    }

    /// Unregistering follows the rule registering does: an id with an
    /// instance is that instance's plugin's, whether or not core has the
    /// device yet, and whoever core guessed owns it.
    #[tokio::test]
    async fn unregistering_follows_the_instance_rule() {
        let (_dir, store, bridge) = identity_bridge().await;
        // hue's schema arrives before its registration.
        bridge
            .handle_mqtt(
                "homecore/devices/hue/x/schema",
                br#"{"attributes":{"on":{"kind":"bool"}}}"#,
            )
            .await
            .unwrap();
        assert!(store.get_device("hue.x").await.unwrap().is_none());
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.wled/unregister",
                br#"{"device_id":"hue.x"}"#,
            )
            .await
            .unwrap();
        assert!(
            store.get_device_schema("hue.x").await.unwrap().is_some(),
            "wled removed hue's schema"
        );

        // hue's device known only from its state (a guessed owner) is hue's
        // to remove, and not wled's.
        bridge
            .handle_mqtt("homecore/devices/hue/y/state", br#"{"on":true}"#)
            .await
            .unwrap();
        assert_ne!(
            store.get_device("hue.y").await.unwrap().unwrap().plugin_id,
            "plugin.hue"
        );
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.wled/unregister",
                br#"{"device_id":"hue.y"}"#,
            )
            .await
            .unwrap();
        assert!(store.get_device("hue.y").await.unwrap().is_some());
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.hue/unregister",
                br#"{"device_id":"hue.y"}"#,
            )
            .await
            .unwrap();
        assert!(store.get_device("hue.y").await.unwrap().is_none());

        // Another instance's device is never its to remove.
        store
            .upsert_device(&DeviceState::new("wled.1", "Strip", "plugin.wled"))
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.hue/unregister",
                br#"{"device_id":"wled.1"}"#,
            )
            .await
            .unwrap();
        assert!(store.get_device("wled.1").await.unwrap().is_some());
    }

    /// An id with an instance is that instance's plugin's, also when old
    /// data says another plugin registered it (before instances): that
    /// plugin can't register it any more, and its own plugin can.
    #[tokio::test]
    async fn the_instance_rule_wins_over_a_legacy_owner() {
        let (_dir, store, bridge) = identity_bridge().await;
        store
            .upsert_device(&DeviceState::new("hue.x", "Old", "plugin.wled"))
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.wled/register",
                br#"{"device_id":"hue.x","name":"Wled's"}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_device("hue.x").await.unwrap().unwrap().name,
            "Old"
        );
        bridge
            .handle_mqtt(
                "homecore/plugins/plugin.hue/register",
                br#"{"device_id":"hue.x","name":"Hall"}"#,
            )
            .await
            .unwrap();
        let d = store.get_device("hue.x").await.unwrap().unwrap();
        assert_eq!(
            (d.plugin_id.as_str(), d.name.as_str()),
            ("plugin.hue", "Hall")
        );
    }
}

/// Devices an ecosystem profile maps, through the bridge to the store.
#[cfg(test)]
mod profile_device_tests {
    use super::*;
    use hc_types::device::DeviceState;

    const SHELLY_PROFILE: &str = r#"
        [ecosystem]
        name   = "shelly"

        [[ecosystem.state_topics]]
        pattern   = "shellies/{device}/relay/{relay}"
        device_id = "{device}_relay{relay}"
        attribute = "on"
        coerce    = { on = "onoff_to_bool" }

        [[ecosystem.availability_topics]]
        pattern = "shellies/{device}/online"
        payload = "raw_bool"
    "#;

    /// A Shelly's `online` is for its relays, whose ids are not the Shelly's
    /// own: it used to go to `shelly.sh1`, a device made of nothing, and the
    /// relays never went offline.
    #[tokio::test]
    async fn an_ecosystems_online_topic_is_for_the_devices_it_speaks_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let profile = hc_topic_map::loader::load_profile_str(SHELLY_PROFILE).unwrap();
        let router = EcosystemRouter::new(vec![profile], None).unwrap();
        let bridge = StateBridge::new(EventBus::new(64), EventBus::new(64), store.clone())
            .with_router(Arc::new(router));

        for (topic, payload) in [
            ("shellies/sh1/relay/0", "on"),
            ("shellies/sh1/relay/1", "off"),
            ("shellies/sh1_2/relay/0", "on"),
        ] {
            bridge.handle_mqtt(topic, payload.as_bytes()).await.unwrap();
        }
        bridge
            .handle_mqtt("shellies/sh1/online", b"false")
            .await
            .unwrap();

        for (id, up) in [
            ("shelly.sh1_relay0", false),
            ("shelly.sh1_relay1", false),
            ("shelly.sh1_2_relay0", true),
        ] {
            let d = store.get_device(id).await.unwrap().unwrap();
            assert_eq!(d.available, up, "{id}");
        }
        assert!(store.get_device("shelly.sh1").await.unwrap().is_none());
    }

    const PLUG_PROFILE: &str = r#"
        [ecosystem]
        name   = "tasmota"

        [[ecosystem.state_topics]]
        pattern       = "stat/{device}/POWER"
        attribute     = "on"
        coerce        = { on = "onoff_to_bool" }
        device_type   = "switch"
        name          = "Plug {device}"

        [[ecosystem.state_topics]]
        pattern   = "tele/{device}/SENSOR"
        partial   = true

        [ecosystem.devices.hall]
        name = "Hall lamp"

        [[ecosystem.cmd_topics]]
        source    = "homecore/devices/tasmota/{device}/cmd"
        target    = "cmnd/{device}/POWER"
        attribute = "on"
    "#;

    const SWITCH_TYPE: &str = r#"
        [types.switch]
        description = "Binary on/off switch"
          [types.switch.attributes.on]
          type   = "boolean"
          access = "rw"
    "#;

    async fn profile_bridge() -> (StateBridge, StateStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let profile = hc_topic_map::loader::load_profile_str(PLUG_PROFILE).unwrap();
        let router = EcosystemRouter::new(vec![profile], None).unwrap();
        let types = DeviceTypeRegistry::from_str(SWITCH_TYPE).unwrap();
        let bridge = StateBridge::new(EventBus::new(64), EventBus::new(64), store.clone())
            .with_router(Arc::new(router))
            .with_device_types(Arc::new(types));
        (bridge, store, dir)
    }

    /// A profile that says what its devices are gets them their type, their
    /// schema from the catalog, and a name; one that says nothing leaves the
    /// device as it always was.
    #[tokio::test]
    async fn a_profile_device_gets_its_type_schema_and_name() {
        let (bridge, store, _dir) = profile_bridge().await;
        bridge
            .handle_mqtt("stat/kitchen/POWER", b"ON")
            .await
            .unwrap();

        let plug = store.get_device("tasmota.kitchen").await.unwrap().unwrap();
        assert_eq!(plug.device_type.as_deref(), Some("switch"));
        assert_eq!(plug.name, "Plug kitchen");
        assert_eq!(plug.plugin_id, "tasmota");
        assert_eq!(plug.attributes["on"], serde_json::json!(true));
        let schema = store
            .get_device_schema("tasmota.kitchen")
            .await
            .unwrap()
            .unwrap();
        assert!(schema.attributes.contains_key("on"));

        // The device's own entry wins over the topic's name.
        bridge.handle_mqtt("stat/hall/POWER", b"OFF").await.unwrap();
        let hall = store.get_device("tasmota.hall").await.unwrap().unwrap();
        assert_eq!(hall.name, "Hall lamp");
        assert_eq!(hall.device_type.as_deref(), Some("switch"));

        // A topic that describes nothing creates the device as before.
        bridge
            .handle_mqtt("tele/garage/SENSOR", br#"{"Temperature":4.5}"#)
            .await
            .unwrap();
        let garage = store.get_device("tasmota.garage").await.unwrap().unwrap();
        assert_eq!(garage.device_type, None);
        assert_eq!(garage.name, "tasmota.garage");
    }

    /// A device made before its profile said what it was is given the type
    /// on its next reading, and a name someone chose in the app survives.
    #[tokio::test]
    async fn an_untyped_profile_device_is_typed_and_a_rename_kept() {
        let (bridge, store, _dir) = profile_bridge().await;
        let mut old = DeviceState::new("tasmota.kitchen", "tasmota.kitchen", "tasmota");
        old.name_override = Some("Kettle".into());
        store.upsert_device(&old).await.unwrap();

        bridge
            .handle_mqtt("stat/kitchen/POWER", b"ON")
            .await
            .unwrap();
        let plug = store.get_device("tasmota.kitchen").await.unwrap().unwrap();
        assert_eq!(plug.device_type.as_deref(), Some("switch"));
        assert_eq!(plug.name_override.as_deref(), Some("Kettle"));
        assert!(store
            .get_device_schema("tasmota.kitchen")
            .await
            .unwrap()
            .is_some());
    }

    /// A profile device someone removed stays removed, described or not.
    #[tokio::test]
    async fn a_removed_profile_device_stays_removed() {
        let (bridge, store, _dir) = profile_bridge().await;
        store
            .forget_device(hc_state::device_store::ForgottenDevice {
                device_id: "tasmota.kitchen".into(),
                plugin_id: "tasmota".into(),
                name: "Plug kitchen".into(),
                removed_at: Utc::now(),
                uninstalled: false,
            })
            .await
            .unwrap();
        bridge
            .handle_mqtt("stat/kitchen/POWER", b"ON")
            .await
            .unwrap();
        assert!(store.get_device("tasmota.kitchen").await.unwrap().is_none());
    }

    /// Turning an ecosystem on takes in what the broker already carried for
    /// it: its devices appear at once, not on each one's next report.
    #[tokio::test]
    async fn turning_an_ecosystem_on_takes_in_what_was_already_heard() {
        let dir = tempfile::tempdir().unwrap();
        let set = crate::profiles::ProfileSet::load(dir.path());
        let db = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &db.path().join("s.redb").to_string_lossy(),
            &db.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(64), EventBus::new(64), store.clone())
            .with_profiles(Arc::clone(&set));

        bridge
            .handle_mqtt("shellies/shelly1-98CDAC/relay/0", b"on")
            .await
            .unwrap();
        assert!(store
            .get_device("shelly-gen1.shelly1-98cdac_relay0")
            .await
            .unwrap()
            .is_none());

        set.turn_on("shelly-gen1.toml").unwrap();
        bridge.profiles_changed().await;
        let relay = store
            .get_device("shelly-gen1.shelly1-98cdac_relay0")
            .await
            .unwrap()
            .expect("taken in from what was heard");
        assert_eq!(relay.device_type.as_deref(), Some("switch"));
        assert_eq!(relay.attributes["on"], serde_json::json!(true));
        assert!(set
            .heard_since(Utc::now() - chrono::Duration::minutes(5))
            .is_empty());
    }

    /// A cleared retained topic is no reading and no sign of life: it makes
    /// no device.
    #[tokio::test]
    async fn an_empty_message_on_a_profile_topic_makes_no_device() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plugs.toml"),
            "[ecosystem]\nname = \"plugs\"\n\n\
             [[ecosystem.state_topics]]\npattern = \"plugs/{device}/power\"\nattribute = \"on\"\n",
        )
        .unwrap();
        let set = crate::profiles::ProfileSet::load(dir.path());
        let db = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &db.path().join("s.redb").to_string_lossy(),
            &db.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(64), EventBus::new(64), store.clone())
            .with_profiles(Arc::clone(&set));
        bridge.handle_mqtt("plugs/gone/power", b"").await.unwrap();
        assert!(store.get_device("plugs.gone").await.unwrap().is_none());
        bridge.handle_mqtt("plugs/here/power", b"on").await.unwrap();
        assert!(store.get_device("plugs.here").await.unwrap().is_some());
    }

    /// Saying what a device is from the app applies at once, to a device that
    /// already exists, without waiting for it to report again; and a topic
    /// no profile takes in is kept for the app to show.
    #[tokio::test]
    async fn a_change_from_the_app_applies_without_the_device_reporting() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plugs.toml"),
            "[ecosystem]\nname = \"plugs\"\n\n\
             [[ecosystem.state_topics]]\npattern = \"plugs/{device}/power\"\nattribute = \"on\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("device-types.toml"), SWITCH_TYPE).unwrap();
        let set = crate::profiles::ProfileSet::load(dir.path());

        let db = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &db.path().join("s.redb").to_string_lossy(),
            &db.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(64), EventBus::new(64), store.clone())
            .with_profiles(Arc::clone(&set));

        bridge
            .handle_mqtt("plugs/kettle/power", b"true")
            .await
            .unwrap();
        let kettle = store.get_device("plugs.kettle").await.unwrap().unwrap();
        assert_eq!(kettle.device_type, None);
        assert_eq!(set.profile_of("plugs.kettle").as_deref(), Some("plugs"));

        set.set_devices(
            "plugs",
            &[crate::profiles::DeviceEntryChange {
                device_id: "plugs.kettle".into(),
                device_type: Some("switch".into()),
                name: Some("Kettle".into()),
            }],
        )
        .unwrap();
        bridge.profiles_changed().await;
        let kettle = store.get_device("plugs.kettle").await.unwrap().unwrap();
        assert_eq!(kettle.device_type.as_deref(), Some("switch"));
        assert_eq!(kettle.name, "Kettle");
        assert!(store
            .get_device_schema("plugs.kettle")
            .await
            .unwrap()
            .is_some());

        // Saying it is nothing takes the type and its schema off again.
        set.set_devices(
            "plugs",
            &[crate::profiles::DeviceEntryChange {
                device_id: "plugs.kettle".into(),
                device_type: None,
                name: Some("Kettle".into()),
            }],
        )
        .unwrap();
        bridge.profiles_changed().await;
        let kettle = store.get_device("plugs.kettle").await.unwrap().unwrap();
        assert_eq!(kettle.device_type, None);
        assert!(store
            .get_device_schema("plugs.kettle")
            .await
            .unwrap()
            .is_none());

        bridge
            .handle_mqtt("esphome/garage/state", b"closed")
            .await
            .unwrap();
        let heard = set.heard_since(Utc::now() - chrono::Duration::minutes(5));
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0].topic, "esphome/garage/state");
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use hc_types::device::DeviceState;

    /// A plugin that still sends °F has its readings stored in °C, and the
    /// conversion is recorded; one that sends °C is left alone.
    #[tokio::test]
    async fn fahrenheit_is_stored_as_celsius_and_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        store
            .upsert_device(&DeviceState::new("old.1", "Porch", "plugin.old"))
            .await
            .unwrap();
        let conversions = Conversions::default();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(16), store.clone())
            .with_conversions(conversions.clone());
        bridge
            .handle_mqtt(
                "homecore/devices/old/1/schema",
                br#"{"attributes": {"temperature": {"kind": "float", "unit": "F"}}}"#,
            )
            .await
            .unwrap();
        bridge
            .handle_mqtt("homecore/devices/old/1/state", br#"{"temperature": 68}"#)
            .await
            .unwrap();
        bridge
            .handle_mqtt(
                "homecore/devices/old/1/state/partial",
                br#"{"temperature": 77}"#,
            )
            .await
            .unwrap();
        let stored = store.get_device("old.1").await.unwrap().unwrap();
        assert_eq!(stored.attributes["temperature"], serde_json::json!(25.0));
        let c = conversions.list();
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].from, c[0].count), ("°F", 2));

        // A °C plugin, with no schema at all.
        bridge
            .handle_mqtt("homecore/devices/new/1/state", br#"{"temperature": 21.5}"#)
            .await
            .unwrap();
        let stored = store.get_device("new.1").await.unwrap().unwrap();
        assert_eq!(stored.attributes["temperature"], serde_json::json!(21.5));
        assert_eq!(conversions.list().len(), 1);
    }
}

#[cfg(test)]
mod management_response_tests {
    use super::*;

    /// A `get_config` reply is a plugin's whole config, secrets included.
    /// It goes to the management RPC's private channel and nowhere on the
    /// public bus, which feeds `/events`, the event WebSocket and rules.
    #[tokio::test]
    async fn a_management_reply_never_reaches_the_public_bus() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let pub_bus = EventBus::new(16);
        let mut public = pub_bus.subscribe();
        let responses = ManagementResponses::new(16);
        let mut private = responses.subscribe();
        let bridge = StateBridge::new(EventBus::new(16), pub_bus, store)
            .with_management_responses(responses);

        let reply = br#"{"request_id":"r1","status":"ok","data":"password = \"not-for-events\""}"#;
        bridge
            .handle_mqtt("homecore/plugins/plugin.demo/manage/response", reply)
            .await
            .unwrap();

        let got = private.try_recv().expect("reply on the private channel");
        assert_eq!(got["request_id"], "r1");
        assert!(
            matches!(
                public.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "nothing may reach the public bus"
        );

        // With no private channel attached the reply is dropped, still not
        // put on the public bus.
        let pub_bus = EventBus::new(16);
        let mut public = pub_bus.subscribe();
        let store = StateStore::open(
            &dir.path().join("s2.redb").to_string_lossy(),
            &dir.path().join("h2.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(16), pub_bus, store);
        bridge
            .handle_mqtt("homecore/plugins/plugin.demo/manage/response", reply)
            .await
            .unwrap();
        assert!(matches!(
            public.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    /// A stopping copy's last heartbeat says so; a heartbeat without the
    /// field, or with anything but `true` in it, is an ordinary one.
    #[tokio::test]
    async fn a_heartbeat_says_whether_its_copy_is_stopping() {
        let dir = tempfile::tempdir().unwrap();
        let pub_bus = EventBus::new(16);
        let mut public = pub_bus.subscribe();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(16), pub_bus, store);
        for (payload, expected) in [
            (r#"{"instance_id":"a1","stopping":true}"#, true),
            (r#"{"instance_id":"a1"}"#, false),
            (r#"{"instance_id":"a1","stopping":false}"#, false),
            (r#"{"instance_id":"a1","stopping":"yes"}"#, false),
        ] {
            bridge
                .handle_mqtt("homecore/plugins/plugin.demo/heartbeat", payload.as_bytes())
                .await
                .unwrap();
            match public.try_recv() {
                Ok(Event::PluginHeartbeat {
                    stopping, instance, ..
                }) => {
                    assert_eq!(stopping, expected, "{payload}");
                    assert_eq!(instance.instance_id.as_deref(), Some("a1"));
                }
                other => panic!("no heartbeat event for {payload}: {other:?}"),
            }
        }
    }

    /// One of two copies of a plugin stops: it says so in a heartbeat, then
    /// marks its devices offline, then the plugin. The other copy still has
    /// the devices, so they stay online. A plugin's only copy stopping, and
    /// a goodbye with no stopping heartbeat, take the devices offline as
    /// they always did.
    #[tokio::test]
    async fn a_leaving_copys_device_offlines_are_ignored_while_another_copy_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(64), store.clone());
        let say = |topic: &'static str, payload: &'static str| {
            let bridge = &bridge;
            async move { bridge.handle_mqtt(topic, payload.as_bytes()).await.unwrap() }
        };
        let available = |id: &'static str| {
            let store = store.clone();
            async move { store.get_device(id).await.unwrap().unwrap().available }
        };
        say(
            "homecore/plugins/plugin.hue/register",
            r#"{"device_id":"hue.a","plugin_id":"plugin.hue","name":"Lamp","device_type":"light"}"#,
        )
        .await;
        const HB: &str = "homecore/plugins/plugin.hue/heartbeat";
        const AVAIL: &str = "homecore/devices/hue/a/availability";
        const STATUS: &str = "homecore/plugins/plugin.hue/status";
        say(AVAIL, "online").await;
        assert!(available("hue.a").await);

        // Two copies beating; one leaves.
        say(HB, r#"{"instance_id":"aaaa"}"#).await;
        say(HB, r#"{"instance_id":"bbbb"}"#).await;
        say(HB, r#"{"instance_id":"aaaa","stopping":true}"#).await;
        say(AVAIL, "offline").await;
        assert!(available("hue.a").await, "the other copy still has it");
        say(STATUS, "offline").await;
        // After the goodbye, an offline is the running copy's own word.
        say(AVAIL, "offline").await;
        assert!(!available("hue.a").await);
        say(AVAIL, "online").await;

        // The copy left is the only one: its devices go offline with it.
        say(HB, r#"{"instance_id":"bbbb","stopping":true}"#).await;
        say(AVAIL, "offline").await;
        assert!(!available("hue.a").await, "a lone copy takes its devices");
        say(STATUS, "offline").await;
        say(AVAIL, "online").await;

        // No stopping heartbeat (an older SDK): as it always was, also
        // with two copies running.
        say(HB, r#"{"instance_id":"cccc"}"#).await;
        say(HB, r#"{"instance_id":"dddd"}"#).await;
        say(AVAIL, "offline").await;
        assert!(!available("hue.a").await);
        say(AVAIL, "online").await;

        // Another plugin's copy leaving says nothing about this device.
        say(
            "homecore/plugins/plugin.wled/heartbeat",
            r#"{"instance_id":"w1"}"#,
        )
        .await;
        say(
            "homecore/plugins/plugin.wled/heartbeat",
            r#"{"instance_id":"w2"}"#,
        )
        .await;
        say(
            "homecore/plugins/plugin.wled/heartbeat",
            r#"{"instance_id":"w1","stopping":true}"#,
        )
        .await;
        say(AVAIL, "offline").await;
        assert!(!available("hue.a").await);
    }

    #[test]
    fn plugin_control_topics() {
        for t in [
            "homecore/plugins/plugin.hue/heartbeat",
            "homecore/plugins/plugin.hue/logs",
            "homecore/plugins/plugin.hue/capabilities",
            "homecore/plugins/plugin.hue/status",
            "homecore/plugins/plugin.hue/alerts",
            "homecore/plugins/plugin.hue/manage/response",
        ] {
            assert!(is_plugin_control(t), "{t}");
        }
        for t in [
            // Device reports and registrations keep their order on the main loop.
            "homecore/plugins/plugin.hue/register",
            "homecore/plugins/plugin.hue/unregister",
            "homecore/devices/hue/a/state",
            "homecore/devices/hue/a/cmd/result",
            "homecore/events/plugin_command_result",
            // Core's own requests to the plugin.
            "homecore/plugins/plugin.hue/manage/cmd",
            "homecore/plugins/plugin.hue/status/extra",
            "homecore/plugins/plugin.hue",
        ] {
            assert!(!is_plugin_control(t), "{t}");
        }
    }

    /// A plugin's reply reaches core while the bridge is still working
    /// through a long run of registrations. On one loop it waited behind
    /// them all, and during the 0.3.0 upgrade the Assistant's REST key was
    /// given up on before its reply was read.
    #[tokio::test]
    async fn a_plugin_reply_does_not_wait_for_registrations() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let bus = EventBus::new(4096);
        let responses = ManagementResponses::new(16);
        let mut private = responses.subscribe();
        let bridge = StateBridge::new(bus.clone(), EventBus::new(4096), store.clone())
            .with_management_responses(responses);
        let running = tokio::spawn(bridge.run());
        tokio::task::yield_now().await;

        let mqtt = |topic: &str, payload: Vec<u8>| Event::MqttMessage {
            timestamp: Utc::now(),
            topic: topic.to_string(),
            payload,
            retain: false,
        };
        const DEVICES: usize = 1000;
        for i in 0..DEVICES {
            let reg = format!(r#"{{"device_id":"hue.d{i}","name":"Lamp {i}"}}"#);
            let _ = bus.publish(mqtt(
                "homecore/plugins/plugin.hue/register",
                reg.into_bytes(),
            ));
        }
        let _ = bus.publish(mqtt(
            "homecore/plugins/plugin.hue/manage/response",
            br#"{"request_id":"r1","status":"ok"}"#.to_vec(),
        ));

        let got = tokio::time::timeout(std::time::Duration::from_secs(10), private.recv())
            .await
            .expect("the reply arrives")
            .unwrap();
        assert_eq!(got["request_id"], "r1");
        let registered = store.list_devices().await.unwrap().len();
        assert!(
            registered < DEVICES,
            "the reply waited for all {registered} registrations"
        );
        running.abort();
    }

    /// A device that is off, so `{"on": true}` changes it.
    fn off() -> HashMap<String, serde_json::Value> {
        HashMap::from([("on".to_string(), serde_json::json!(false))])
    }

    fn hue_command(device: &str) -> crate::command_confirm::Sent {
        crate::command_confirm::Sent {
            device_id: device.into(),
            device_name: None,
            plugin_id: "plugin.hue".into(),
            command: serde_json::json!({"on": true}),
            source: "api".into(),
            source_id: None,
            correlation_id: None,
            command_id: None,
        }
    }

    /// A state report, `cmd/result` and the older `plugin_command_result`
    /// event each settle the commands held for their device.
    #[tokio::test]
    async fn reports_and_results_settle_commands() {
        use crate::command_confirm::Resolution;
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            &dir.path().join("s.redb").to_string_lossy(),
            &dir.path().join("h.db").to_string_lossy(),
        )
        .await
        .unwrap();
        let alerts = crate::alerts::AlertsHandle::new();
        let commands = alerts.commands().clone();
        let bridge = StateBridge::new(EventBus::new(16), EventBus::new(16), store)
            .with_commands(commands.clone());

        let echo = commands.track(hue_command("hue.1"), Some(&off())).unwrap();
        bridge
            .handle_mqtt("homecore/devices/hue/1/state/partial", br#"{"on":true}"#)
            .await
            .unwrap();
        assert_eq!(echo.await.unwrap(), Resolution::Confirmed);

        let ok = commands.track(hue_command("hue.2"), Some(&off())).unwrap();
        bridge
            .handle_mqtt("homecore/devices/hue/2/cmd/result", br#"{"ok":true}"#)
            .await
            .unwrap();
        assert_eq!(ok.await.unwrap(), Resolution::Confirmed);

        let failed = commands.track(hue_command("hue.3"), Some(&off())).unwrap();
        bridge
            .handle_mqtt(
                "homecore/devices/hue/3/cmd/result",
                br#"{"ok":false,"code":"bridge_unreachable","message":"Can't reach the bridge"}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            failed.await.unwrap(),
            Resolution::Failed {
                code: Some("bridge_unreachable".into()),
                message: Some("Can't reach the bridge".into())
            }
        );

        // From a plugin that has never sent `cmd/result` (hue has, above).
        let mut caseta = hue_command("caseta.4");
        caseta.plugin_id = "plugin.caseta".into();
        let old = commands.track(caseta, Some(&off())).unwrap();
        bridge
            .handle_mqtt(
                "homecore/events/plugin_command_result",
                br#"{"plugin_id":"plugin.caseta","device_id":"caseta.4","operation":"light","success":false,"error":"timed out","error_code":"timeout"}"#,
            )
            .await
            .unwrap();
        assert!(matches!(
            old.await.unwrap(),
            Resolution::Failed { message: Some(m), .. } if m == "timed out"
        ));
        assert_eq!(commands.pending_count(), 0);
    }
}
