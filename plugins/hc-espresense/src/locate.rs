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
//!
//! A node stops reporting a device past its reach (max distance). A last
//! reading near that reach which isn't followed by another means the device
//! walked out of range, so it counts for only `edge` instead of `timeout`:
//! otherwise leaving a small room's short reach held someone there, and kept
//! them from the room they walked into, for the whole timeout.

use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    pub timeout: Duration,
    /// When no node hears someone any more, how much longer they stay in
    /// the room they were last in (another room hearing them moves them).
    pub stay: Duration,
    pub away: Duration,
    pub margin_m: f64,
    pub hold: Duration,
    /// How long a reading near its node's reach counts; zero: like any other.
    pub edge: Duration,
}

/// A reading at or past this share of its node's reach is near the edge.
pub const EDGE_SHARE: f64 = 0.8;

impl Default for Tuning {
    fn default() -> Self {
        Self {
            timeout: Duration::seconds(30),
            stay: Duration::zero(),
            away: Duration::seconds(300),
            margin_m: 0.5,
            hold: Duration::seconds(5),
            edge: Duration::seconds(5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Heard {
    pub distance: f64,
    pub at: DateTime<Utc>,
    /// The node's reach (max distance) when it heard it, if known.
    pub reach: Option<f64>,
}

impl Heard {
    /// Near the node's reach: the next step out and the node goes quiet.
    pub fn at_edge(&self) -> bool {
        self.reach
            .is_some_and(|r| r > 0.0 && self.distance >= r * EDGE_SHARE)
    }

    /// Whether it still counts for choosing a room.
    pub fn counts(&self, now: DateTime<Utc>, t: &Tuning) -> bool {
        let age = now - self.at;
        if t.edge > Duration::zero() && self.at_edge() && age > t.edge {
            return false;
        }
        age <= t.timeout
    }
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
    pub fn hear(&mut self, room: &str, distance: f64, reach: Option<f64>, at: DateTime<Utc>) {
        self.heard.insert(
            room.to_string(),
            Heard {
                distance,
                at,
                reach,
            },
        );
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

    /// The rooms whose node heard it within `timeout` (`edge` for a reading
    /// near the node's reach), nearest first.
    pub fn fresh(&self, now: DateTime<Utc>, t: &Tuning) -> Vec<(&str, f64)> {
        let mut v: Vec<(&str, f64)> = self
            .heard
            .iter()
            .filter(|(_, h)| h.counts(now, t))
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
            self.pending = None;
            // Heard by no node now: a phone lying still goes quiet. They
            // stay where they were last heard a while longer, not gone.
            let kept = self
                .room
                .as_deref()
                .and_then(|r| self.heard.get(r))
                .is_some_and(|h| now - h.at <= t.timeout + t.stay && now - h.at <= t.away);
            if !kept {
                self.room = None;
            }
            return self.room.clone();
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
        l.hear("office", 2.0, None, s(0));
        assert_eq!(l.decide(s(0), &t).as_deref(), Some("office"));
        assert_eq!(l.distance(), Some(2.0));
        assert!(l.home(s(0), &t));
    }

    #[test]
    fn a_nearer_room_must_be_clearly_nearer_and_stay_so() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 2.0, None, s(0));
        l.decide(s(0), &t);
        // Nearer, but within the margin: stays.
        l.hear("hall", 1.7, None, s(1));
        assert_eq!(l.decide(s(1), &t).as_deref(), Some("office"));
        // Clearly nearer, but not yet for the hold.
        l.hear("hall", 1.0, None, s(2));
        assert_eq!(l.decide(s(2), &t).as_deref(), Some("office"));
        l.hear("office", 2.0, None, s(4));
        l.hear("hall", 1.0, None, s(5));
        assert_eq!(l.decide(s(5), &t).as_deref(), Some("office"));
        // Held for five seconds: moves.
        l.hear("hall", 1.0, None, s(7));
        assert_eq!(l.decide(s(7), &t).as_deref(), Some("hall"));
    }

    #[test]
    fn flapping_between_two_rooms_does_not_move_it() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 2.0, None, s(0));
        l.decide(s(0), &t);
        for i in 1..30 {
            let (o, h) = if i % 2 == 0 { (2.0, 1.2) } else { (1.2, 2.0) };
            l.hear("office", o, None, s(i));
            l.hear("hall", h, None, s(i));
            assert_eq!(l.decide(s(i), &t).as_deref(), Some("office"), "{i}");
        }
    }

    #[test]
    fn a_room_that_stops_hearing_it_gives_way_at_once() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 1.0, None, s(0));
        l.decide(s(0), &t);
        l.hear("hall", 4.0, None, s(20));
        assert_eq!(l.decide(s(20), &t).as_deref(), Some("office"));
        // The office last heard it 31 s ago.
        l.hear("hall", 4.0, None, s(31));
        assert_eq!(l.decide(s(31), &t).as_deref(), Some("hall"));
    }

    #[test]
    fn unheard_it_leaves_every_room_then_home() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 1.0, None, s(0));
        l.decide(s(0), &t);
        assert_eq!(l.decide(s(31), &t), None);
        assert!(l.home(s(31), &t));
        assert!(!l.home(s(301), &t));
        l.decide(s(301), &t);
        assert!(l.heard.is_empty());
    }

    #[test]
    fn heard_by_no_node_it_stays_in_its_room_a_while() {
        let t = Tuning {
            stay: Duration::seconds(120),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        l.hear("living_room", 4.8, None, s(0));
        l.decide(s(0), &t);
        // Quiet past the timeout, within the stay: still there.
        assert_eq!(l.decide(s(100), &t).as_deref(), Some("living_room"));
        // Heard again: carries on, the stay starts over.
        l.hear("living_room", 4.9, None, s(140));
        assert_eq!(l.decide(s(260), &t).as_deref(), Some("living_room"));
        // Quiet for timeout + stay: out.
        assert_eq!(l.decide(s(291), &t), None);
    }

    #[test]
    fn staying_gives_way_to_a_room_that_hears_it() {
        let t = Tuning {
            stay: Duration::seconds(120),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        l.hear("family_room", 2.0, None, s(0));
        l.decide(s(0), &t);
        assert_eq!(l.decide(s(60), &t).as_deref(), Some("family_room"));
        l.hear("living_room", 3.0, None, s(61));
        assert_eq!(l.decide(s(61), &t).as_deref(), Some("living_room"));
    }

    #[test]
    fn staying_never_outlasts_away() {
        let t = Tuning {
            stay: Duration::seconds(900),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        l.hear("office", 1.0, None, s(0));
        l.decide(s(0), &t);
        assert_eq!(l.decide(s(300), &t).as_deref(), Some("office"));
        assert_eq!(l.decide(s(301), &t), None);
        assert!(!l.home(s(301), &t));
    }

    #[test]
    fn a_reading_at_the_edge_of_reach_gives_way_after_the_edge_time() {
        let t = Tuning {
            stay: Duration::seconds(120),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        // In a small bathroom with a 1 m reach.
        l.hear("bathroom", 0.5, Some(1.0), s(0));
        l.decide(s(0), &t);
        // Walking out: its last reading, 0.9 m of 1 m, then nothing.
        l.hear("bathroom", 0.9, Some(1.0), s(10));
        l.hear("office", 1.9, Some(3.0), s(12));
        assert_eq!(l.decide(s(12), &t).as_deref(), Some("bathroom"));
        // 6 s on, the bathroom's reading no longer counts: the office, at once.
        l.hear("office", 1.9, Some(3.0), s(16));
        assert_eq!(l.decide(s(16), &t).as_deref(), Some("office"));
    }

    #[test]
    fn a_reading_well_inside_reach_keeps_the_whole_timeout() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("bathroom", 0.5, Some(1.0), s(0));
        l.decide(s(0), &t);
        l.hear("office", 1.9, Some(3.0), s(20));
        assert_eq!(l.decide(s(20), &t).as_deref(), Some("bathroom"));
        l.hear("office", 1.9, Some(3.0), s(31));
        assert_eq!(l.decide(s(31), &t).as_deref(), Some("office"));
    }

    #[test]
    fn at_the_edge_and_heard_by_no_other_node_they_stay_as_before() {
        let t = Tuning {
            stay: Duration::seconds(120),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        l.hear("bathroom", 0.9, Some(1.0), s(0));
        l.decide(s(0), &t);
        assert_eq!(l.decide(s(100), &t).as_deref(), Some("bathroom"));
        assert_eq!(l.decide(s(149), &t).as_deref(), Some("bathroom"));
        assert_eq!(l.decide(s(151), &t), None);
    }

    #[test]
    fn with_no_reach_known_or_the_edge_off_it_is_as_before() {
        for (reach, edge) in [(None, 5), (Some(1.0), 0)] {
            let t = Tuning {
                edge: Duration::seconds(edge),
                ..Tuning::default()
            };
            let mut l = Locator::default();
            l.hear("bathroom", 0.9, reach, s(0));
            l.decide(s(0), &t);
            l.hear("office", 1.9, Some(3.0), s(20));
            assert_eq!(
                l.decide(s(20), &t).as_deref(),
                Some("bathroom"),
                "{reach:?} {edge}"
            );
            l.hear("office", 1.9, Some(3.0), s(31));
            assert_eq!(l.decide(s(31), &t).as_deref(), Some("office"));
        }
    }
}
