//! Glue device: schedule — weekly time blocks that produce an on/off state.
//!
//! # Attributes
//!
//! ```json
//! {
//!   "active": false,
//!   "blocks": [
//!     { "days": ["Mon","Tue","Wed","Thu","Fri"], "start": "08:00", "end": "17:00" },
//!     { "days": ["Sat"], "start": "10:00", "end": "14:00" }
//!   ]
//! }
//! ```
//!
//! The schedule is evaluated every minute by the GlueManager tick.
//! `active` is `true` if the current time falls within any block.

use super::apply_state_update;
use crate::EventBus;
use chrono::{Datelike, Timelike, Weekday};
use hc_state::StateStore;
use hc_types::device::DeviceChange;
use serde_json::json;
use tracing::warn;

pub const SCHEDULE_ID_PREFIX: &str = "schedule_";

fn weekday_name(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}

fn parse_hm(s: &str) -> Option<(u32, u32)> {
    let mut parts = s.split(':');
    let h = parts.next()?.parse().ok()?;
    let m = parts.next()?.parse().ok()?;
    Some((h, m))
}

/// Whether any block covers this weekday and minute of the day.
///
/// A block that runs overnight (an end before its start) belongs to the day
/// it starts on: "Fri 22:00 to 06:00" is Friday night into Saturday morning.
/// Both halves were checked against the same day, so it ran on Friday's
/// early morning, which nobody asked for, and stopped at Saturday's midnight.
fn active_at(blocks: &[serde_json::Value], weekday: Weekday, minute: u32) -> bool {
    let today = weekday_name(weekday);
    let yesterday = weekday_name(weekday.pred());
    blocks.iter().any(|block| {
        let days = block["days"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();
        let start = block["start"].as_str().and_then(parse_hm);
        let end = block["end"].as_str().and_then(parse_hm);
        let (Some((sh, sm)), Some((eh, em))) = (start, end) else {
            return false;
        };
        let (start_min, end_min) = (sh * 60 + sm, eh * 60 + em);
        if start_min <= end_min {
            // Normal range: 08:00 - 17:00
            days.contains(&today) && minute >= start_min && minute < end_min
        } else {
            // Overnight: 22:00 - 06:00
            (days.contains(&today) && minute >= start_min)
                || (days.contains(&yesterday) && minute < end_min)
        }
    })
}

/// Recalculate a schedule device's `active` state from the current time.
pub async fn recalculate(state: &StateStore, pub_bus: &EventBus, device_id: &str) {
    let dev = match state.get_device(device_id).await {
        Ok(Some(d)) => d,
        Ok(None) => return,
        Err(e) => {
            warn!(%device_id, error = %e, "Could not read schedule {device_id} to update it: {e}. It is tried again at the next tick");
            return;
        }
    };

    let blocks = dev
        .attributes
        .get("blocks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let now = hc_time::now_local();
    let is_active = active_at(&blocks, now.weekday(), now.hour() * 60 + now.minute());

    let currently_active = dev
        .attributes
        .get("active")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if is_active == currently_active {
        return;
    }

    let change = DeviceChange::homecore("schedule_tick");
    if let Err(e) = apply_state_update(state, pub_bus, device_id, change, |attrs| {
        attrs.insert("active".into(), json!(is_active));
    })
    .await
    {
        warn!(%device_id, error = %e, "Could not save schedule {device_id} as {}: {e}. It is tried again at the next tick", if is_active { "active" } else { "inactive" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_overnight_block_belongs_to_the_day_it_starts() {
        let blocks = [json!({ "days": ["Fri", "Sat"], "start": "22:00", "end": "06:00" })];
        let at = |day, h: u32| active_at(&blocks, day, h * 60);
        assert!(!at(Weekday::Fri, 3), "Thursday night was not asked for");
        assert!(at(Weekday::Fri, 23));
        assert!(at(Weekday::Sat, 3));
        assert!(!at(Weekday::Sat, 12));
        assert!(at(Weekday::Sat, 22));
        assert!(at(Weekday::Sun, 5), "Saturday night ends on Sunday morning");
        assert!(!at(Weekday::Sun, 6));
        assert!(!at(Weekday::Sun, 23));

        let day = [json!({ "days": ["Mon"], "start": "08:00", "end": "17:00" })];
        assert!(active_at(&day, Weekday::Mon, 9 * 60));
        assert!(!active_at(&day, Weekday::Tue, 9 * 60));
        assert!(!active_at(&day, Weekday::Mon, 17 * 60));
    }
}
