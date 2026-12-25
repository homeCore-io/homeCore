//! Between the YoLink hub and homeCore.
//!
//! # Tasks
//!
//! Four, so that nothing slow stands in front of something urgent:
//!
//! - **the feed** ([`feed_loop`]): device reports as the hub pushes them — a
//!   leak, a door, a lock. Handled at once; it never waits on the hub's HTTP
//!   API. (A poll of 28 devices takes 28 s or more, and used to run inline
//!   here, holding up every leak alert and lock command behind it.)
//! - **commands** ([`command_worker`]): in order for each device, several
//!   devices at once (a plug never waits on a slow lock), each answered — a
//!   failure is said on the device (`last_command_error`) and as a
//!   `plugin_command_result` event. A full queue is said too, never dropped.
//! - **polling** ([`poll_loop`]): the hourly true-up, the device inventory,
//!   "Check every device now", and a sweep after the feed reconnects
//!   (rate-limited) to catch what it missed while down.
//! - **the silence watcher** ([`watch_loop`]): a battery sensor that has not
//!   reported for `silent_after_mins` goes offline.
//!
//! The device registry is behind a std mutex held only for in-memory work —
//! never across an await.
//!
//! **Devices are removed only when the hub's list leaves them out twice
//! running** (a single short list is shown as offline), and leftovers from an
//! earlier run are cleared at the first inventory, not an hour later.

use anyhow::Result;
use chrono::{DateTime, Duration as Span, Utc};
use plugin_sdk_rs::types::{DeviceChange, PluginAlert, PluginNotice};
use plugin_sdk_rs::{DeviceHardware, DevicePublisher, PluginNotices};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify, Semaphore};
use tracing::{debug, info, trace, warn};

use crate::config::Mode;
use crate::devices::{read, DeviceKind};
use crate::state::{iso, local_of, Dev, Effects, Source};
use crate::yolink::api::YolinkApi;
use crate::yolink::mqtt::FeedEvent;
use crate::yolink::types::{is_device_unreachable, ApiError, DeviceInfo, YolinkReport};

/// After the feed comes back, wait this long, then sweep — at most once per
/// [`SWEEP_EVERY`].
const SWEEP_SETTLE: Duration = Duration::from_secs(20);
const SWEEP_EVERY: Duration = Duration::from_secs(600);
/// A report from a device not in the list reads the list again, at most
/// this often.
const STRANGER_EVERY: Duration = Duration::from_secs(120);
/// How often the silence watcher looks.
const WATCH_EVERY: Duration = Duration::from_secs(60);

pub struct Options {
    pub poll_interval: Duration,
    pub inventory_interval: Duration,
    pub poll_device_delay: Duration,
    pub initial_fetch_delay: Duration,
    pub silent_after: Span,
}

/// How the feed is, for the page.
#[derive(Debug, Clone, Default)]
pub struct Feed {
    pub connected: bool,
    pub since: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub reconnects: u32,
    pub last_event_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub struct Registry {
    /// By YoLink device id.
    pub devices: BTreeMap<String, Dev>,
    /// Plugs known to meter, kept across restarts.
    pub metering: BTreeSet<String>,
    /// The hub, when the list includes it.
    pub hub: Option<DeviceInfo>,
    /// Listed, but not bridged (the hub, kinds not supported): a report
    /// from one is not a sign of a new device.
    pub not_bridged: HashSet<String>,
    /// Reported but not listed, and the list already read again for them;
    /// forgotten at each hourly inventory.
    pub strangers: HashSet<String>,
    /// Listed but of a kind this plugin cannot bridge: id → (name, type).
    /// Shown on the page; each is logged once.
    pub unsupported: BTreeMap<String, (String, String)>,
    pub inventoried: bool,
    /// Leftovers from an earlier run have been cleared. Tried again at each
    /// inventory until it works.
    pub reconciled: bool,
}

impl Registry {
    /// The device a homeCore id names (`yolink.d88b4c01000413df`), with its
    /// YoLink device id.
    pub fn device_by_hc_id(&self, hc_id: &str) -> Option<(&String, &Dev)> {
        self.devices.iter().find(|(_, d)| d.hc_id == hc_id)
    }
}

pub struct Shared {
    pub publisher: DevicePublisher,
    pub api: Arc<YolinkApi>,
    /// YoLink's cloud, beside a local hub: where names and models come
    /// from. A local hub's list has no model, and keeps the name a device
    /// had when it was paired; a rename in the YoLink app reaches the cloud
    /// only.
    cloud: std::sync::OnceLock<Arc<YolinkApi>>,
    pub notices: PluginNotices,
    pub opts: Options,
    pub mode: Mode,
    /// The hub's address (local) or YoLink's (cloud), for the page.
    pub host: String,
    reg: Mutex<Registry>,
    pub feed: Mutex<Feed>,
    pub last_poll: Mutex<Option<DateTime<Utc>>>,
    pub polling: Mutex<bool>,
    last_errors: Mutex<HashMap<String, Option<String>>>,
    pub poll_now: Notify,
    pub rescan: Notify,
    sweep: Notify,
    /// A report from a device the list did not have: one just paired.
    stranger: Notify,
    store: PathBuf,
}

/// The plugs learnt to meter, from the store beside the config. No file yet
/// is nothing learnt; a file that can't be read is said, and relearnt.
fn load_metering(store: &std::path::Path) -> BTreeSet<String> {
    let text = match std::fs::read_to_string(store) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeSet::new(),
        Err(e) => {
            warn!(path = %store.display(), error = %e, "Could not read {}, the list of plugs found to report power: {e}. Starting with none; each plug is learnt again at its next power report", store.display());
            return BTreeSet::new();
        }
    };
    match serde_json::from_str::<Value>(&text)
        .and_then(|v| serde_json::from_value::<BTreeSet<String>>(v["metering"].clone()))
    {
        Ok(m) => m,
        Err(e) => {
            warn!(path = %store.display(), error = %e, "The list of plugs found to report power, {}, is not valid: {e}. Starting with none; each plug is learnt again at its next power report", store.display());
            BTreeSet::new()
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn new(
        publisher: DevicePublisher,
        api: Arc<YolinkApi>,
        notices: PluginNotices,
        opts: Options,
        mode: Mode,
        host: String,
        store: PathBuf,
    ) -> Arc<Self> {
        let metering = load_metering(&store);
        Arc::new(Self {
            publisher,
            api,
            cloud: std::sync::OnceLock::new(),
            notices,
            opts,
            mode,
            host,
            reg: Mutex::new(Registry {
                metering,
                ..Default::default()
            }),
            feed: Mutex::new(Feed::default()),
            last_poll: Mutex::new(None),
            polling: Mutex::new(false),
            last_errors: Mutex::new(HashMap::new()),
            poll_now: Notify::new(),
            rescan: Notify::new(),
            sweep: Notify::new(),
            stranger: Notify::new(),
            store,
        })
    }

    pub fn registry(&self) -> MutexGuard<'_, Registry> {
        lock(&self.reg)
    }

    /// Take names and models from YoLink's cloud (beside a local hub).
    pub fn names_from_cloud(&self, cloud: Arc<YolinkApi>) {
        let _ = self.cloud.set(cloud);
    }

    /// The cloud's name and model for each device in a local hub's list.
    /// When the cloud does not answer, a device keeps the name and model it
    /// has, so an outage never renames anything back.
    async fn name_from_cloud(&self, list: &mut [DeviceInfo]) {
        let Some(cloud) = self.cloud.get() else {
            return;
        };
        let theirs = match cloud.get_device_list().await {
            Ok(l) => l,
            Err(e) => {
                warn!(error = %e, "Could not read device names and models from YoLink's cloud: {e}. Each device keeps the name and model it has and works as before; tried again at the next inventory");
                self.notices.raise(
                    PluginNotice::warning(
                        "cloud_names",
                        format!("YoLink's cloud gave no device names or models: {e}"),
                    )
                    .with_remedy(
                        "Check the UAID and secret key under YoLink cloud account. \
                         The devices keep working through the local hub.",
                    ),
                );
                let reg = self.registry();
                for info in list.iter_mut() {
                    if let Some(known) = reg.devices.get(&info.device_id) {
                        info.name = known.info.name.clone();
                        if known.info.model_name.is_some() {
                            info.model_name = known.info.model_name.clone();
                        }
                    }
                }
                return;
            }
        };
        self.notices.clear("cloud_names");
        let theirs: HashMap<String, DeviceInfo> = theirs
            .into_iter()
            .map(|d| (d.device_id.clone(), d))
            .collect();
        for info in list.iter_mut() {
            let Some(c) = theirs.get(&info.device_id) else {
                continue;
            };
            if !c.name.trim().is_empty() && c.name != info.name {
                debug!(device_id = %info.device_id, hub = %info.name, cloud = %c.name, "The cloud's name for {} is {}; using it", info.name, c.name);
                info.name = c.name.clone();
            }
            if c.model_name.is_some() {
                info.model_name = c.model_name.clone();
            }
        }
    }

    fn save_store(&self) {
        let metering = self.registry().metering.clone();
        let body = json!({ "metering": metering });
        if let Err(e) = std::fs::write(&self.store, body.to_string()) {
            warn!(path = %self.store.display(), error = %e, "Could not save the list of plugs found to report power to {}: {e}. It is kept in memory; after a restart they are learnt again", self.store.display());
        }
    }

    /// Say what a reading changed.
    async fn emit(&self, hc_id: &str, fx: Effects, cmd: Option<&Value>) {
        if fx.is_empty() {
            return;
        }
        if !fx.patch.is_empty() {
            let patch = Value::Object(fx.patch);
            trace!(hc_id, patch = %patch, "Publishing");
            let r = match cmd {
                Some(c) => {
                    self.publisher
                        .publish_state_partial_for_command(
                            hc_id,
                            &patch,
                            c,
                            self.publisher.plugin_id(),
                        )
                        .await
                }
                None => {
                    self.publisher
                        .publish_state_partial_with_change(hc_id, &patch, Some(&provenance(&patch)))
                        .await
                }
            };
            if let Err(e) = r {
                warn!(hc_id, error = %e, "Could not send {hc_id}'s new state to homeCore: {e}. Not resent; homeCore shows the earlier value until the next change");
            }
        }
        if let Some(online) = fx.availability {
            if let Err(e) = self.publisher.publish_availability(hc_id, online).await {
                warn!(hc_id, online, error = %e, "Could not mark {hc_id} {} in homeCore: {e}. Not resent until its availability changes again", if online { "online" } else { "offline" });
            }
        }
        if let Some(alerts) = fx.alerts {
            if let Err(e) = self.publisher.set_alerts(hc_id, &alerts).await {
                warn!(hc_id, error = %e, "Could not send {hc_id}'s alerts (such as low battery) to homeCore: {e}. Sent again when they next change");
            }
        }
    }

    /// Take a reading for a device, publish what changed, and keep a plug's
    /// newly learnt meter (with its schema).
    async fn take(&self, yl_id: &str, src: Source<'_>, data: &Value, cmd: Option<&Value>) {
        let now = Utc::now();
        let (hc_id, fx, learnt) = {
            let mut reg = self.registry();
            let Some(dev) = reg.devices.get_mut(yl_id) else {
                if !matches!(src, Source::Event { .. }) {
                    // A check or command answered for one removed while it
                    // ran (a check runs beside the list reads now): gone.
                    debug!(device_id = %yl_id, "An answer for a device no longer in the list");
                } else if reg.not_bridged.contains(yl_id) {
                    trace!(device_id = %yl_id, "Report from a device this plugin does not bridge");
                } else if !reg.strangers.insert(yl_id.to_string()) {
                    // Already asked for; the list did not have it. Asked
                    // again after the next hourly inventory.
                    debug!(device_id = %yl_id, "Report from a device the hub does not list, ignoring");
                } else {
                    // Most likely one just paired: read the list now rather
                    // than at the next hourly inventory.
                    info!(device_id = %yl_id, "YoLink device {yl_id} sent a report but is not in the device list (most likely just paired); reading the device list again");
                    self.stranger.notify_one();
                }
                return;
            };
            let Some(r) = read(&dev.kind, &dev.caps, data) else {
                debug!(hc_id = %dev.hc_id, "Nothing this kind understands in that report");
                return;
            };
            let fx = dev.apply(src, r, now, self.opts.silent_after);
            let learnt = fx.learnt_metering;
            let hc_id = dev.hc_id.clone();
            if learnt {
                reg.metering.insert(yl_id.to_string());
            }
            (hc_id, fx, learnt)
        };
        if learnt {
            info!(hc_id, "The plug {hc_id} reported power use for the first time; adding power readings to it in homeCore");
            self.save_store();
            self.publish_schema(yl_id).await;
        }
        self.emit(&hc_id, fx, cmd).await;
        self.publish_hardware(yl_id).await;
    }

    /// The schema, when it differs from the one last published.
    async fn publish_schema(&self, yl_id: &str) {
        let (hc_id, value) = {
            let mut reg = self.registry();
            let Some(dev) = reg.devices.get_mut(yl_id) else {
                return;
            };
            let Some(schema) = crate::schema::schema_for(&dev.kind, &dev.caps) else {
                return;
            };
            let value = serde_json::to_value(&schema).unwrap_or(Value::Null);
            let text = value.to_string();
            if dev.schema_sent.as_deref() == Some(text.as_str()) {
                return;
            }
            dev.schema_sent = Some(text);
            (dev.hc_id.clone(), value)
        };
        if let Err(e) = self
            .publisher
            .register_device_schema_json(&hc_id, &value)
            .await
        {
            warn!(hc_id, error = %e, "Could not send homeCore the attribute labels of {hc_id}: {e}. Tried again after its next report");
            if let Some(d) = self.registry().devices.get_mut(yl_id) {
                d.schema_sent = None;
            }
        }
    }

    /// Register (again) when it is new or what it is changed: name, type,
    /// model, firmware.
    async fn publish_hardware(&self, yl_id: &str) {
        let job = {
            let mut reg = self.registry();
            let Some(dev) = reg.devices.get_mut(yl_id) else {
                return;
            };
            let now = (dev.info.model_name.clone(), dev.version.clone());
            if dev.hardware_sent.as_ref() == Some(&now) {
                return;
            }
            dev.hardware_sent = Some(now.clone());
            let mut hw = DeviceHardware::new().manufacturer("YoLink");
            hw.model = now.0;
            hw.sw_version = now.1;
            (
                dev.hc_id.clone(),
                dev.info.name.clone(),
                dev.kind.homecore_device_type().to_string(),
                hw,
            )
        };
        let (hc_id, name, ty, hw) = job;
        if let Err(e) = self
            .publisher
            .register_device_detailed(&hc_id, &name, Some(&ty), None, None, Some(&hw))
            .await
        {
            warn!(hc_id, name = %name, error = %e, "Could not register {name} ({hc_id}) with homeCore: {e}. Tried again after its next report");
            if let Some(d) = self.registry().devices.get_mut(yl_id) {
                d.hardware_sent = None;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Inventory
    // -----------------------------------------------------------------------

    /// Read the hub's device list: register what is new or changed, mark
    /// offline what is missing, remove what is missing twice running.
    pub async fn sync_inventory(&self, republish: bool) -> Result<usize> {
        let mut list = self.api.get_device_list().await?;
        self.name_from_cloud(&mut list).await;
        if list.is_empty() {
            // An account or hub with nothing paired yet is not a failure:
            // it used to fail startup three times and exit, and homeCore
            // restarted it, forever. Said on the page instead, and looked at
            // again at the next inventory. Nothing known is removed on an
            // empty list (one could be a hub's glitch), and the leftovers
            // from an earlier run wait for a list that has something in it.
            let known = self.registry().devices.len();
            warn!(
                known,
                "YoLink's device list came back empty; nothing to bridge until a device is paired. The {known} device(s) already known are kept; the list is read again at the next inventory"
            );
            self.notices.raise(
                PluginNotice::warning(
                    "no_devices",
                    "YoLink lists no devices for this hub or account.",
                )
                .with_remedy(
                    "Pair a device in the YoLink app (on this hub, for a local hub). \
                     The plugin looks again at the next inventory, or press Rescan devices.",
                ),
            );
            return Ok(known);
        }
        self.notices.clear("no_devices");
        let first = !self.registry().inventoried;
        let mut seen = HashSet::new();
        let mut fresh = Vec::new();
        let mut renamed = Vec::new();
        {
            let mut reg = self.registry();
            reg.not_bridged.clear();
            let mut unsupported = BTreeMap::new();
            for info in list {
                let kind = DeviceKind::from_yolink_type(&info.device_type);
                if kind == DeviceKind::Hub {
                    reg.not_bridged.insert(info.device_id.clone());
                    reg.hub = Some(info);
                    continue;
                }
                if !kind.is_supported() {
                    if !reg.unsupported.contains_key(&info.device_id) {
                        info!(name = %info.name, device_type = %info.device_type,
                            "Not adding the YoLink device {} to homeCore: its type, {}, is not one this plugin bridges yet",
                            info.name, info.device_type);
                    }
                    reg.not_bridged.insert(info.device_id.clone());
                    unsupported.insert(
                        info.device_id.clone(),
                        (info.name.clone(), info.device_type.clone()),
                    );
                    continue;
                }
                let id = info.device_id.clone();
                seen.insert(id.clone());
                let metering = reg.metering.contains(&id);
                match reg.devices.get_mut(&id) {
                    Some(dev) => {
                        dev.missing = 0;
                        if dev.info.name != info.name
                            || dev.kind != kind
                            || dev.info.model_name != info.model_name
                            || republish
                        {
                            dev.hardware_sent = None;
                            if republish {
                                dev.schema_sent = None;
                            }
                            renamed.push(id.clone());
                        }
                        if dev.info.model_name != info.model_name {
                            // What it can do follows the model; a plug seen
                            // metering still meters. The schema follows.
                            let mut caps =
                                crate::devices::Caps::from_model(info.model_name.as_deref());
                            caps.metering |= dev.caps.metering;
                            dev.caps = caps;
                        }
                        dev.info = info;
                        dev.kind = kind;
                    }
                    None => {
                        let Some(hc_id) =
                            local_of(&id).and_then(|l| self.publisher.device_id(&l).ok())
                        else {
                            warn!(device_id = %id, name = %info.name, "Skipping the YoLink device {} ({id}): its id can't be made into a homeCore device id", info.name);
                            continue;
                        };
                        info!(name = %info.name, device_type = %info.device_type, hc_id, "Registering {} ({}) as {hc_id}: new in YoLink's device list", info.name, info.device_type);
                        reg.devices
                            .insert(id.clone(), Dev::new(info, kind, metering, hc_id));
                        fresh.push(id);
                    }
                }
            }
            reg.unsupported = unsupported;
        }
        for id in fresh.iter().chain(renamed.iter()) {
            self.publish_hardware(id).await;
            self.publish_schema(id).await;
        }
        for id in &fresh {
            let (hc_id, kind) = {
                let reg = self.registry();
                let d = &reg.devices[id];
                (d.hc_id.clone(), d.kind.clone())
            };
            // Names this kind no longer publishes, removed from homeCore.
            if let Some(gone) = crate::schema::retired_state(&kind) {
                if let Err(e) = self.publisher.publish_state_partial(&hc_id, &gone).await {
                    warn!(hc_id, error = %e, "Could not clear the old attribute names {hc_id}'s kind no longer uses: {e}. They stay on the device until it is next added");
                }
            }
            if let Err(e) = self.publisher.subscribe_commands(&hc_id).await {
                warn!(hc_id, error = %e, "Could not listen for homeCore commands to {hc_id}: {e}. Commands to it go unanswered until the plugin restarts");
            }
        }
        // One found after startup (just paired) is read now, not at the
        // next hourly poll. At startup the first poll does it.
        if !first {
            for (i, id) in fresh.iter().enumerate() {
                if i > 0 && !self.opts.poll_device_delay.is_zero() {
                    tokio::time::sleep(self.opts.poll_device_delay).await;
                }
                let info = self.registry().devices.get(id).map(|d| d.info.clone());
                if let Some(info) = info {
                    self.poll_one(id, &info).await;
                }
            }
        }

        // Missing: offline the first time, removed the second.
        let missing: Vec<String> = self
            .registry()
            .devices
            .keys()
            .filter(|id| !seen.contains(*id))
            .cloned()
            .collect();
        for id in missing {
            let (hc_id, gone, fx) = {
                let mut reg = self.registry();
                let Some(d) = reg.devices.get_mut(&id) else {
                    continue;
                };
                d.missing += 1;
                let gone = d.missing >= 2;
                (
                    d.hc_id.clone(),
                    gone,
                    if gone {
                        Effects::default()
                    } else {
                        d.unreachable()
                    },
                )
            };
            if gone {
                info!(hc_id, "Removing {hc_id} from homeCore: it was missing from YoLink's device list two reads running");
                match self
                    .publisher
                    .unregister_device(self.publisher.plugin_id(), &hc_id)
                    .await
                {
                    Ok(_) => {
                        self.registry().devices.remove(&id);
                        let forgot = self.registry().metering.remove(&id);
                        if forgot {
                            self.save_store();
                        }
                    }
                    // Kept, and tried again at the next inventory.
                    Err(e) => {
                        warn!(hc_id, error = %e, "Could not remove {hc_id} from homeCore (missing from YoLink's device list): {e}. Tried again at the next inventory")
                    }
                }
            } else {
                warn!(
                    hc_id,
                    "{hc_id} is missing from YoLink's device list; marked offline until it is back. Removed if still missing at the next inventory"
                );
                self.emit(&hc_id, fx, None).await;
            }
        }

        // Leftovers from an earlier run — devices this plugin published that
        // the hub no longer has — are cleared at the first inventory, and
        // tried again at the next one when that fails.
        if !self.registry().reconciled {
            let live: HashSet<String> = self
                .registry()
                .devices
                .values()
                .map(|d| d.hc_id.clone())
                .collect();
            match self.publisher.reconcile_devices(live).await {
                Ok(r) => {
                    if !r.stale_unregistered.is_empty() {
                        info!(removed = ?r.stale_unregistered, "Removed {} device(s) left from an earlier run that YoLink no longer lists: {}", r.stale_unregistered.len(), r.stale_unregistered.join(", "));
                    }
                    self.registry().reconciled = true;
                }
                Err(e) => {
                    warn!(error = %e, "Could not remove the devices left from an earlier run that YoLink no longer lists: {e}. Tried again at the next inventory")
                }
            }
        }
        self.registry().inventoried = true;
        let n = self.registry().devices.len();
        info!(
            devices = n,
            new = fresh.len(),
            "Read YoLink's device list: {n} device(s) bridged, {} new",
            fresh.len()
        );
        Ok(n)
    }

    // -----------------------------------------------------------------------
    // Polling
    // -----------------------------------------------------------------------

    /// `getState` every device, paced. Exclusive: a second request while one
    /// runs is dropped.
    pub async fn poll_all(&self, why: &str) {
        {
            let mut p = lock(&self.polling);
            if *p {
                debug!(why, "A check is already running; not starting another");
                return;
            }
            *p = true;
        }
        let ids: Vec<(String, DeviceInfo)> = self
            .registry()
            .devices
            .iter()
            .map(|(id, d)| (id.clone(), d.info.clone()))
            .collect();
        info!(
            count = ids.len(),
            why,
            "Reading the state of all {} YoLink devices, one by one ({why})",
            ids.len()
        );
        for (i, (id, info)) in ids.iter().enumerate() {
            if i > 0 && !self.opts.poll_device_delay.is_zero() {
                tokio::time::sleep(self.opts.poll_device_delay).await;
            }
            self.poll_one(id, info).await;
        }
        *lock(&self.last_poll) = Some(Utc::now());
        *lock(&self.polling) = false;
        // The silence check right away, not a minute later.
        self.check_silence().await;
    }

    async fn poll_one(&self, id: &str, info: &DeviceInfo) {
        // One the hub could not reach last time is tried once: three tries,
        // each waiting on the hub's radio, made a check minutes longer for
        // a few flat sensors, only to say "offline" again.
        let unreached = self.registry().devices.get(id).is_some_and(|d| d.unreached);
        let got = if unreached {
            self.api.get_device_state_once(info).await
        } else {
            self.api.get_device_state(info).await
        };
        match got {
            Ok(data) => {
                trace!(device_id = %id, data = %data, "getState");
                self.take(id, Source::Poll, &data, None).await;
            }
            Err(e) if is_device_unreachable(&e) => {
                // Still unreachable after the retries: what flat batteries
                // look like from here. Said once, not at every check.
                if unreached {
                    debug!(device = %info.name, error = %e, "Device still unreachable");
                } else {
                    warn!(device = %info.name, device_id = %id, error = %e, "YoLink could not reach {} after retries (often a flat battery): {e}. Marked offline; tried once at each later check", info.name);
                }
                let fx = {
                    let mut reg = self.registry();
                    reg.devices
                        .get_mut(id)
                        .map(|d| (d.hc_id.clone(), d.unreachable()))
                };
                if let Some((hc_id, fx)) = fx {
                    self.emit(&hc_id, fx, None).await;
                }
            }
            Err(e) => {
                warn!(device = %info.name, device_id = %id, error = %e, "Could not read the state of {} from YoLink: {e}. Its last known state stays; read again at the next check", info.name)
            }
        }
    }

    pub async fn check_silence(&self) {
        let now = Utc::now();
        let out: Vec<(String, Effects)> = self
            .registry()
            .devices
            .values_mut()
            .map(|d| {
                (
                    d.hc_id.clone(),
                    d.check_silence(now, self.opts.silent_after),
                )
            })
            .filter(|(_, fx)| !fx.is_empty())
            .collect();
        for (hc_id, fx) in out {
            warn!(hc_id, silent_after_mins = self.opts.silent_after.num_minutes(), "No report from {hc_id} for over {} minutes; showing it as not reporting until it is heard from", self.opts.silent_after.num_minutes());
            self.emit(&hc_id, fx, None).await;
        }
    }

    /// The feed says it is connected but nothing has come for hours. YoLink
    /// devices check in every hour or so, and the hub repeats each poll as
    /// a report, so a quiet feed is a wrong Network ID or a hub that has
    /// stopped sending: said on the page, not left to look connected.
    pub fn check_feed_quiet(&self, now: DateTime<Utc>) {
        let quiet_after = Span::from_std(self.opts.poll_interval * 3)
            .unwrap_or(Span::hours(3))
            .max(Span::hours(3));
        let quiet = {
            let f = lock(&self.feed);
            let last = f.last_event_at.max(f.since);
            f.connected
                && !self.registry().devices.is_empty()
                && last.is_some_and(|t| now - t > quiet_after)
        };
        if quiet {
            self.notices.raise(
                PluginNotice::warning(
                    "feed_quiet",
                    format!(
                        "The YoLink event feed is connected, but no device has reported \
                         through it for over {} hours. Devices only update at each full \
                         refresh.",
                        quiet_after.num_hours()
                    ),
                )
                .with_remedy(
                    "On a local hub, check the Network ID under Configuration: a wrong \
                     one connects but receives nothing. Otherwise restart the hub.",
                ),
            );
        }
    }

    // -----------------------------------------------------------------------
    // Reports
    // -----------------------------------------------------------------------

    pub async fn on_report(&self, report: YolinkReport) {
        let at = report
            .time
            .and_then(|ms| chrono::TimeZone::timestamp_millis_opt(&Utc, ms).single())
            .unwrap_or_else(Utc::now);
        lock(&self.feed).last_event_at = Some(Utc::now());
        self.notices.clear("feed_quiet");
        // The hub repeats every API call it answers as a report. A read
        // changes nothing, and homeCore's own command has already said what
        // it did. A write that is not ours (the YoLink app, a YoLink
        // automation) is a change from outside, and is taken: it used to be
        // dropped with the rest, and waited for the hourly check.
        if is_echo(&report.event)
            && (!is_write(&report.event) || self.commanded_recently(&report.device_id))
        {
            trace!(event = %report.event, "The hub's echo of an API call; ignored");
            return;
        }
        if DeviceKind::is_power_report(&report.event) {
            // Undocumented units; only proof the plug meters.
            let learnt = {
                let mut reg = self.registry();
                let learnt = match reg.devices.get_mut(&report.device_id) {
                    Some(d) if d.kind.is_relay() && !d.caps.metering => {
                        d.caps.metering = true;
                        true
                    }
                    _ => false,
                };
                if learnt {
                    reg.metering.insert(report.device_id.clone());
                }
                learnt
            };
            if learnt {
                self.save_store();
                self.publish_schema(&report.device_id).await;
            }
            return;
        }
        debug!(device_id = %report.device_id, event = %report.event, "YoLink report");
        self.take(
            &report.device_id,
            Source::Event {
                name: &report.event,
                at,
            },
            &report.data,
            None,
        )
        .await;
    }

    /// homeCore sent this device a command moments ago, so a write the hub
    /// repeats now is that command's echo.
    fn commanded_recently(&self, yl_id: &str) -> bool {
        self.registry()
            .devices
            .get(yl_id)
            .and_then(|d| d.last_command_at)
            .is_some_and(|t| Utc::now() - t <= Span::seconds(ECHO_WITHIN_SECS))
    }

    // -----------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------

    pub async fn run_command(&self, hc_id: &str, cmd: &Value) {
        let result = self.command(hc_id, cmd).await;
        report(self, hc_id, &operation_of(cmd), cmd, result).await;
    }

    async fn command(&self, hc_id: &str, cmd: &Value) -> Result<(), String> {
        let (yl_id, info, kind) = {
            let reg = self.registry();
            let (yl_id, d) = reg
                .device_by_hc_id(hc_id)
                .ok_or_else(|| "not one of the hub's devices".to_string())?;
            (yl_id.clone(), d.info.clone(), d.kind.clone())
        };
        let calls = kind.translate_command(cmd).map_err(|e| e.to_string())?;
        for (suffix, params) in calls {
            debug!(hc_id, method = suffix, params = %params, "Sending to YoLink");
            let at = Utc::now();
            if let Some(d) = self.registry().devices.get_mut(&yl_id) {
                d.last_command_at = Some(at);
            }
            let data = self
                .api
                .device_call(&info, suffix, params.clone())
                .await
                .map_err(|e| said(&e))?;
            // What the hub answered is the state now. setAttributes answers
            // with what was set, in YoLink's names.
            let reading = if suffix == "setAttributes" {
                json!({ "state": { "lock": lock_word(self, &yl_id) }, "attributes": params })
            } else {
                data
            };
            self.take(&yl_id, Source::Command { at }, &reading, Some(cmd))
                .await;
        }
        Ok(())
    }
}

/// The lock's current word, so a settings change re-reads only the settings.
fn lock_word(s: &Shared, yl_id: &str) -> &'static str {
    match s
        .registry()
        .devices
        .get(yl_id)
        .and_then(|d| d.published.get("locked"))
    {
        Some(Value::Bool(false)) => "unlocked",
        _ => "locked",
    }
}

/// Where a change the device reported came from: a hand at a lock
/// (fingerprint, button, key, code, card) is `physical`; anything else the
/// hub tells us is `external` — "another app or hub", which is what an
/// automation's "changed outside homeCore" means. Without it every report was
/// `unknown`, and a rule waiting for an outside change never started.
pub fn provenance(patch: &Value) -> DeviceChange {
    match patch.get("last_lock_method").and_then(Value::as_str) {
        Some(m @ ("fingerprint" | "button" | "key" | "code" | "card")) => {
            DeviceChange::physical(Some(format!("YoLink {m}")))
        }
        _ => DeviceChange::external("YoLink"),
    }
}

/// The hub's echo of an API call (`Outlet.getState`, `LockV2.setState`).
pub fn is_echo(event: &str) -> bool {
    [
        ".getState",
        ".setState",
        ".setAttributes",
        ".fetchState",
        ".setSettings",
    ]
    .iter()
    .any(|s| event.ends_with(s))
}

/// A write (`.setState`, `.setAttributes`, `.setSettings`): another app's
/// change when homeCore did not just send one.
pub fn is_write(event: &str) -> bool {
    [".setState", ".setAttributes", ".setSettings"]
        .iter()
        .any(|s| event.ends_with(s))
}

/// How long after homeCore's own command a write the hub repeats is taken
/// as its echo. A command is retried for up to about 50 s.
const ECHO_WITHIN_SECS: i64 = 60;

/// An error in words for `last_command_error`.
fn said(e: &anyhow::Error) -> String {
    match e.downcast_ref::<ApiError>() {
        Some(a) if a.is_device_unreachable() => {
            "The hub couldn't reach it (000201). It may be out of range, or its batteries are flat".into()
        }
        Some(a) if a.is_rate_limited() => format!(
            "The hub is busy ({}): too many requests to it in a minute. Try again shortly",
            a.code
        ),
        Some(a) if a.is_token_refused() || ApiError::kind_of(&a.code) == "auth_failed" => format!(
            "YoLink refused the sign-in ({}: {}). Check the Client ID and Secret under Configuration",
            a.code,
            a.words()
        ),
        Some(a) => format!("YoLink said no ({}: {})", a.code, a.words()),
        None => format!("The hub didn't answer: {e:#}"),
    }
}

/// The YoLink code a [`said`] message carries: `(020104` → `020104`.
fn code_in(e: &str) -> Option<&str> {
    e.match_indices('(').find_map(|(i, _)| {
        let rest = &e[i + 1..];
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        (end >= 3).then(|| &rest[..end])
    })
}

/// The attributes a command sets, without homeCore's own metadata
/// (`_hc`, `correlation_id`).
fn operation_of(cmd: &Value) -> String {
    cmd.as_object()
        .map(|o| {
            o.keys()
                .filter(|k| !k.starts_with('_') && k.as_str() != "correlation_id")
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default()
}

/// A failure's kind, for `plugin_command_result`.
pub fn error_code(e: &str) -> &'static str {
    if let Some(code) = code_in(e) {
        return ApiError::kind_of(code);
    }
    let l = e.to_ascii_lowercase();
    if l.contains("couldn't reach") {
        "unreachable"
    } else if l.contains("busy") || l.contains("020104") || l.contains("010301") {
        "rate_limited"
    } else if l.contains("queue") || l.contains("waiting") {
        "busy"
    } else if l.contains("needs") || l.contains("takes") || l.contains("only reports") {
        "invalid_params"
    } else if l.contains("didn't answer") {
        "no_answer"
    } else {
        "rejected"
    }
}

/// Keep a device's `last_command_error` and say whether it needs publishing:
/// when it changed, and the first time since the plugin started — core kept
/// the one from before.
fn error_changed(
    held: &mut HashMap<String, Option<String>>,
    hc_id: &str,
    now: &Option<String>,
) -> bool {
    let before = held.insert(hc_id.to_string(), now.clone());
    before.as_ref() != Some(now)
}

/// Say how a command went: on the device (`last_command_error`, null once
/// one succeeds), as `cmd/result`, and as a `plugin_command_result` event.
/// `cmd` is the command answered: the answer names it (`_hc.command_id`).
pub async fn report(
    s: &Shared,
    hc_id: &str,
    operation: &str,
    cmd: &Value,
    result: Result<(), String>,
) {
    if let Err(e) = &result {
        warn!(hc_id, operation, error = %e, "The {operation} command to {hc_id} failed: {e}. The sender is told, and the error is kept on the device");
    }
    let now = result.as_ref().err().cloned();
    let changed = error_changed(&mut lock(&s.last_errors), hc_id, &now);
    // Every failure is said, with when: the same error twice is still two
    // failures, and a screen waiting on its command sees the second one.
    let patch = match &now {
        Some(e) => {
            json!({ "last_command_error": e, "last_command_failed_at": crate::state::iso(Utc::now()) })
        }
        None => json!({ "last_command_error": null }),
    };
    if changed || now.is_some() {
        if let Err(e) = s.publisher.publish_state_partial(hc_id, &patch).await {
            warn!(hc_id, error = %e, "Could not record the last command error on {hc_id} in homeCore: {e}. Sent again with the next command result");
            // Not held as said, so the next result says it again.
            lock(&s.last_errors).remove(hc_id);
        }
    }
    // `cmd/result` first: homeCore then ignores this plugin's older
    // `plugin_command_result` events, which any plugin could send.
    let said = match &result {
        Ok(()) => plugin_sdk_rs::CommandResult::ok(),
        Err(e) => plugin_sdk_rs::CommandResult::failed(error_code(e), e.as_str()),
    }
    .for_command(cmd);
    if let Err(e) = s.publisher.publish_command_result(hc_id, &said).await {
        warn!(hc_id, operation, error = %e, "Could not send homeCore the result of the {operation} command to {hc_id}: {e}. The sender waits until homeCore gives up on it");
    }
    let mut payload = json!({
        "plugin_id": s.publisher.plugin_id(),
        "device_id": hc_id,
        "operation": operation,
        "success": result.is_ok(),
    });
    if let Err(e) = &result {
        payload["error"] = json!(e);
        payload["error_code"] = json!(error_code(e));
    }
    if let Err(e) = s
        .publisher
        .publish_event("plugin_command_result", &payload)
        .await
    {
        warn!(hc_id, operation, error = %e, "Could not send the plugin_command_result event for the {operation} command to {hc_id}: {e}. Not resent");
    }
}

// ---------------------------------------------------------------------------
// The tasks
// ---------------------------------------------------------------------------

pub async fn feed_loop(s: Arc<Shared>, mut rx: mpsc::Receiver<FeedEvent>) {
    let mut was_down = false;
    while let Some(ev) = rx.recv().await {
        match ev {
            FeedEvent::Up => {
                {
                    let mut f = lock(&s.feed);
                    f.connected = true;
                    f.since = Some(Utc::now());
                    f.last_error = None;
                    if was_down {
                        f.reconnects += 1;
                    }
                }
                if was_down {
                    // What happened while it was down is only in the devices.
                    s.sweep.notify_one();
                }
                was_down = false;
            }
            FeedEvent::Down(e) => {
                // Down says more than quiet does.
                s.notices.clear("feed_quiet");
                let mut f = lock(&s.feed);
                f.connected = false;
                f.since = Some(Utc::now());
                f.last_error = Some(e);
                was_down = true;
            }
            FeedEvent::Report(r) => s.on_report(r).await,
        }
    }
}

/// Commands to different devices at once, this many at most.
const COMMANDS_AT_ONCE: usize = 4;
/// Commands waiting for one device before more are refused.
const LANE_DEPTH: usize = 16;

/// Hands each command to its device's own queue. One device's commands run
/// in order; different devices' run side by side (up to
/// [`COMMANDS_AT_ONCE`]). A single queue made a plug wait on a lock: a lock
/// takes seconds to answer, and one out of range about 50 s of retries.
pub async fn command_worker(s: Arc<Shared>, mut rx: mpsc::Receiver<(String, Value)>) {
    let gate = Arc::new(Semaphore::new(COMMANDS_AT_ONCE));
    let mut lanes: HashMap<String, mpsc::Sender<Value>> = HashMap::new();
    while let Some((hc_id, cmd)) = rx.recv().await {
        let tx = lanes.entry(hc_id.clone()).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(LANE_DEPTH);
            tokio::spawn(lane(s.clone(), hc_id.clone(), rx, gate.clone()));
            tx
        });
        if let Err(e) = tx.try_send(cmd) {
            let cmd = match e {
                mpsc::error::TrySendError::Full(c) | mpsc::error::TrySendError::Closed(c) => c,
            };
            let s = s.clone();
            tokio::spawn(async move {
                report(
                    &s,
                    &hc_id,
                    &operation_of(&cmd),
                    &cmd,
                    Err("Too many commands waiting for this device; this one was not sent".into()),
                )
                .await;
            });
        }
    }
}

/// One device's commands, in order.
async fn lane(s: Arc<Shared>, hc_id: String, mut rx: mpsc::Receiver<Value>, gate: Arc<Semaphore>) {
    while let Some(cmd) = rx.recv().await {
        // The gate is never closed.
        let _turn = gate.acquire().await;
        s.run_command(&hc_id, &cmd).await;
    }
}

/// A full check on its own task, so the loop keeps answering rescans, a
/// just-paired device and the sweep: a check of 28 devices a second apart
/// takes half a minute, minutes with some unreachable, and all of them used
/// to wait for it. `poll_all` itself refuses a second check while one runs.
fn check_all(s: &Arc<Shared>, why: &'static str) {
    let s = s.clone();
    tokio::spawn(async move { s.poll_all(why).await });
}

pub async fn poll_loop(s: Arc<Shared>) {
    if !s.opts.initial_fetch_delay.is_zero() {
        tokio::time::sleep(s.opts.initial_fetch_delay).await;
        check_all(&s, "start-up");
    }
    let mut poll = tokio::time::interval(s.opts.poll_interval);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    poll.tick().await;
    let mut inv = tokio::time::interval(s.opts.inventory_interval);
    inv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    inv.tick().await;
    // Waits are deadlines, not sleeps inside an arm: a sweep settling or a
    // list read held back used to hold up "Check every device now" and
    // "Rescan devices" for up to two minutes.
    let mut last_sweep: Option<Instant> = None;
    let mut sweep_at: Option<tokio::time::Instant> = None;
    let mut last_stranger: Option<Instant> = None;
    let mut stranger_at: Option<tokio::time::Instant> = None;
    let due = |at: Option<tokio::time::Instant>| {
        tokio::time::sleep_until(at.unwrap_or_else(tokio::time::Instant::now))
    };
    loop {
        tokio::select! {
            _ = s.stranger.notified() => {
                // At most once per STRANGER_EVERY: a device the hub reports
                // but never lists (a shared one) must not hammer the API.
                if stranger_at.is_none() {
                    let wait = last_stranger
                        .map(|t| STRANGER_EVERY.saturating_sub(t.elapsed()))
                        .unwrap_or_default();
                    stranger_at = Some(tokio::time::Instant::now() + wait);
                }
            }
            _ = due(stranger_at), if stranger_at.is_some() => {
                stranger_at = None;
                last_stranger = Some(Instant::now());
                if let Err(e) = s.sync_inventory(false).await {
                    warn!(error = %e, "Could not read YoLink's device list after a report from an unlisted device: {e}. Tried again at the next inventory or the next such report");
                }
            }
            _ = poll.tick() => check_all(&s, "the regular poll"),
            _ = inv.tick() => {
                s.registry().strangers.clear();
                if let Err(e) = s.sync_inventory(false).await {
                    warn!(error = %e, "Could not read YoLink's device list at the regular inventory: {e}. Tried again at the next one");
                }
            }
            _ = s.poll_now.notified() => check_all(&s, "asked for with Check every device now"),
            _ = s.rescan.notified() => {
                s.registry().strangers.clear();
                if let Err(e) = s.sync_inventory(true).await {
                    warn!(error = %e, "Rescan devices (asked for) could not read YoLink's device list: {e}. Nothing changed; press Rescan devices again or wait for the next inventory");
                }
            }
            _ = s.sweep.notified() => {
                if last_sweep.is_some_and(|t| t.elapsed() < SWEEP_EVERY) {
                    debug!("The feed came back again; the last sweep was recent enough");
                } else if sweep_at.is_none() {
                    sweep_at = Some(tokio::time::Instant::now() + SWEEP_SETTLE);
                }
            }
            _ = due(sweep_at), if sweep_at.is_some() => {
                sweep_at = None;
                last_sweep = Some(Instant::now());
                check_all(&s, "the event feed reconnected");
            }
        }
    }
}

pub async fn watch_loop(s: Arc<Shared>) {
    let mut t = tokio::time::interval(WATCH_EVERY);
    loop {
        t.tick().await;
        s.check_silence().await;
        s.check_feed_quiet(Utc::now());
    }
}

/// The SDK's command callback: hand the command to the worker, and when the
/// queue is full say so on the device rather than drop it.
pub fn enqueue(s: &Arc<Shared>, tx: &mpsc::Sender<(String, Value)>, hc_id: String, cmd: Value) {
    if let Err(e) = tx.try_send((hc_id, cmd)) {
        let (hc_id, cmd) = match e {
            mpsc::error::TrySendError::Full(x) | mpsc::error::TrySendError::Closed(x) => x,
        };
        let s = s.clone();
        tokio::spawn(async move {
            report(
                &s,
                &hc_id,
                &operation_of(&cmd),
                &cmd,
                Err("Too many commands waiting for the hub; this one was not sent".into()),
            )
            .await;
        });
    }
}

// ---------------------------------------------------------------------------
// Status, for the page
// ---------------------------------------------------------------------------

/// Signal strength in words, from LoRa dBm.
pub fn signal_words(dbm: Option<i64>) -> &'static str {
    match dbm {
        None => "unknown",
        Some(d) if d >= -90 => "good",
        Some(d) if d >= -105 => "fair",
        Some(_) => "poor",
    }
}

pub fn status(s: &Shared) -> Value {
    let feed = lock(&s.feed).clone();
    let last_poll = *lock(&s.last_poll);
    let polling = *lock(&s.polling);
    let reg = s.registry();
    let devices: Vec<Value> = reg
        .devices
        .values()
        .map(|d| {
            json!({
                "device_id": d.hc_id,
                "name": d.info.name,
                "yolink_type": d.info.device_type,
                "model": d.info.model_name,
                "hub_id": d.info.parent_device_id,
                "kind": d.kind.words(),
                "battery_powered": d.kind.is_battery(),
                "last_report_at": d.last_report.map(iso),
                "battery_level": d.battery_level,
                "rssi": d.signal,
                "signal": signal_words(d.signal),
                "online": d.online,
                "silent": d.silent,
                "metering": d.caps.metering,
                "temperature_only": d.caps.temp_only,
                "firmware": d.version,
                "alerts": d.alerts.iter().map(|a: &PluginAlert| json!({ "topic": a.topic, "reason": a.reason })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "status": "ok",
        "configured": true,
        "mode": match s.mode { Mode::Local => "local", Mode::Cloud => "cloud" },
        "hub": {
            "address": s.host,
            "model": reg.hub.as_ref().and_then(|h| h.model_name.clone()),
            "name": reg.hub.as_ref().map(|h| h.name.clone()),
        },
        "feed": {
            "connected": feed.connected,
            "since": feed.since.map(iso),
            "last_error": feed.last_error,
            "reconnects": feed.reconnects,
        },
        "last_event_at": feed.last_event_at.map(iso),
        "last_poll_at": last_poll.map(iso),
        "polling": polling,
        "silent_after_mins": s.opts.silent_after.num_minutes(),
        "devices": devices,
        "not_bridged": reg.unsupported.values().map(|(name, ty)| json!({ "name": name, "yolink_type": ty })).collect::<Vec<_>>(),
    })
}

/// Raise the notice that says YoLink could not be reached at startup.
pub fn startup_failed(notices: &PluginNotices, e: &anyhow::Error, attempt: u32, of: u32) {
    notices.raise(
        PluginNotice::error(
            "hub_unreachable",
            format!("Couldn't start talking to YoLink (try {attempt} of {of}): {e}"),
        )
        .with_remedy(
            "Check the hub's address and the Client ID and Secret under Configuration. \
             The plugin tries again in a minute, then gives up and homeCore restarts it.",
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echoes_are_recognised() {
        assert!(is_echo("Outlet.getState"));
        assert!(is_echo("LockV2.setState"));
        assert!(is_echo("LockV2.setAttributes"));
        assert!(!is_echo("LeakSensor.Alert"));
        assert!(!is_echo("THSensor.Report"));
        assert!(!is_echo("Outlet.StatusChange"));
        assert!(is_write("Outlet.setState"));
        assert!(is_write("LockV2.setAttributes"));
        assert!(!is_write("Outlet.getState"));
    }

    #[test]
    fn failures_have_kinds() {
        assert_eq!(
            error_code("The hub couldn't reach it (000201). It may be out of range"),
            "unreachable"
        );
        assert_eq!(
            error_code("The hub is busy (020104): too many"),
            "rate_limited"
        );
        assert_eq!(
            error_code("Too many commands waiting for the hub; this one was not sent"),
            "busy"
        );
        assert_eq!(
            error_code("'sound_level' needs 0–3 (mute to high)"),
            "invalid_params"
        );
        assert_eq!(
            error_code("YoLink said no (010200: params is not valid)"),
            "invalid_params"
        );
    }

    /// A bridge over a stand-in hub whose device list is `lists[n]` on the
    /// n-th read (the last one repeated).
    async fn over_fake_hub(lists: Vec<Value>) -> Arc<Shared> {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (url, _) = crate::testing::http(move |req| {
            if req.path.ends_with("/token") {
                return json!({ "access_token": "t", "expires_in": 7200 });
            }
            assert!(req.body.contains("Home.getDeviceList"), "{}", req.body);
            let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let devices = lists[n.min(lists.len() - 1)].clone();
            json!({ "code": "000000", "data": { "devices": devices } })
        })
        .await;
        let tokens = crate::auth::TokenManager::new(
            format!("{url}/open/yolink/token"),
            "c".into(),
            "s".into(),
        );
        Shared::new(
            DevicePublisher::test_instance("plugin.yolink"),
            Arc::new(YolinkApi::new(url, tokens)),
            PluginNotices::test_instance(),
            Options {
                poll_interval: Duration::from_secs(3600),
                inventory_interval: Duration::from_secs(3600),
                poll_device_delay: Duration::ZERO,
                initial_fetch_delay: Duration::ZERO,
                silent_after: Span::minutes(540),
            },
            Mode::Local,
            "127.0.0.1".into(),
            std::env::temp_dir().join("hc-yolink-test-never-written.json"),
        )
    }

    /// A local hub's list has no models and keeps a device's first name.
    /// With a cloud account beside it, both come from the cloud; the cloud
    /// failing later renames nothing back.
    #[tokio::test]
    async fn names_and_models_come_from_the_cloud_beside_a_local_hub() {
        let hub = json!([
            { "deviceId": "aa00000000000001", "token": "t", "name": "MBR Temperature", "type": "THSensor" },
            { "deviceId": "aa00000000000002", "token": "t", "name": "Only on the hub", "type": "THSensor" }
        ]);
        let s = over_fake_hub(vec![hub]).await;
        let up = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let up2 = up.clone();
        let (url, _) = crate::testing::http(move |req| {
            if req.path.ends_with("/token") {
                return json!({ "access_token": "t", "expires_in": 7200 });
            }
            if !up2.load(std::sync::atomic::Ordering::SeqCst) {
                return json!({ "code": "010104", "desc": "down" });
            }
            json!({ "code": "000000", "data": { "devices": [
                { "deviceId": "aa00000000000001", "token": "other", "name": "Bath2 TH", "type": "THSensor", "modelName": "YS8003-UC" }
            ] } })
        })
        .await;
        let tokens = crate::auth::TokenManager::new(
            format!("{url}/open/yolink/token"),
            "c".into(),
            "s".into(),
        );
        s.names_from_cloud(Arc::new(YolinkApi::new(url, tokens)));
        s.sync_inventory(false).await.unwrap();
        {
            let reg = s.registry();
            let d = &reg.devices["aa00000000000001"];
            assert_eq!(d.info.name, "Bath2 TH");
            assert_eq!(d.info.model_name.as_deref(), Some("YS8003-UC"));
            assert_eq!(d.info.token, "t", "the hub's own token is kept");
            assert_eq!(reg.devices["aa00000000000002"].info.name, "Only on the hub");
        }
        up.store(false, std::sync::atomic::Ordering::SeqCst);
        s.sync_inventory(false).await.unwrap();
        assert_eq!(
            s.registry().devices["aa00000000000001"].info.name,
            "Bath2 TH",
            "with the cloud down a device keeps the name it has"
        );
        assert_eq!(
            s.registry().devices["aa00000000000001"]
                .info
                .model_name
                .as_deref(),
            Some("YS8003-UC")
        );
    }

    /// The model is not in every listing. A probe first listed without one
    /// and then with `YS8004` is a probe from then on: no humidity.
    #[tokio::test]
    async fn a_model_learnt_from_a_later_listing_sets_what_the_device_can_do() {
        let bare = json!([{ "deviceId": "aa00000000000001", "token": "t", "name": "Freezer", "type": "THSensor" }]);
        let full = json!([{ "deviceId": "aa00000000000001", "token": "t", "name": "Freezer", "type": "THSensor", "modelName": "YS8004-UC" }]);
        let s = over_fake_hub(vec![bare, full]).await;
        s.sync_inventory(false).await.unwrap();
        assert!(!s.registry().devices["aa00000000000001"].caps.temp_only);
        s.sync_inventory(false).await.unwrap();
        assert!(
            s.registry().devices["aa00000000000001"].caps.temp_only,
            "the model now says it is a probe"
        );
    }

    fn plug() -> Value {
        json!([{ "deviceId": "aa00000000000002", "token": "t", "name": "Humidifier", "type": "Outlet" }])
    }

    fn set_state(on: &str) -> YolinkReport {
        YolinkReport {
            device_id: "aa00000000000002".into(),
            event: "Outlet.setState".into(),
            time: None,
            data: json!({ "state": on }),
        }
    }

    /// A plug switched in the YoLink app comes as `Outlet.setState`, like
    /// the echo of homeCore's own command. It is a change from outside, and
    /// used to be dropped until the hourly check.
    #[tokio::test]
    async fn a_write_from_another_app_is_taken_and_our_echo_is_not() {
        let s = over_fake_hub(vec![plug()]).await;
        s.sync_inventory(false).await.unwrap();
        s.on_report(set_state("open")).await;
        assert_eq!(
            s.registry().devices["aa00000000000002"].published.get("on"),
            Some(&json!(true))
        );
        // homeCore just sent one: what the hub repeats now is its echo.
        s.registry()
            .devices
            .get_mut("aa00000000000002")
            .unwrap()
            .last_command_at = Some(Utc::now());
        s.on_report(set_state("closed")).await;
        assert_eq!(
            s.registry().devices["aa00000000000002"].published.get("on"),
            Some(&json!(true)),
            "our own echo is not news"
        );
    }

    /// Connected with nothing arriving for hours (a wrong Network ID) is
    /// said on the page, and cleared by the next report.
    #[tokio::test]
    async fn a_connected_feed_that_stays_quiet_is_said() {
        let s = over_fake_hub(vec![plug()]).await;
        s.sync_inventory(false).await.unwrap();
        let start = Utc::now() - Span::hours(4);
        {
            let mut f = lock(&s.feed);
            f.connected = true;
            f.since = Some(start);
        }
        s.check_feed_quiet(start + Span::hours(2));
        assert!(!s.notices.current().iter().any(|n| n.code == "feed_quiet"));
        s.check_feed_quiet(Utc::now());
        assert!(s.notices.current().iter().any(|n| n.code == "feed_quiet"));
        s.on_report(set_state("open")).await;
        assert!(!s.notices.current().iter().any(|n| n.code == "feed_quiet"));
    }

    /// core keeps `last_command_error` across a restart of the plugin. The
    /// first command after a start says it, so an error from before the
    /// restart is cleared by the next success instead of staying for good.
    #[test]
    fn the_first_result_after_a_restart_says_the_error() {
        let mut held = HashMap::new();
        assert!(error_changed(&mut held, "yolink.a", &None), "said once");
        assert!(!error_changed(&mut held, "yolink.a", &None), "not again");
        let e = Some("The hub is busy".to_string());
        assert!(error_changed(&mut held, "yolink.a", &e));
        assert!(!error_changed(&mut held, "yolink.a", &e));
        assert!(error_changed(&mut held, "yolink.a", &None));
    }

    #[test]
    fn the_operation_is_what_was_set() {
        let cmd = json!({ "_hc": {}, "correlation_id": "x", "sound_level": 1 });
        assert_eq!(operation_of(&cmd), "sound_level");
    }

    #[test]
    fn a_report_is_an_outside_change_and_a_hand_is_physical() {
        let ext = provenance(&json!({ "water_detected": true }));
        assert_eq!(serde_json::to_value(&ext.kind).unwrap(), json!("external"));
        let hand = provenance(&json!({ "locked": false, "last_lock_method": "fingerprint" }));
        assert_eq!(serde_json::to_value(&hand.kind).unwrap(), json!("physical"));
        let app = provenance(&json!({ "locked": false, "last_lock_method": "app" }));
        assert_eq!(serde_json::to_value(&app.kind).unwrap(), json!("external"));
    }

    #[test]
    fn signal_in_words() {
        assert_eq!(signal_words(Some(-71)), "good");
        assert_eq!(signal_words(Some(-100)), "fair");
        assert_eq!(signal_words(Some(-115)), "poor");
        assert_eq!(signal_words(None), "unknown");
    }

    #[test]
    fn said_names_the_codes() {
        let e: anyhow::Error = ApiError {
            code: "020104".into(),
            desc: "Device is busy".into(),
        }
        .into();
        assert!(said(&e).contains("busy"));
        let e: anyhow::Error = ApiError {
            code: "000201".into(),
            desc: String::new(),
        }
        .into();
        assert_eq!(error_code(&said(&e)), "unreachable");
    }

    /// Every documented code is in words, and its kind reaches cmd/result.
    #[test]
    fn api_codes_are_said_plainly() {
        let said_of = |code: &str| {
            said(
                &ApiError {
                    code: code.into(),
                    desc: String::new(),
                }
                .into(),
            )
        };
        let s = said_of("010203");
        assert_eq!(
            s,
            "YoLink said no (010203: this device doesn't support that command)"
        );
        assert_eq!(error_code(&s), "unsupported");
        let s = said_of("010102");
        assert!(s.starts_with("YoLink refused the sign-in (010102"), "{s}");
        assert_eq!(error_code(&s), "auth_failed");
        assert_eq!(error_code(&said_of("010200")), "invalid_params");
        assert_eq!(error_code(&said_of("010301")), "rate_limited");
        assert_eq!(error_code(&said_of("020101")), "not_found");
        assert_eq!(error_code(&said_of("010000")), "unavailable");
        // An unknown code keeps YoLink's own words.
        let s = said(
            &ApiError {
                code: "123456".into(),
                desc: "Something new".into(),
            }
            .into(),
        );
        assert_eq!(s, "YoLink said no (123456: Something new)");
        assert_eq!(error_code(&s), "rejected");
    }
}
