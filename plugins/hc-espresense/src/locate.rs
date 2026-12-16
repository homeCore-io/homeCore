//! Which room a tracked device is in: the nearest node that heard it
//! recently, held steady.
//!
//! Home Assistant's `mqtt_room` moves a person to whichever node reported a
//! shorter distance last, so someone sitting between two rooms flips between
//! them every few seconds. Here a move needs:
//!
//! - **a margin**: the new room's node is nearer by at least `margin_m`, and
//! - **a hold**: it has stayed nearer for `hold`,
//!
//! unless the current room's node has stopped hearing the device (`timeout`),
//! when the nearest other room takes over at once. With no node hearing it
//! for `timeout` the device is in no room; for `away` it is not home.

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    pub timeout: Duration,
    pub away: Duration,
    pub margin_m: f64,
    pub hold: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            timeout: Duration::seconds(30),
            away: Duration::seconds(300),
            margin_m: 0.5,
            hold: Duration::seconds(5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Heard {
    pub distance: f64,
    pub at: DateTime<Utc>,
}

/// One tracked device's sightings and where it is.
#[derive(Debug, Clone, Default)]
pub struct Locator {
    /// The last each node heard it, by room.
    pub heard: BTreeMap<String, Heard>,
    /// The room it is in.
    pub room: Option<String>,
    /// A nearer room waiting out the hold: (room, since).
    pending: Option<(String, DateTime<Utc>)>,
}

impl Locator {
    pub fn hear(&mut self, room: &str, distance: f64, at: DateTime<Utc>) {
        self.heard.insert(room.to_string(), Heard { distance, at });
    }

    /// A node is gone: what it heard no longer counts.
    pub fn forget_room(&mut self, room: &str) {
        self.heard.remove(room);
    }

    pub fn last_seen(&self) -> Option<DateTime<Utc>> {
        self.heard.values().map(|h| h.at).max()
    }

    pub fn home(&self, now: DateTime<Utc>, t: &Tuning) -> bool {
        self.last_seen().is_some_and(|at| now - at <= t.away)
    }

    /// The rooms whose node heard it within `timeout`, nearest first.
    pub fn fresh(&self, now: DateTime<Utc>, t: &Tuning) -> Vec<(&str, f64)> {
        let mut v: Vec<(&str, f64)> = self
            .heard
            .iter()
            .filter(|(_, h)| now - h.at <= t.timeout)
            .map(|(r, h)| (r.as_str(), h.distance))
            .collect();
        v.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(b.0)));
        v
    }

    /// Where it is now. Call after each sighting and every second or so.
    pub fn decide(&mut self, now: DateTime<Utc>, t: &Tuning) -> Option<String> {
        // Sightings older than `away` serve nothing any more.
        self.heard.retain(|_, h| now - h.at <= t.away);
        let fresh = self.fresh(now, t);
        let Some(&(nearest, nearest_d)) = fresh.first() else {
            self.room = None;
            self.pending = None;
            return None;
        };
        let current = self
            .room
            .as_deref()
            .and_then(|r| fresh.iter().find(|(f, _)| *f == r).copied());
        let Some((cur, cur_d)) = current else {
            // In no room, or its room's node stopped hearing it: the nearest.
            self.room = Some(nearest.to_string());
            self.pending = None;
            return self.room.clone();
        };
        if nearest == cur || nearest_d + t.margin_m > cur_d {
            self.pending = None;
            return self.room.clone();
        }
        match &self.pending {
            Some((p, since)) if p == nearest => {
                if now - *since >= t.hold {
                    self.room = Some(nearest.to_string());
                    self.pending = None;
                }
            }
            _ => self.pending = Some((nearest.to_string(), now)),
        }
        self.room.clone()
    }

    /// Distance to the node of the room it is in.
    pub fn distance(&self) -> Option<f64> {
        self.room
            .as_ref()
            .and_then(|r| self.heard.get(r))
            .map(|h| h.distance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-15T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
    fn s(n: i64) -> DateTime<Utc> {
        t0() + Duration::seconds(n)
    }

    #[test]
    fn the_first_sighting_places_it() {
        let t = Tuning::default();
        let mut l = Locator::default();
        assert_eq!(l.decide(s(0), &t), None);
        l.hear("office", 2.0, s(0));
        assert_eq!(l.decide(s(0), &t).as_deref(), Some("office"));
        assert_eq!(l.distance(), Some(2.0));
        assert!(l.home(s(0), &t));
    }

    #[test]
    fn a_nearer_room_must_be_clearly_nearer_and_stay_so() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 2.0, s(0));
        l.decide(s(0), &t);
        // Nearer, but within the margin: stays.
        l.hear("hall", 1.7, s(1));
        assert_eq!(l.decide(s(1), &t).as_deref(), Some("office"));
        // Clearly nearer, but not yet for the hold.
        l.hear("hall", 1.0, s(2));
        assert_eq!(l.decide(s(2), &t).as_deref(), Some("office"));
        l.hear("office", 2.0, s(4));
        l.hear("hall", 1.0, s(5));
        assert_eq!(l.decide(s(5), &t).as_deref(), Some("office"));
        // Held for five seconds: moves.
        l.hear("hall", 1.0, s(7));
        assert_eq!(l.decide(s(7), &t).as_deref(), Some("hall"));
    }

    #[test]
    fn flapping_between_two_rooms_does_not_move_it() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 2.0, s(0));
        l.decide(s(0), &t);
        for i in 1..30 {
            let (o, h) = if i % 2 == 0 { (2.0, 1.2) } else { (1.2, 2.0) };
            l.hear("office", o, s(i));
            l.hear("hall", h, s(i));
            assert_eq!(l.decide(s(i), &t).as_deref(), Some("office"), "{i}");
        }
    }

    #[test]
    fn a_room_that_stops_hearing_it_gives_way_at_once() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 1.0, s(0));
        l.decide(s(0), &t);
        l.hear("hall", 4.0, s(20));
        assert_eq!(l.decide(s(20), &t).as_deref(), Some("office"));
        // The office last heard it 31 s ago.
        l.hear("hall", 4.0, s(31));
        assert_eq!(l.decide(s(31), &t).as_deref(), Some("hall"));
    }

    #[test]
    fn unheard_it_leaves_every_room_then_home() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 1.0, s(0));
        l.decide(s(0), &t);
        assert_eq!(l.decide(s(31), &t), None);
        assert!(l.home(s(31), &t));
        assert!(!l.home(s(301), &t));
        l.decide(s(301), &t);
        assert!(l.heard.is_empty());
    }
}
