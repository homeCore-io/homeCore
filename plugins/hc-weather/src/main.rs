//! hc-weather: the weather for a place, as a homeCore device.
//!
//! One device per place, `<instance>.<id>` (`weather.home`): the weather now, today's figures,
//! seven days (`forecast`, which the app's Weather card draws), the next 24
//! hours (`forecast_hourly`, for automations) and the air, from Open-Meteo;
//! and the national weather service's warnings as homeCore alerts, with
//! `alert_level` for automations. With no places configured it reports the
//! house, where homeCore's `[location]` says it is.
//!
//! Each kind of reading has its own timer (the weather now every 15 minutes,
//! as often as Open-Meteo updates it; the forecast every half hour; warnings
//! every two minutes), so one slow service holds up nothing else. Only what
//! changed is published.
//!
//! Data: Open-Meteo.com (CC BY 4.0), the US National Weather Service, and
//! MeteoAlarm.

mod alerts;
mod conditions;
mod config;
#[cfg(test)]
mod fake;
mod locations;
mod maps;
mod openmeteo;
mod schema;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use locations::{Alerts, Place};
use plugin_sdk_rs::mqtt_log_layer::{MqttLogHandle, MqttLogLayer};
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{DevicePublisher, PluginClient, PluginConfig, PluginNotices};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use config::Config;

#[tokio::main]
async fn main() {
    let (mqtt_layer, mqtt_logs) = MqttLogLayer::new();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "hc_weather=info,plugin_sdk_rs=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(mqtt_layer)
        .init();

    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/config.toml".to_string());

    if let Err(e) = run(&config_path, mqtt_logs).await {
        error!(
            config = %config_path,
            error = %format!("{e:#}"),
            "hc-weather stopped: {e:#}. It exits and homeCore starts it again after a pause; if this repeats, check the settings file {config_path} and the broker login"
        );
        std::process::exit(1);
    }
}

/// The folder the map pictures are kept in and served from: beside the
/// config.
fn files_dir(config_path: &str, plugin_id: &str) -> PathBuf {
    plugin_sdk_rs::instance_file(
        &Path::new(config_path)
            .parent()
            .unwrap_or(Path::new("."))
            .join(".weather-files"),
        plugin_id,
        config::PACKAGE,
    )
}

fn snapshot_path(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(".published-device-ids.json")
}

/// The services a place is read from, each on its own timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Source {
    Now,
    Forecast,
    Air,
    Warnings,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Now => "now",
            Source::Forecast => "forecast",
            Source::Air => "air",
            Source::Warnings => "warnings",
        }
    }
}

/// What the plugin's page shows for a place.
#[derive(Debug, Clone, Default)]
struct PlaceStatus {
    device_id: String,
    name: String,
    latitude: f64,
    longitude: f64,
    country: Option<String>,
    warnings_from: &'static str,
    updated: BTreeMap<&'static str, DateTime<Utc>>,
    failing: BTreeMap<&'static str, String>,
}

struct Shared {
    publisher: DevicePublisher,
    notices: PluginNotices,
    http: reqwest::Client,
    cfg: config::WeatherSection,
    /// The NWS asks for a User-Agent that names the program and a contact.
    nws_agent: String,
    /// Each device's state as last published.
    state: Mutex<HashMap<String, Map<String, Value>>>,
    status: Mutex<BTreeMap<String, PlaceStatus>>,
    /// Each device's warnings as last said, so they're said again only when
    /// they change.
    said: Mutex<HashMap<String, Vec<alerts::WxAlert>>>,
    /// Woken by the `refresh` action: every timer runs now.
    refresh: Notify,
    /// How many reads of the weather services are under way, for the
    /// pages' "refreshing" sign.
    reading: std::sync::atomic::AtomicUsize,
    /// Each place's radar and cloud pictures.
    maps: maps::Maps,
    /// The places' ids in the order the settings list them, which is the
    /// order the pages show them in.
    order: Mutex<Vec<String>>,
    /// Set once every place has been looked up and started: until then an
    /// empty list of places means "still starting", not "none".
    started: std::sync::atomic::AtomicBool,
}

impl Shared {
    /// The places as the settings list them (any other after, by id).
    fn in_order<'a>(
        &self,
        all: &'a BTreeMap<String, PlaceStatus>,
    ) -> Vec<(&'a String, &'a PlaceStatus)> {
        let order = self.order.lock().expect("order");
        let mut list: Vec<_> = all.iter().collect();
        list.sort_by_key(|(id, _)| order.iter().position(|o| o == *id).unwrap_or(usize::MAX));
        list
    }
}

impl Shared {
    /// Publish what changed in `patch` for a device.
    async fn merge(&self, device_id: &str, patch: Map<String, Value>) {
        let changed: Map<String, Value> = {
            let mut all = self.state.lock().expect("state");
            let now = all.entry(device_id.to_string()).or_default();
            patch
                .into_iter()
                .filter(|(k, v)| {
                    let differs = now.get(k) != Some(v);
                    if differs {
                        now.insert(k.clone(), v.clone());
                    }
                    differs
                })
                .collect()
        };
        if changed.is_empty() {
            return;
        }
        let keys: Vec<String> = changed.keys().cloned().collect();
        if let Err(e) = self
            .publisher
            .publish_state_partial(device_id, &Value::Object(changed))
            .await
        {
            warn!(
                device_id,
                error = %e,
                "Could not publish the new weather readings ({}) for {device_id} to homeCore: {e}. They are sent again after the next read",
                keys.join(", ")
            );
            // Not published, so not remembered as said: the next read sends
            // these again instead of finding nothing changed.
            if let Some(now) = self.state.lock().expect("state").get_mut(device_id) {
                for k in &keys {
                    now.remove(k);
                }
            }
        }
    }

    /// Record how a read went, and say so on the plugin's page if a service
    /// can't be reached from any place.
    fn note(&self, place: &str, source: Source, result: Result<(), String>) {
        let failing: Vec<(String, String)> = {
            let mut all = self.status.lock().expect("status");
            if let Some(s) = all.get_mut(place) {
                match result {
                    Ok(()) => {
                        s.updated.insert(source.name(), Utc::now());
                        s.failing.remove(source.name());
                    }
                    Err(e) => {
                        s.failing.insert(source.name(), e);
                    }
                }
            }
            all.values()
                .filter_map(|s| {
                    s.failing
                        .get(source.name())
                        .map(|e| (s.name.clone(), e.clone()))
                })
                .collect()
        };
        let (code, service) = match source {
            Source::Warnings => ("unreachable_warnings", "the weather service's warnings"),
            _ => ("unreachable_open_meteo", "Open-Meteo"),
        };
        let code = format!("{code}_{}", source.name());
        if failing.is_empty() {
            self.notices.clear(&code);
        } else {
            let (who, why) = &failing[0];
            self.notices.raise(
                PluginNotice::warning(
                    code,
                    format!("Can't read {service} ({}) for {who}: {why}", source.name()),
                )
                .with_remedy(
                    "It tries again on its next turn. Check this machine can reach the internet.",
                ),
            );
        }
    }
}

async fn get_json(http: &reqwest::Client, url: &str, agent: Option<&str>) -> Result<Value> {
    let mut req = http.get(url);
    if let Some(a) = agent {
        req = req
            .header(reqwest::header::USER_AGENT, a)
            .header(reqwest::header::ACCEPT, "application/geo+json");
    }
    // The address carries the place's latitude and longitude: the cause is
    // kept, the address left out.
    let res = req
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("no answer")?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    Ok(res.json().await.map_err(reqwest::Error::without_url)?)
}

/// One read of one source for one place.
async fn read(shared: &Shared, place: &Place, source: Source) -> Result<Map<String, Value>> {
    let c = &shared.cfg;
    let (lat, lon) = (place.latitude, place.longitude);
    match source {
        Source::Now => {
            let v = get_json(
                &shared.http,
                &openmeteo::current_url(&c.forecast_url, lat, lon),
                None,
            )
            .await?;
            openmeteo::parse_current(&v)
        }
        Source::Forecast => {
            let v = get_json(
                &shared.http,
                &openmeteo::forecast_url(&c.forecast_url, lat, lon),
                None,
            )
            .await?;
            openmeteo::parse_forecast(&v)
        }
        Source::Air => {
            let v = get_json(
                &shared.http,
                &openmeteo::air_url(&c.air_quality_url, lat, lon),
                None,
            )
            .await?;
            openmeteo::parse_air(&v)
        }
        Source::Warnings => {
            let now = Utc::now();
            let found = match &place.alerts {
                Alerts::Off => Vec::new(),
                Alerts::Nws => {
                    let url = format!(
                        "{}/alerts/active?point={:.4},{:.4}",
                        c.nws_url.trim_end_matches('/'),
                        lat,
                        lon
                    );
                    let v = get_json(&shared.http, &url, Some(&shared.nws_agent)).await?;
                    alerts::parse_nws(&v, now)
                }
                Alerts::Meteoalarm { feed, area } => {
                    let url = format!("{}/feeds-{feed}", c.meteoalarm_url.trim_end_matches('/'));
                    let v = get_json(&shared.http, &url, None).await?;
                    alerts::parse_meteoalarm(&v, area, now)
                }
            };
            let id = place.device_id.clone();
            let changed = shared.said.lock().expect("said").get(&id) != Some(&found);
            if changed {
                // Remembered as said only once said: a failed publish is
                // tried again on the next read, not taken as done.
                shared
                    .publisher
                    .set_alerts(&id, &alerts::to_plugin_alerts(&found))
                    .await?;
                shared
                    .said
                    .lock()
                    .expect("said")
                    .insert(id.clone(), found.clone());
                if !found.is_empty() {
                    info!(
                        device_id = %id,
                        count = found.len(),
                        "Weather warnings for {} ({id}) changed: {} in force now",
                        place.name,
                        found.len()
                    );
                }
            }
            Ok(alerts::summary(&found))
        }
    }
}

/// The places as configured, the first of each id kept; and the ids given
/// to more than one.
fn first_of_each_id(
    entries: Vec<config::LocationEntry>,
) -> (Vec<config::LocationEntry>, Vec<String>) {
    let mut seen = HashSet::new();
    let mut twice = Vec::new();
    let kept = entries
        .into_iter()
        .filter(|e| {
            let first = seen.insert(e.id.clone());
            if !first && !twice.contains(&e.id) {
                twice.push(e.id.clone());
            }
            first
        })
        .collect();
    (kept, twice)
}

impl Shared {
    /// Warnings already said whose end has passed, unsaid: for when the
    /// service can't be asked whether they have.
    async fn drop_ended(&self, device_id: &str, now: DateTime<Utc>) {
        let left = {
            let said = self.said.lock().expect("said");
            match said.get(device_id).and_then(|found| still_on(found, now)) {
                Some(left) => left,
                None => return,
            }
        };
        if let Err(e) = self
            .publisher
            .set_alerts(device_id, &alerts::to_plugin_alerts(&left))
            .await
        {
            // What was said stays as it was, so the next failed read tries
            // clearing them again.
            warn!(
                device_id,
                error = %e,
                "Could not clear the weather warnings for {device_id} whose end has passed (the warnings service can't be read): {e}. Tried again after the next failed read"
            );
            return;
        }
        self.said
            .lock()
            .expect("said")
            .insert(device_id.to_string(), left.clone());
        self.merge(device_id, alerts::summary(&left)).await;
    }
}

/// The warnings whose end hasn't passed, when some has; `None` when none has.
fn still_on(found: &[alerts::WxAlert], now: DateTime<Utc>) -> Option<Vec<alerts::WxAlert>> {
    let left: Vec<_> = found
        .iter()
        .filter(|a| a.until.is_none_or(|t| t > now))
        .cloned()
        .collect();
    (left.len() != found.len()).then_some(left)
}

/// How long to wait after `failed` reads in a row: a minute, doubling each
/// time, never longer than the usual turn. A blip then costs a minute of old
/// weather rather than a whole turn.
fn retry_after(failed: u32, every: Duration) -> Duration {
    if failed == 0 {
        return every;
    }
    let secs = 60u64.saturating_mul(1 << (failed - 1).min(10));
    Duration::from_secs(secs).min(every)
}

/// Read one source for one place, now and then every `every`, or sooner
/// when someone asks for a refresh or the last read failed.
async fn poll(shared: Arc<Shared>, place: Place, source: Source, every: Duration) {
    let id = place.device_id.clone();
    let mut misses = 0u32;
    let mut failed = 0u32;
    let mut online = false;
    loop {
        shared
            .reading
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let got = read(&shared, &place, source).await;
        shared
            .reading
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        match got {
            Ok(patch) => {
                failed = 0;
                shared.merge(&id, patch).await;
                shared.note(&place.id, source, Ok(()));
                if source == Source::Now {
                    misses = 0;
                    if !online {
                        // Taken as said only once it is: a failed publish
                        // is tried again on the next read.
                        match shared.publisher.publish_availability(&id, true).await {
                            Ok(()) => online = true,
                            Err(e) => {
                                warn!(
                                    device_id = %id,
                                    error = %e,
                                    "Read the weather for {} ({id}) but could not mark it online in homeCore: {e}. Tried again after the next read",
                                    place.name
                                )
                            }
                        }
                    }
                }
            }
            Err(e) => {
                failed += 1;
                warn!(
                    device_id = %id,
                    source = source.name(),
                    failed,
                    error = %format!("{e:#}"),
                    "Could not read the {} weather for {} ({id}): {e:#}. Trying again in {} s",
                    source.name(),
                    place.name,
                    retry_after(failed, every).as_secs()
                );
                shared.note(&place.id, source, Err(format!("{e:#}")));
                // Warnings already said stay said while the service can't be
                // asked, but not past their own end.
                if source == Source::Warnings {
                    shared.drop_ended(&id, Utc::now()).await;
                }
                // The weather now unread twice running: say the device is
                // offline rather than show old weather as current.
                if source == Source::Now {
                    misses += 1;
                    if misses >= 2 && online {
                        match shared.publisher.publish_availability(&id, false).await {
                            Ok(()) => online = false,
                            Err(e) => {
                                warn!(
                                    device_id = %id,
                                    error = %e,
                                    "The weather now for {} ({id}) could not be read twice running, but marking it offline in homeCore failed: {e}. Tried again after the next failed read",
                                    place.name
                                )
                            }
                        }
                    }
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(retry_after(failed, every)) => {}
            _ = shared.refresh.notified() => {}
        }
    }
}

async fn run(config_path: &str, mqtt_logs: MqttLogHandle) -> Result<()> {
    let cfg = Config::load(config_path)?;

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
    let version = env!("CARGO_PKG_VERSION");
    let http = reqwest::Client::builder()
        .user_agent(format!("homeCore-hc-weather/{version}"))
        .timeout(Duration::from_secs(20))
        .build()?;
    let contact = cfg.weather.contact.trim();
    let nws_agent = if contact.is_empty() {
        format!("homeCore-hc-weather/{version} (https://github.com/homeCore-io/homeCore)")
    } else {
        format!(
            "homeCore-hc-weather/{version} (https://github.com/homeCore-io/homeCore; {contact})"
        )
    };

    let shared = Arc::new(Shared {
        publisher: publisher.clone(),
        notices: notices.clone(),
        http: http.clone(),
        cfg: cfg.weather,
        nws_agent,
        state: Mutex::new(HashMap::new()),
        status: Mutex::new(BTreeMap::new()),
        said: Mutex::new(HashMap::new()),
        refresh: Notify::new(),
        reading: Default::default(),
        maps: maps::Maps::new(files_dir(config_path, &cfg.homecore.plugin_id)),
        order: Mutex::new(Vec::new()),
        started: Default::default(),
    });

    let for_actions = shared.clone();
    let mgmt = client
        .enable_management(
            60,
            Some(version.to_string()),
            Some(config_path.to_string()),
            None,
        )
        .await?
        .with_capabilities(capabilities())
        .with_alert_kinds(alerts::alert_kinds())
        .with_custom_handler(move |cmd| match cmd["action"].as_str()? {
            "status" => Some(status_of(&for_actions)),
            "map" => Some(map_of(&for_actions)),
            "refresh" => {
                for_actions.refresh.notify_waiters();
                Some(json!({ "status": "ok" }))
            }
            _ => None,
        });
    let mgmt = match config::config_schema() {
        Some(s) => mgmt.with_config_schema(s),
        None => mgmt,
    };
    let mgmt = mgmt
        .with_config_descriptor(config::config_descriptor())
        .with_files_dir(shared.maps.dir());
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, version),
        None => mgmt,
    };

    // The event loop first, before anything is registered (see the template).
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let cmd_publisher = publisher.clone();
    tokio::spawn(async move {
        // Nothing here takes commands; the weather is read, not set. A
        // command for a place is refused at once, never left to time out.
        let on_command = move |device_id: String, payload: Value| {
            let p = cmd_publisher.clone();
            tokio::spawn(async move { refuse_command(&p, &device_id, &payload).await });
        };
        if let Err(e) = client.run_managed(on_command, mgmt).await {
            error!(
                error = %e,
                "The plugin's connection to homeCore's broker ended: {e}. It reconnects to the broker by itself, so this is a bug; please report it. The plugin exits and homeCore starts it again"
            );
        }
        // Harmless if it fails: nobody waiting means run() has already ended.
        let _ = done_tx.send(());
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    // ---- the places ----
    let cache = locations::Cache::open(config_path, &cfg.homecore.plugin_id);
    let (mut entries, twice) = first_of_each_id(shared.cfg.locations.clone());
    for id in twice {
        notices.raise(
            PluginNotice::warning(
                format!("place_id_twice_{id}"),
                format!("Two places have the id \"{id}\"; only the first is reported."),
            )
            .with_remedy("Give each place its own id in this plugin's settings."),
        );
    }
    let house = entries.is_empty();
    let mut house_at = None;
    if house {
        match plugin_sdk_rs::wait_house_location(Duration::from_secs(5)).await {
            Some(here) => {
                notices.clear(NO_HOUSE_LOCATION);
                house_at = Some(here);
                entries.push(house_entry(here));
            }
            None => notices.raise(
                PluginNotice::warning(
                    NO_HOUSE_LOCATION,
                    "No places are set, and homeCore hasn't said where the house is yet.",
                )
                .with_remedy(
                    "Set the house's location in homeCore's settings (the house appears here \
                     within a minute), or add a place in this plugin's settings.",
                ),
            ),
        }
    }

    let cache = Arc::new(tokio::sync::Mutex::new(cache));
    let mut places = Vec::new();
    for e in &entries {
        // The configured id is the device's local id, as it is. One that
        // can't be is refused, not rewritten: the place gets no device until
        // its id is changed, and as places.len() then falls short, nothing
        // is reconciled away either.
        let code = format!("place_id_invalid_{}", e.id);
        let device_id = match locations::device_id(&publisher, &e.id) {
            Ok(id) => {
                notices.clear(&code);
                id
            }
            Err(why) => {
                notices.raise(
                    PluginNotice::warning(code, format!("{} has no device: {why}", e.name))
                        .with_remedy("Change the place's id in this plugin's settings."),
                );
                continue;
            }
        };
        let code = format!("place_not_found_{}", e.id);
        let mut why = String::new();
        let found =
            locations::resolve_patiently(e, &cache, &http, &shared.cfg.geocoding_url, [], |err| {
                why = err.to_string()
            })
            .await;
        let Some((lat, lon, country)) = found else {
            notices.raise(
                PluginNotice::warning(code.clone(), format!("Can't place {}: {why}", e.name))
                    .with_remedy("Give its coordinates, or check its postal code or name."),
            );
            // Looked up again, less and less often, until it is found.
            tokio::spawn(place_later(
                shared.clone(),
                e.clone(),
                device_id,
                cache.clone(),
                code,
            ));
            continue;
        };
        notices.clear(&code);
        places.push(place_of(&notices, e, device_id, lat, lon, country));
    }

    // Pictures kept for places that are no longer configured go.
    let kept: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    shared.maps.forget_others(&kept).await;
    *shared.order.lock().expect("order") = kept;

    // ---- their devices ----
    for p in &places {
        start_place(&shared, p).await?;
    }
    let live: HashSet<String> = places.iter().map(|p| p.device_id.clone()).collect();
    // Only once every place is placed: a lookup that failed this time must
    // not retire a device that is fine.
    if places.len() == entries.len() && !entries.is_empty() {
        if let Err(e) = publisher.reconcile_devices(live).await {
            warn!(
                error = %e,
                "Could not remove the weather devices of places no longer configured: {e}. They stay until the plugin next starts"
            );
        }
    }

    shared
        .started
        .store(true, std::sync::atomic::Ordering::Relaxed);

    // ---- their timers ----
    let mut house_timers = Vec::new();
    for p in places {
        let timers = spawn_timers(&shared, p);
        if house {
            house_timers = timers;
        }
    }
    // The house's place follows homeCore's [location]: set later, or moved.
    if house {
        tokio::spawn(follow_house(shared.clone(), house_at, house_timers));
    }

    // Until the event loop stops; then exit, and homeCore restarts us.
    // An error here is the event loop's task gone without a word (a panic):
    // just as much the end, and said.
    if done_rx.await.is_err() {
        error!(
            "The plugin's connection to homeCore's broker stopped without an error (its task ended unexpectedly). The plugin exits and homeCore starts it again"
        );
    }
    Ok(())
}

/// A place whose lookup failed at start, looked up again a minute later, then
/// less and less often (at most hourly), and given its device and timers once
/// it is found.
async fn place_later(
    shared: Arc<Shared>,
    e: config::LocationEntry,
    device_id: String,
    cache: Arc<tokio::sync::Mutex<locations::Cache>>,
    code: String,
) {
    tokio::time::sleep(Duration::from_secs(60)).await;
    let waits = (1u32..).map(|n| Duration::from_secs((60u64 << n.min(6)).min(3600)));
    let found = locations::resolve_patiently(
        &e,
        &cache,
        &shared.http,
        &shared.cfg.geocoding_url,
        waits,
        |err| {
            warn!(
                place = %e.id,
                error = %err,
                "Still can't find where the place {} ({}) is: {err}. Looked up again later, at most hourly; give its coordinates in the settings to skip the lookup",
                e.name,
                e.id
            )
        },
    )
    .await;
    let Some((lat, lon, country)) = found else {
        return;
    };
    shared.notices.clear(&code);
    let p = place_of(&shared.notices, &e, device_id, lat, lon, country);
    match start_place(&shared, &p).await {
        Ok(()) => {
            spawn_timers(&shared, p);
        }
        Err(err) => warn!(
            device_id = %p.device_id,
            error = %err,
            "Found where {} is, but could not register its device {} with homeCore: {err}. It is not tried again until the plugin restarts",
            p.name,
            p.device_id
        ),
    }
}

/// A place found, with whose warnings it gets.
fn place_of(
    notices: &PluginNotices,
    e: &config::LocationEntry,
    device_id: String,
    lat: f64,
    lon: f64,
    country: Option<String>,
) -> Place {
    let code = format!("warnings_off_{}", e.id);
    let alerts = match locations::alerts_for(
        e.alerts,
        lat,
        lon,
        country.as_deref(),
        e.meteoalarm_area.as_deref(),
    ) {
        Ok(a) => {
            notices.clear(&code);
            a
        }
        Err(why) => {
            notices.raise(
                PluginNotice::warning(code, format!("No warnings for {}: {why}", e.name))
                    .with_remedy("Set its country and region in this plugin's settings."),
            );
            Alerts::Off
        }
    };
    Place {
        id: e.id.clone(),
        device_id,
        name: e.name.clone(),
        latitude: lat,
        longitude: lon,
        country,
        alerts,
    }
}

/// A place's device: registered, every reading named once (null until read).
async fn start_place(shared: &Shared, p: &Place) -> Result<()> {
    let publisher = &shared.publisher;
    let schema = schema::device_schema();
    let blank: Map<String, Value> = schema
        .attributes
        .keys()
        .map(|k| (k.clone(), Value::Null))
        .collect();
    let id = p.device_id.clone();
    publisher
        .register_device_full(
            &id,
            &format!("{} weather", p.name),
            Some("weather"),
            None,
            None,
        )
        .await?;
    publisher.register_device_schema(&id, &schema).await?;
    // Subscribed only to refuse: a command for a place gets an answer
    // instead of waiting for homeCore to give up on it.
    if let Err(e) = publisher.subscribe_commands(&id).await {
        warn!(
            device_id = %id,
            error = %e,
            "Could not subscribe to commands for {id}: {e}. A command sent to it is not refused here and times out in homeCore instead"
        );
    }
    publisher
        .publish_state(&id, &Value::Object(blank.clone()))
        .await?;
    shared
        .state
        .lock()
        .expect("state")
        .insert(id.clone(), blank);
    shared.status.lock().expect("status").insert(
        p.id.clone(),
        PlaceStatus {
            device_id: id.clone(),
            name: p.name.clone(),
            latitude: p.latitude,
            longitude: p.longitude,
            country: p.country.clone(),
            warnings_from: match p.alerts {
                Alerts::Nws => "US National Weather Service",
                Alerts::Meteoalarm { .. } => "MeteoAlarm",
                Alerts::Off => "none",
            },
            ..Default::default()
        },
    );
    info!(
        device_id = %id,
        lat = p.latitude,
        lon = p.longitude,
        "Weather place {} registered as {id} at {:.4}, {:.4}; warnings from {}",
        p.name,
        p.latitude,
        p.longitude,
        match p.alerts {
            Alerts::Nws => "the US National Weather Service",
            Alerts::Meteoalarm { .. } => "MeteoAlarm",
            Alerts::Off => "nowhere (off for this place)",
        }
    );
    Ok(())
}

/// What a command for a place gets: the weather is read, not set. Said at
/// once on the device's `cmd/result`, rather than the command waiting
/// unanswered until homeCore gives up on it.
async fn refuse_command(publisher: &DevicePublisher, device_id: &str, command: &Value) {
    warn!(
        device_id,
        "Refused a command for {device_id}: it is a weather place, which only reports the weather and has nothing to set"
    );
    let refusal = plugin_sdk_rs::CommandResult::failed(
        "read_only",
        "A weather place only reports the weather; there is nothing to set on it.",
    )
    .for_command(command);
    if let Err(e) = publisher.publish_command_result(device_id, &refusal).await {
        warn!(
            device_id,
            error = %e,
            "Could not send the refusal of a command for {device_id}: {e}. homeCore counts it as unconfirmed unless the device's state shows the change"
        );
    }
}

/// Each kind of reading for a place on its own timer.
fn spawn_timers(shared: &Arc<Shared>, p: Place) -> Vec<tokio::task::JoinHandle<()>> {
    let c = &shared.cfg;
    let secs = |s: u64, floor: u64| Duration::from_secs(s.max(floor));
    [
        (Source::Now, secs(c.current_interval_secs, 300)),
        (Source::Forecast, secs(c.forecast_interval_secs, 600)),
        (Source::Air, secs(c.air_quality_interval_secs, 600)),
        (Source::Warnings, secs(c.alerts_interval_secs, 60)),
    ]
    .into_iter()
    .map(|(source, every)| tokio::spawn(poll(shared.clone(), p.clone(), source, every)))
    .chain(
        c.maps
            .then(|| tokio::spawn(poll_maps(shared.clone(), p.clone()))),
    )
    .collect()
}

/// A place's radar and cloud pictures, kept up: the frames that are missing
/// fetched every five minutes (a minute after a failure), the old deleted.
/// A layer that can't be had is said once on the plugin's page, and in the
/// log when it starts and when it ends, not every round.
async fn poll_maps(shared: Arc<Shared>, place: Place) {
    let mut failing: BTreeMap<maps::Layer, String> = BTreeMap::new();
    loop {
        let trouble = shared
            .maps
            .round(
                &shared.http,
                &shared.cfg,
                &place.id,
                place.latitude,
                place.longitude,
                Utc::now(),
            )
            .await;
        for layer in maps::Layer::ALL {
            let code = format!("unreachable_map_{}_{}", layer.id(), place.id);
            match trouble.iter().find(|t| t.layer == layer) {
                Some(t) => {
                    if failing.get(&layer) != Some(&t.why) {
                        warn!(
                            place = %place.id,
                            layer = layer.id(),
                            error = %t.why,
                            "Can't get the {} pictures for {}'s map: {}. The frames already here stay on the map; asked again in a minute",
                            layer.id(),
                            place.name,
                            t.why
                        );
                    }
                    failing.insert(layer, t.why.clone());
                    shared.notices.raise(
                        PluginNotice::warning(
                            code,
                            format!(
                                "Can't get the {} pictures for {}'s map: {}",
                                layer.id(),
                                place.name,
                                t.why
                            ),
                        )
                        .with_remedy(
                            "It asks again every minute. Check this machine can reach the internet.",
                        ),
                    );
                }
                None => {
                    if failing.remove(&layer).is_some() {
                        info!(
                            place = %place.id,
                            layer = layer.id(),
                            "The {} pictures for {}'s map are arriving again",
                            layer.id(),
                            place.name
                        );
                    }
                    shared.notices.clear(&code);
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(maps::next_round(&trouble)) => {}
            _ = shared.refresh.notified() => {}
        }
    }
}

const NO_HOUSE_LOCATION: &str = "no_house_location";

/// How often to look whether homeCore's [location] has been set or moved.
const HOUSE_CHECK: Duration = Duration::from_secs(60);

/// The house as a place, when no places are configured.
fn house_entry(here: plugin_sdk_rs::HouseLocation) -> config::LocationEntry {
    config::LocationEntry {
        id: "home".into(),
        name: "Home".into(),
        latitude: Some(here.latitude),
        longitude: Some(here.longitude),
        postal_code: None,
        country: None,
        query: None,
        alerts: config::AlertSource::Auto,
        meteoalarm_area: None,
    }
}

/// Whether the house's place has to be (re)started: homeCore says where the
/// house is, and it isn't where the place already is.
fn house_moved(
    at: Option<plugin_sdk_rs::HouseLocation>,
    now: Option<plugin_sdk_rs::HouseLocation>,
) -> Option<plugin_sdk_rs::HouseLocation> {
    now.filter(|here| at != Some(*here))
}

/// With no places configured, the weather is the house's, and the house's
/// location was read once at start: set afterwards, the plugin said "no
/// house location" until restarted; moved, it went on reporting the old
/// place. It is looked at every minute, and the house's place started, or
/// its timers started again at the new spot, when it changes.
async fn follow_house(
    shared: Arc<Shared>,
    mut at: Option<plugin_sdk_rs::HouseLocation>,
    mut timers: Vec<tokio::task::JoinHandle<()>>,
) {
    loop {
        tokio::time::sleep(HOUSE_CHECK).await;
        let Some(here) = house_moved(at, plugin_sdk_rs::house_location()) else {
            continue;
        };
        info!(
            lat = here.latitude,
            lon = here.longitude,
            "homeCore's house location is now {:.4}, {:.4} (set or moved); moving the house's weather place there",
            here.latitude,
            here.longitude
        );
        let e = house_entry(here);
        let device_id = match locations::device_id(&shared.publisher, &e.id) {
            Ok(id) => id,
            Err(why) => {
                warn!(
                    error = %why,
                    "homeCore's house location changed, but the house's weather place has no valid device id: {why}. Tried again in a minute"
                );
                continue;
            }
        };
        let p = place_of(
            &shared.notices,
            &e,
            device_id,
            here.latitude,
            here.longitude,
            None,
        );
        if let Err(err) = start_place(&shared, &p).await {
            // Tried again on the next look.
            warn!(
                device_id = %p.device_id,
                error = %err,
                "Could not register the house's weather place {} at its new location with homeCore: {err}. Tried again in a minute",
                p.device_id
            );
            continue;
        }
        shared.notices.clear(NO_HOUSE_LOCATION);
        for t in timers.drain(..) {
            t.abort();
        }
        timers = spawn_timers(&shared, p);
        at = Some(here);
    }
}

/// The `status` action: each place, where it is, whose warnings it gets, and
/// when each reading was last fetched (or why it wasn't).
fn status_of(shared: &Shared) -> Value {
    let said = shared.said.lock().expect("said").clone();
    let all = shared.status.lock().expect("status");
    let places: Vec<Value> = shared
        .in_order(&all)
        .into_iter()
        .map(|(id, s)| {
            json!({
                "id": id,
                "device_id": s.device_id,
                "name": s.name,
                "latitude": s.latitude,
                "longitude": s.longitude,
                "country": s.country,
                "warnings_from": s.warnings_from,
                "updated": s.updated.iter().map(|(k, t)| (k.to_string(), json!(t.to_rfc3339()))).collect::<Map<_, _>>(),
                "failing": s.failing,
                "warnings": said.get(&s.device_id).map(|w| warnings_json(w)).unwrap_or_default(),
            })
        })
        .collect();
    json!({
        "status": "ok",
        "started": shared.started.load(std::sync::atomic::Ordering::Relaxed),
        "reading": shared.reading.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "places": places,
    })
}

/// The `map` action: for each place, where it is, the area its pictures
/// cover, each layer's frames (files to ask homeCore for), and the outline
/// of each warning the service drew one for.
fn map_of(shared: &Shared) -> Value {
    let said = shared.said.lock().expect("said").clone();
    let all = shared.status.lock().expect("status");
    let places: Vec<Value> = shared
        .in_order(&all)
        .into_iter()
        .map(|(id, s)| {
            let map = shared.maps.describe(id);
            let shapes: Vec<Value> = said
                .get(&s.device_id)
                .into_iter()
                .flatten()
                .filter_map(|a| {
                    Some(json!({
                        "id": a.id,
                        "event": a.event,
                        "level": a.level,
                        "shape": a.shape.clone()?,
                    }))
                })
                .collect();
            json!({
                "id": id,
                "device_id": s.device_id,
                "name": s.name,
                "latitude": s.latitude,
                "longitude": s.longitude,
                "bounds": map.as_ref().map(|m| m["bounds"].clone()),
                "layers": map.map(|m| m["layers"].clone()).unwrap_or_else(|| json!([])),
                "shapes": shapes,
            })
        })
        .collect();
    json!({ "status": "ok", "maps": shared.cfg.maps, "places": places })
}

/// The warnings in full, for the plugin's page: the alert list carries only
/// the headline.
fn warnings_json(found: &[alerts::WxAlert]) -> Vec<Value> {
    found
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "event": a.event,
                "headline": a.headline,
                "level": a.level,
                "since": a.since.map(|t| t.to_rfc3339()),
                "until": a.until.map(|t| t.to_rfc3339()),
                "description": a.description,
                "instruction": a.instruction,
            })
        })
        .collect()
}

fn capabilities() -> plugin_sdk_rs::types::Capabilities {
    use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
    let action = |id: &str, label: &str, description: &str, role| Action {
        id: id.into(),
        label: label.into(),
        description: Some(description.into()),
        params: None,
        result: None,
        stream: false,
        cancelable: false,
        concurrency: Concurrency::default(),
        item_key: None,
        item_operations: None,
        requires_role: role,
        timeout_ms: Some(5_000),
        danger: false,
    };
    Capabilities {
        spec: "1".into(),
        plugin_id: String::new(),
        actions: vec![
            action(
                "status",
                "Status",
                "Each place, where it is, whose warnings it gets, and when each reading was last fetched.",
                RequiresRole::ReadOnly,
            ),
            action(
                "map",
                "Map",
                "Each place's map: the area its radar and cloud pictures cover, their frames, and the outlines of its warnings.",
                RequiresRole::ReadOnly,
            ),
            action(
                "refresh",
                "Refresh now",
                "Read every place's weather and warnings now, rather than on their next turn.",
                RequiresRole::User,
            ),
        ],
        api_scopes: Vec::new(),
    }
}

#[cfg(test)]
mod place_tests {
    use super::*;

    fn place(id: &str, name: &str) -> config::LocationEntry {
        config::LocationEntry {
            id: id.into(),
            name: name.into(),
            latitude: Some(1.0),
            longitude: Some(2.0),
            postal_code: None,
            country: None,
            query: None,
            alerts: config::AlertSource::Off,
            meteoalarm_area: None,
        }
    }

    /// Two places given one id would be one device read by two sets of
    /// timers, its weather and warnings flipping between the two places
    /// every turn. The first keeps the id; the other is refused.
    #[test]
    fn a_place_id_given_twice_is_used_once() {
        let (kept, twice) = first_of_each_id(vec![
            place("home", "Home"),
            place("lake", "Lake"),
            place("home", "Cabin"),
        ]);
        assert_eq!(
            kept.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["Home", "Lake"]
        );
        assert_eq!(twice, vec!["home".to_string()]);
    }

    fn shared() -> Shared {
        shared_with(DevicePublisher::test_instance("plugin.weather"))
    }

    fn shared_with(publisher: DevicePublisher) -> Shared {
        Shared {
            publisher,
            notices: PluginNotices::test_instance(),
            http: reqwest::Client::new(),
            cfg: config::WeatherSection::default(),
            nws_agent: String::new(),
            state: Mutex::new(HashMap::new()),
            status: Mutex::new(BTreeMap::new()),
            said: Mutex::new(HashMap::new()),
            refresh: Notify::new(),
            reading: Default::default(),
            maps: maps::Maps::new(std::env::temp_dir().join("hc-weather-test-files")),
            order: Mutex::new(Vec::new()),
            started: Default::default(),
        }
    }

    fn warning(id: &str, until: DateTime<Utc>) -> alerts::WxAlert {
        alerts::WxAlert {
            id: id.into(),
            event: "Flood Warning".into(),
            headline: format!("Flood Warning {id}"),
            level: 3,
            since: None,
            until: Some(until),
            description: None,
            instruction: None,
            shape: None,
        }
    }

    /// A warning is said until the service stops listing it or it ends.
    /// While the service can't be reached, one whose end has passed is
    /// unsaid anyway: a tornado warning shouldn't stand for a day because
    /// api.weather.gov was down when it ended.
    #[test]
    fn a_warning_that_has_ended_clears_while_the_service_is_down() {
        let now = Utc::now();
        let said = vec![
            warning("gone", now - chrono::Duration::minutes(5)),
            warning("on", now + chrono::Duration::hours(2)),
        ];
        let left = super::still_on(&said, now).expect("one ended");
        assert_eq!(
            left.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["on"]
        );
        assert_eq!(super::still_on(&left, now), None, "nothing more to clear");
    }

    /// What couldn't be published was still remembered as said, so it was
    /// never sent again: an ended warning stayed raised, a reading stayed
    /// unpublished until it changed. (The test publisher can't deliver.)
    #[tokio::test]
    async fn what_could_not_be_published_is_tried_again() {
        let s = shared();
        let now = Utc::now();
        let said = vec![
            warning("gone", now - chrono::Duration::minutes(5)),
            warning("on", now + chrono::Duration::hours(2)),
        ];
        s.said
            .lock()
            .unwrap()
            .insert("weather.home".into(), said.clone());
        s.drop_ended("weather.home", now).await;
        assert_eq!(
            s.said.lock().unwrap()["weather.home"],
            said,
            "kept, to clear on the next try"
        );

        let mut patch = Map::new();
        patch.insert("temperature".into(), json!(3.5));
        s.merge("weather.home", patch).await;
        let state = s.state.lock().unwrap();
        assert!(
            state
                .get("weather.home")
                .is_none_or(|m| !m.contains_key("temperature")),
            "not remembered as published"
        );
    }

    /// A place takes no commands, but it hears them: one sent to it is
    /// refused at once on its `cmd/result` instead of waiting for homeCore
    /// to give up on it.
    #[tokio::test]
    async fn a_command_for_a_place_is_heard_and_refused() {
        let (publisher, recorder) = DevicePublisher::recording("plugin.weather");
        let s = shared_with(publisher.clone());
        let p = Place {
            id: "home".into(),
            device_id: "weather.home".into(),
            name: "Home".into(),
            latitude: 1.0,
            longitude: 2.0,
            country: None,
            alerts: Alerts::Off,
        };
        start_place(&s, &p).await.unwrap();
        let sent = recorder.take();
        assert!(
            sent.iter().any(|x| *x
                == plugin_sdk_rs::testing::Sent::Subscribe(
                    "homecore/devices/weather/home/cmd".into()
                )),
            "{sent:?}"
        );

        refuse_command(&publisher, "weather.home", &json!({})).await;
        let results = recorder.published_on("homecore/devices/weather/home/cmd/result");
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0]["ok"], false, "{}", results[0]);
        assert_eq!(results[0]["code"], "read_only", "{}", results[0]);
    }
}

#[cfg(test)]
mod retry_tests {
    use super::retry_after;
    use std::time::Duration;

    /// The house's location was read once at start: one set later was never
    /// used, and one moved was never followed.
    #[test]
    fn the_house_is_followed_when_it_is_set_or_moved() {
        let a = plugin_sdk_rs::HouseLocation {
            latitude: 45.0,
            longitude: -75.0,
        };
        let b = plugin_sdk_rs::HouseLocation {
            latitude: 45.5,
            longitude: -75.0,
        };
        assert_eq!(super::house_moved(None, None), None, "still not said");
        assert_eq!(super::house_moved(None, Some(a)), Some(a), "set later");
        assert_eq!(super::house_moved(Some(a), Some(a)), None, "unchanged");
        assert_eq!(super::house_moved(Some(a), Some(b)), Some(b), "moved");
        assert_eq!(super::house_moved(Some(a), None), None, "keep the last one");
        let e = super::house_entry(b);
        assert_eq!(
            (e.id.as_str(), e.latitude, e.longitude),
            ("home", Some(45.5), Some(-75.0))
        );
    }

    #[test]
    fn a_failed_read_is_tried_again_sooner_but_never_later_than_usual() {
        let turn = Duration::from_secs(900);
        assert_eq!(retry_after(0, turn), turn);
        assert_eq!(retry_after(1, turn), Duration::from_secs(60));
        assert_eq!(retry_after(2, turn), Duration::from_secs(120));
        assert_eq!(retry_after(4, turn), Duration::from_secs(480));
        assert_eq!(retry_after(5, turn), turn);
        assert_eq!(retry_after(40, turn), turn);
        // Warnings every two minutes: never stretched past that.
        let warnings = Duration::from_secs(120);
        assert_eq!(retry_after(3, warnings), warnings);
    }
}

#[cfg(test)]
mod conformance_tests {
    #[test]
    fn the_declaration_follows_the_rules() {
        plugin_sdk_rs::conformance::check_all(
            &super::schema::device_schema(),
            &super::capabilities(),
        )
        .assert_ok();
        plugin_sdk_rs::conformance::check_device_schema_json(
            &serde_json::to_value(super::schema::device_schema()).unwrap(),
        )
        .assert_ok();
    }

    #[test]
    fn every_action_is_both_advertised_and_routed() {
        plugin_sdk_rs::conformance::check_actions_routed(
            &super::capabilities(),
            &["status", "map", "refresh"],
        )
        .assert_ok();
    }
}
