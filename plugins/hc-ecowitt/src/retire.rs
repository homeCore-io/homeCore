//! Retiring devices for sensors the gateway no longer has paired.
//!
//! The plugin creates a device the first time the gateway reports it, and the
//! gateway reports only what it hears. Silence alone can't retire a device: a
//! sensor with a flat battery is silent too, and removing it would drop its
//! room and break the rules that use it. The gateway's own list of sensor
//! slots (`/get_sensors_info`) says more: each slot holds the id of the sensor
//! paired to it, `FFFFFFFF` while none is (or while it searches for one), or
//! `FFFFFFFE` when it is turned off.
//!
//! A device is retired only when
//! - every slot that could feed it is in that list and none has a sensor,
//! - the gateway has not reported it since the plugin started, and
//! - that has held for [`GRACE`], so re-pairing a sensor (its slot searches
//!   for a few minutes) never costs its device.
//!
//! Devices this file doesn't map (the gateway itself, the weather station and
//! indoor readings, which the console's own sensors can feed) are never retired.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

/// How long a device's slots must stay empty before it is retired.
pub const GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Slot ids that mean no sensor: searching, and turned off.
const EMPTY_SLOT: [&str; 2] = ["FFFFFFFF", "FFFFFFFE"];

/// The sensor-slot types (`type` in `/get_sensors_info`) that can feed a
/// device, or `None` for a device that is never retired.
/// `local` is the device's local id (`temp_3`).
pub fn feeding_slots(local: &str) -> Option<Vec<u32>> {
    let rest = local;
    let channel = |slug: &str, first: u32, count: u32| -> Option<Vec<u32>> {
        let n: u32 = rest.strip_prefix(slug)?.strip_prefix('_')?.parse().ok()?;
        (1..=count).contains(&n).then(|| vec![first + n - 1])
    };
    match rest {
        // The tipping bucket: a WH40, a WN20, or the bucket in a WS65/WS69.
        "rain" => Some(vec![3, 70, 0]),
        // The piezo gauge in a WS90 or a WS85.
        "piezo_rain" => Some(vec![48, 49]),
        "lightning" => Some(vec![26]),
        _ => channel("temp", 6, 8) // WH31, CH1–8
            .or_else(|| channel("leak", 27, 4)) // WH55
            .or_else(|| channel("pm25", 22, 4)) // WH41
            .or_else(|| channel("tf", 31, 8)) // WN34
            .or_else(|| channel("leaf", 40, 8)) // WN35
            .or_else(|| channel("lds", 66, 4)), // WH54
    }
}

/// The gateway's slots, by type: whether each has a sensor paired. `None`
/// when the pages hold no slot list at all, so nothing is judged from a
/// failed or unexpected answer.
pub fn slots(pages: &[Value]) -> Option<HashMap<u32, bool>> {
    let mut out = HashMap::new();
    for page in pages {
        for slot in page.as_array()? {
            let Some(kind) = slot["type"]
                .as_str()
                .and_then(|t| t.parse::<u32>().ok())
                .or_else(|| slot["type"].as_u64().map(|t| t as u32))
            else {
                continue;
            };
            let Some(id) = slot["id"].as_str() else {
                continue;
            };
            let paired = !EMPTY_SLOT.contains(&id.to_ascii_uppercase().as_str());
            // Pages can repeat a slot; paired anywhere is paired.
            *out.entry(kind).or_insert(false) |= paired;
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The devices among `known` with no sensor behind them now. A known id is
/// `<instance>.<local id>` (`ecowitt.temp_3`); one without an instance is no
/// device of this plugin's and is never judged.
pub fn unbacked(
    known: &HashSet<String>,
    reported: &HashSet<String>,
    slots: &HashMap<u32, bool>,
) -> HashSet<String> {
    known
        .iter()
        .filter(|id| !reported.contains(*id))
        .filter(|id| {
            id.split_once('.')
                .and_then(|(_, local)| feeding_slots(local))
                .is_some_and(|feeds| {
                    feeds
                        .iter()
                        .all(|t| slots.get(t).is_some_and(|paired| !paired))
                })
        })
        .cloned()
        .collect()
}

/// One check: `since` holds when each device was first seen unbacked (unix
/// seconds). Returns the devices to retire now; `since` keeps only the ones
/// still waiting.
pub fn step(
    since: &mut BTreeMap<String, u64>,
    unbacked: &HashSet<String>,
    now: u64,
) -> Vec<String> {
    since.retain(|id, _| unbacked.contains(id));
    for id in unbacked {
        since.entry(id.clone()).or_insert(now);
    }
    let due: Vec<String> = since
        .iter()
        .filter(|(_, first)| now.saturating_sub(**first) >= GRACE.as_secs())
        .map(|(id, _)| id.clone())
        .collect();
    for id in &due {
        since.remove(id);
    }
    due
}

/// When each unpaired device was first seen so. No file is nothing waiting;
/// one that can't be read is said, and every wait starts again.
pub fn load(path: &std::path::Path) -> BTreeMap<String, u64> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "Could not read {}, the record of when sensors were first found unpaired: {e}. Every device's one day wait before retiring starts again", path.display());
            return BTreeMap::new();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        tracing::warn!(path = %path.display(), error = %e, "The record of when sensors were first found unpaired, {}, is not valid JSON: {e}. Every device's one day wait before retiring starts again", path.display());
        BTreeMap::new()
    })
}

pub fn save(path: &std::path::Path, since: &BTreeMap<String, u64>) {
    let written = serde_json::to_vec_pretty(since)
        .map_err(std::io::Error::other)
        .and_then(|text| std::fs::write(path, text));
    if let Err(e) = written {
        tracing::warn!(path = %path.display(), error = %e, "Could not save {}, the record of when sensors were first found unpaired: {e}. It is kept in memory until the plugin restarts; after a restart every wait starts again", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// The slots a GW2000 with a WS90 and no tipping bucket lists (trimmed).
    fn ws90_gateway() -> Vec<Value> {
        vec![
            json!([
                { "img": "wh85", "type": "49", "id": "FFFFFFFF" },
                { "img": "wh90", "type": "48", "id": "920E" },
                { "img": "wh69", "type": "0",  "id": "FFFFFFFF" },
                { "img": "wh40", "type": "3",  "id": "FFFFFFFF" },
                { "img": "wn20", "type": "70", "id": "FFFFFFFF" },
                { "img": "wh57", "type": "26", "id": "DD9F" },
                { "img": "wh31", "type": "6",  "id": "69" },
                { "img": "wh31", "type": "7",  "id": "60" },
                { "img": "wh31", "type": "13", "id": "FFFFFFFE" },
            ]),
            // Page 2 repeats some slots.
            json!([{ "img": "wh31", "type": "6", "id": "69" }]),
        ]
    }

    #[test]
    fn a_bucket_gauge_with_no_bucket_paired_has_nothing_behind_it() {
        let s = slots(&ws90_gateway()).unwrap();
        let known = set(&["ecowitt.rain", "ecowitt.piezo_rain", "ecowitt.lightning"]);
        assert_eq!(unbacked(&known, &set(&[]), &s), set(&["ecowitt.rain"]));
    }

    #[test]
    fn a_paired_sensor_that_is_silent_keeps_its_device() {
        // CH2 has a sensor paired (a flat battery, say) but isn't reporting.
        let s = slots(&ws90_gateway()).unwrap();
        let known = set(&["ecowitt.temp_2", "ecowitt.temp_8"]);
        assert_eq!(unbacked(&known, &set(&[]), &s), set(&["ecowitt.temp_8"]));
    }

    #[test]
    fn a_ws69_still_paired_keeps_the_bucket_gauge() {
        let mut pages = ws90_gateway();
        pages.push(json!([{ "type": "0", "id": "EC" }]));
        let s = slots(&pages).unwrap();
        assert!(unbacked(&set(&["ecowitt.rain"]), &set(&[]), &s).is_empty());
    }

    #[test]
    fn a_device_reported_this_run_is_never_retired() {
        let s = slots(&ws90_gateway()).unwrap();
        let known = set(&["ecowitt.rain"]);
        assert!(unbacked(&known, &known, &s).is_empty());
    }

    #[test]
    fn devices_not_mapped_or_with_slots_not_listed_are_kept() {
        let s = slots(&ws90_gateway()).unwrap();
        let known = set(&[
            "ecowitt.weather",
            "ecowitt.indoor",
            "ecowitt.gw_7c87cebe93c4",
            "ecowitt.co2",
            "ecowitt.soil_1",
            "ecowitt.leak_1", // its slot isn't in this list
            "other_rain",
        ]);
        assert!(unbacked(&known, &set(&[]), &s).is_empty());
    }

    /// An id without an instance (from before 0.3) is not one of this
    /// plugin's devices: never judged, so never retired.
    #[test]
    fn ids_without_an_instance_are_never_judged() {
        let s = slots(&ws90_gateway()).unwrap();
        let known = set(&["ecowitt_rain", "ecowitt_temp_8", "ecowitt.temp_8"]);
        assert_eq!(unbacked(&known, &set(&[]), &s), set(&["ecowitt.temp_8"]));
    }

    #[test]
    fn channels_map_to_their_slots() {
        assert_eq!(feeding_slots("temp_1"), Some(vec![6]));
        assert_eq!(feeding_slots("temp_8"), Some(vec![13]));
        assert_eq!(feeding_slots("temp_9"), None);
        assert_eq!(feeding_slots("lds_4"), Some(vec![69]));
        assert_eq!(feeding_slots("tf_2"), Some(vec![32]));
        assert_eq!(feeding_slots("temp_x"), None);
    }

    #[test]
    fn an_answer_without_a_slot_list_judges_nothing() {
        assert!(slots(&[json!({ "error": "status 500" })]).is_none());
        assert!(slots(&[json!([])]).is_none());
    }

    #[test]
    fn retired_only_after_a_day_unpaired_and_a_re_pair_resets_the_clock() {
        let mut since = BTreeMap::new();
        let rain = set(&["ecowitt.rain"]);
        assert!(step(&mut since, &rain, 1_000).is_empty());
        assert!(step(&mut since, &rain, 1_000 + 3_600).is_empty());
        // Paired again (or reported): forgotten.
        assert!(step(&mut since, &set(&[]), 1_000 + 7_200).is_empty());
        assert!(since.is_empty());
        // Unpaired from here: due a day later, and only then.
        assert!(step(&mut since, &rain, 10_000).is_empty());
        assert!(step(&mut since, &rain, 10_000 + GRACE.as_secs() - 1).is_empty());
        assert_eq!(
            step(&mut since, &rain, 10_000 + GRACE.as_secs()),
            vec!["ecowitt.rain"]
        );
        assert!(since.is_empty());
    }
}
