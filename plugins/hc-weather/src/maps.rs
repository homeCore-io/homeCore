//! Radar and cloud pictures for each place's map.
//!
//! The Weather page lays moving pictures over a map: rain as radar sees it
//! and clouds as a satellite sees them, each a frame every ten minutes for
//! the last two hours. The plugin fetches them, one picture of the area
//! around the place per frame, and keeps them in its files folder; the app
//! gets them from homeCore (`host.fileUrl`), so a display needs no way to
//! the internet of its own and the services are asked once, not once per
//! screen.
//!
//! - **Radar**: NOAA's composite of the US radars (a WMS that snaps to the
//!   nearest scan), and Iowa State's copy of the same radars when NOAA's
//!   doesn't answer.
//! - **Clouds**: NASA's GeoColor from the GOES satellites: true color by
//!   day, infrared with city lights by night, about an hour behind.
//!
//! Both cover the Americas only; a place elsewhere has no pictures, and its
//! map says so. **A file's name is its identity** (the app keeps each for
//! good): layer, time, and the area it covers.

use crate::config::WeatherSection;
use chrono::{DateTime, Duration as Span, DurationRound, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// A frame every ten minutes...
const STEP_MINS: i64 = 10;
/// ...for the last two hours: thirteen.
const FRAMES: i64 = 13;
/// Each picture's sides, in pixels.
const PIXELS: u32 = 1024;
/// How far behind now each layer's newest frame is: a radar scan takes a
/// few minutes to be published, a GeoColor picture most of an hour.
const RADAR_LAG_MINS: i64 = 4;
const CLOUDS_LAG_MINS: i64 = 50;
/// NASA answers with a small plain picture for a time it has nothing for
/// yet. A real one of this size is several times larger.
const CLOUDS_BLANK_BYTES: usize = 12_000;
/// How long between rounds, and after a round where something failed.
const EVERY: Duration = Duration::from_secs(300);
const AFTER_FAILURE: Duration = Duration::from_secs(60);
/// A pause before each request, so a service is not asked in a burst.
const BETWEEN: Duration = Duration::from_millis(250);
/// How many of the newest frames may still be on their way.
const NEWEST: usize = 4;

const EARTH_RADIUS_M: f64 = 6_378_137.0;

/// The two layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Radar,
    Clouds,
}

impl Layer {
    pub const ALL: [Layer; 2] = [Layer::Radar, Layer::Clouds];

    pub fn id(self) -> &'static str {
        match self {
            Layer::Radar => "radar",
            Layer::Clouds => "clouds",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Layer::Radar => "Radar",
            Layer::Clouds => "Clouds",
        }
    }
    fn credit(self) -> &'static str {
        match self {
            Layer::Radar => "NOAA",
            Layer::Clouds => "NASA GIBS",
        }
    }
    fn ext(self) -> &'static str {
        match self {
            Layer::Radar => "png",
            Layer::Clouds => "jpg",
        }
    }
    fn lag(self) -> i64 {
        match self {
            Layer::Radar => RADAR_LAG_MINS,
            Layer::Clouds => CLOUDS_LAG_MINS,
        }
    }
    /// Why a place has none of this layer, or `None` when it is covered.
    fn uncovered(self, lat: f64, lon: f64) -> Option<&'static str> {
        match self {
            // NOAA's composite: the lower 48 states and their edges.
            Layer::Radar if !(20.0..=52.0).contains(&lat) || !(-130.0..=-60.0).contains(&lon) => {
                Some("Radar covers the continental United States only")
            }
            // The two GOES satellites see the Americas and the oceans beside them.
            Layer::Clouds if !(-60.0..=60.0).contains(&lat) || !(-170.0..=-20.0).contains(&lon) => {
                Some("Cloud pictures cover the Americas only")
            }
            _ => None,
        }
    }
}

/// The area a place's pictures cover: a square in Web Mercator, as wide on
/// the ground as the settings ask, with the place at its center.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    /// Web Mercator meters: west, south, east, north.
    pub meters: [f64; 4],
    /// The same in degrees: west, south, east, north.
    pub degrees: [f64; 4],
}

impl Area {
    pub fn around(lat: f64, lon: f64, span_km: f64) -> Area {
        let x = EARTH_RADIUS_M * lon.to_radians();
        let y = EARTH_RADIUS_M
            * (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
                .tan()
                .ln();
        // Mercator stretches distances by 1/cos(latitude).
        let half = span_km * 500.0 / lat.to_radians().cos().max(0.2);
        let meters = [x - half, y - half, x + half, y + half];
        let lon_of = |x: f64| (x / EARTH_RADIUS_M).to_degrees();
        let lat_of = |y: f64| {
            (2.0 * (y / EARTH_RADIUS_M).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees()
        };
        Area {
            meters,
            degrees: [
                lon_of(meters[0]),
                lat_of(meters[1]),
                lon_of(meters[2]),
                lat_of(meters[3]),
            ],
        }
    }

    /// A short name for the area, for a file's name: a place that moves, or
    /// a span that changes, makes new files.
    fn key(&self) -> String {
        let [w, s, e, _] = self.meters;
        format!(
            "{:x}_{:x}_{:x}",
            (w / 1000.0) as i64 & 0xffff_ffff,
            (s / 1000.0) as i64 & 0xffff_ffff,
            ((e - w) / 1000.0) as i64
        )
    }

    fn bbox(&self) -> String {
        let [w, s, e, n] = self.meters;
        format!("{w:.0},{s:.0},{e:.0},{n:.0}")
    }
}

/// The times a layer's frames are for, oldest first: every ten minutes, the
/// newest as late as the layer's service has by `now`.
pub fn frame_times(layer: Layer, now: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    let newest = (now - Span::minutes(layer.lag()))
        .duration_trunc(Span::minutes(STEP_MINS))
        .unwrap_or(now);
    (0..FRAMES)
        .rev()
        .map(|i| newest - Span::minutes(i * STEP_MINS))
        .collect()
}

/// A frame's file, within the files folder.
pub fn file_name(place: &str, layer: Layer, t: DateTime<Utc>, area: &Area) -> String {
    format!(
        "maps/{place}/{}-{}-{}.{}",
        layer.id(),
        t.format("%Y%m%dT%H%M"),
        area.key(),
        layer.ext()
    )
}

fn wms(base: &str, layers: &str, format: &str, area: &Area, t: DateTime<Utc>) -> String {
    let sep = if base.contains('?') { '&' } else { '?' };
    format!(
        "{base}{sep}service=WMS&version=1.1.1&request=GetMap&layers={layers}&styles=\
         &format={format}&transparent=true&srs=EPSG:3857&bbox={}&width={PIXELS}&height={PIXELS}\
         &time={}",
        area.bbox(),
        t.format("%Y-%m-%dT%H:%M:00Z")
    )
}

/// Where a frame is asked for, in the order to try.
pub fn frame_urls(
    cfg: &WeatherSection,
    layer: Layer,
    lon: f64,
    area: &Area,
    t: DateTime<Utc>,
) -> Vec<String> {
    match layer {
        Layer::Radar => [
            (&cfg.radar_url, "conus_bref_qcd"),
            (&cfg.radar_fallback_url, "nexrad-n0q-wmst"),
        ]
        .into_iter()
        .filter(|(base, _)| !base.trim().is_empty())
        .map(|(base, layers)| wms(base.trim(), layers, "image/png", area, t))
        .collect(),
        Layer::Clouds => {
            // GOES-West sees the Pacific coast and beyond; GOES-East the rest.
            let sat = if lon < -113.0 {
                "GOES-West"
            } else {
                "GOES-East"
            };
            vec![wms(
                cfg.clouds_url.trim(),
                &format!("{sat}_ABI_GeoColor"),
                "image/jpeg",
                area,
                t,
            )]
        }
    }
}

/// One frame kept.
#[derive(Debug, Clone, PartialEq)]
struct Frame {
    time: DateTime<Utc>,
    file: String,
}

#[derive(Debug, Clone, Default)]
struct LayerState {
    frames: Vec<Frame>,
    /// Why the last round could not get a frame, if it could not.
    failing: Option<String>,
    /// While a round is fetching frames: how many it has of how many it
    /// wants, for the page's progress line.
    fetching: Option<(usize, usize)>,
}

#[derive(Debug, Clone)]
struct PlaceMap {
    area: Area,
    layers: BTreeMap<Layer, LayerState>,
}

/// Every place's pictures, and the folder they are in.
pub struct Maps {
    dir: PathBuf,
    places: Mutex<BTreeMap<String, PlaceMap>>,
    /// Frames the service had nothing for long after their time: a gap in
    /// its record, not asked for again.
    gaps: Mutex<std::collections::BTreeSet<String>>,
}

/// What a round got wrong, for the plugin's notices.
pub struct Trouble {
    pub layer: Layer,
    pub why: String,
}

impl Maps {
    pub fn new(dir: PathBuf) -> Maps {
        Maps {
            dir,
            places: Mutex::new(BTreeMap::new()),
            gaps: Mutex::new(Default::default()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What the page needs to draw a place's map: where it is, the area its
    /// pictures cover, and each layer's frames, oldest first.
    pub fn describe(&self, place: &str) -> Option<Value> {
        let all = self.places.lock().expect("maps");
        let m = all.get(place)?;
        let layers: Vec<Value> = m
            .layers
            .iter()
            .map(|(layer, s)| {
                json!({
                    "id": layer.id(),
                    "label": layer.label(),
                    "credit": layer.credit(),
                    "frames": s.frames.iter().map(|f| json!({
                        "time": f.time.to_rfc3339(),
                        "file": f.file,
                    })).collect::<Vec<_>>(),
                    "failing": s.failing,
                    "fetching": s.fetching.map(|(have, want)| json!({ "have": have, "want": want })),
                })
            })
            .collect();
        Some(json!({ "bounds": m.area.degrees, "layers": layers }))
    }

    /// The frames already in the folder for these times, so a restart shows
    /// them at once instead of fetching them again.
    fn kept(&self, place: &str, layer: Layer, area: &Area, times: &[DateTime<Utc>]) -> Vec<Frame> {
        times
            .iter()
            .map(|t| Frame {
                time: *t,
                file: file_name(place, layer, *t, area),
            })
            .filter(|f| self.dir.join(&f.file).is_file())
            .collect()
    }

    /// One round for one place: fetch the frames that are missing, forget
    /// the ones that have aged out. Returns what could not be had.
    pub async fn round(
        &self,
        http: &reqwest::Client,
        cfg: &WeatherSection,
        place: &str,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
    ) -> Vec<Trouble> {
        let area = Area::around(lat, lon, cfg.map_span_km.clamp(200.0, 2000.0));
        let folder = self.dir.join("maps").join(place);
        let mut trouble = Vec::new();
        let mut wanted: Vec<String> = Vec::new();
        // Every layer is on the page from the first moment, with what is
        // already here: the second is not hidden while the first is fetched.
        for layer in Layer::ALL {
            if layer.uncovered(lat, lon).is_none() && !self.known(place, layer) {
                let times = frame_times(layer, now);
                let here = self.kept(place, layer, &area, &times);
                let fetching = (here.len() < times.len()).then_some((here.len(), times.len()));
                self.set(place, area, layer, here, None, fetching);
            }
        }
        for layer in Layer::ALL {
            if let Some(why) = layer.uncovered(lat, lon) {
                self.set(place, area, layer, Vec::new(), Some(why.to_string()), None);
                continue;
            }
            let times = frame_times(layer, now);
            wanted.extend(times.iter().map(|t| file_name(place, layer, *t, &area)));
            // Say what is already here, and how much is still to fetch,
            // before fetching the rest.
            let want = {
                let gaps = self.gaps.lock().expect("gaps");
                times
                    .iter()
                    .filter(|t| !gaps.contains(&file_name(place, layer, **t, &area)))
                    .count()
            };
            let progress = |have: usize| (have < want).then_some((have, want));
            let here = self.kept(place, layer, &area, &times);
            let fetching = progress(here.len());
            self.set(place, area, layer, here, None, fetching);
            let mut failing = None;
            for (i, t) in times.iter().enumerate() {
                let file = file_name(place, layer, *t, &area);
                let path = self.dir.join(&file);
                if path.is_file() || self.gaps.lock().expect("gaps").contains(&file) {
                    continue;
                }
                // Three places asking at once is what a service throttles.
                tokio::time::sleep(BETWEEN).await;
                match fetch(http, &frame_urls(cfg, layer, lon, &area, *t), layer).await {
                    Ok(Some(bytes)) => {
                        if let Err(e) = save(&folder, &path, &bytes).await {
                            failing = Some(format!("could not save {}: {e}", path.display()));
                            break;
                        }
                        // Each frame shows on the page as it lands.
                        let here = self.kept(place, layer, &area, &times);
                        let fetching = progress(here.len());
                        self.set(place, area, layer, here, None, fetching);
                    }
                    // Nothing for that time. One of the newest is not
                    // published yet and is asked for again next round; an
                    // older one is a gap in the service's record.
                    Ok(None) => {
                        if i + NEWEST < times.len() {
                            self.gaps.lock().expect("gaps").insert(file);
                        }
                    }
                    Err(why) => {
                        failing = Some(why);
                        // One service down fails every frame the same way.
                        break;
                    }
                }
            }
            if let Some(why) = &failing {
                trouble.push(Trouble {
                    layer,
                    why: why.clone(),
                });
            }
            self.set(
                place,
                area,
                layer,
                self.kept(place, layer, &area, &times),
                failing,
                None,
            );
        }
        self.forget_old(&folder, place, &wanted).await;
        self.gaps
            .lock()
            .expect("gaps")
            .retain(|f| !f.starts_with(&format!("maps/{place}/")) || wanted.contains(f));
        trouble
    }

    /// Whether the page has been told of this layer yet.
    fn known(&self, place: &str, layer: Layer) -> bool {
        let all = self.places.lock().expect("maps");
        all.get(place)
            .is_some_and(|m| m.layers.contains_key(&layer))
    }

    fn set(
        &self,
        place: &str,
        area: Area,
        layer: Layer,
        frames: Vec<Frame>,
        failing: Option<String>,
        fetching: Option<(usize, usize)>,
    ) {
        let mut all = self.places.lock().expect("maps");
        let m = all.entry(place.to_string()).or_insert_with(|| PlaceMap {
            area,
            layers: BTreeMap::new(),
        });
        m.area = area;
        m.layers.insert(
            layer,
            LayerState {
                frames,
                failing,
                fetching,
            },
        );
    }

    /// Delete the place's files no frame wants any more.
    async fn forget_old(&self, folder: &Path, place: &str, wanted: &[String]) {
        let Ok(mut entries) = tokio::fs::read_dir(folder).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if wanted.iter().any(|w| w.ends_with(&format!("/{name}"))) {
                continue;
            }
            if let Err(e) = tokio::fs::remove_file(entry.path()).await {
                tracing::warn!(
                    place,
                    file = %entry.path().display(),
                    error = %e,
                    "Could not delete the old map picture {} for {place}: {e}. It stays on disk and is tried again in five minutes",
                    entry.path().display()
                );
            }
        }
    }

    /// The pictures of places that are no longer configured, deleted: at
    /// start, every folder but those of `places`.
    pub async fn forget_others(&self, places: &[String]) {
        let Ok(mut entries) = tokio::fs::read_dir(self.dir.join("maps")).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if places.contains(&name) {
                continue;
            }
            self.places.lock().expect("maps").remove(&name);
            if let Err(e) = tokio::fs::remove_dir_all(entry.path()).await {
                tracing::warn!(
                    place = %name,
                    error = %e,
                    "Could not delete the map pictures of the removed place {name} in {}: {e}. They stay on disk; delete the folder by hand to free the space",
                    entry.path().display()
                );
            }
        }
    }
}

/// How long to wait before the next round.
pub fn next_round(trouble: &[Trouble]) -> Duration {
    if trouble.is_empty() {
        EVERY
    } else {
        AFTER_FAILURE
    }
}

/// A picture is written beside its name first and moved into place, so the
/// app is never handed half of one.
async fn save(folder: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    tokio::fs::create_dir_all(folder).await?;
    let part = path.with_extension("part");
    tokio::fs::write(&part, bytes).await?;
    tokio::fs::rename(&part, path).await
}

/// One frame from the first source that has it. `Ok(None)`: the service
/// answered, with nothing for that time yet.
async fn fetch(
    http: &reqwest::Client,
    urls: &[String],
    layer: Layer,
) -> Result<Option<Vec<u8>>, String> {
    let mut last = String::from("no service is set for it");
    for url in urls {
        match fetch_one(http, url).await {
            Ok(bytes) if layer == Layer::Clouds && bytes.len() < CLOUDS_BLANK_BYTES => {
                return Ok(None)
            }
            Ok(bytes) => return Ok(Some(bytes)),
            Err(why) => last = why,
        }
    }
    Err(last)
}

async fn fetch_one(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let host = url.split('/').nth(2).unwrap_or("the service").to_string();
    let res = http
        .get(url)
        .timeout(Duration::from_secs(45))
        .send()
        .await
        .map_err(|e| format!("{host} did not answer: {}", e.without_url()))?;
    if !res.status().is_success() {
        return Err(format!("{host} answered {}", res.status()));
    }
    // A map service reports an error as a page of text with a 200.
    let kind = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !kind.starts_with("image/") {
        return Err(format!("{host} answered with {kind:?}, not a picture"));
    }
    let bytes = res
        .bytes()
        .await
        .map_err(|e| format!("{host} stopped part way: {}", e.without_url()))?;
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn frames_are_every_ten_minutes_and_end_as_late_as_the_service_has() {
        let now = Utc.with_ymd_and_hms(2026, 12, 29, 19, 47, 12).unwrap();
        let radar = frame_times(Layer::Radar, now);
        assert_eq!(radar.len(), 13);
        assert_eq!(
            radar[12],
            Utc.with_ymd_and_hms(2026, 12, 29, 19, 40, 0).unwrap()
        );
        assert_eq!(
            radar[0],
            Utc.with_ymd_and_hms(2026, 12, 29, 17, 40, 0).unwrap()
        );
        // GeoColor is most of an hour behind.
        let clouds = frame_times(Layer::Clouds, now);
        assert_eq!(
            clouds[12],
            Utc.with_ymd_and_hms(2026, 12, 29, 18, 50, 0).unwrap()
        );
    }

    #[test]
    fn the_area_is_a_square_around_the_place_as_wide_as_asked() {
        let a = Area::around(45.0, -69.0, 900.0);
        let [w, s, e, n] = a.degrees;
        assert!(w < -69.0 && e > -69.0 && s < 45.0 && n > 45.0);
        // 900 km at 45° north is about 11.4° of longitude.
        assert!((e - w - 11.43).abs() < 0.1, "{}", e - w);
        // Square in the map's own meters, so the picture is not stretched.
        let [mw, ms, me, mn] = a.meters;
        assert!(((me - mw) - (mn - ms)).abs() < 1.0);
    }

    #[test]
    fn a_frame_is_named_by_its_layer_time_and_area() {
        let a = Area::around(45.0, -69.0, 900.0);
        let t = Utc.with_ymd_and_hms(2026, 12, 29, 19, 40, 0).unwrap();
        let name = file_name("cabin", Layer::Radar, t, &a);
        assert!(
            name.starts_with("maps/cabin/radar-20261229T1940-"),
            "{name}"
        );
        assert!(name.ends_with(".png"));
        // Moved, or wider: another name, since the app keeps each for good.
        assert_ne!(
            name,
            file_name("cabin", Layer::Radar, t, &Area::around(45.0, -69.5, 900.0))
        );
        assert_ne!(
            name,
            file_name("cabin", Layer::Radar, t, &Area::around(45.0, -69.0, 600.0))
        );
        assert!(file_name("cabin", Layer::Clouds, t, &a).ends_with(".jpg"));
    }

    #[test]
    fn radar_is_asked_of_noaa_first_and_clouds_of_the_satellite_that_sees_the_place() {
        let cfg = WeatherSection::default();
        let t = Utc.with_ymd_and_hms(2026, 12, 29, 19, 40, 0).unwrap();
        let a = Area::around(45.0, -69.0, 900.0);
        let radar = frame_urls(&cfg, Layer::Radar, -69.0, &a, t);
        assert_eq!(radar.len(), 2);
        assert!(radar[0].contains("noaa.gov") && radar[0].contains("time=2026-12-29T19:40:00Z"));
        assert!(radar[0].contains("srs=EPSG:3857&bbox="));
        assert!(radar[1].contains("iastate.edu"));
        assert!(frame_urls(&cfg, Layer::Clouds, -69.0, &a, t)[0].contains("GOES-East_ABI_GeoColor"));
        assert!(
            frame_urls(&cfg, Layer::Clouds, -123.0, &a, t)[0].contains("GOES-West_ABI_GeoColor")
        );
    }

    #[test]
    fn a_place_outside_the_pictures_says_so() {
        assert!(Layer::Radar.uncovered(45.0, -69.0).is_none());
        assert!(Layer::Radar.uncovered(52.5, 13.4).is_some());
        assert!(Layer::Clouds.uncovered(52.5, 13.4).is_some());
        // Hawaii: the satellite sees it, the radar composite does not.
        assert!(Layer::Radar.uncovered(21.3, -157.8).is_some());
        assert!(Layer::Clouds.uncovered(21.3, -157.8).is_none());
    }

    #[tokio::test]
    async fn frames_on_disk_are_described_and_old_ones_deleted() {
        let dir = std::env::temp_dir().join(format!("hc-weather-maps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let maps = Maps::new(dir.clone());
        let a = Area::around(45.0, -69.0, 900.0);
        let now = Utc.with_ymd_and_hms(2026, 12, 29, 19, 47, 0).unwrap();
        let times = frame_times(Layer::Radar, now);
        let folder = dir.join("maps/cabin");
        let newest = file_name("cabin", Layer::Radar, times[12], &a);
        save(&folder, &dir.join(&newest), b"png").await.unwrap();
        save(&folder, &folder.join("radar-20200101T0000-old.png"), b"png")
            .await
            .unwrap();

        maps.set(
            "cabin",
            a,
            Layer::Radar,
            maps.kept("cabin", Layer::Radar, &a, &times),
            None,
            Some((1, 13)),
        );
        let said = maps.describe("cabin").unwrap();
        // A round under way says how far it is, for the page's progress.
        assert_eq!(said["layers"][0]["fetching"]["have"], 1);
        assert_eq!(said["layers"][0]["fetching"]["want"], 13);
        assert_eq!(said["layers"][0]["frames"][0]["file"], newest);
        assert_eq!(said["layers"][0]["frames"].as_array().unwrap().len(), 1);
        assert_eq!(said["bounds"].as_array().unwrap().len(), 4);

        maps.forget_old(&folder, "cabin", std::slice::from_ref(&newest))
            .await;
        assert!(dir.join(&newest).is_file());
        assert!(!folder.join("radar-20200101T0000-old.png").exists());

        // A place taken out of the settings: its pictures go with it.
        maps.forget_others(&["home".to_string()]).await;
        assert!(!folder.exists() && maps.describe("cabin").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
