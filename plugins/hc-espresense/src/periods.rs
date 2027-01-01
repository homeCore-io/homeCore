//! Times of day: the house's periods (Morning, Evening, Night…) and which one
//! it is now, and each room's scene for a person in a period.
//!
//! A period starts at a clock time, or at sunrise or sunset with an offset,
//! on the days of the week given, and lasts until the next period starts
//! (across midnight and the week). A period can also follow one of
//! homeCore's modes instead: while that mode is on, it is the period,
//! whatever the clock says. With several such modes on, the first period in
//! the list wins.
//!
//! Everything here is pure: the engine gives it the local time, today's sun
//! times and which modes are on.

use std::collections::{BTreeMap, HashSet};

use chrono::{Datelike, Duration, NaiveDateTime, NaiveTime};
use serde::{Deserialize, Serialize};

/// A room scene that leaves things as they are.
pub const KEEP: &str = "keep";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Period {
    /// Stable, short (`morning`); rooms' scenes are kept by it.
    pub id: String,
    pub name: String,
    /// When it starts, by days of the week.
    #[serde(default)]
    pub starts: Vec<Start>,
    /// A homeCore mode (`core.mode_night`): while it is on, this is the period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Start {
    /// Monday is 0, Sunday 6.
    pub days: Vec<u8>,
    #[serde(flatten)]
    pub at: At,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "at", rename_all = "snake_case")]
pub enum At {
    /// `HH:MM`, local time.
    Clock { time: String },
    /// Sunrise or sunset, minutes after it (before when negative).
    Sun {
        event: SunEvent,
        #[serde(default)]
        offset_min: i32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SunEvent {
    Sunrise,
    Sunset,
}

/// Today's sunrise and sunset, local time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sun {
    pub rise: NaiveTime,
    pub set: NaiveTime,
}

/// What a room does when the period changes while its scenes follow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnChange {
    /// Run the new period's scene.
    Follow,
    /// Run it unless the room's devices were changed since its last scene.
    #[default]
    UnlessChanged,
    /// Leave it; the new period's scenes apply when someone next comes in.
    OnArrival,
}

/// A room's scenes in one period. A person or "empty" left out uses the
/// room's own scene (any time); [`KEEP`] leaves things as they are.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PeriodScenes {
    #[serde(default)]
    pub scenes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty: Option<String>,
    /// Rotations, the same way: by person, and for empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rotations: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_rotation: Option<String>,
}

fn clock(t: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(t.trim(), "%H:%M").ok()
}

impl At {
    /// The time it falls at, given today's sun, with the days it moves into
    /// (a sun start pushed past midnight is the next day's, or the day
    /// before's); `None` for a sun time not known yet.
    fn time(&self, sun: Option<Sun>) -> Option<(i64, NaiveTime)> {
        match self {
            At::Clock { time } => clock(time).map(|t| (0, t)),
            At::Sun { event, offset_min } => {
                let s = sun?;
                let base = match event {
                    SunEvent::Sunrise => s.rise,
                    SunEvent::Sunset => s.set,
                };
                let (t, secs) =
                    base.overflowing_add_signed(Duration::minutes(i64::from(*offset_min)));
                Some((secs / 86_400, t))
            }
        }
    }
}

/// The periods as given, or what is wrong with them.
pub fn check(periods: &[Period]) -> Result<(), String> {
    let mut ids = HashSet::new();
    for p in periods {
        if p.id.is_empty()
            || p.id.len() > 32
            || !p
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(format!("A period's id can't be {:?}", p.id));
        }
        if !ids.insert(p.id.as_str()) {
            return Err(format!("Two periods are called {}", p.id));
        }
        let name = p.name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err("Every period needs a name, of 40 characters at most".into());
        }
        if p.starts.is_empty() && p.mode.is_none() {
            return Err(format!("{name} needs a start or a mode"));
        }
        if let Some(m) = &p.mode {
            if !m.starts_with("core.mode_") {
                return Err(format!(
                    "{name} follows {m}, which isn't one of homeCore's modes"
                ));
            }
        }
        for s in &p.starts {
            if s.days.is_empty() || s.days.iter().any(|d| *d > 6) {
                return Err(format!(
                    "{name} has a start on no day, or on a day that isn't one"
                ));
            }
            match &s.at {
                At::Clock { time } if clock(time).is_none() => {
                    return Err(format!(
                        "{name} starts at {time:?}, which isn't a time (HH:MM)"
                    ));
                }
                At::Sun { offset_min, .. } if offset_min.abs() > 240 => {
                    return Err(format!("{name}'s start is more than 4 hours from the sun"));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// The period now: a mode's while it is on, else the one that started last
/// (looking back over the week). `None` with no periods, or none that has
/// started (only sun starts, with the sun not known yet).
pub fn current<'a>(
    periods: &'a [Period],
    now: NaiveDateTime,
    sun: Option<Sun>,
    modes_on: &HashSet<String>,
) -> Option<&'a Period> {
    if let Some(p) = periods
        .iter()
        .find(|p| p.mode.as_ref().is_some_and(|m| modes_on.contains(m)))
    {
        return Some(p);
    }
    let mut best: Option<(NaiveDateTime, &Period)> = None;
    for back in 0..8 {
        let date = now.date() - Duration::days(back);
        let weekday = date.weekday().num_days_from_monday() as u8;
        for p in periods {
            for s in p.starts.iter().filter(|s| s.days.contains(&weekday)) {
                let Some((days, t)) = s.at.time(sun) else {
                    continue;
                };
                let at = (date + Duration::days(days)).and_time(t);
                if at <= now && best.is_none_or(|(b, _)| at > b) {
                    best = Some((at, p));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// A room's scene for `who` (a person, or `None` for empty) in `period`:
/// the period's own, else the room's any-time one. `None` runs nothing,
/// and so does [`KEEP`].
pub fn scene_for<'a>(
    any_time: &'a BTreeMap<String, String>,
    any_time_empty: Option<&'a String>,
    by_period: &'a BTreeMap<String, PeriodScenes>,
    period: Option<&str>,
    who: Option<&str>,
) -> Option<&'a str> {
    let in_period = period.and_then(|p| by_period.get(p));
    let chosen = match who {
        Some(id) => in_period
            .and_then(|ps| ps.scenes.get(id))
            .or_else(|| any_time.get(id)),
        None => in_period
            .and_then(|ps| ps.empty.as_ref())
            .or(any_time_empty),
    };
    chosen
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != KEEP)
}

/// A room's rotation for `who` in `period`, chosen as [`scene_for`] chooses
/// a scene: the period's own, else the room's any-time one. `None` plays
/// nothing, and so does [`KEEP`].
pub fn rotation_for<'a>(
    any_time: &'a BTreeMap<String, String>,
    any_time_empty: Option<&'a String>,
    by_period: &'a BTreeMap<String, PeriodScenes>,
    period: Option<&str>,
    who: Option<&str>,
) -> Option<&'a str> {
    let in_period = period.and_then(|p| by_period.get(p));
    let chosen = match who {
        Some(id) => in_period
            .and_then(|ps| ps.rotations.get(id))
            .or_else(|| any_time.get(id)),
        None => in_period
            .and_then(|ps| ps.empty_rotation.as_ref())
            .or(any_time_empty),
    };
    chosen
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != KEEP)
}

/// Whether a device was changed since a scene left it as `set`: what it
/// reports `now` differs from what the scene gave it. A light the scene
/// turned off counts only by being on; small differences (a dimmer's
/// rounding, a colour's nearest match) don't count; a setting the device
/// doesn't report can't tell, so it doesn't count.
pub fn changed(
    set: &serde_json::Map<String, serde_json::Value>,
    now: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    use serde_json::Value;
    let on = |m: &serde_json::Map<String, Value>| m.get("on").and_then(Value::as_bool);
    if let (Some(want), Some(is)) = (on(set), on(now)) {
        if want != is {
            return true;
        }
        if !want {
            return false;
        }
    }
    set.iter()
        .filter(|(k, _)| k.as_str() != "on")
        .any(|(k, want)| {
            let Some(is) = now.get(k) else { return false };
            match (want, is) {
                (Value::Number(a), Value::Number(b)) => {
                    let (a, b) = (a.as_f64().unwrap_or(0.0), b.as_f64().unwrap_or(0.0));
                    let slack = match k.as_str() {
                        "brightness_pct" | "volume" => 5.0,
                        "color_temp" => 150.0,
                        _ => (a.abs() * 0.02).max(0.5),
                    };
                    (a - b).abs() > slack
                }
                (Value::Object(a), Value::Object(b)) if k == "color_xy" => {
                    let d = |m: &serde_json::Map<String, Value>, c: &str| {
                        m.get(c).and_then(Value::as_f64)
                    };
                    match (d(a, "x"), d(a, "y"), d(b, "x"), d(b, "y")) {
                        (Some(ax), Some(ay), Some(bx), Some(by)) => {
                            (ax - bx).abs() > 0.03 || (ay - by).abs() > 0.03
                        }
                        _ => false,
                    }
                }
                (a, b) => a != b,
            }
        })
}

/// The local time to judge times of day by: `now`, or the latest seen
/// while the clock is behind it by up to 2 hours (clocks going back for
/// daylight saving). A bigger step back (the time zone or clock changed) is
/// taken as it is.
pub fn judged_at(high: &mut Option<NaiveDateTime>, now: NaiveDateTime) -> NaiveDateTime {
    match *high {
        Some(h) if now < h && h - now <= chrono::Duration::hours(2) => h,
        _ => {
            *high = Some(now);
            now
        }
    }
}

/// The homeCore modes the periods follow, as homeCore's `device_references`
/// lists them: only those in `only`, when given.
pub fn references(periods: &[Period], only: Option<&[&str]>) -> Vec<serde_json::Value> {
    periods
        .iter()
        .filter_map(|p| {
            let mode = p.mode.as_deref()?;
            only.is_none_or(|ids| ids.contains(&mode)).then(|| {
                serde_json::json!({
                    "id": format!("period:{}", p.id),
                    "device_id": mode,
                    "where": format!("Times of day, {}", p.name),
                    "attribute": "on",
                    "access": "read",
                })
            })
        })
        .collect()
}

/// Have every period that follows the mode `from` follow `to`, or with
/// `dry_run` only say so. One answer per period that follows `from`; a `to`
/// that is not one of homeCore's modes is refused and changes nothing.
pub fn replace_mode(
    periods: &mut [Period],
    from: &str,
    to: &str,
    dry_run: bool,
) -> Vec<serde_json::Value> {
    let refusal = (!to.starts_with("core.mode_"))
        .then(|| format!("a time of day follows only one of homeCore's modes, and {to} isn't one"));
    let mut places = Vec::new();
    for p in periods.iter_mut() {
        if p.mode.as_deref() != Some(from) {
            continue;
        }
        let mut place = serde_json::json!({
            "id": format!("period:{}", p.id),
            "where": format!("Times of day, {}", p.name),
            "attribute": "on",
            "access": "read",
        });
        match &refusal {
            Some(why) => {
                place["result"] = "refused".into();
                place["reason"] = why.as_str().into();
            }
            None if dry_run => place["result"] = "would_change".into(),
            None => {
                p.mode = Some(to.to_string());
                place["result"] = "changed".into();
            }
        }
        places.push(place);
    }
    places
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_repeated_hour_when_clocks_go_back_is_judged_once() {
        use chrono::NaiveDate;
        let at = |h, m| {
            NaiveDate::from_ymd_opt(2026, 11, 1)
                .unwrap()
                .and_hms_opt(h, m, 0)
                .unwrap()
        };
        let mut high = None;
        assert_eq!(super::judged_at(&mut high, at(1, 50)), at(1, 50));
        // 02:00 summer time is 01:00 again: held at 01:50 until it passes.
        assert_eq!(super::judged_at(&mut high, at(1, 0)), at(1, 50));
        assert_eq!(super::judged_at(&mut high, at(1, 40)), at(1, 50));
        assert_eq!(super::judged_at(&mut high, at(1, 51)), at(1, 51));
        // A clock set back three hours is taken as it is.
        let before = at(1, 51) - chrono::Duration::hours(3);
        assert_eq!(super::judged_at(&mut high, before), before);
    }

    use super::*;
    use chrono::NaiveDate;

    const WEEKDAYS: [u8; 5] = [0, 1, 2, 3, 4];
    const WEEKEND: [u8; 2] = [5, 6];

    fn at(time: &str, days: &[u8]) -> Start {
        Start {
            days: days.to_vec(),
            at: At::Clock { time: time.into() },
        }
    }

    fn week() -> Vec<Period> {
        vec![
            Period {
                id: "morning".into(),
                name: "Morning".into(),
                starts: vec![at("06:30", &WEEKDAYS), at("08:30", &WEEKEND)],
                mode: None,
            },
            Period {
                id: "evening".into(),
                name: "Evening".into(),
                starts: vec![Start {
                    days: (0..7).collect(),
                    at: At::Sun {
                        event: SunEvent::Sunset,
                        offset_min: -30,
                    },
                }],
                mode: None,
            },
            Period {
                id: "night".into(),
                name: "Night".into(),
                starts: vec![at("23:00", &(0..7).collect::<Vec<_>>())],
                mode: Some("core.mode_movie".into()),
            },
        ]
    }

    fn when(y: i32, m: u32, d: u32, time: &str) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_time(clock(time).unwrap())
    }

    const SUN: Sun = Sun {
        rise: NaiveTime::from_hms_opt(7, 10, 0).unwrap(),
        set: NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
    };

    fn id(p: Option<&Period>) -> &str {
        p.map(|p| p.id.as_str()).unwrap_or("-")
    }

    #[test]
    fn a_sun_start_past_midnight_is_the_next_days() {
        // Late: sunset + 4 h, Fridays only, with a 22:10 sunset.
        let ps = vec![
            Period {
                id: "day".into(),
                name: "Day".into(),
                starts: vec![at("12:00", &(0..7).collect::<Vec<_>>())],
                mode: None,
            },
            Period {
                id: "late".into(),
                name: "Late".into(),
                starts: vec![Start {
                    days: vec![4],
                    at: At::Sun {
                        event: SunEvent::Sunset,
                        offset_min: 240,
                    },
                }],
                mode: None,
            },
        ];
        let sun = Sun {
            rise: NaiveTime::from_hms_opt(5, 0, 0).unwrap(),
            set: NaiveTime::from_hms_opt(22, 10, 0).unwrap(),
        };
        let off = HashSet::new();
        // 2026-12-18 is a Friday: early Friday morning is still Day.
        assert_eq!(
            id(current(&ps, when(2026, 12, 18, "03:00"), Some(sun), &off)),
            "day"
        );
        // Early Saturday morning is Late, Friday's start.
        assert_eq!(
            id(current(&ps, when(2026, 12, 19, "03:00"), Some(sun), &off)),
            "late"
        );
        assert_eq!(
            id(current(&ps, when(2026, 12, 19, "13:00"), Some(sun), &off)),
            "day"
        );
    }

    #[test]
    fn the_period_is_the_last_to_start_across_the_week() {
        let ps = week();
        let off = HashSet::new();
        // 2026-12-16 is a Wednesday; 2026-12-19 a Saturday.
        assert_eq!(
            id(current(&ps, when(2026, 12, 16, "07:00"), Some(SUN), &off)),
            "morning"
        );
        assert_eq!(
            id(current(&ps, when(2026, 12, 16, "16:30"), Some(SUN), &off)),
            "evening"
        );
        assert_eq!(
            id(current(&ps, when(2026, 12, 16, "16:29"), Some(SUN), &off)),
            "morning"
        );
        assert_eq!(
            id(current(&ps, when(2026, 12, 16, "23:30"), Some(SUN), &off)),
            "night"
        );
        // After midnight, before the morning: still last night's.
        assert_eq!(
            id(current(&ps, when(2026, 12, 17, "02:00"), Some(SUN), &off)),
            "night"
        );
        // A weekend morning starts later.
        assert_eq!(
            id(current(&ps, when(2026, 12, 19, "07:00"), Some(SUN), &off)),
            "night"
        );
        assert_eq!(
            id(current(&ps, when(2026, 12, 19, "08:30"), Some(SUN), &off)),
            "morning"
        );
    }

    #[test]
    fn a_mode_that_is_on_is_the_period() {
        let ps = week();
        let on: HashSet<String> = ["core.mode_movie".to_string()].into();
        assert_eq!(
            id(current(&ps, when(2026, 12, 16, "10:00"), Some(SUN), &on)),
            "night"
        );
    }

    #[test]
    fn sun_starts_wait_for_the_sun() {
        let ps = week();
        let off = HashSet::new();
        // Without sun times, the evening can't start: the morning goes on.
        assert_eq!(
            id(current(&ps, when(2026, 12, 16, "18:00"), None, &off)),
            "morning"
        );
        assert_eq!(
            id(current(&[], when(2026, 12, 16, "18:00"), None, &off)),
            "-"
        );
    }

    #[test]
    fn a_rooms_scene_is_the_periods_or_its_any_time_one() {
        let any: BTreeMap<String, String> = [("alex".into(), "bright".into())].into();
        let empty = "off".to_string();
        let by: BTreeMap<String, PeriodScenes> = [
            (
                "evening".into(),
                PeriodScenes {
                    scenes: [("alex".into(), "warm".into())].into(),
                    ..Default::default()
                },
            ),
            (
                "night".into(),
                PeriodScenes {
                    scenes: [("alex".into(), KEEP.into())].into(),
                    empty: Some(KEEP.into()),
                    ..Default::default()
                },
            ),
        ]
        .into();
        let s = |p: Option<&str>, w: Option<&str>| scene_for(&any, Some(&empty), &by, p, w);
        assert_eq!(s(Some("evening"), Some("alex")), Some("warm"));
        assert_eq!(s(Some("morning"), Some("alex")), Some("bright"));
        assert_eq!(s(None, Some("alex")), Some("bright"));
        assert_eq!(s(Some("evening"), None), Some("off"));
        assert_eq!(s(Some("night"), Some("alex")), None, "keep runs nothing");
        assert_eq!(s(Some("night"), None), None);
        assert_eq!(s(Some("evening"), Some("sam")), None);
    }

    #[test]
    fn a_rooms_rotation_is_chosen_like_its_scene_and_apart_from_it() {
        let any: BTreeMap<String, String> = [("alex".into(), "jazz".into())].into();
        let empty = "radio".to_string();
        let by: BTreeMap<String, PeriodScenes> = [(
            "evening".into(),
            PeriodScenes {
                // A scene for the evening but no rotation: the any-time one plays.
                scenes: [("alex".into(), "warm".into())].into(),
                rotations: [("sam".into(), "news".into())].into(),
                empty_rotation: Some(KEEP.into()),
                ..Default::default()
            },
        )]
        .into();
        let r = |p: Option<&str>, w: Option<&str>| rotation_for(&any, Some(&empty), &by, p, w);
        assert_eq!(r(Some("evening"), Some("alex")), Some("jazz"));
        assert_eq!(r(Some("evening"), Some("sam")), Some("news"));
        assert_eq!(r(None, Some("sam")), None);
        assert_eq!(r(None, None), Some("radio"));
        assert_eq!(r(Some("evening"), None), None, "keep plays nothing");
        let none = BTreeMap::new();
        assert_eq!(
            rotation_for(&none, None, &none_by(), None, Some("alex")),
            None
        );
    }

    fn none_by() -> BTreeMap<String, PeriodScenes> {
        BTreeMap::new()
    }

    #[test]
    fn a_device_changed_by_hand_is_told_from_rounding() {
        let m = |v: serde_json::Value| v.as_object().unwrap().clone();
        let set = m(
            serde_json::json!({"on": true, "brightness_pct": 70, "color_xy": {"x": 0.675, "y": 0.322}}),
        );
        assert!(!changed(
            &set,
            &m(
                serde_json::json!({"on": true, "brightness_pct": 69, "color_xy": {"x": 0.67, "y": 0.32}, "reachable": true})
            )
        ));
        assert!(changed(
            &set,
            &m(serde_json::json!({"on": true, "brightness_pct": 40}))
        ));
        assert!(changed(
            &set,
            &m(serde_json::json!({"on": false, "brightness_pct": 70}))
        ));
        assert!(changed(
            &set,
            &m(serde_json::json!({"on": true, "color_xy": {"x": 0.3, "y": 0.3}}))
        ));
        let off = m(serde_json::json!({"on": false}));
        assert!(!changed(
            &off,
            &m(serde_json::json!({"on": false, "brightness_pct": 12}))
        ));
        assert!(changed(&off, &m(serde_json::json!({"on": true}))));
        assert!(
            !changed(&set, &m(serde_json::json!({}))),
            "says nothing: can't tell"
        );
    }

    #[test]
    fn periods_are_checked() {
        assert!(check(&week()).is_ok());
        let mut bad = week();
        bad[1].id = "morning".into();
        assert!(check(&bad).is_err(), "two of one id");
        let mut bad = week();
        bad[0].starts[0].at = At::Clock {
            time: "25:00".into(),
        };
        assert!(check(&bad).is_err());
        let mut bad = week();
        bad[0].starts[0].days = vec![7];
        assert!(check(&bad).is_err());
        let mut bad = week();
        bad[2].mode = Some("hue.x".into());
        assert!(check(&bad).is_err());
        let mut bad = week();
        bad[0].starts.clear();
        assert!(check(&bad).is_err(), "neither a start nor a mode");
    }

    #[test]
    fn a_replaced_mode_is_followed_by_the_periods_that_followed_the_old_one() {
        let period = |id: &str, mode: Option<&str>| Period {
            id: id.into(),
            name: id.to_uppercase(),
            starts: Vec::new(),
            mode: mode.map(str::to_string),
        };
        let mut periods = vec![
            period("night", Some("core.mode_night")),
            period("guests", Some("core.mode_guests")),
            period("day", None),
        ];
        let only = ["core.mode_guests"];
        let refs = references(&periods, Some(&only));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["where"], "Times of day, GUESTS");
        assert_eq!(references(&periods, None).len(), 2);

        // Not a mode: refused, nothing changed.
        let got = replace_mode(&mut periods, "core.mode_guests", "hue.lamp", false);
        assert_eq!(got[0]["result"], "refused");
        assert_eq!(periods[1].mode.as_deref(), Some("core.mode_guests"));
        // A dry run says so and changes nothing.
        let got = replace_mode(&mut periods, "core.mode_guests", "core.mode_company", true);
        assert_eq!(got[0]["result"], "would_change");
        assert_eq!(periods[1].mode.as_deref(), Some("core.mode_guests"));
        let got = replace_mode(&mut periods, "core.mode_guests", "core.mode_company", false);
        assert_eq!(got[0]["result"], "changed");
        assert_eq!(periods[1].mode.as_deref(), Some("core.mode_company"));
        // Again: nothing follows the old mode any more.
        assert!(
            replace_mode(&mut periods, "core.mode_guests", "core.mode_company", false).is_empty()
        );
    }
}
