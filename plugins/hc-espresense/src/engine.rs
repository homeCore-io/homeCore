//! Everything the plugin knows, on one task.
//!
//! Every input (a node's message, a command, a page's action, the one-second
//! tick, a scene's result) comes in on one channel and is handled in turn, so
//! there are no locks and no two decisions about a room at once. Nothing
//! slow happens here: scenes are activated on tasks of their own and their
//! results come back as inputs.
//!
//! Devices in homeCore:
//! - a **node** per ESPresense room: online, firmware, uptime, memory, its
//!   settings (writable), restart, update, enroll;
//! - a **person** per tracked id (enrolled ones are tracked unless ignored):
//!   the room they're in, distance, home;
//! - a **room** per node: who is there, whose room it is (`active_person`),
//!   and the scene that last followed.

use chrono::{DateTime, Duration, Utc};
use plugin_sdk_rs::types::schema::DeviceSchema;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{ApiAccess, CommandResult, DevicePublisher, PluginNotices};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::board;
use crate::espresense::{self, Msg, NodeSetting};
use crate::locate::{Locator, Tuning};
use crate::pairing::{self, Stage, Step};
use crate::periods::{self, OnChange};
use crate::priority;
use crate::readings::{self, Moves, Pending, Samples};
use crate::schema;
use crate::store::{Doc, RoomSetup, Store, Tracked};

/// How long after start no scene is activated: who is where is still being
/// learnt, and a restart must not change every room's lights.
const WARMUP_SECS: i64 = 35;
/// How long a node offers to pair when asked to enroll.
const ENROLL_SECS: i64 = 120;
/// A node that says nothing for this long is offline: an online node reports
/// what it hears every few seconds and its health every 15.
const SILENT_SECS: i64 = 30;
/// How long an untracked device stays on the "seen nearby" list.
const NEARBY_KEEP_MINS: i64 = 10;
const NEARBY_MAX: usize = 300;
/// A node "hears" a device it reported within this long.
const HEARD_SECS: i64 = 60;

pub enum Input {
    Message {
        topic: String,
        payload: Vec<u8>,
        /// Replayed by the broker on subscribing, not sent just now.
        retained: bool,
    },
    Command {
        hc_id: String,
        cmd: Value,
    },
    Action {
        cmd: Value,
        reply: oneshot::Sender<Value>,
    },
    Tick,
    /// Send an enrolled device's config again, for the nodes (the one that
    /// paired it among them) that didn't take it the first time.
    ResendConfig {
        id: String,
    },
    /// The device configs a node holds, read from it (or why they couldn't
    /// be).
    NodeConfigs {
        room: String,
        held: Result<BTreeMap<String, Option<i64>>, String>,
    },
    /// Another device's state, followed: homeCore's modes (and the day
    /// mode's sun times).
    DeviceState {
        id: String,
        state: Value,
    },
    /// Whether a room was changed by hand since its scene ran (`None`: it
    /// couldn't be told), before the period's scene runs there.
    HandChecked {
        room: String,
        scene: String,
        changed: Option<bool>,
    },
    /// How a room's devices ended up a moment after its scene ran.
    Settled {
        room: String,
        scene: String,
        devices: Settled,
    },
    SceneDone {
        room: String,
        scene: String,
        /// Which of the room's activations: only the latest counts.
        seq: u64,
        result: Result<(), String>,
    },
    RotationDone {
        room: String,
        rotation: String,
        result: Played,
    },
}

/// How playing a room's rotation went.
#[derive(Debug)]
pub enum Played {
    Ok,
    /// The rotation has nothing for this time of day: not a fault.
    NothingForNow(String),
    Failed(String),
}

#[derive(Default)]
struct Node {
    hc_id: String,
    /// What the node calls itself (`name`), when it said.
    name: Option<String>,
    online: Option<bool>,
    firmware: Option<String>,
    /// Its address, from its health report: its own settings are reached there.
    ip: Option<String>,
    settings: BTreeMap<String, Value>,
    update_error: Option<String>,
    uptime_s: Option<i64>,
    free_heap: Option<i64>,
    /// Devices it reported, and when.
    heard: HashMap<String, DateTime<Utc>>,
    registered: bool,
    published: Map<String, Value>,
    /// Every value it has published under its room (`rooms/<room>/<key>`),
    /// so forgetting it clears them all, the ones this plugin doesn't read
    /// too.
    keys: BTreeSet<String>,
    /// Its last live message (a reading or its health report).
    live_at: Option<DateTime<Utc>>,
    /// Taken as offline for saying nothing, not by its own status: the
    /// broker only notices a node that lost power after its keep-alive.
    silent: bool,
    /// Whether it holds every device config: when it is next checked, if a
    /// check is under way, what it misses, and how far fixing that went.
    pairing_due: Option<DateTime<Utc>>,
    pairing_busy: bool,
    pairing_missing: BTreeSet<String>,
    pairing_stage: Stage,
    pairing_error: Option<String>,
    /// When this plugin last told it to restart for a missing config.
    pairing_restarted: Option<DateTime<Utc>>,
    /// Restarts for the configs missing now, since it last held them all.
    pairing_restarts: u32,
    /// Live settings sent to it (by attribute) and not yet echoed back: a
    /// node that has hung still looks online, and ignores them.
    unconfirmed: BTreeMap<String, Pending>,
}

/// A node's last signal from someone: (rssi, rssi@1m, when).
type Signal = (Option<f64>, Option<f64>, DateTime<Utc>);

#[derive(Default)]
struct Person {
    hc_id: String,
    locator: Locator,
    /// The last signal each node had, for calibrating: (rssi, rssi@1m, when).
    signal: BTreeMap<String, Signal>,
    /// Each node's recent signals, for averages (`readings`).
    samples: BTreeMap<String, Samples>,
    /// When their room changed, for the last hour.
    moves: Moves,
    /// The name its sightings carry.
    seen_name: Option<String>,
    registered: bool,
    published: Map<String, Value>,
}

/// Devices as a scene left them, by device id: the settings the scene gave
/// each, as the device then reported them.
pub type Settled = BTreeMap<String, Map<String, Value>>;

/// How long after a scene runs its devices are read, to see how it left them
/// (a plugin's own scene in it, a colour the light can't show).
const SETTLE_SECS: u64 = 10;

#[derive(Default)]
struct RoomState {
    hc_id: String,
    /// Who is here, in the order they came in.
    present: Vec<(String, DateTime<Utc>)>,
    holder: Option<String>,
    holder_since: Option<DateTime<Utc>>,
    last_scene: Option<String>,
    last_scene_at: Option<DateTime<Utc>>,
    scene_error: Option<String>,
    /// Left as someone set it by hand when the period changed: the period's
    /// scenes wait until someone comes or goes.
    held: bool,
    /// How its last scene left the devices: the room is changed by hand
    /// when they are no longer so.
    settled: Option<(String, Settled)>,
    /// Its activations so far, so a slow one's result never overwrites a
    /// later one's.
    scene_seq: u64,
    /// The rotation to play once the scene asked for with `scene_seq` is
    /// done: a scene first, then its rotation.
    pending_rotation: Option<String>,
    last_rotation: Option<String>,
    last_rotation_at: Option<DateTime<Utc>>,
    rotation_error: Option<String>,
    registered: bool,
    published: Map<String, Value>,
}

struct Nearby {
    name: Option<String>,
    room: String,
    distance: f64,
    at: DateTime<Utc>,
}

pub struct Engine {
    publisher: DevicePublisher,
    notices: PluginNotices,
    store: Store,
    doc: Doc,
    tuning: Tuning,
    step: f64,
    started: DateTime<Utc>,
    nodes: BTreeMap<String, Node>,
    people: BTreeMap<String, Person>,
    rooms: BTreeMap<String, RoomState>,
    /// ESPresense's own device configs (names, calibration), by id.
    configs: BTreeMap<String, Value>,
    /// Configs the broker has said since start; the rest of `configs` came
    /// from the setup file and are put back after the warm-up.
    configs_heard: HashSet<String>,
    /// The node offering to pair, and since when.
    enrolling: Option<(String, DateTime<Utc>)>,
    /// Configs this plugin published itself, and when: heard back, they are
    /// no enrollment.
    own_configs: HashMap<String, DateTime<Utc>>,
    /// The last device enrolled while the plugin ran: for the page.
    last_enrolled: Option<Value>,
    nearby: HashMap<String, Nearby>,
    api: watch::Receiver<Option<ApiAccess>>,
    http: reqwest::Client,
    tx: mpsc::Sender<Input>,
    dropped: Arc<AtomicU64>,
    reconciled: bool,
    /// The broker's device configs checked against the saved ones, once.
    configs_restored: bool,
    /// Nodes whose settings are being saved.
    node_saves: Arc<std::sync::Mutex<HashSet<String>>>,
    /// The lists automations choose from, as last given to homeCore: rooms
    /// (for a person's room), people (for whose room it is), times of day.
    room_choices: Vec<(String, String)>,
    people_choices: Vec<(String, String)>,
    period_choices: Option<Vec<(String, String)>>,
    /// The time of day's device.
    tod_hc_id: String,
    tod_published: Map<String, Value>,
    /// The house's time of day now (a period's id), once worked out.
    period: Option<String>,
    period_known: bool,
    /// The latest local time seen: when clocks go back, times of day are
    /// judged from it until the clock passes it again, so the repeated hour
    /// doesn't change them back and forth.
    local_high: Option<chrono::NaiveDateTime>,
    /// Today's sunrise and sunset, from homeCore's day mode.
    sun: Option<periods::Sun>,
    /// homeCore's modes that are on, of those followed.
    modes_on: HashSet<String>,
    /// Devices whose state this plugin follows.
    followed: HashSet<String>,
    /// The broker port this plugin signs in on: what a node is told to use.
    broker_port: u16,
}

/// How long after an enrollment its config is sent again.
const RESEND_SECS: u64 = 10;

/// homeCore's day mode: it says today's sunrise and sunset.
const DAY_MODE: &str = "core.mode_day";

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Whether the broker kept its retained device configs, judging by those
/// heard since starting: a node's own beacon config is sent again whenever
/// it reconnects, so only another device's tells.
fn broker_kept_configs(heard: &HashSet<String>, configs: &BTreeMap<String, Value>) -> bool {
    heard
        .iter()
        .any(|id| !espresense::is_node_beacon(id, configs.get(id)))
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        publisher: DevicePublisher,
        notices: PluginNotices,
        store: Store,
        tuning: Tuning,
        step: f64,
        api: watch::Receiver<Option<ApiAccess>>,
        tx: mpsc::Sender<Input>,
        dropped: Arc<AtomicU64>,
    ) -> Self {
        let doc = match store.load() {
            Ok(d) => {
                notices.clear("setup_unreadable");
                d
            }
            Err(e) => {
                warn!(path = %store.path().display(), error = %e, "Could not read the saved people and rooms in {}: {e}. Starting with none, and nothing is saved over the file until it is fixed and the plugin restarted", store.path().display());
                notices.raise(
                    PluginNotice::error(
                        "setup_unreadable",
                        format!("The saved people and rooms can't be read: {e}"),
                    )
                    .with_remedy(format!(
                        "Fix or remove {} and restart the plugin. Nothing is saved over it meanwhile.",
                        store.path().display()
                    )),
                );
                Doc::default()
            }
        };
        let configs = doc.configs.clone();
        Self {
            publisher,
            notices,
            store,
            doc,
            tuning,
            step,
            started: Utc::now(),
            nodes: BTreeMap::new(),
            people: BTreeMap::new(),
            rooms: BTreeMap::new(),
            configs,
            configs_heard: HashSet::new(),
            enrolling: None,
            own_configs: HashMap::new(),
            last_enrolled: None,
            nearby: HashMap::new(),
            api,
            http: http_client(),
            tx,
            dropped,
            reconciled: false,
            configs_restored: false,
            node_saves: Arc::default(),
            room_choices: Vec::new(),
            people_choices: Vec::new(),
            period_choices: None,
            tod_hc_id: String::new(),
            tod_published: Map::new(),
            period: None,
            period_known: false,
            local_high: None,
            sun: None,
            modes_on: HashSet::new(),
            followed: HashSet::new(),
            broker_port: 1883,
        }
    }

    /// The broker port the plugin signs in on, for the page's node setup.
    pub fn with_broker_port(mut self, port: u16) -> Self {
        self.broker_port = port;
        self
    }

    pub async fn run(mut self, mut rx: mpsc::Receiver<Input>) {
        self.follow_modes().await;
        // Everyone tracked is a device from the start: those tracked by hand,
        // and enrolled devices known from their saved configs.
        let ids: Vec<String> = self
            .doc
            .tracked
            .keys()
            .chain(self.configs.keys())
            .filter(|id| self.is_tracked(id))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for id in ids {
            self.person_entry(&id);
            self.register_person(&id).await;
        }
        while let Some(input) = rx.recv().await {
            let now = Utc::now();
            match input {
                Input::Message {
                    topic,
                    payload,
                    retained,
                } => self.on_message(&topic, &payload, retained, now).await,
                Input::Command { hc_id, cmd } => self.on_command(&hc_id, &cmd).await,
                Input::Action { cmd, reply } => {
                    // A node's own settings are read and saved over HTTP,
                    // away from this loop: a slow node mustn't hold up the
                    // readings.
                    if let Some(job) = self.board_job(&cmd) {
                        tokio::spawn(async move {
                            let _ = reply.send(job.run().await);
                        });
                        continue;
                    }
                    let answer = self.on_action(&cmd, now).await;
                    let _ = reply.send(answer);
                }
                Input::Tick => self.on_tick(now).await,
                Input::ResendConfig { id } => self.resend_config(&id).await,
                Input::NodeConfigs { room, held } => self.on_node_configs(&room, held, now).await,
                Input::DeviceState { id, state } => self.on_device_state(&id, &state),
                Input::Settled {
                    room,
                    scene,
                    devices,
                } => {
                    if let Some(r) = self.rooms.get_mut(&room) {
                        if r.last_scene.as_deref() == Some(scene.as_str()) {
                            r.settled = Some((scene, devices));
                        }
                    }
                }
                Input::HandChecked {
                    room,
                    scene,
                    changed,
                } => self.on_hand_checked(&room, scene, changed),
                Input::SceneDone {
                    room,
                    scene,
                    seq,
                    result,
                } => self.on_scene_done(&room, &scene, seq, result, now).await,
                Input::RotationDone {
                    room,
                    rotation,
                    result,
                } => self.on_rotation_done(&room, &rotation, result, now).await,
            }
        }
    }

    // -----------------------------------------------------------------------
    // Messages from the nodes
    // -----------------------------------------------------------------------

    async fn on_message(
        &mut self,
        topic: &str,
        payload: &[u8],
        retained: bool,
        now: DateTime<Utc>,
    ) {
        match espresense::parse(topic, payload) {
            Msg::Seen { id, room, sighting } => {
                let id = self.unalias(id);
                // A node that reports before its status arrives is published
                // now, not at the next tick.
                let new = !self.nodes.contains_key(&room);
                self.node_live(&room, now, true).await;
                self.node_entry(&room).heard.insert(id.clone(), now);
                if new {
                    self.publish_node(&room).await;
                }
                if self.is_tracked(&id) {
                    // Its reach now: a reading near it that isn't followed by
                    // another means they walked out of it.
                    let reach = self
                        .nodes
                        .get(&room)
                        .and_then(|n| n.settings.get("max_distance_m"))
                        .and_then(Value::as_f64);
                    let p = self.person_entry(&id);
                    p.locator.hear(&room, sighting.distance, reach, now);
                    p.signal
                        .insert(room.clone(), (sighting.rssi, sighting.rssi_at_1m, now));
                    if let Some(rssi) = sighting.rssi {
                        p.samples.entry(room.clone()).or_default().push(now, rssi);
                    }
                    if sighting.name.is_some() {
                        p.seen_name = sighting.name.clone();
                    }
                    self.relocate(&id, now).await;
                } else {
                    self.remember_nearby(id, room, sighting.distance, sighting.name, now);
                }
            }
            Msg::Status { room, online } => {
                let n = self.node_entry(&room);
                n.online = Some(online);
                n.silent = false;
                if online {
                    n.live_at = Some(now);
                }
                if !online && retained {
                    debug!(room, "The ESPresense node in {room} was offline when it was last heard (its kept status message); shown offline until it is heard again");
                } else if !online {
                    info!(room, "The ESPresense node in {room} said it went offline (its status message); shown offline until it is heard again");
                }
                self.publish_node(&room).await;
            }
            Msg::Telemetry { room, tele } => {
                self.node_live(&room, now, !retained).await;
                let n = self.node_entry(&room);
                let uptime = tele.get("uptime").and_then(Value::as_i64);
                // Started (again), or first heard: check its configs once it
                // has had time to take them.
                if n.pairing_due.is_none() || uptime.zip(n.uptime_s).is_some_and(|(u, was)| u < was)
                {
                    let settled =
                        Duration::seconds((pairing::SETTLE_SECS - uptime.unwrap_or(0)).max(0));
                    n.pairing_due = Some(now + settled);
                }
                n.uptime_s = uptime;
                n.free_heap = tele.get("freeHeap").and_then(Value::as_i64);
                let ip = tele.get("ip").and_then(Value::as_str).map(str::to_string);
                if ip != n.ip && n.pairing_error.is_some() {
                    // Its address was the trouble: checked at once, not in 5 minutes.
                    n.pairing_due = Some(now);
                }
                n.ip = ip;
                if let Some(v) = ["ver", "version", "firm"]
                    .iter()
                    .find_map(|k| tele.get(*k).and_then(Value::as_str))
                {
                    n.firmware = Some(v.to_string());
                }
                self.publish_node(&room).await;
            }
            Msg::Setting { room, key, text } => {
                let n = self.node_entry(&room);
                n.keys.insert(key.clone());
                let mut renamed = false;
                let mut first_name = false;
                match key.as_str() {
                    "name" => {
                        let name = Some(text).filter(|t| !t.is_empty());
                        if name != n.name {
                            // Registered before its name arrived (the broker
                            // replays in no order), or renamed on its page:
                            // its devices take the name again.
                            renamed = n.registered;
                            first_name = n.name.is_none();
                            n.name = name;
                            if renamed {
                                n.registered = false;
                            }
                        }
                    }
                    "update_error" => n.update_error = Some(text).filter(|t| !t.is_empty()),
                    "version" | "firmware" => n.firmware = Some(text).filter(|t| !t.is_empty()),
                    k => {
                        if let Some(s) = NodeSetting::by_key(k) {
                            // Echoed back: whatever it sends, the node is answering.
                            if n.unconfirmed.remove(s.attr).is_some() {
                                debug!(room, key = k, "The node confirmed a setting it was sent");
                            }
                            match s.read(&text) {
                                Some(v) => {
                                    n.settings.insert(s.attr.to_string(), v);
                                }
                                None => {
                                    debug!(room, key = k, text, "A setting this plugin can't read")
                                }
                            }
                        }
                    }
                }
                if renamed {
                    if let Some(r) = self.rooms.get_mut(&room) {
                        r.registered = false;
                    }
                    if first_name {
                        debug!(room, name = %self.node_name(&room), "The ESPresense node in {room} is named {} (its name came after it was registered); its node and room devices take the name", self.node_name(&room));
                    } else {
                        info!(room, name = %self.node_name(&room), "The ESPresense node in {room} is named {} now; its node and room devices take the name", self.node_name(&room));
                    }
                }
                self.publish_node(&room).await;
            }
            Msg::DeviceConfig { id, config } => {
                let was = self.is_tracked(&id);
                self.configs_heard.insert(id.clone());
                // Only a config sent just now by a node: not one the broker
                // replays, and not one this plugin sent itself.
                let own = self
                    .own_configs
                    .remove(&id)
                    .is_some_and(|at| now - at <= Duration::seconds(30));
                if let (Some(c), Some((room, since)), false, false) =
                    (&config, &self.enrolling, retained, own)
                {
                    if now - *since <= Duration::seconds(ENROLL_SECS + 30)
                        && !espresense::is_node_beacon(&id, Some(c))
                    {
                        let name = c.get("name").and_then(Value::as_str).unwrap_or_default();
                        // A key the nodes already had: a device that paired
                        // before answered, which may not be the one meant.
                        let known = self.configs.contains_key(&id);
                        if known {
                            warn!(id, name, room, "Enrolled {name} ({id}) at the {room} node, but the nodes already had this key: a device paired earlier may have answered instead of the one meant. Check it is the right device");
                        } else {
                            info!(id, name, room, "Enrolled {name} ({id}): it paired with the {room} node while enrolling was on. Its config is sent to every node again in {RESEND_SECS} s");
                        }
                        self.last_enrolled = Some(json!({
                            "id": id, "name": name, "room": room, "at": iso(now), "known": known,
                        }));
                        self.enrolling = None;
                        // The node that paired it doesn't always take the
                        // config it sent itself until it reconnects: send
                        // it again once the pairing is over.
                        let tx = self.tx.clone();
                        let resend = id.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(RESEND_SECS)).await;
                            let _ = tx.send(Input::ResendConfig { id: resend }).await;
                        });
                        // Enrolling it is asking for it to be tracked.
                        if self.doc.ignored.remove(&id) {
                            let _ = self.save();
                        }
                    }
                }
                match config {
                    Some(c) => {
                        if self.configs.get(&id) != Some(&c) {
                            self.pairing_soon(now);
                        }
                        self.configs.insert(id.clone(), c.clone());
                        if self.doc.configs.get(&id) != Some(&c) {
                            self.doc.configs.insert(id.clone(), c);
                            let _ = self.save();
                        }
                    }
                    None => {
                        self.configs.remove(&id);
                        if self.doc.configs.remove(&id).is_some() {
                            let _ = self.save();
                        }
                    }
                }
                if self.is_tracked(&id) && !was {
                    info!(id, "Tracking {id} as a person in homeCore: its ESPresense device config arrived and marks it enrolled");
                    self.nearby.remove(&id);
                    self.person_entry(&id);
                    self.register_person(&id).await;
                } else if self.is_tracked(&id) {
                    // Its name may have changed.
                    self.register_person(&id).await;
                } else if was {
                    self.drop_person(&id, now).await;
                }
            }
            Msg::Ignored(why) => debug!(topic, why, "ESPresense message ignored"),
        }
    }

    fn remember_nearby(
        &mut self,
        id: String,
        room: String,
        distance: f64,
        name: Option<String>,
        now: DateTime<Utc>,
    ) {
        if espresense::is_node_beacon(&id, self.configs.get(&id)) {
            return;
        }
        let e = self.nearby.entry(id).or_insert(Nearby {
            name: None,
            room: room.clone(),
            distance,
            at: now,
        });
        // The nearest node's view, or a fresher one from the same.
        if e.room == room || distance <= e.distance || now - e.at > Duration::seconds(30) {
            e.room = room;
            e.distance = distance;
        }
        e.at = now;
        if name.is_some() {
            e.name = name;
        }
        if self.nearby.len() > NEARBY_MAX {
            if let Some(oldest) = self
                .nearby
                .iter()
                .min_by_key(|(_, n)| n.at)
                .map(|(k, _)| k.clone())
            {
                self.nearby.remove(&oldest);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Who is tracked
    // -----------------------------------------------------------------------

    /// Tracked by hand, or enrolled with ESPresense and not ignored.
    /// The id a reading is about. A node reports a device under the `id` its
    /// config gives (an enrolled phone's alias, such as `alex_s_iphone`); the
    /// device is known by its config's own id (`irk:…`).
    fn unalias(&self, reported: String) -> String {
        self.configs
            .iter()
            .find(|(key, c)| {
                key.as_str() != reported
                    && c.get("id").and_then(Value::as_str) == Some(reported.as_str())
            })
            .map(|(key, _)| key.clone())
            .unwrap_or(reported)
    }

    fn is_tracked(&self, id: &str) -> bool {
        let config = self.configs.get(id);
        if espresense::is_node_beacon(id, config) {
            return false;
        }
        self.doc.tracked.contains_key(id) || (config.is_some() && !self.doc.ignored.contains(id))
    }

    fn display_name(&self, id: &str) -> String {
        if let Some(t) = self
            .doc
            .tracked
            .get(id)
            .filter(|t| !t.name.trim().is_empty())
        {
            return t.name.clone();
        }
        if let Some(n) = self
            .configs
            .get(id)
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .filter(|n| !n.trim().is_empty())
        {
            return n.to_string();
        }
        if let Some(n) = self.people.get(id).and_then(|p| p.seen_name.clone()) {
            return n;
        }
        id.to_string()
    }

    fn node_name(&self, room: &str) -> String {
        self.nodes
            .get(room)
            .and_then(|n| n.name.clone())
            .unwrap_or_else(|| title(room))
    }

    fn person_entry(&mut self, id: &str) -> &mut Person {
        let hc_id = plugin_sdk_rs::local_id(&["person", id])
            .and_then(|l| self.publisher.device_id(&l).ok())
            .unwrap_or_default();
        self.people.entry(id.to_string()).or_insert_with(|| Person {
            hc_id,
            ..Default::default()
        })
    }

    fn node_entry(&mut self, room: &str) -> &mut Node {
        if !self.rooms.contains_key(room) {
            let hc_id = plugin_sdk_rs::local_id(&["room", room])
                .and_then(|l| self.publisher.device_id(&l).ok())
                .unwrap_or_default();
            self.rooms.insert(
                room.to_string(),
                RoomState {
                    hc_id,
                    ..Default::default()
                },
            );
        }
        let hc_id = plugin_sdk_rs::local_id(&["node", room])
            .and_then(|l| self.publisher.device_id(&l).ok())
            .unwrap_or_default();
        self.nodes.entry(room.to_string()).or_insert_with(|| Node {
            hc_id,
            ..Default::default()
        })
    }

    /// Takes someone no longer tracked out of every room's setup, so a room
    /// never names a stranger (which would refuse its next save).
    fn forget_in_rooms(&mut self, id: &str) {
        if self.is_tracked(id) {
            return;
        }
        let mut changed = false;
        for room in self.doc.rooms.values_mut() {
            let ranked = room.ranking.ranks.len();
            room.ranking.ranks.retain(|r| r != id);
            changed |= room.ranking.ranks.len() != ranked;
            changed |= room.ranking.overrides.remove(id);
            changed |= room.scenes.remove(id).is_some();
            changed |= room.rotations.remove(id).is_some();
            for ps in room.by_period.values_mut() {
                changed |= ps.scenes.remove(id).is_some();
                changed |= ps.rotations.remove(id).is_some();
            }
        }
        if changed {
            let _ = self.save();
        }
    }

    async fn drop_person(&mut self, id: &str, now: DateTime<Utc>) {
        self.forget_in_rooms(id);
        let Some(p) = self.people.remove(id) else {
            return;
        };
        if p.registered && !p.hc_id.is_empty() {
            if let Err(e) = self
                .publisher
                .unregister_device(self.publisher.plugin_id(), &p.hc_id)
                .await
            {
                warn!(id, hc_id = %p.hc_id, error = %e, "Could not remove {}, the homeCore device for {id}, after it stopped being tracked: {e}. It stays in homeCore until removed there or cleared at the next start", p.hc_id);
            }
        }
        // Out of every room it was in.
        let rooms: Vec<String> = self.rooms.keys().cloned().collect();
        for room in rooms {
            self.reassign(&room, now).await;
        }
    }

    // -----------------------------------------------------------------------
    // Where people are, and whose room it is
    // -----------------------------------------------------------------------

    async fn relocate(&mut self, id: &str, now: DateTime<Utc>) {
        for room in self.locate(id, now).await {
            self.reassign(&room, now).await;
        }
    }

    /// Where someone is now; the rooms they left and entered, to reassign.
    async fn locate(&mut self, id: &str, now: DateTime<Utc>) -> Vec<String> {
        let tuning = self.tuning;
        let name = self.display_name(id);
        let Some(p) = self.people.get_mut(id) else {
            return Vec::new();
        };
        let before = p.locator.room.clone();
        // Their room's node stopped hearing them (past the timeout).
        let unheard = before
            .as_deref()
            .is_some_and(|r| !p.locator.counts(r, now, &tuning));
        let quiet_secs = before
            .as_deref()
            .and_then(|r| p.locator.heard.get(r))
            .map(|h| (now - h.at).num_seconds())
            .unwrap_or_default();
        // Their room's last reading, if it was at the edge of its node's reach
        // and has stopped counting for that reason alone.
        let left_reach = before
            .as_deref()
            .filter(|r| !p.locator.counts(r, now, &tuning))
            .and_then(|r| p.locator.heard.get(r))
            .filter(|h| h.at_edge() && now - h.at <= tuning.timeout)
            .copied();
        let after = p.locator.decide(now, &tuning);
        if before != after {
            p.moves.push(now);
            let why = match (&after, p.locator.last_seen()) {
                (Some(_), _) if let Some(h) = left_reach => format!(
                    "the {} node's last reading ({:.1} m of its {:.1} m reach) is {} s old, so they left its reach",
                    before.as_deref().unwrap_or("room"),
                    h.distance,
                    h.reach.unwrap_or(0.0),
                    (now - h.at).num_seconds()
                ),
                (None, Some(at)) => format!(
                    "no node has heard them for {} s (out of a room after {} s, kept {} s more)",
                    (now - at).num_seconds(),
                    tuning.timeout.num_seconds(),
                    tuning.stay.num_seconds()
                ),
                (Some(r), _) if before.is_none() => format!("the {r} node heard them nearest"),
                (Some(_), _) if unheard => format!(
                    "the {} node stopped hearing them (nothing for {quiet_secs} s) and another node hears them",
                    before.as_deref().unwrap_or("room"),
                ),
                _ => format!(
                    "another node has read nearer by {} m or more, over {} s",
                    tuning.margin_m,
                    tuning.hold.num_seconds()
                ),
            };
            info!(id, from = ?before, to = ?after, "{name} moved from {} to {}, {why}", before.as_deref().unwrap_or("nowhere"), after.as_deref().unwrap_or("nowhere"));
            self.publish_person(id, now).await;
            return [before, after].into_iter().flatten().collect();
        }
        self.publish_person(id, now).await;
        Vec::new()
    }

    /// Who is in `room` now, and whose room it is.
    async fn reassign(&mut self, room: &str, now: DateTime<Utc>) {
        let here: Vec<String> = self
            .people
            .iter()
            .filter(|(_, p)| p.locator.room.as_deref() == Some(room))
            .map(|(id, _)| id.clone())
            .collect();
        let ranking = self
            .doc
            .rooms
            .get(room)
            .map(|r| r.ranking.clone())
            .unwrap_or_default();
        let Some(state) = self.rooms.get_mut(room) else {
            return;
        };
        let before = state.present.len();
        state.present.retain(|(id, _)| here.contains(id));
        let someone_left = state.present.len() != before;
        let arrived: Vec<String> = here
            .iter()
            .filter(|id| !state.present.iter().any(|(p, _)| p == *id))
            .cloned()
            .collect();
        for id in &arrived {
            state.present.push((id.clone(), now));
        }
        // A hold lasts until someone comes or goes.
        if someone_left || !arrived.is_empty() {
            state.held = false;
        }
        let present: Vec<String> = state.present.iter().map(|(id, _)| id.clone()).collect();
        let holder = priority::holder(state.holder.as_deref(), &present, &arrived, &ranking);
        let changed = holder != state.holder;
        let was = state.holder.clone();
        if changed {
            state.holder = holder.clone();
            state.holder_since = holder.as_ref().map(|_| now);
        }
        if changed {
            let name = |id: &Option<String>| {
                id.as_deref()
                    .map(|i| self.display_name(i))
                    .unwrap_or_else(|| "nobody".into())
            };
            info!(room, from = ?was, to = ?holder, "{room} now belongs to {} (was {}), by who is there and the room's ranking", name(&holder), name(&was));
            self.follow(room, holder.as_deref(), now);
        }
        self.publish_room(room).await;
    }

    /// The room's scene for its new holder (or for empty), if the room
    /// follows its people.
    fn follow(&mut self, room: &str, holder: Option<&str>, now: DateTime<Utc>) {
        if let Some(r) = self.rooms.get_mut(room) {
            r.held = false;
            // A rotation queued behind an earlier choice's scene is that
            // choice's: it mustn't play after the room has moved on.
            r.pending_rotation = None;
        }
        let scene = self.scene_now(room, holder);
        let rotation = self.rotation_now(room, holder);
        if scene.is_none() && rotation.is_none() {
            return;
        }
        if now - self.started < Duration::seconds(WARMUP_SECS) {
            debug!(
                room,
                ?scene,
                ?rotation,
                "Still learning who is where; no scene yet"
            );
            return;
        }
        self.run_choice(room, scene, rotation);
    }

    /// The rotation a following room wants now for `who` (`None`: empty),
    /// in the current period.
    fn rotation_now(&self, room: &str, who: Option<&str>) -> Option<String> {
        let setup = self.doc.rooms.get(room).filter(|s| s.follow)?;
        periods::rotation_for(
            &setup.rotations,
            setup.empty_rotation.as_ref(),
            &setup.by_period,
            self.period.as_deref(),
            who,
        )
        .map(str::to_string)
    }

    /// A choice: its scene first, then its rotation once the scene is done
    /// (or at once, with no scene).
    fn run_choice(&mut self, room: &str, scene: Option<String>, rotation: Option<String>) {
        match scene {
            Some(scene) => {
                if let Some(r) = self.rooms.get_mut(room) {
                    r.pending_rotation = rotation;
                }
                self.activate(room, scene);
            }
            None => {
                if let Some(r) = self.rooms.get_mut(room) {
                    r.pending_rotation = None;
                    // An earlier scene still running is superseded: it mustn't
                    // be recorded as this room's last scene when it ends.
                    r.scene_seq += 1;
                }
                if let Some(rotation) = rotation {
                    self.play(room, rotation);
                }
            }
        }
    }

    /// Plays a rotation's pick for now, off the loop; the answer comes back
    /// as [`Input::RotationDone`].
    fn play(&self, room: &str, rotation: String) {
        let access = self.api.borrow().clone();
        let tx = self.tx.clone();
        let http = self.http.clone();
        let room = room.to_string();
        info!(room, rotation, "Playing the rotation {rotation} in {room}");
        tokio::spawn(async move {
            let result = match access {
                None => Played::Failed(
                    "homeCore hasn't given this plugin access to its rotations yet".to_string(),
                ),
                Some(a) if !a.scopes.iter().any(|s| s == "devices:command") => Played::Failed(
                    "homeCore gave this plugin no permission to play rotations (devices:command)"
                        .to_string(),
                ),
                Some(a) => play_rotation(&http, &a, &rotation).await,
            };
            let _ = tx
                .send(Input::RotationDone {
                    room,
                    rotation,
                    result,
                })
                .await;
        });
    }

    async fn on_rotation_done(
        &mut self,
        room: &str,
        rotation: &str,
        result: Played,
        now: DateTime<Utc>,
    ) {
        let Some(state) = self.rooms.get_mut(room) else {
            return;
        };
        match result {
            Played::Ok => {
                state.last_rotation = Some(rotation.to_string());
                state.last_rotation_at = Some(now);
                state.rotation_error = None;
                self.notices.clear("rotations_failing");
            }
            Played::NothingForNow(why) => {
                info!(room, rotation, "The rotation {rotation} for {room} played nothing: {why}. That is how it was set up for this time of day");
                state.last_rotation = Some(rotation.to_string());
                state.last_rotation_at = Some(now);
                state.rotation_error = None;
            }
            Played::Failed(e) => {
                warn!(room, rotation, error = %e, "Could not play the rotation {rotation} in {room}: {e}. The error is shown on the room and on the plugin page");
                state.rotation_error = Some(e.clone());
                self.notices.raise(
                    PluginNotice::warning(
                        "rotations_failing",
                        format!("A room's rotation could not be played: {e}"),
                    )
                    .with_remedy(
                        "Check the rotation still exists, and that the plugin's access to homeCore \
                         includes commanding devices (Plugins › ESPresense).",
                    ),
                );
            }
        }
        self.publish_room(room).await;
    }

    /// The scene a following room wants now for `who` (`None`: empty), in
    /// the current period.
    fn scene_now(&self, room: &str, who: Option<&str>) -> Option<String> {
        let setup = self.doc.rooms.get(room).filter(|s| s.follow)?;
        periods::scene_for(
            &setup.scenes,
            setup.empty_scene.as_ref(),
            &setup.by_period,
            self.period.as_deref(),
            who,
        )
        .map(str::to_string)
    }

    fn activate(&mut self, room: &str, scene: String) {
        let access = self.api.borrow().clone();
        let tx = self.tx.clone();
        let http = self.http.clone();
        let Some(seq) = self.rooms.get_mut(room).map(|r| {
            r.scene_seq += 1;
            r.scene_seq
        }) else {
            return;
        };
        let room = room.to_string();
        info!(room, scene, "Running the scene {scene} in {room}");
        tokio::spawn(async move {
            let result = match access {
                None => {
                    Err("homeCore hasn't given this plugin access to its scenes yet".to_string())
                }
                Some(a) if !a.scopes.iter().any(|s| s == "scenes:run") => {
                    Err("homeCore gave this plugin no permission to run scenes".to_string())
                }
                Some(a) => activate_scene(&http, &a, &scene).await,
            };
            let _ = tx
                .send(Input::SceneDone {
                    room,
                    scene,
                    seq,
                    result,
                })
                .await;
        });
    }

    async fn on_scene_done(
        &mut self,
        room: &str,
        scene: &str,
        seq: u64,
        result: Result<(), String>,
        now: DateTime<Utc>,
    ) {
        let Some(state) = self.rooms.get_mut(room) else {
            return;
        };
        if seq != state.scene_seq {
            if let Err(e) = &result {
                warn!(room, scene, error = %e, "An earlier scene for {room}, {scene}, could not be run: {e}. A later scene has since been asked for, so this one is let go");
            }
            return;
        }
        // The scene is done (or failed, which shouldn't hold back the music):
        // now its rotation.
        if let Some(rotation) = state.pending_rotation.take() {
            self.play(room, rotation);
        }
        let Some(state) = self.rooms.get_mut(room) else {
            return;
        };
        match &result {
            Ok(()) => {
                state.last_scene = Some(scene.to_string());
                state.last_scene_at = Some(now);
                state.scene_error = None;
                state.settled = None;
                self.notices.clear("scenes_failing");
                self.read_settled(room, scene);
            }
            Err(e) => {
                warn!(room, scene, error = %e, "Could not run the scene {scene} in {room}: {e}. The error is shown on the room and on the plugin page");
                state.scene_error = Some(e.clone());
                self.notices.raise(
                    PluginNotice::warning(
                        "scenes_failing",
                        format!("A room scene could not be activated: {e}"),
                    )
                    .with_remedy(
                        "Check the scene still exists, and that the plugin's access to homeCore \
                         includes running scenes (Plugins › ESPresense).",
                    ),
                );
            }
        }
        self.publish_room(room).await;
    }

    /// A live message from a node: one taken as offline for saying nothing
    /// is back.
    /// A message from the node. `fresh`: sent just now, not a retained one
    /// replayed; it brings back a node that said it went offline too (an
    /// offline will can be delivered after the node is back, so it would
    /// otherwise stay offline while reporting).
    async fn node_live(&mut self, room: &str, now: DateTime<Utc>, fresh: bool) {
        let n = self.node_entry(room);
        if !fresh {
            return;
        }
        n.live_at = Some(now);
        if n.silent || n.online == Some(false) {
            let said = !n.silent;
            n.silent = false;
            n.online = Some(true);
            if said {
                info!(room, "The ESPresense node in {room} is reporting again after its status said it went offline; shown online");
            } else {
                info!(room, "The ESPresense node in {room} is heard again after being taken as offline; shown online");
            }
            self.publish_node(room).await;
        }
    }

    async fn on_tick(&mut self, now: DateTime<Utc>) {
        self.check_period(now);
        self.check_pairing(now);
        self.refresh_choices().await;
        self.publish_time_of_day().await;
        // Configs this plugin sent that no node echoed within 30 s.
        self.own_configs
            .retain(|_, at| now - *at <= Duration::seconds(30));
        // Everyone first, then each room once: two leaving a room together
        // empty it, rather than handing it to the second for a moment (and
        // running their scene) on the way.
        let ids: Vec<String> = self.people.keys().cloned().collect();
        let mut changed = BTreeSet::new();
        for id in ids {
            changed.extend(self.locate(&id, now).await);
        }
        for room in changed {
            self.reassign(&room, now).await;
        }
        let rooms: Vec<String> = self.nodes.keys().cloned().collect();
        let started = self.started;
        for room in &rooms {
            if let Some(n) = self.nodes.get_mut(room) {
                n.unconfirmed.retain(|_, p| !p.expired(now));
                for (key, p) in n
                    .unconfirmed
                    .iter_mut()
                    .filter(|(_, p)| !p.warned && p.overdue(now))
                {
                    p.warned = true;
                    warn!(room, key, sent = %p.sent, "The ESPresense node in {room} hasn't confirmed {key} = {} sent {} s ago; it may have hung, though it can still look online: power cycle it, then send the setting again", p.sent, (now - p.at).num_seconds());
                }
                let quiet_since = n.live_at.unwrap_or(started).max(started);
                if n.online == Some(true) && now - quiet_since > Duration::seconds(SILENT_SECS) {
                    info!(
                        room,
                        secs = SILENT_SECS,
                        "Nothing heard from the ESPresense node in {room} for over {SILENT_SECS} s; shown offline until it is heard again"
                    );
                    n.online = Some(false);
                    n.silent = true;
                }
                n.heard
                    .retain(|_, at| now - *at <= Duration::seconds(HEARD_SECS));
            }
            self.publish_node(room).await;
        }
        self.nearby
            .retain(|_, n| now - n.at <= Duration::minutes(NEARBY_KEEP_MINS));
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            warn!(
                dropped,
                "Dropped {dropped} ESPresense messages in the last second: they arrived faster than the plugin handles them and its queue was full. Lower the nodes' reporting (Max distance, or include only the devices tracked)"
            );
            self.notices.raise(PluginNotice::warning(
                "messages_dropped",
                format!("{dropped} ESPresense messages were dropped in a second: more than the plugin keeps up with."),
            ).with_remedy("Lower the nodes' reporting (Max distance, or include only the devices you track)."));
        } else {
            self.notices.clear("messages_dropped");
        }
        // Devices from an earlier run that aren't here any more, once the
        // retained messages have said which nodes there are.
        if !self.reconciled && now - self.started >= Duration::seconds(WARMUP_SECS) {
            if !self.configs_restored {
                self.configs_restored = true;
                self.restore_configs().await;
                self.unheard_nodes().await;
            }
            self.reconcile().await;
        }
        self.remember_nodes();
    }

    /// The device configs the broker no longer holds (it restarted), put
    /// back as the nodes left them: retained, for every node.
    async fn restore_configs(&mut self) {
        // A broker that kept its retained messages replays the other device
        // configs: then a config missing now was removed on purpose (in
        // ESPresense, while this plugin was stopped) and is forgotten, not
        // put back. Only the configs of devices that aren't nodes tell: a
        // node sends its room settings and its own beacon's config again
        // whenever it reconnects, but nothing sends a phone's. With none
        // heard at all, the broker lost them, and all are put back.
        let kept = broker_kept_configs(&self.configs_heard, &self.configs);
        if kept {
            // Someone tracked here keeps theirs: a config missed at the start
            // (a dropped message) mustn't untrack them or clear their rooms.
            // It goes back on the broker below instead.
            let gone: Vec<String> = self
                .doc
                .configs
                .keys()
                .filter(|id| !self.configs_heard.contains(*id) && !self.is_tracked(id))
                .cloned()
                .collect();
            if !gone.is_empty() {
                for id in &gone {
                    info!(id, "Forgetting the ESPresense device config for {id}: the broker kept the others, so it was removed (in ESPresense) while the plugin was stopped");
                    self.doc.configs.remove(id);
                    self.configs.remove(id);
                }
                let _ = self.save();
                for id in gone {
                    self.drop_person(&id, Utc::now()).await;
                }
            }
        }
        let missing: Vec<(String, Value)> = self
            .doc
            .configs
            .iter()
            .filter(|(id, _)| !self.configs_heard.contains(*id) && espresense::topic_safe(id))
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        for (id, config) in missing {
            if kept {
                info!(
                    id,
                    "Putting back the ESPresense device config for {id} on the broker: it wasn't heard at the start though the others were, and {id} is tracked here, so it is kept"
                );
            } else {
                info!(
                    id,
                    "Putting back the ESPresense device config for {id} on the broker: the broker lost its retained configs (it restarted), and this plugin kept a copy"
                );
            }
            self.own_configs.insert(id.clone(), Utc::now());
            if let Err(e) = self
                .publisher
                .publish_topic(
                    &espresense::config_topic(&id),
                    config.to_string().as_bytes(),
                    true,
                )
                .await
            {
                warn!(id, error = %e, "Could not put back the ESPresense device config for {id} on the broker: {e}. Nodes that lost it don't know the device; restart the plugin to try again, or pair the device again");
            }
        }
    }

    // -----------------------------------------------------------------------
    // Every node holding every device config
    // -----------------------------------------------------------------------

    /// The device configs every node should hold: the enrolled devices',
    /// not the nodes' own beacons.
    fn expected_configs(&self) -> BTreeMap<String, Value> {
        self.configs
            .iter()
            .filter(|(id, c)| {
                !espresense::is_node_beacon(id, Some(c)) && espresense::topic_safe(id)
            })
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect()
    }

    /// A config changed (enrolled, renamed, calibrated): check every node
    /// once it has had time to take it.
    fn pairing_soon(&mut self, now: DateTime<Utc>) {
        let at = now + Duration::seconds(pairing::SETTLE_SECS);
        for n in self.nodes.values_mut() {
            n.pairing_due = Some(n.pairing_due.map_or(at, |d| d.min(at)));
        }
    }

    /// Read the configs of each online node that is due, away from this
    /// loop.
    fn check_pairing(&mut self, now: DateTime<Utc>) {
        // The configs on the broker are known once its retained ones came.
        if now - self.started < Duration::seconds(WARMUP_SECS) {
            return;
        }
        for (room, n) in self.nodes.iter_mut() {
            if n.pairing_busy || n.online != Some(true) || n.pairing_due.is_none_or(|d| d > now) {
                continue;
            }
            let ip = match board::address(n.ip.as_deref()) {
                Ok(ip) => ip,
                Err(e) => {
                    if n.pairing_error.as_deref() != Some(e.as_str()) {
                        warn!(room, error = %e, "Couldn't check which device configs the {room} node holds: its address is not usable ({e}). Tried again in {} s", pairing::EVERY_SECS);
                    }
                    n.pairing_error = Some(e);
                    n.pairing_due = Some(now + Duration::seconds(pairing::EVERY_SECS));
                    continue;
                }
            };
            n.pairing_busy = true;
            let tx = self.tx.clone();
            let room = room.clone();
            tokio::spawn(async move {
                let held = board::configs(ip).await.and_then(|b| pairing::held(&b));
                let _ = tx.send(Input::NodeConfigs { room, held }).await;
            });
        }
    }

    async fn on_node_configs(
        &mut self,
        room: &str,
        held: Result<BTreeMap<String, Option<i64>>, String>,
        now: DateTime<Utc>,
    ) {
        let expected = self.expected_configs();
        let name = self.node_name(room);
        let Some(n) = self.nodes.get_mut(room) else {
            return;
        };
        n.pairing_busy = false;
        n.pairing_due = Some(now + Duration::seconds(pairing::EVERY_SECS));
        let held = match held {
            Ok(h) => {
                if n.pairing_error.take().is_some() {
                    info!(
                        room,
                        "The device configs of the {room} node can be read again"
                    );
                }
                h
            }
            Err(e) => {
                if n.pairing_error.as_deref() != Some(e.as_str()) {
                    warn!(room, error = %e, "Couldn't read which device configs the {room} node holds: {e}. Tried again in {} s", pairing::EVERY_SECS);
                }
                n.pairing_error = Some(e);
                return;
            }
        };
        let missing = pairing::missing(&expected, &held);
        // Already reported, and now missing others too: helped afresh.
        let stage = if n.pairing_stage == Stage::Reported
            && missing.iter().any(|id| !n.pairing_missing.contains(id))
        {
            n.pairing_restarts = 0;
            Stage::Fine
        } else {
            n.pairing_stage
        };
        let mut step = pairing::next(stage, !missing.is_empty(), n.pairing_restarted, now);
        if stage == Stage::Reported
            && step == Step::Resend
            && n.pairing_restarts >= pairing::MAX_RESTARTS
        {
            // Tried enough: the notice stays, the node isn't restarted again.
            step = Step::Wait;
        }
        n.pairing_missing = missing.clone();
        let code = format!("configs_missing_{room}");
        match step {
            Step::Fine => {
                if n.pairing_stage != Stage::Fine {
                    info!(
                        room,
                        "The {room} node holds every enrolled device's config now"
                    );
                }
                n.pairing_stage = Stage::Fine;
                n.pairing_restarts = 0;
                self.notices.clear(&code);
            }
            Step::Resend => {
                n.pairing_stage = Stage::Resent;
                n.pairing_due = Some(now + Duration::seconds(pairing::SETTLE_SECS));
                info!(room, missing = ?missing, "The {room} node lacks the configs of {}; sending them again and checking in {} s", missing.iter().cloned().collect::<Vec<_>>().join(", "), pairing::SETTLE_SECS);
                for id in missing {
                    self.resend_config(&id).await;
                }
            }
            Step::Restart => {
                n.pairing_stage = Stage::Restarted;
                n.pairing_restarted = Some(now);
                n.pairing_restarts += 1;
                n.pairing_due = Some(now + Duration::seconds(pairing::AFTER_RESTART_SECS));
                info!(room, missing = ?missing, "The {room} node still lacks the configs of {} after they were sent again; restarting it so it takes them all, and checking in {} s", missing.iter().cloned().collect::<Vec<_>>().join(", "), pairing::AFTER_RESTART_SECS);
                if let Err(e) = self
                    .node_command(room, &json!({ "action": "restart" }))
                    .await
                {
                    warn!(room, error = %e, "Couldn't restart the {room} node to make it take its missing device configs: {e}. Checked again in {} s", pairing::AFTER_RESTART_SECS);
                }
            }
            Step::Report => {
                n.pairing_stage = Stage::Reported;
                let names: Vec<String> = missing.iter().map(|id| self.config_name(id)).collect();
                warn!(room, missing = ?missing, "The {room} node still lacks the configs of {}, even after sending them again and a restart. Said on the plugin page; restart the node from its own page or check it is connected to homeCore's broker", names.join(", "));
                self.notices.raise(
                    PluginNotice::warning(
                        code,
                        format!(
                            "The {name} node doesn't recognise {}: it didn't take their pairing, even after sending it again and a restart.",
                            names.join(", ")
                        ),
                    )
                    .with_remedy("Restart the node from its own page, or check that it is connected to homeCore's broker."),
                );
            }
            Step::Wait => {}
        }
    }

    /// A device config's name, for people: its `name`, else its id.
    fn config_name(&self, id: &str) -> String {
        self.configs
            .get(id)
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| id.to_string())
    }

    /// An enrolled device's config, sent again as it was last heard.
    async fn resend_config(&mut self, id: &str) {
        let Some(config) = self.configs.get(id).cloned() else {
            return;
        };
        if !espresense::topic_safe(id) {
            return;
        }
        info!(
            id,
            "Sending the config of the enrolled device {id} again, so every node takes it"
        );
        self.own_configs.insert(id.to_string(), Utc::now());
        if let Err(e) = self
            .publisher
            .publish_topic(
                &espresense::config_topic(id),
                config.to_string().as_bytes(),
                true,
            )
            .await
        {
            warn!(id, error = %e, "Could not send the config of the enrolled device {id} again: {e}. Restart the node that paired it if it doesn't find the device");
        }
    }

    /// Nodes known from before that said nothing since the start (unplugged
    /// while homeCore restarted): kept, and shown offline, not removed.
    async fn unheard_nodes(&mut self) {
        let unheard: Vec<String> = self
            .doc
            .nodes
            .iter()
            .filter(|r| !self.nodes.contains_key(*r) && espresense::topic_safe(r))
            .cloned()
            .collect();
        for room in unheard {
            info!(room, "The ESPresense node in {room} hasn't been heard since homeCore started (it left nothing on the broker); kept and shown offline until it comes back. Forget it on the plugin page if it is gone for good");
            self.node_entry(&room).online = Some(false);
            self.publish_node(&room).await;
            self.publish_room(&room).await;
        }
    }

    /// Notes every node heard, so it outlives a start it isn't heard at.
    fn remember_nodes(&mut self) {
        let new: Vec<String> = self
            .nodes
            .keys()
            .filter(|r| !self.doc.nodes.contains(*r))
            .cloned()
            .collect();
        if new.is_empty() {
            return;
        }
        self.doc.nodes.extend(new.iter().cloned());
        if let Err(e) = self.save() {
            warn!(error = %e, "Could not save the list of nodes ({}): {e}. Tried again in a second", new.join(", "));
            for r in &new {
                self.doc.nodes.remove(r);
            }
        }
    }

    async fn reconcile(&mut self) {
        let live: HashSet<String> = self
            .nodes
            .values()
            .map(|n| n.hc_id.clone())
            .chain(self.rooms.values().map(|r| r.hc_id.clone()))
            .chain(self.people.values().map(|p| p.hc_id.clone()))
            .chain(std::iter::once(self.tod_hc_id.clone()))
            .filter(|id| !id.is_empty())
            .collect();
        match self.publisher.reconcile_devices(live).await {
            Ok(r) => {
                if !r.stale_unregistered.is_empty() {
                    info!(removed = ?r.stale_unregistered, "Removed {} device(s) left from an earlier run that no node, room or person here has now: {}", r.stale_unregistered.len(), r.stale_unregistered.join(", "));
                }
                self.reconciled = true;
            }
            Err(e) => {
                warn!(error = %e, "Could not remove the devices left from an earlier run: {e}. Tried again in a second")
            }
        }
    }

    // -----------------------------------------------------------------------
    // Publishing
    // -----------------------------------------------------------------------

    /// Only what changed, as a partial.
    async fn send_changes(
        publisher: &DevicePublisher,
        hc_id: &str,
        published: &mut Map<String, Value>,
        now: Map<String, Value>,
    ) {
        let mut patch = Map::new();
        for (k, v) in now {
            if published.get(&k) != Some(&v) {
                published.insert(k.clone(), v.clone());
                patch.insert(k, v);
            }
        }
        if patch.is_empty() {
            return;
        }
        if let Err(e) = publisher
            .publish_state_partial(hc_id, &Value::Object(patch))
            .await
        {
            warn!(hc_id, error = %e, "Could not send {hc_id}'s changes to homeCore: {e}. Its whole state is sent again at its next update");
            // Said again next time.
            published.clear();
        }
    }

    async fn register(
        &self,
        hc_id: &str,
        name: &str,
        device_type: &str,
        schema: DeviceSchema,
        commands: bool,
    ) -> bool {
        let hw = plugin_sdk_rs::DeviceHardware::new().manufacturer("ESPresense");
        if let Err(e) = self
            .publisher
            .register_device_detailed(hc_id, name, Some(device_type), None, None, Some(&hw))
            .await
        {
            warn!(hc_id, name, error = %e, "Could not register {name} ({hc_id}) with homeCore: {e}. Its state is not sent until it registers");
            return false;
        }
        let schema = serde_json::to_value(&schema).unwrap_or(Value::Null);
        if let Err(e) = self
            .publisher
            .register_device_schema_json(hc_id, &schema)
            .await
        {
            warn!(hc_id, name, error = %e, "Could not send homeCore the attribute labels of {name} ({hc_id}): {e}. Sent again when it is next registered");
        }
        if commands {
            if let Err(e) = self.publisher.subscribe_commands(hc_id).await {
                warn!(hc_id, name, error = %e, "Could not listen for homeCore commands to {name} ({hc_id}): {e}. Commands to it go unanswered until it is next registered");
            }
        }
        if let Err(e) = self.publisher.publish_availability(hc_id, true).await {
            warn!(hc_id, name, error = %e, "Could not mark {name} ({hc_id}) online in homeCore after registering it: {e}. Not resent until it is next registered");
        }
        true
    }

    async fn register_person(&mut self, id: &str) {
        let name = self.display_name(id);
        let Some(hc_id) = self.people.get(id).map(|p| p.hc_id.clone()) else {
            return;
        };
        if hc_id.is_empty() {
            warn!(
                id,
                "Not tracking {id} ({name}) in homeCore: this ESPresense id can't be made into a homeCore device id"
            );
            return;
        }
        let ok = self
            .register(
                &hc_id,
                &name,
                "presence_sensor",
                schema::person(&self.room_choices),
                false,
            )
            .await;
        if let Some(p) = self.people.get_mut(id) {
            p.registered = ok;
            p.published.clear();
        }
        self.publish_person(id, Utc::now()).await;
    }

    async fn publish_person(&mut self, id: &str, now: DateTime<Utc>) {
        let step = self.step;
        let tuning = self.tuning;
        let room_names: BTreeMap<String, String> = self
            .nodes
            .keys()
            .map(|r| (r.clone(), self.node_name(r)))
            .collect();
        let Some(p) = self.people.get_mut(id) else {
            return;
        };
        if !p.registered {
            return;
        }
        let room = p.locator.room.clone();
        let mut a = Map::new();
        a.insert("espresense_id".into(), json!(id));
        a.insert("room".into(), json!(room));
        a.insert(
            "room_name".into(),
            json!(room
                .as_ref()
                .map(|r| room_names.get(r).cloned().unwrap_or_else(|| title(r)))),
        );
        let home = json!(p.locator.home(now, &tuning));
        let roomed = p.published.get("room") != Some(&json!(room));
        let homed = p.published.get("home") != Some(&home);
        a.insert("home".into(), home);
        // When last seen, at most once a minute while nothing else changes:
        // a node reports a person every second or two, and each would be a
        // history entry.
        let seen = p.locator.last_seen();
        let shown = p
            .published
            .get("last_seen")
            .and_then(Value::as_str)
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc));
        // Not heard since this start: homeCore keeps the last one it has.
        let last_seen = match (seen, shown) {
            (Some(s), Some(o)) if !roomed && !homed && s - o < Duration::seconds(60) => {
                Some(json!(iso(o)))
            }
            (Some(s), _) => Some(json!(iso(s))),
            (None, _) => None,
        };
        if let Some(v) = last_seen {
            a.insert("last_seen".into(), v);
        }
        // Distance in steps, so a person standing still writes no history.
        let d = p.locator.distance(&tuning);
        let old = p.published.get("distance_m").and_then(Value::as_f64);
        let distance = match (d, old) {
            (Some(d), Some(o)) if !roomed && (d - o).abs() < step => json!(o),
            (Some(d), _) => json!(round1(d)),
            (None, _) => Value::Null,
        };
        a.insert("distance_m".into(), distance);
        let hc_id = p.hc_id.clone();
        Self::send_changes(&self.publisher, &hc_id, &mut p.published, a).await;
    }

    /// A node's device, and its room's, registered once (tried again at the
    /// next publish when homeCore didn't take it).
    async fn ensure_node(&mut self, room: &str) {
        let Some((hc_id, done)) = self
            .nodes
            .get(room)
            .map(|n| (n.hc_id.clone(), n.registered))
        else {
            return;
        };
        if hc_id.is_empty() {
            return;
        }
        if done {
            // Its room may have failed to register: tried again.
            if self.rooms.get(room).is_some_and(|r| !r.registered) {
                self.register_room(room).await;
            }
            return;
        }
        let name = self.node_name(room);
        let ok = self
            .register(
                &hc_id,
                &format!("{name} node"),
                "presence_node",
                schema::node(),
                true,
            )
            .await;
        if let Some(n) = self.nodes.get_mut(room) {
            n.registered = ok;
            n.published.clear();
        }
        self.register_room(room).await;
    }

    async fn publish_node(&mut self, room: &str) {
        self.ensure_node(room).await;
        let here = self
            .people
            .values()
            .filter(|p| p.locator.room.as_deref() == Some(room))
            .count();
        let Some(n) = self.nodes.get_mut(room) else {
            return;
        };
        if !n.registered {
            return;
        }
        let mut a = Map::new();
        a.insert("room".into(), json!(room));
        a.insert("firmware".into(), json!(n.firmware));
        a.insert("uptime_s".into(), json!(n.uptime_s));
        a.insert("free_heap".into(), json!(n.free_heap));
        a.insert("update_error".into(), json!(n.update_error));
        a.insert("devices_heard".into(), json!(n.heard.len()));
        a.insert("people_here".into(), json!(here));
        for s in espresense::NODE_SETTINGS {
            a.insert(
                s.attr.into(),
                n.settings.get(s.attr).cloned().unwrap_or(Value::Null),
            );
        }
        let hc_id = n.hc_id.clone();
        let online = n.online;
        let was_online = n.published.get("__online").cloned();
        // homeCore takes any state from a device as a sign it is up, so an
        // offline node says nothing more (its count of devices heard still
        // falls as they age out) until it is back.
        if online != Some(false) {
            Self::send_changes(&self.publisher, &hc_id, &mut n.published, a).await;
        }
        if let Some(on) = online {
            if was_online != Some(json!(on)) {
                if let Err(e) = self.publisher.publish_availability(&hc_id, on).await {
                    warn!(hc_id, room, online = on, error = %e, "Could not mark the {room} node {} in homeCore: {e}. Tried again at its next update", if on { "online" } else { "offline" });
                } else if let Some(n) = self.nodes.get_mut(room) {
                    n.published.insert("__online".into(), json!(on));
                }
            }
        }
    }

    async fn publish_room(&mut self, room: &str) {
        let names: BTreeMap<String, String> = self
            .people
            .keys()
            .map(|id| (id.clone(), self.display_name(id)))
            .collect();
        let follow = self.doc.rooms.get(room).is_some_and(|r| r.follow);
        let Some(r) = self.rooms.get_mut(room) else {
            return;
        };
        if !r.registered {
            return;
        }
        let occupants: Vec<String> = r
            .present
            .iter()
            .map(|(id, _)| names.get(id).cloned().unwrap_or_else(|| id.clone()))
            .collect();
        let mut a = Map::new();
        a.insert("occupied".into(), json!(!r.present.is_empty()));
        a.insert("occupancy_count".into(), json!(r.present.len()));
        a.insert("occupants".into(), json!(occupants));
        a.insert("active_person".into(), json!(r.holder));
        a.insert(
            "active_person_name".into(),
            json!(r
                .holder
                .as_ref()
                .map(|h| names.get(h).cloned().unwrap_or_else(|| h.clone()))),
        );
        a.insert("active_since".into(), json!(r.holder_since.map(iso)));
        a.insert("scenes_follow".into(), json!(follow));
        a.insert("last_scene".into(), json!(r.last_scene));
        a.insert("last_scene_at".into(), json!(r.last_scene_at.map(iso)));
        a.insert("scene_error".into(), json!(r.scene_error));
        a.insert("last_rotation".into(), json!(r.last_rotation));
        a.insert(
            "last_rotation_at".into(),
            json!(r.last_rotation_at.map(iso)),
        );
        a.insert("rotation_error".into(), json!(r.rotation_error));
        let hc_id = r.hc_id.clone();
        Self::send_changes(&self.publisher, &hc_id, &mut r.published, a).await;
    }

    // -----------------------------------------------------------------------
    // Commands to a node's device
    // -----------------------------------------------------------------------

    async fn on_command(&mut self, hc_id: &str, cmd: &Value) {
        let action = cmd
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("unnamed")
            .to_string();
        let node = self
            .nodes
            .iter()
            .find(|(_, n)| n.hc_id == hc_id)
            .map(|(r, _)| r.clone());
        let room = self
            .rooms
            .iter()
            .find(|(_, r)| r.hc_id == hc_id)
            .map(|(r, _)| r.clone());
        let result = match (node, room) {
            (Some(node), _) => self.node_command(&node, cmd).await,
            (None, Some(room)) => self.room_command(&room, cmd, Utc::now()).await,
            (None, None) => Err("Only a node or a room takes commands".to_string()),
        };
        let said = match &result {
            Ok(()) => CommandResult::ok(),
            Err(e) => CommandResult::failed("rejected", e.as_str()),
        }
        .for_command(cmd);
        if let Err(e) = self.publisher.publish_command_result(hc_id, &said).await {
            warn!(hc_id, action, error = %e, "Could not send homeCore the result of the {action} command to {hc_id}: {e}. The sender waits until homeCore gives up on it");
        }
        if let Err(e) = &result {
            warn!(hc_id, action, error = %e, "Refused the {action} command to {hc_id}: {e}. The sender is told why");
        }
    }

    /// What an automation asks of a room: run its scene, stop or start
    /// following, hold or release.
    async fn room_command(
        &mut self,
        room: &str,
        cmd: &Value,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let action = cmd.get("action").and_then(Value::as_str).ok_or(
            "A room takes an action: run_scene, stop_following, start_following, hold or release",
        )?;
        let name = self.node_name(room);
        match action {
            "run_scene" => {
                let setup = self
                    .doc
                    .rooms
                    .get(room)
                    .ok_or_else(|| format!("{name} has no scenes chosen"))?;
                let who = self.rooms.get(room).and_then(|r| r.holder.clone());
                let scene = periods::scene_for(
                    &setup.scenes,
                    setup.empty_scene.as_ref(),
                    &setup.by_period,
                    self.period.as_deref(),
                    who.as_deref(),
                )
                .map(str::to_string);
                let rotation = periods::rotation_for(
                    &setup.rotations,
                    setup.empty_rotation.as_ref(),
                    &setup.by_period,
                    self.period.as_deref(),
                    who.as_deref(),
                )
                .map(str::to_string);
                if scene.is_none() && rotation.is_none() {
                    return Err(format!(
                        "{name} has no scene or rotation for who is there at this time of day"
                    ));
                }
                info!(room, ?scene, ?rotation, "An automation asked {room} to run its scene; running the scene and rotation for who is there at this time of day");
                if let Some(r) = self.rooms.get_mut(room) {
                    r.held = false;
                }
                self.run_choice(room, scene, rotation);
            }
            "stop_following" | "start_following" => {
                let on = action == "start_following";
                let setup = self.doc.rooms.entry(room.to_string()).or_default();
                let changed = setup.follow != on;
                if changed {
                    setup.follow = on;
                    self.save()
                        .map_err(|e| format!("The change couldn't be saved: {e}"))?;
                    info!(
                        room,
                        on,
                        "An automation {} scenes following the people in {room}",
                        if on { "started" } else { "stopped" }
                    );
                }
                // Started again: the room takes its scene for who is there.
                // Already following, nothing changes (run_scene re-runs it).
                if on && changed {
                    let holder = self.rooms.get(room).and_then(|r| r.holder.clone());
                    self.follow(room, holder.as_deref(), now);
                }
                if !on {
                    if let Some(r) = self.rooms.get_mut(room) {
                        r.pending_rotation = None;
                    }
                }
                self.publish_room(room).await;
            }
            "hold" | "release" => {
                let r = self
                    .rooms
                    .get_mut(room)
                    .ok_or_else(|| format!("{name} isn't known yet"))?;
                r.held = action == "hold";
                info!(
                    room,
                    held = r.held,
                    "{room} was {} by a command: its scene {} with who comes and goes",
                    if r.held { "held" } else { "released" },
                    if r.held {
                        "no longer changes"
                    } else {
                        "changes again"
                    }
                );
                self.publish_room(room).await;
            }
            other => return Err(format!("A room can't {other}")),
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // The lists automations choose from, and the time of day's device
    // -----------------------------------------------------------------------

    /// When the rooms, people or times of day change, the devices that
    /// offer them as choices are registered again with the new lists.
    async fn refresh_choices(&mut self) {
        let mut rooms: Vec<(String, String)> = self
            .nodes
            .keys()
            .map(|r| (r.clone(), self.node_name(r)))
            .collect();
        rooms.sort();
        if rooms != self.room_choices {
            self.room_choices = rooms;
            let ids: Vec<String> = self
                .people
                .iter()
                .filter(|(_, p)| p.registered)
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                self.register_person(&id).await;
            }
        }
        let mut people: Vec<(String, String)> = self
            .people
            .keys()
            .map(|id| (id.clone(), self.display_name(id)))
            .collect();
        people.sort();
        if people != self.people_choices {
            self.people_choices = people;
            let rooms: Vec<String> = self
                .rooms
                .iter()
                .filter(|(_, r)| r.registered)
                .map(|(room, _)| room.clone())
                .collect();
            for room in rooms {
                self.register_room(&room).await;
            }
        }
        let periods: Vec<(String, String)> = self
            .doc
            .periods
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        if self.period_choices.as_ref() != Some(&periods) {
            if self.tod_hc_id.is_empty() {
                self.tod_hc_id = plugin_sdk_rs::local_id(&["time_of_day"])
                    .and_then(|l| self.publisher.device_id(&l).ok())
                    .unwrap_or_default();
            }
            if self.tod_hc_id.is_empty() {
                return;
            }
            let tod = self.tod_hc_id.clone();
            if self
                .register(
                    &tod,
                    "Time of day",
                    "sensor",
                    schema::time_of_day(&periods),
                    false,
                )
                .await
            {
                self.period_choices = Some(periods);
                self.tod_published.clear();
            }
        }
    }

    /// A room's device again, with the current list of people.
    async fn register_room(&mut self, room: &str) {
        let Some(r) = self
            .rooms
            .get(room)
            .map(|r| r.hc_id.clone())
            .filter(|r| !r.is_empty())
        else {
            return;
        };
        let name = self.node_name(room);
        let ok = self
            .register(
                &r,
                &name,
                "occupancy_sensor",
                schema::room(&self.people_choices),
                true,
            )
            .await;
        if let Some(rs) = self.rooms.get_mut(room) {
            rs.registered = ok;
            rs.published.clear();
        }
        self.publish_room(room).await;
    }

    async fn publish_time_of_day(&mut self) {
        if self.tod_hc_id.is_empty() || self.period_choices.is_none() {
            return;
        }
        let name = self.period.as_ref().map(|id| {
            self.doc
                .periods
                .iter()
                .find(|p| &p.id == id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| id.clone())
        });
        let mut a = Map::new();
        a.insert("period".into(), json!(self.period));
        a.insert("period_name".into(), json!(name));
        let hc_id = self.tod_hc_id.clone();
        Self::send_changes(&self.publisher, &hc_id, &mut self.tod_published, a).await;
    }

    /// A command for a node: a setting, or restart, update, enroll.
    async fn node_command(&mut self, room: &str, cmd: &Value) -> Result<(), String> {
        let Some(obj) = cmd.as_object() else {
            return Err("A command is a JSON object".into());
        };
        let mut sends: Vec<(String, String)> = Vec::new();
        // The live settings among them, by attribute, to see them echoed back.
        let mut pending: Vec<(String, Value)> = Vec::new();
        // Some(true) to start enrolling, Some(false) to stop, once sent.
        let mut enroll: Option<bool> = None;
        if let Some(action) = obj.get("action").and_then(Value::as_str) {
            let payload = match action {
                "restart" => ("restart", "PRESS".to_string()),
                "update" => ("update", "PRESS".to_string()),
                "enroll" => (
                    "enroll",
                    obj.get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| "PRESS".into()),
                ),
                "cancel_enroll" => ("cancelEnroll", "PRESS".to_string()),
                other => return Err(format!("A node can't {other}")),
            };
            enroll = matches!(action, "enroll" | "cancel_enroll").then_some(action == "enroll");
            sends.push((payload.0.to_string(), payload.1));
        }
        for (k, v) in obj {
            if k == "action" || k == "name" || k.starts_with('_') || k == "correlation_id" {
                continue;
            }
            let s =
                NodeSetting::by_attr(k).ok_or_else(|| format!("{k} isn't a setting of a node"))?;
            let text = s.write(v)?;
            // As the node will hold it (3 sent is 3.0 read back), so a value
            // it already runs compares equal below.
            pending.push((
                s.attr.to_string(),
                s.read(&text).unwrap_or_else(|| v.clone()),
            ));
            sends.push((s.key.to_string(), text));
        }
        if sends.is_empty() {
            return Err("Nothing to do".into());
        }
        if !pending.is_empty()
            && self
                .nodes
                .get(room)
                .is_some_and(|n| n.online == Some(false))
        {
            return Err(format!(
                "The {room} node is offline, so it can't take settings now; send them once it is back"
            ));
        }
        if !espresense::topic_safe(room) {
            return Err("This node's name can't be written to".into());
        }
        for (key, payload) in sends {
            debug!(room, key, payload, "To the node");
            self.publisher
                .publish_topic(
                    &espresense::set_topic(room, &key),
                    payload.as_bytes(),
                    false,
                )
                .await
                .map_err(|e| format!("Couldn't send it to the node: {e:#}"))?;
        }
        let now = Utc::now();
        if let Some(n) = self.nodes.get_mut(room) {
            for (attr, v) in pending {
                // A value it already runs may not be echoed again: nothing to wait for.
                if n.settings.get(&attr) == Some(&v) {
                    continue;
                }
                n.unconfirmed.insert(attr, Pending::new(v, now));
            }
        }
        match enroll {
            Some(true) => self.enrolling = Some((room.to_string(), Utc::now())),
            Some(false) => self.enrolling = None,
            None => {}
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Times of day
    // -----------------------------------------------------------------------

    /// Follow the day mode (for the sun) and every mode a period follows.
    async fn follow_modes(&mut self) {
        let wanted: Vec<String> = std::iter::once(DAY_MODE.to_string())
            .chain(self.doc.periods.iter().filter_map(|p| p.mode.clone()))
            .filter(|m| !self.followed.contains(m))
            .collect();
        for id in wanted {
            match self.publisher.subscribe_state(&id).await {
                Ok(()) => {
                    self.followed.insert(id);
                }
                Err(e) => {
                    warn!(id, error = %e, "Couldn't follow the homeCore mode {id} (used for the times of day): {e}. Tried again when the times of day are next saved or the plugin restarts")
                }
            }
        }
    }

    fn on_device_state(&mut self, id: &str, state: &Value) {
        if id == DAY_MODE {
            let t = |k: &str| {
                state
                    .get(k)
                    .and_then(Value::as_str)
                    .and_then(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").ok())
            };
            if let (Some(rise), Some(set)) = (t("sunrise_today"), t("sunset_today")) {
                self.sun = Some(periods::Sun { rise, set });
            }
        }
        if let Some(on) = state.get("on").and_then(Value::as_bool) {
            if on {
                self.modes_on.insert(id.to_string());
            } else {
                self.modes_on.remove(id);
            }
        }
    }

    /// The period now; when it changes, the rooms that follow it take its
    /// scenes.
    fn check_period(&mut self, now: DateTime<Utc>) {
        let local = periods::judged_at(&mut self.local_high, hc_time::now_local().naive_local());
        let period = periods::current(&self.doc.periods, local, self.sun, &self.modes_on)
            .map(|p| p.id.clone());
        if self.period_known && period == self.period {
            return;
        }
        let first = !self.period_known;
        self.period_known = true;
        let name = |id: &Option<String>| {
            id.as_ref().map(|i| {
                self.doc
                    .periods
                    .iter()
                    .find(|p| &p.id == i)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| i.clone())
            })
        };
        info!(
            from = ?name(&self.period),
            to = ?name(&period),
            "The time of day is now {} (was {}), by the clock, the sun and homeCore's modes",
            name(&period).unwrap_or_else(|| "none".to_string()),
            name(&self.period).unwrap_or_else(|| "none".to_string())
        );
        self.period = period;
        // The first look at the clock isn't a change, and nothing runs until
        // the plugin knows who is where.
        if first || now - self.started < Duration::seconds(WARMUP_SECS) {
            return;
        }
        let rooms: Vec<String> = self.rooms.keys().cloned().collect();
        for room in rooms {
            self.period_changed(&room);
        }
    }

    fn period_changed(&mut self, room: &str) {
        let Some(on_change) = self
            .doc
            .rooms
            .get(room)
            .filter(|s| s.follow)
            .map(|s| s.on_change)
        else {
            return;
        };
        let Some(state) = self.rooms.get(room) else {
            return;
        };
        let holder = state.holder.clone();
        let held = state.held;
        // The period's rotation, when it isn't the one playing.
        let rotation = self
            .rotation_now(room, holder.as_deref())
            .filter(|r| state.last_rotation.as_deref() != Some(r.as_str()));
        let scene = self
            .scene_now(room, holder.as_deref())
            .filter(|s| state.last_scene.as_deref() != Some(s.as_str()));
        let Some(scene) = scene else {
            // No new scene: a new rotation plays by itself, as a scene would.
            if let Some(rotation) = rotation {
                if on_change != OnChange::OnArrival && !held {
                    self.play(room, rotation);
                }
            }
            return;
        };
        let Some(state) = self.rooms.get(room) else {
            return;
        };
        let settled = state
            .settled
            .clone()
            .filter(|(s, _)| state.last_scene.as_ref() == Some(s))
            .map(|(_, d)| d);
        match (on_change, state.held, state.last_scene.clone()) {
            (OnChange::OnArrival, ..) => {}
            (_, true, _) => {
                debug!(
                    room,
                    "Held as it is, by hand or by an automation; the period's scene waits"
                )
            }
            (OnChange::Follow, false, _) | (OnChange::UnlessChanged, false, None) => {
                self.run_choice(room, Some(scene), rotation)
            }
            (OnChange::UnlessChanged, false, Some(_)) => match settled {
                Some(devices) => self.check_by_hand(room, devices, scene),
                // How it left them was never read: it can't be told.
                None => self.run_choice(room, Some(scene), rotation),
            },
        }
    }

    /// A moment after a room's scene ran, how it left the devices; it comes
    /// back as [`Input::Settled`].
    fn read_settled(&self, room: &str, scene: &str) {
        let Some(a) = self.api.borrow().clone().filter(|a| {
            ["scenes:read", "devices:read"]
                .iter()
                .all(|s| a.scopes.iter().any(|x| x == s))
        }) else {
            return;
        };
        let tx = self.tx.clone();
        let http = self.http.clone();
        let (room, scene) = (room.to_string(), scene.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(SETTLE_SECS)).await;
            match settled(&http, &a, &scene).await {
                Ok(devices) => {
                    let _ = tx
                        .send(Input::Settled {
                            room,
                            scene,
                            devices,
                        })
                        .await;
                }
                Err(e) => {
                    warn!(room, scene, error = %e, "Couldn't read how the scene {scene} left the devices in {room}: {e}. A change by hand there won't be noticed until its next scene")
                }
            }
        });
    }

    /// Whether the room's devices are still as its last scene left them,
    /// off the loop; the answer comes back as [`Input::HandChecked`].
    fn check_by_hand(&self, room: &str, devices: Settled, scene: String) {
        let access = self.api.borrow().clone();
        let tx = self.tx.clone();
        let http = self.http.clone();
        let room = room.to_string();
        tokio::spawn(async move {
            let changed = match access {
                Some(a) => match changed_since(&http, &a, &devices).await {
                    Ok(c) => Some(c),
                    Err(e) => {
                        warn!(room, error = %e, "Couldn't tell whether {room} was changed by hand since its scene: {e}. Taken as unchanged, so the new time of day's scene runs");
                        None
                    }
                },
                None => None,
            };
            let _ = tx
                .send(Input::HandChecked {
                    room,
                    scene,
                    changed,
                })
                .await;
        });
    }

    fn on_hand_checked(&mut self, room: &str, scene: String, changed: Option<bool>) {
        if changed == Some(true) {
            info!(
                room,
                "{room} was changed by hand since its scene {scene}; left as it is for the new time of day, and held"
            );
            if let Some(r) = self.rooms.get_mut(room) {
                r.held = true;
            }
            return;
        }
        // Unchanged, or it couldn't be told: the period's scene, if it is
        // still the one wanted (people may have come or gone, or the room
        // been held or stopped following, while the devices were read).
        let Some(state) = self.rooms.get(room) else {
            return;
        };
        let holder = state.holder.clone();
        if state.held || self.scene_now(room, holder.as_deref()).as_deref() != Some(scene.as_str())
        {
            debug!(
                room,
                scene, "The room changed while it was checked; its scene is left"
            );
            return;
        }
        let rotation = self
            .rotation_now(room, holder.as_deref())
            .filter(|r| state.last_rotation.as_deref() != Some(r.as_str()));
        self.run_choice(room, Some(scene), rotation);
    }

    async fn set_periods(&mut self, cmd: &Value, now: DateTime<Utc>) -> Result<Value, String> {
        let periods: Vec<periods::Period> =
            serde_json::from_value(cmd.get("periods").cloned().unwrap_or(Value::Null))
                .map_err(|e| format!("The times of day aren't right: {e}"))?;
        let periods: Vec<periods::Period> = periods
            .into_iter()
            .map(|mut p| {
                p.name = p.name.trim().to_string();
                p
            })
            .collect();
        periods::check(&periods)?;
        // Rooms' scenes for a period that is gone go with it.
        let ids: HashSet<&str> = periods.iter().map(|p| p.id.as_str()).collect();
        for setup in self.doc.rooms.values_mut() {
            setup.by_period.retain(|id, _| ids.contains(id.as_str()));
        }
        self.doc.periods = periods;
        self.save()?;
        self.follow_modes().await;
        self.check_period(now);
        Ok(json!({ "period": self.period }))
    }

    // -----------------------------------------------------------------------
    // The devices it names, for homeCore (`device_references`)
    // -----------------------------------------------------------------------

    /// The homeCore modes the times of day follow: the only devices of
    /// another owner this plugin keeps by id. Only those in `device_ids`,
    /// when given.
    fn device_references(&self, cmd: &Value) -> Value {
        let only: Option<Vec<&str>> = cmd
            .get("device_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect());
        let references = periods::references(&self.doc.periods, only.as_deref());
        json!({ "references": references })
    }

    /// Have every time of day that follows the mode `from` follow `to`
    /// (homeCore's `replace_device_reference`), or with `dry_run` say what
    /// that would do. Only another of homeCore's modes is taken.
    async fn replace_device_reference(
        &mut self,
        cmd: &Value,
        now: DateTime<Utc>,
    ) -> Result<Value, String> {
        let arg = |k: &str| cmd.get(k).and_then(Value::as_str).unwrap_or_default();
        let (from, to) = (arg("from").to_string(), arg("to").to_string());
        if from.is_empty() || to.is_empty() || from == to {
            return Err("Which devices? Two different ids, `from` and `to`".into());
        }
        let dry_run = cmd.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        let before = self.doc.periods.clone();
        let mut places = periods::replace_mode(&mut self.doc.periods, &from, &to, dry_run);
        let refused = places.iter().find(|p| p["result"] == json!("refused"));
        if let Some(why) = refused.and_then(|p| p["reason"].as_str()) {
            warn!(from, to, "Not following {to} in place of the mode {from} for the times of day: {why}. They keep {from}; choose a mode on the Times of day page");
        }
        if self.doc.periods != before {
            if let Err(e) = self.save() {
                // Not kept, so not done: as it was, and each place says why.
                self.doc.periods = before;
                for place in &mut places {
                    place["result"] = json!("refused");
                    place["reason"] = json!(e);
                }
                return Ok(json!({ "places": places }));
            }
            info!(from, to, "The times of day that followed the mode {from} now follow {to}, as homeCore asked when the device was replaced");
            // Whether the new mode is on, as homeCore has it, until it says so.
            self.modes_on.remove(&from);
            if cmd["to_device"]["attributes"]["on"] == json!(true) {
                self.modes_on.insert(to.clone());
            }
            self.follow_modes().await;
            self.check_period(now);
        }
        Ok(json!({ "places": places }))
    }

    // -----------------------------------------------------------------------
    // The page's actions
    // -----------------------------------------------------------------------

    async fn on_action(&mut self, cmd: &Value, now: DateTime<Utc>) -> Value {
        let action = cmd
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let r: Result<Value, String> = match action {
            "status" => Ok(self.status(now)),
            "readings" => self.readings(cmd, now),
            "track" => self.track(cmd).await,
            "untrack" => self.untrack(cmd, now).await,
            "rename" => self.rename(cmd).await,
            "set_room" => self.set_room(cmd, now).await,
            "calibrate" => self.calibrate(cmd).await,
            "node_command" => {
                let room = cmd
                    .get("room")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !self.nodes.contains_key(&room) {
                    Err("No such node".into())
                } else {
                    let c = cmd.get("command").cloned().unwrap_or(Value::Null);
                    self.node_command(&room, &c).await.map(|_| json!({}))
                }
            }
            "forget_node" => self.forget_node(cmd).await,
            "set_periods" => self.set_periods(cmd, now).await,
            "device_references" => Ok(self.device_references(cmd)),
            "replace_device_reference" => self.replace_device_reference(cmd, now).await,
            _ => Err(format!("Unknown action {action}")),
        };
        match r {
            Ok(mut v) => {
                v["status"] = json!("ok");
                v
            }
            Err(e) => json!({ "status": "error", "error": e }),
        }
    }

    fn save(&mut self) -> Result<(), String> {
        if self
            .notices
            .current()
            .iter()
            .any(|n| n.code == "setup_unreadable")
        {
            let e = "The saved setup couldn't be read at start, so nothing is saved over it";
            warn!(path = %self.store.path().display(), "{e}: this change is kept only until the plugin restarts. Fix or remove {} and restart the plugin", self.store.path().display());
            return Err(e.into());
        }
        self.store.save(&self.doc).map_err(|e| {
            warn!(path = %self.store.path().display(), error = %e, "Could not save the people and rooms to {}: {e}. The change is kept only until the plugin restarts", self.store.path().display());
            format!("Couldn't save: {e}")
        })
    }

    fn id_arg(cmd: &Value) -> Result<String, String> {
        cmd.get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|i| espresense::topic_safe(i))
            .map(str::to_string)
            .ok_or_else(|| "Which device? (`id`)".to_string())
    }

    async fn track(&mut self, cmd: &Value) -> Result<Value, String> {
        let id = Self::id_arg(cmd)?;
        let name = cmd
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let name = if name.is_empty() {
            self.nearby
                .get(&id)
                .and_then(|n| n.name.clone())
                .unwrap_or_default()
        } else {
            name
        };
        self.doc.ignored.remove(&id);
        self.doc.tracked.insert(id.clone(), Tracked { name });
        self.save()?;
        self.nearby.remove(&id);
        self.person_entry(&id);
        self.register_person(&id).await;
        Ok(json!({ "device_id": self.people.get(&id).map(|p| p.hc_id.clone()) }))
    }

    async fn untrack(&mut self, cmd: &Value, now: DateTime<Utc>) -> Result<Value, String> {
        let id = Self::id_arg(cmd)?;
        self.doc.tracked.remove(&id);
        if self.configs.contains_key(&id) {
            self.doc.ignored.insert(id.clone());
        }
        self.save()?;
        // Also takes it out of the rooms' setups.
        self.drop_person(&id, now).await;
        Ok(json!({}))
    }

    async fn rename(&mut self, cmd: &Value) -> Result<Value, String> {
        let id = Self::id_arg(cmd)?;
        if !self.is_tracked(&id) {
            return Err("Not a tracked device".into());
        }
        let name = cmd
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        self.doc.tracked.entry(id.clone()).or_default().name = name;
        self.save()?;
        self.register_person(&id).await;
        let rooms: Vec<String> = self.rooms.keys().cloned().collect();
        for room in rooms {
            self.publish_room(&room).await;
        }
        Ok(json!({}))
    }

    async fn set_room(&mut self, cmd: &Value, now: DateTime<Utc>) -> Result<Value, String> {
        let room = cmd
            .get("room")
            .and_then(Value::as_str)
            .filter(|r| self.nodes.contains_key(*r) || self.doc.rooms.contains_key(*r))
            .ok_or_else(|| "Which room? (`room`)".to_string())?
            .to_string();
        let setup: RoomSetup =
            serde_json::from_value(cmd.get("setup").cloned().unwrap_or(Value::Null))
                .map_err(|e| format!("The room's setup isn't right: {e}"))?;
        if let Some(stranger) = setup
            .ranking
            .ranks
            .iter()
            .chain(setup.ranking.overrides.iter())
            .chain(setup.scenes.keys())
            .chain(setup.rotations.keys())
            .chain(setup.by_period.values().flat_map(|p| p.scenes.keys()))
            .chain(setup.by_period.values().flat_map(|p| p.rotations.keys()))
            .find(|id| !self.is_tracked(id))
        {
            return Err(format!("{stranger} isn't tracked"));
        }
        let mut setup = setup;
        setup
            .by_period
            .retain(|id, _| self.doc.periods.iter().any(|p| &p.id == id));
        self.doc.rooms.insert(room.clone(), setup);
        self.save()?;
        // The new ranking may change who holds it now (and a newly
        // following room takes its holder's scene).
        let before = self.rooms.get(&room).and_then(|r| r.holder.clone());
        self.reassign(&room, now).await;
        let after = self.rooms.get(&room).and_then(|r| r.holder.clone());
        let follows_now = cmd
            .get("apply_now")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if before == after && follows_now {
            self.follow(&room, after.as_deref(), now);
        }
        self.publish_room(&room).await;
        Ok(json!({}))
    }

    /// A device's 1 m signal, kept by the nodes: ESPresense's own config for
    /// it, its name and id kept.
    async fn calibrate(&mut self, cmd: &Value) -> Result<Value, String> {
        let id = Self::id_arg(cmd)?;
        let rssi = cmd
            .get("rssi_at_1m")
            .and_then(Value::as_f64)
            .filter(|r| (-100.0..=-10.0).contains(r))
            .ok_or_else(|| "rssi_at_1m is a signal from -100 to -10 dBm".to_string())?;
        // Only a device this plugin knows: a typo would otherwise put a
        // config on every node for a device that doesn't exist.
        if !self.is_tracked(&id)
            && !self.configs.contains_key(&id)
            && !self.nearby.contains_key(&id)
        {
            return Err(format!("{id} isn't a device the nodes have seen"));
        }
        let mut config = self
            .configs
            .get(&id)
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        // `id` in ESPresense's config is the alias the nodes report it
        // under: an enrolled phone's, kept; the device's own id otherwise.
        if config
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|a| a.trim().is_empty())
        {
            config["id"] = json!(id);
        }
        if config.get("name").is_none() {
            config["name"] = json!(self.display_name(&id));
        }
        config["rssi@1m"] = json!(rssi.round() as i64);
        // A phone 1 m from a node is about -55 to -70 dBm. Much louder and its
        // distances read too long, so nodes stop reporting it past their reach.
        if !(-80.0..=-50.0).contains(&rssi) {
            warn!(
                id = %id,
                rssi_at_1m = rssi,
                "Calibrated {id} at {rssi:.0} dBm at 1 m, outside the usual -55 to -70 for a phone at 1 m; \
                 its distances will read {} and rooms may lose it. Calibrate it again held 1 m from a node",
                if rssi > -50.0 { "too long" } else { "too short" }
            );
        }
        self.own_configs.insert(id.clone(), Utc::now());
        self.publisher
            .publish_topic(
                &espresense::config_topic(&id),
                config.to_string().as_bytes(),
                true,
            )
            .await
            .map_err(|e| format!("Couldn't send it to the nodes: {e:#}"))?;
        Ok(json!({ "config": config }))
    }

    /// A node that is gone (renamed, or taken down): its device goes, and so
    /// do the retained messages it left.
    async fn forget_node(&mut self, cmd: &Value) -> Result<Value, String> {
        let room = cmd
            .get("room")
            .and_then(Value::as_str)
            .filter(|r| espresense::topic_safe(r))
            .ok_or_else(|| "Which node? (`room`)".to_string())?
            .to_string();
        if self.nodes.get(&room).and_then(|n| n.online) == Some(true) {
            return Err("This node is online; rename or unplug it first".into());
        }
        let Some(node) = self.nodes.remove(&room) else {
            return Err("No such node".into());
        };
        if self.doc.nodes.remove(&room) {
            let _ = self.save();
        }
        let room_dev = self.rooms.remove(&room);
        for hc_id in [Some(node.hc_id), room_dev.map(|r| r.hc_id)]
            .into_iter()
            .flatten()
        {
            if let Err(e) = self
                .publisher
                .unregister_device(self.publisher.plugin_id(), &hc_id)
                .await
            {
                warn!(hc_id, room, error = %e, "Could not remove {hc_id} from homeCore while forgetting the {room} node: {e}. Remove it in homeCore, or it is cleared at the next start");
            }
        }
        let mut keys: BTreeSet<String> = ["status", "name", "update_error", "telemetry"]
            .into_iter()
            .map(str::to_string)
            .collect();
        keys.extend(espresense::NODE_SETTINGS.iter().map(|s| s.key.to_string()));
        keys.extend(node.keys.iter().cloned());
        info!(room, cleared = keys.len(), "Forgetting the ESPresense node in {room}, as asked: removing its devices and clearing {} retained messages it left on the broker", keys.len());
        for key in keys {
            let topic = format!("{}/rooms/{room}/{key}", espresense::BRANCH);
            if let Err(e) = self.publisher.publish_topic(&topic, b"", true).await {
                warn!(topic, room, error = %e, "Could not clear {topic}, left on the broker by the forgotten {room} node: {e}. It stays on the broker until cleared by hand");
            }
        }
        for p in self.people.values_mut() {
            p.locator.forget_room(&room);
            p.signal.remove(&room);
            p.samples.remove(&room);
        }
        self.notices.clear(&format!("configs_missing_{room}"));
        if self.enrolling.as_ref().is_some_and(|(r, _)| r == &room) {
            self.enrolling = None;
        }
        Ok(json!({}))
    }

    /// What tuning needs: each person's average signal at each node over a
    /// window, how often their room changed, and each node's settings and
    /// the ones it hasn't confirmed.
    fn readings(&self, cmd: &Value, now: DateTime<Utc>) -> Result<Value, String> {
        let window = readings::window(cmd.get("window_secs"));
        let only = cmd.get("id").and_then(Value::as_str);
        if let Some(id) = only {
            if !self.people.contains_key(id) {
                return Err(format!("No one tracked is {id}"));
            }
        }
        let fresh = |p: &Person| -> BTreeMap<String, f64> {
            p.locator
                .fresh(now, &self.tuning)
                .into_iter()
                .map(|(r, d)| (r.to_string(), round1(d)))
                .collect()
        };
        let people: Vec<Value> = self
            .people
            .iter()
            .filter(|(id, _)| only.is_none_or(|o| o == id.as_str()))
            .map(|(id, p)| {
                let distances = fresh(p);
                let nodes: BTreeMap<&String, Value> = p
                    .samples
                    .iter()
                    .filter_map(|(room, s)| {
                        let w = s.summary(now, window)?;
                        let last = p.signal.get(room).map(|(_, _, at)| iso(*at));
                        Some((
                            room,
                            json!({
                                "avg_rssi": round1(w.avg),
                                "min": round1(w.min),
                                "max": round1(w.max),
                                "count": w.count,
                                "distance_m": distances.get(room.as_str()),
                                "last_heard": last,
                            }),
                        ))
                    })
                    .collect();
                json!({
                    "id": id,
                    "name": self.display_name(id),
                    "room": p.locator.room,
                    "rssi_at_1m": self.configs.get(id).and_then(|c| c.get("rssi@1m")).cloned(),
                    "moves_last_hour": p.moves.last_hour(now),
                    "nodes": nodes,
                })
            })
            .collect();
        let nodes: Vec<Value> = self
            .nodes
            .iter()
            .map(|(room, n)| {
                json!({
                    "room": room,
                    "online": n.online,
                    "uptime_s": n.uptime_s,
                    "settings": n.settings,
                    "unconfirmed": n.unconfirmed.iter().map(|(k, p)| p.view(k, now)).collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(json!({
            "window_secs": window,
            "tuning": {
                "timeout_secs": self.tuning.timeout.num_seconds(),
                "stay_secs": self.tuning.stay.num_seconds(),
                "away_secs": self.tuning.away.num_seconds(),
                "switch_margin_m": self.tuning.margin_m,
                "switch_hold_secs": self.tuning.hold.num_seconds(),
                "edge_timeout_secs": self.tuning.edge.num_seconds(),
                "smoothing_secs": self.tuning.smooth.num_seconds(),
            },
            "people": people,
            "nodes": nodes,
        }))
    }

    /// Everything, for the page.
    fn status(&self, now: DateTime<Utc>) -> Value {
        let nodes: Vec<Value> = self
            .nodes
            .iter()
            .map(|(room, n)| {
                json!({
                    "room": room,
                    "name": self.node_name(room),
                    "device_id": n.hc_id,
                    "online": n.online,
                    "firmware": n.firmware,
                    "ip": n.ip,
                    "uptime_s": n.uptime_s,
                    "free_heap": n.free_heap,
                    "update_error": n.update_error,
                    "devices_heard": n.heard.len(),
                    "settings": n.settings,
                    "unconfirmed": n.unconfirmed.iter().map(|(k, p)| p.view(k, now)).collect::<Vec<_>>(),
                    "missing_configs": n.pairing_missing.iter().map(|id| self.config_name(id)).collect::<Vec<_>>(),
                    "configs_error": n.pairing_error,
                })
            })
            .collect();
        let people: Vec<Value> = self
            .people
            .iter()
            .map(|(id, p)| {
                let signal: BTreeMap<&String, Value> = p
                    .signal
                    .iter()
                    .filter(|(_, (_, _, at))| now - *at <= Duration::seconds(HEARD_SECS))
                    .map(|(r, (rssi, at1m, at))| {
                        (
                            r,
                            json!({ "rssi": rssi, "rssi_at_1m": at1m, "at": iso(*at) }),
                        )
                    })
                    .collect();
                let distances: BTreeMap<&str, f64> = p
                    .locator
                    .fresh(now, &self.tuning)
                    .into_iter()
                    .map(|(r, d)| (r, round1(d)))
                    .collect();
                json!({
                    "id": id,
                    "name": self.display_name(id),
                    "kind": espresense::id_kind(id),
                    "device_id": p.hc_id,
                    "enrolled": self.configs.contains_key(id),
                    "by_hand": self.doc.tracked.contains_key(id),
                    "room": p.locator.room,
                    "distance_m": p.locator.distance(&self.tuning).map(round1),
                    "distances": distances,
                    "home": p.locator.home(now, &self.tuning),
                    "last_seen": p.locator.last_seen().map(iso),
                    "signal": signal,
                    "rssi_at_1m": self.configs.get(id).and_then(|c| c.get("rssi@1m")).cloned(),
                })
            })
            .collect();
        let rooms: Vec<Value> = self
            .rooms
            .iter()
            .map(|(room, r)| {
                json!({
                    "room": room,
                    "name": self.node_name(room),
                    "device_id": r.hc_id,
                    "present": r.present.iter().map(|(id, since)| json!({ "id": id, "since": iso(*since) })).collect::<Vec<_>>(),
                    "holder": r.holder,
                    "holder_since": r.holder_since.map(iso),
                    "last_scene": r.last_scene,
                    "last_scene_at": r.last_scene_at.map(iso),
                    "scene_error": r.scene_error,
                    "last_rotation": r.last_rotation,
                    "last_rotation_at": r.last_rotation_at.map(iso),
                    "rotation_error": r.rotation_error,
                    "held": r.held,
                    "setup": self.doc.rooms.get(room).cloned().unwrap_or_default(),
                })
            })
            .collect();
        let mut nearby: Vec<(&String, &Nearby)> = self.nearby.iter().collect();
        nearby.sort_by(|a, b| a.1.distance.total_cmp(&b.1.distance));
        let nearby: Vec<Value> = nearby
            .into_iter()
            .take(100)
            .map(|(id, n)| {
                json!({
                    "id": id,
                    "name": n.name,
                    "kind": espresense::id_kind(id),
                    "room": n.room,
                    "distance_m": round1(n.distance),
                    "last_seen": iso(n.at),
                })
            })
            .collect();
        json!({
            "configured": true,
            "nodes": nodes,
            "people": people,
            "rooms": rooms,
            "nearby": nearby,
            "ignored": self.doc.ignored,
            "last_enrolled": self.last_enrolled,
            "broker_port": self.broker_port,
            "periods": self.doc.periods,
            "period": self.period,
            "sun": self.sun.map(|s| json!({ "rise": s.rise.format("%H:%M").to_string(), "set": s.set.format("%H:%M").to_string() })),
            "scenes_access": self.api.borrow().as_ref().map(|a| a.scopes.iter().any(|s| s == "scenes:run")).unwrap_or(false),
            "tuning": {
                "timeout_secs": self.tuning.timeout.num_seconds(),
                "stay_secs": self.tuning.stay.num_seconds(),
                "away_secs": self.tuning.away.num_seconds(),
                "switch_margin_m": self.tuning.margin_m,
                "switch_hold_secs": self.tuning.hold.num_seconds(),
                "edge_timeout_secs": self.tuning.edge.num_seconds(),
                "smoothing_secs": self.tuning.smooth.num_seconds(),
            },
        })
    }
}

/// `GET` a path of homeCore's API with the plugin's key.
async fn api_get(http: &reqwest::Client, a: &ApiAccess, path: &[&str]) -> Result<Value, String> {
    let mut url = reqwest::Url::parse(&format!("{}/", a.url.trim_end_matches('/')))
        .map_err(|e| format!("homeCore's address is not a URL: {e}"))?;
    url.path_segments_mut()
        .map_err(|_| "homeCore's address can't take a path".to_string())?
        .pop_if_empty()
        .extend(path);
    let resp = http
        .get(url)
        .bearer_auth(&a.key)
        .send()
        .await
        .map_err(|e| format!("homeCore didn't answer: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "homeCore said {} for {}",
            resp.status(),
            path.join("/")
        ));
    }
    resp.json()
        .await
        .map_err(|e| format!("homeCore's answer couldn't be read: {e}"))
}

/// The devices `scene` sets, as they now report the settings it gave them.
/// A plugin's scene in it (actions only) has nothing to read.
async fn settled(http: &reqwest::Client, a: &ApiAccess, scene: &str) -> Result<Settled, String> {
    let s = api_get(http, a, &["scenes", scene]).await?;
    let mut out = Settled::new();
    let Some(states) = s.get("states").and_then(Value::as_object) else {
        return Ok(out);
    };
    for (device, set) in states {
        let Some(set) = set.as_object() else { continue };
        let keys: Vec<&String> = set.keys().filter(|k| k.as_str() != "actions").collect();
        if keys.is_empty() {
            continue;
        }
        let d = api_get(http, a, &["devices", device]).await?;
        let Some(now) = d.get("attributes").and_then(Value::as_object) else {
            continue;
        };
        let kept: Map<String, Value> = keys
            .into_iter()
            .filter_map(|k| now.get(k).map(|v| (k.clone(), v.clone())))
            .collect();
        if !kept.is_empty() {
            out.insert(device.clone(), kept);
        }
    }
    Ok(out)
}

/// Whether any device is no longer as `devices` says it was left.
async fn changed_since(
    http: &reqwest::Client,
    a: &ApiAccess,
    devices: &Settled,
) -> Result<bool, String> {
    for (device, was) in devices {
        let d = api_get(http, a, &["devices", device]).await?;
        let Some(now) = d.get("attributes").and_then(Value::as_object) else {
            continue;
        };
        if periods::changed(was, now) {
            debug!(device, "Changed since the scene ran");
            return Ok(true);
        }
    }
    Ok(false)
}

/// `POST /scenes/{id}/activate` with the plugin's key.
async fn activate_scene(http: &reqwest::Client, a: &ApiAccess, scene: &str) -> Result<(), String> {
    let mut url = reqwest::Url::parse(&format!("{}/", a.url.trim_end_matches('/')))
        .map_err(|e| format!("homeCore's address is not a URL: {e}"))?;
    url.path_segments_mut()
        .map_err(|_| "homeCore's address can't take a path".to_string())?
        .pop_if_empty()
        .extend(["scenes", scene, "activate"]);
    let resp = http
        .post(url)
        .bearer_auth(&a.key)
        .send()
        .await
        .map_err(|e| format!("homeCore didn't answer: {e}"))?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let body = resp.text().await.unwrap_or_default();
    let why = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| body.chars().take(200).collect());
    Err(match status.as_u16() {
        404 => "That scene no longer exists".to_string(),
        401 | 403 => format!("homeCore refused this plugin running scenes ({status})"),
        _ => format!("homeCore said {status}: {why}"),
    })
}

/// `POST /rotations/{id}/play` with the plugin's key: plays the rotation's
/// pick for now, as an automation's step does.
async fn play_rotation(http: &reqwest::Client, a: &ApiAccess, rotation: &str) -> Played {
    let mut url = match reqwest::Url::parse(&format!("{}/", a.url.trim_end_matches('/'))) {
        Ok(url) => url,
        Err(e) => return Played::Failed(format!("homeCore's address is not a URL: {e}")),
    };
    match url.path_segments_mut() {
        Ok(mut p) => {
            p.pop_if_empty().extend(["rotations", rotation, "play"]);
        }
        Err(()) => return Played::Failed("homeCore's address can't take a path".into()),
    }
    let resp = match http.post(url).bearer_auth(&a.key).send().await {
        Ok(r) => r,
        Err(e) => return Played::Failed(format!("homeCore didn't answer: {e}")),
    };
    let status = resp.status();
    if status.is_success() {
        return Played::Ok;
    }
    let body = resp.text().await.unwrap_or_default();
    let why = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| body.chars().take(200).collect());
    played_from(status.as_u16(), why)
}

/// What homeCore's answer to playing a rotation means.
fn played_from(status: u16, why: String) -> Played {
    match status {
        409 => Played::NothingForNow(why),
        404 => Played::Failed("That rotation no longer exists".into()),
        401 | 403 => Played::Failed(format!(
            "homeCore refused this plugin playing rotations ({status})"
        )),
        _ => Played::Failed(format!("homeCore said {status}: {why}")),
    }
}

/// `living_room` → `Living room`.
fn title(room: &str) -> String {
    let words = room.replace(['_', '-'], " ");
    let mut c = words.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// A node's own settings (its Settings page), over HTTP
// ---------------------------------------------------------------------------

/// Reading or saving one node's settings, run off the engine's loop.
struct BoardJob {
    room: String,
    ip: Result<std::net::Ipv4Addr, String>,
    /// Its live MQTT settings, by attribute.
    live: Map<String, Value>,
    /// The changes to save; `None` reads.
    changes: Option<Map<String, Value>>,
    /// Nodes with a save under way: one at a time each, or the second
    /// would read the node before the first wrote it, and undo it.
    saving: Arc<std::sync::Mutex<HashSet<String>>>,
}

/// A node's save under way, until dropped.
struct Saving(Arc<std::sync::Mutex<HashSet<String>>>, String);

impl Drop for Saving {
    fn drop(&mut self) {
        if let Ok(mut s) = self.0.lock() {
            s.remove(&self.1);
        }
    }
}

impl BoardJob {
    async fn run(self) -> Value {
        let room = self.room.clone();
        let saving = self.changes.is_some();
        let r = async {
            let ip = self.ip?;
            let _saving = match &self.changes {
                None => None,
                Some(_) => {
                    let mut s = self
                        .saving
                        .lock()
                        .map_err(|_| "The plugin couldn't track saves".to_string())?;
                    if !s.insert(self.room.clone()) {
                        return Err("This node is still saving earlier changes; try again in a moment".to_string());
                    }
                    Some(Saving(Arc::clone(&self.saving), self.room.clone()))
                }
            };
            let mut now = board::read(ip).await?;
            let Some(changes) = self.changes else {
                // What the node runs now, by MQTT attribute, beside what its
                // page has saved: a live change isn't saved, and the form
                // shows both when they differ.
                now["live"] = Value::Object(self.live.clone());
                return Ok(json!({ "room": self.room, "settings": now, "fields": board::schema() }));
            };
            let stored = now
                .get("values")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let form = board::form(&stored, &self.live, &changes)?;
            board::write(ip, &form).await?;
            info!(room = %self.room, changed = ?changes.keys().collect::<Vec<_>>(), "Saved settings {} on the ESPresense node in {}, as asked; it restarts to take them", changes.keys().cloned().collect::<Vec<_>>().join(", "), self.room);
            Ok::<_, String>(json!({ "room": self.room, "restarting": true }))
        }
        .await;
        match r {
            Ok(mut v) => {
                v["status"] = json!("ok");
                v
            }
            Err(e) => {
                warn!(room = %room, error = %e, "Could not {} the settings of the ESPresense node in {room}: {e}. The person who asked is told", if saving { "save" } else { "read" });
                json!({ "status": "error", "error": e })
            }
        }
    }
}

impl Engine {
    /// The job for `node_settings` / `save_node_settings`, if that is the
    /// action. An unknown or offline node, or nothing to save, fails in it.
    fn board_job(&self, cmd: &Value) -> Option<BoardJob> {
        let action = cmd.get("action").and_then(Value::as_str)?;
        let saving = match action {
            "node_settings" => false,
            "save_node_settings" => true,
            _ => return None,
        };
        let room = cmd
            .get("room")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let node = self.nodes.get(&room);
        let changes = saving.then(|| {
            cmd.get("settings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        });
        let ip = match node {
            None => Err("No such node".to_string()),
            Some(n) if n.online == Some(false) => Err("The node is offline".to_string()),
            Some(_) if changes.as_ref().is_some_and(Map::is_empty) => {
                Err("No settings to save".to_string())
            }
            Some(n) => board::address(n.ip.as_deref()),
        };
        Some(BoardJob {
            room,
            ip,
            live: node
                .map(|n| n.settings.clone().into_iter().collect())
                .unwrap_or_default(),
            changes,
            saving: Arc::clone(&self.node_saves),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_rotation_with_nothing_for_now_is_not_a_fault() {
        assert!(matches!(
            played_from(409, "none of Evening's choices is for now".into()),
            Played::NothingForNow(w) if w.contains("for now")
        ));
        assert!(
            matches!(played_from(404, String::new()), Played::Failed(w) if w.contains("no longer exists"))
        );
        assert!(
            matches!(played_from(403, String::new()), Played::Failed(w) if w.contains("refused"))
        );
        assert!(matches!(played_from(500, "boom".into()), Played::Failed(w) if w.contains("boom")));
    }

    #[test]
    fn only_a_phones_config_says_the_broker_kept_its_configs() {
        let beacon = "iBeacon:e5ca1ade-f007-ba11-0000-000000000000-64-39032".to_string();
        let configs: BTreeMap<String, Value> = [
            (beacon.clone(), json!({"id": "node:office"})),
            ("irk:abc".to_string(), json!({"id": "alex_phone"})),
        ]
        .into_iter()
        .collect();
        let heard = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        assert!(!broker_kept_configs(&heard(&[]), &configs));
        assert!(
            !broker_kept_configs(&heard(&[&beacon]), &configs),
            "a node sends its own again"
        );
        assert!(broker_kept_configs(&heard(&[&beacon, "irk:abc"]), &configs));
    }

    use super::*;

    #[test]
    fn a_room_s_slug_reads_as_words() {
        assert_eq!(title("living_room"), "Living room");
        assert_eq!(title("office"), "Office");
    }
}
