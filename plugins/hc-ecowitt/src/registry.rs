//! Dynamic device registry — auto-registers devices with homeCore on first sight.

use plugin_sdk_rs::{CommandResult, DevicePublisher};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::parser::DeviceUpdate;

/// Tracks which devices have been registered with homeCore.
/// On first sight of a device_id, registers it automatically.
pub struct DeviceRegistry {
    registered: HashSet<String>,
    /// What each device's published schema describes: every attribute it has
    /// reported, by the value it was described from.
    ///
    /// The schema is derived from what a device actually reports, and that set
    /// grows as sensors are paired. Republishing on every reading would churn a
    /// retained topic several times a minute for no change, so it is published
    /// only when a report carries a name it does not describe yet.
    published_attrs: std::collections::HashMap<String, Map<String, Value>>,
    /// Set by the `republish_devices` action; read once on the next report.
    force_republish: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// When each device's readings last arrived, this run.
    last_reported: HashMap<String, Instant>,
    /// Devices said offline because their readings stopped; said online
    /// again by their next reading.
    stale: HashSet<String>,
    /// When the plugin started: what a device never reported this run is
    /// measured from.
    started: Instant,
    /// When the last report was processed, and how far apart reports come.
    last_batch: Option<Instant>,
    report_every: Duration,
    publisher: DevicePublisher,
    #[allow(dead_code)]
    plugin_id: String,
}

/// How often the gateway is taken to report until two reports have been
/// seen: its default upload interval.
pub const DEFAULT_REPORT_EVERY: Duration = Duration::from_secs(60);

/// How long a sensor may go without a reading before it is said offline:
/// three reports missed in a row, and never less than 90 seconds.
///
/// The gateway reports on a fixed interval and repeats a sensor's last value
/// through a few missed radio packets itself, so three reports without a
/// sensor is a dead battery, a sensor out of range, or a gateway that has
/// stopped reporting. With the usual 60 s interval that is three minutes.
pub fn stale_after(report_every: Duration) -> Duration {
    (report_every * 3).max(Duration::from_secs(90))
}

/// The gap between two reports, as an interval to judge silence by: kept
/// between 10 seconds and 10 minutes, so an upload and a poll landing
/// together, or one long outage, can't make the limit absurd.
pub fn report_interval(gap: Duration) -> Duration {
    gap.clamp(Duration::from_secs(10), Duration::from_secs(600))
}

/// The devices whose readings have stopped: every known sensor not said
/// offline yet whose last reading (or, with none this run, the plugin's
/// start) is `after` or more ago. The gateway's own device is left out; its
/// reads decide whether it is online.
pub fn newly_stale(
    known: &HashSet<String>,
    last_reported: &HashMap<String, Instant>,
    already: &HashSet<String>,
    started: Instant,
    now: Instant,
    after: Duration,
) -> Vec<String> {
    let mut out: Vec<String> = known
        .iter()
        .filter(|id| !already.contains(*id))
        .filter(|id| {
            !id.rsplit('.')
                .next()
                .is_some_and(|local| local.starts_with("gw_"))
        })
        .filter(|id| {
            let last = last_reported.get(*id).copied().unwrap_or(started);
            now.saturating_duration_since(last) >= after
        })
        .cloned()
        .collect();
    out.sort();
    out
}

impl DeviceRegistry {
    pub fn new(publisher: DevicePublisher, plugin_id: String, config_path: &str) -> Self {
        remove_dead_snapshot(config_path);
        Self {
            registered: HashSet::new(),
            published_attrs: std::collections::HashMap::new(),
            force_republish: None,
            last_reported: HashMap::new(),
            stale: HashSet::new(),
            started: Instant::now(),
            last_batch: None,
            report_every: DEFAULT_REPORT_EVERY,
            publisher,
            plugin_id,
        }
    }

    /// How long without a reading makes a sensor offline, from how often the
    /// gateway has been reporting.
    pub fn stale_after(&self) -> Duration {
        stale_after(self.report_every)
    }

    /// Say offline every sensor whose readings have stopped for
    /// [`Self::stale_after`], once each. Without this a gateway that drops
    /// off the network leaves its sensors looking online with old readings.
    pub async fn mark_stale(&mut self) {
        let mut known = self.publisher.known_devices();
        known.extend(self.registered.iter().cloned());
        let now = Instant::now();
        let after = self.stale_after();
        for id in newly_stale(
            &known,
            &self.last_reported,
            &self.stale,
            self.started,
            now,
            after,
        ) {
            let secs = after.as_secs();
            match self.publisher.publish_availability(&id, false).await {
                Ok(()) => {
                    warn!(device_id = %id, silent_for_secs = secs, "No reading from {id} for {secs} seconds, three reports in a row, so it is marked offline in homeCore. Its battery may be flat, it may be out of range, or the gateway has stopped reporting. It is marked online again with its next reading");
                    self.stale.insert(id);
                }
                Err(e) => {
                    warn!(device_id = %id, error = %e, "Could not mark {id} offline in homeCore after {secs} seconds without a reading: {e}. Tried again in 30 seconds");
                }
            }
        }
    }

    /// Wire the flag `republish_devices` sets.
    pub fn with_force_republish(&mut self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.force_republish = Some(flag);
    }

    /// Forget what has been described, so the next report describes it again.
    ///
    /// **What `republish_devices` sets.** Schema publication is gated on the
    /// reported attribute set having changed, which is right for a station
    /// posting every minute and wrong when core has lost a schema — an
    /// unregister deletes the device *and* its schema, a restore from an older
    /// backup predates it — because the set has not changed and nothing
    /// republishes. Only restarting the plugin helped.
    ///
    /// Takes effect on the gateway's next report rather than immediately:
    /// this plugin is a receiver, and there is nothing to describe until the
    /// hardware says something.
    pub fn forget_published_schemas(&mut self) {
        self.published_attrs.clear();
    }

    /// Process a batch of device updates: register new devices, publish state for all.
    pub async fn process_updates(&mut self, updates: Vec<DeviceUpdate>) {
        // A person asked for everything to be described again, and this is the
        // first report since. Exactly once: the flag clears as it is read.
        if self
            .force_republish
            .as_ref()
            .is_some_and(|f| f.swap(false, std::sync::atomic::Ordering::Relaxed))
        {
            info!("Describing every device to homeCore again with this report, because a republish was asked for");
            self.forget_published_schemas();
        }

        if !updates.is_empty() {
            let now = Instant::now();
            if let Some(last) = self.last_batch {
                self.report_every = report_interval(now.saturating_duration_since(last));
            }
            self.last_batch = Some(now);
        }

        for update in updates {
            let device_id = match self.publisher.device_id(&update.local_id) {
                Ok(id) => id,
                Err(e) => {
                    warn!(local_id = %update.local_id, error = %e, "Skipping the reading for {} ({}): it makes no valid device id: {e}", update.name, update.local_id);
                    continue;
                }
            };
            if !self.registered.contains(&device_id) {
                self.register_device(&device_id, &update).await;
            }
            self.last_reported.insert(device_id.clone(), Instant::now());
            if self.stale.contains(&device_id) {
                match self.publisher.publish_availability(&device_id, true).await {
                    Ok(()) => {
                        info!(device_id = %device_id, "{} ({device_id}) is reporting again, so it is marked online in homeCore", update.name);
                        self.stale.remove(&device_id);
                    }
                    Err(e) => {
                        warn!(device_id = %device_id, error = %e, "Could not mark {} ({device_id}) online in homeCore now that it reports again: {e}. Tried again with the next report", update.name);
                    }
                }
            }
            self.publish_schema_if_changed(&device_id, &update).await;
            if let Err(e) = self
                .publisher
                .publish_state(&device_id, &update.state)
                .await
            {
                warn!(device_id, error = %e, "Could not send the new readings of {} ({device_id}) to homeCore: {e}. They are sent again with the next report", update.name);
            }
        }
    }

    /// Publish this device's schema when the set of attributes it reports has
    /// changed since last time — first sighting included.
    async fn publish_schema_if_changed(&mut self, device_id: &str, update: &DeviceUpdate) {
        let Some(described) = self.schema_change(device_id, &update.state) else {
            return;
        };
        let value = Value::Object(described.clone());
        if let Err(e) = crate::schema::publish(&self.publisher, device_id, &value).await {
            warn!(device_id, error = %e, "Could not send homeCore the attribute labels of {} ({device_id}): {e}. Tried again with the next report", update.name);
            return;
        }
        self.published_attrs
            .insert(device_id.to_string(), described);
    }

    /// What the schema describes after `state` — every attribute the device
    /// has reported, by its latest value — or `None` when the one published
    /// already covers it. A reading missing from one report stays described.
    fn schema_change(&self, device_id: &str, state: &Value) -> Option<Map<String, Value>> {
        let obj = state.as_object()?;
        let before = self.published_attrs.get(device_id);
        if before.is_some_and(|b| obj.keys().all(|k| b.contains_key(k))) {
            return None;
        }
        let mut described = before.cloned().unwrap_or_default();
        described.extend(obj.iter().map(|(k, v)| (k.clone(), v.clone())));
        Some(described)
    }

    async fn register_device(&mut self, device_id: &str, update: &DeviceUpdate) {
        if let Err(e) = self
            .publisher
            .register_device_full(
                device_id,
                &update.name,
                Some(update.device_type),
                None, // area — not known from sensor data
                None,
            )
            .await
        {
            warn!(device_id = %device_id, error = %e, "Could not register {} ({device_id}) with homeCore, first seen in the station's data: {e}. Tried again with the next report", update.name);
            return;
        }

        if let Err(e) = self.publisher.subscribe_commands(device_id).await {
            warn!(device_id = %device_id, error = %e, "Could not listen for homeCore commands to {} ({device_id}): {e}. Commands to it go unanswered until the plugin restarts", update.name);
        }

        if let Err(e) = self.publisher.publish_availability(device_id, true).await {
            warn!(device_id, error = %e, "Could not mark {} ({device_id}) online in homeCore after registering it: {e}. Not sent again until the plugin restarts", update.name);
        }

        info!(device_id = %device_id, device_type = update.device_type, name = %update.name, "Registered {} ({}), first seen in the station's data", update.name, device_id);
        self.registered.insert(device_id.to_string());
    }

    /// The devices the gateway has reported since the plugin started.
    pub fn reported(&self) -> &HashSet<String> {
        &self.registered
    }
}

/// `.published-device-ids.json` beside the config: written by this registry
/// on every new device and read by nothing (the SDK keeps its own snapshot,
/// `.published-device-ids.<plugin_id>.json`), and shared by every copy of
/// the plugin. No longer written; an old one is removed.
fn remove_dead_snapshot(config_path: &str) {
    let dead = Path::new(config_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(".published-device-ids.json");
    match std::fs::remove_file(&dead) {
        Ok(()) => {
            info!(path = %dead.display(), "Removed {}, an old device-id file nothing reads any more", dead.display())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            warn!(path = %dead.display(), error = %e, "Could not remove {}, an old device-id file nothing reads any more: {e}. It is harmless; delete it by hand", dead.display())
        }
    }
}

/// What a command for one of this plugin's devices gets: Ecowitt sensors
/// only report, so there is nothing to set. Said at once on the device's
/// `cmd/result`, rather than the command waiting unanswered until homeCore
/// gives up on it.
pub fn command_refusal() -> CommandResult {
    CommandResult::failed(
        "read_only",
        "Ecowitt sensors only report readings; there is nothing to set on them.",
    )
}

/// Refuse a command for `device_id` (see [`command_refusal`]).
pub async fn refuse_command(
    publisher: &DevicePublisher,
    device_id: &str,
    command: &serde_json::Value,
) {
    warn!(
        device_id,
        "Refused a command for {device_id}: Ecowitt sensors only report readings, nothing on them can be set. The sender is told so"
    );
    if let Err(e) = publisher
        .publish_command_result(device_id, &command_refusal().for_command(command))
        .await
    {
        warn!(device_id, error = %e, "Could not send homeCore the refusal of a command for {device_id}: {e}. The command waits until homeCore gives up on it");
    }
}

#[cfg(test)]
mod tests {
    /// A command for a sensor is answered at once on its `cmd/result`:
    /// failed, `read_only` — never left for homeCore to time out.
    #[tokio::test]
    async fn a_command_is_refused_as_read_only() {
        let (publisher, recorder) = DevicePublisher::recording("plugin.ecowitt");
        super::refuse_command(&publisher, "ecowitt.temp_1", &serde_json::json!({})).await;
        let results = recorder.published_on("homecore/devices/ecowitt/temp_1/cmd/result");
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0]["ok"], false, "{}", results[0]);
        assert_eq!(results[0]["code"], "read_only", "{}", results[0]);
    }

    use super::*;

    /// The house's ecowitt devices' local ids
    /// (`sandbox/replica/house/devices.json`).
    const HOUSE: [&str; 6] = [
        "weather",
        "indoor",
        "piezo_rain",
        "lightning",
        "temp_1",
        "gw_7c87cebe93c4",
    ];

    #[test]
    fn ids_for_the_house() {
        let publisher = DevicePublisher::test_instance("plugin.ecowitt");
        for local in HOUSE {
            assert_eq!(
                publisher.device_id(local).unwrap(),
                format!("ecowitt.{local}")
            );
        }
    }

    /// A report without one of a device's readings — a value the gateway
    /// could not read (`--`), or the poll and the upload naming slightly
    /// different sets — does not take that reading out of its schema: the
    /// schema describes everything the device has reported, so it is not
    /// republished smaller and then larger again report by report.
    #[test]
    fn a_reading_missing_from_one_report_stays_in_the_schema() {
        let mut reg = DeviceRegistry::new(
            DevicePublisher::test_instance("plugin.ecowitt"),
            "plugin.ecowitt".into(),
            "/nonexistent/config.toml",
        );
        let id = "ecowitt.temp_1";
        let full =
            serde_json::json!({ "temperature": 20.5, "humidity": 40.0, "battery_low": false });
        let described = reg.schema_change(id, &full).expect("first sight");
        reg.published_attrs.insert(id.into(), described);

        let lost = serde_json::json!({ "humidity": 41.0, "battery_low": false });
        assert!(
            reg.schema_change(id, &lost).is_none(),
            "a reading that went missing for one report is still described"
        );

        let more = serde_json::json!({ "humidity": 41.0, "battery_low": false, "voltage": 1.4 });
        let described = reg.schema_change(id, &more).expect("a new reading");
        let mut names: Vec<&String> = described.keys().collect();
        names.sort();
        assert_eq!(names, ["battery_low", "humidity", "temperature", "voltage"]);
        assert_eq!(
            described["temperature"], 20.5,
            "described from its last value"
        );
    }

    /// The dead snapshot goes; the SDK's own (scoped) one stays.
    #[test]
    fn only_the_dead_snapshot_is_removed() {
        let dir = std::env::temp_dir().join(format!("hc-ecowitt-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dead = dir.join(".published-device-ids.json");
        let sdk = dir.join(".published-device-ids.plugin.ecowitt.json");
        std::fs::write(&dead, "[]").unwrap();
        std::fs::write(&sdk, "[]").unwrap();
        let config = dir.join("plugin.ecowitt.toml");
        remove_dead_snapshot(config.to_str().unwrap());
        assert!(!dead.exists());
        assert!(sdk.exists());
        // Nothing there is fine too.
        remove_dead_snapshot(config.to_str().unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod stale_tests {
    use super::*;

    fn ids(v: &[&str]) -> HashSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_sensor_with_no_reading_for_long_enough_is_stale_and_the_gateway_never_is() {
        let started = Instant::now();
        let now = started + Duration::from_secs(10 * 60);
        let known = ids(&[
            "ecowitt.temp_1",
            "ecowitt.temp_3",
            "ecowitt.gw_7c87cebe93c4",
        ]);
        // temp_1 reported a minute ago; temp_3 has said nothing this run.
        let last = HashMap::from([("ecowitt.temp_1".to_string(), now - Duration::from_secs(60))]);
        let stale = newly_stale(
            &known,
            &last,
            &HashSet::new(),
            started,
            now,
            Duration::from_secs(180),
        );
        assert_eq!(stale, ["ecowitt.temp_3"]);
    }

    #[test]
    fn nothing_is_stale_just_after_starting_and_none_is_said_twice() {
        let started = Instant::now();
        let known = ids(&["ecowitt.temp_1", "ecowitt.weather"]);
        let soon = started + Duration::from_secs(60);
        assert!(newly_stale(
            &known,
            &HashMap::new(),
            &HashSet::new(),
            started,
            soon,
            Duration::from_secs(180),
        )
        .is_empty());

        let later = started + Duration::from_secs(200);
        let already = ids(&["ecowitt.temp_1"]);
        let stale = newly_stale(
            &known,
            &HashMap::new(),
            &already,
            started,
            later,
            Duration::from_secs(180),
        );
        assert_eq!(stale, ["ecowitt.weather"]);
    }

    #[test]
    fn three_missed_reports_make_a_sensor_offline_never_sooner_than_90_seconds() {
        assert_eq!(stale_after(DEFAULT_REPORT_EVERY), Duration::from_secs(180));
        assert_eq!(
            stale_after(Duration::from_secs(16)),
            Duration::from_secs(90)
        );
        assert_eq!(
            stale_after(Duration::from_secs(300)),
            Duration::from_secs(900)
        );
        // An upload and a poll together, or an outage, don't set the pace.
        assert_eq!(
            report_interval(Duration::from_millis(200)),
            Duration::from_secs(10)
        );
        assert_eq!(
            report_interval(Duration::from_secs(4 * 3600)),
            Duration::from_secs(600)
        );
    }
}
