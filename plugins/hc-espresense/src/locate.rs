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
//! Distances are compared smoothed: each node's median over the last
//! `smooth` of readings, so a single reading a metre off (a phone's signal
//! jumps that much sitting still) doesn't move someone sitting where two
//! nodes hear them, and back a few seconds later.
//!
//! unless the current room's node has stopped hearing the device (`timeout`),
//! when the nearest other room takes over at once. A node's lone reading
//! near its reach takes nobody: walking past a room gives one and no more. With no node hearing it
//! for `timeout` the device is in no room; for `away` it is not home.
//!
//! A node stops reporting a device past its reach (max distance). A last
//! reading near that reach which isn't followed by another means the device
//! walked out of range, so it counts for only `edge` instead of `timeout`:
//! otherwise leaving a small room's short reach held someone there, and kept
//! them from the room they walked into, for the whole timeout.

use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, VecDeque};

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
    /// Distances compared are each node's median over this long; zero: the
    /// latest reading alone.
    pub smooth: Duration,
}

/// Smoothing by default: nodes report about every 2 s, so a median of three.
pub const SMOOTH_SECS: i64 = 6;
/// A node quiet for half as long again as the longest of its recent gaps
/// between readings, while another node hears them, has stopped hearing them.
const QUIET_NUM: i32 = 3;
const QUIET_DEN: i32 = 2;
/// ...and for at least this long.
const QUIET_MIN_SECS: i64 = 6;
/// Gaps needed to know a node's usual one.
const QUIET_LEAST: usize = 4;
/// The recent gaps the longest is taken from.
const QUIET_RECENT: usize = 8;
/// A gap this many times the usual one is an absence (they left the room and
/// came back), not the node's rhythm.
const ABSENCE_GAPS: i32 = 3;
/// A node's lone reading waits this long for a second one, at least.
const LONE_MIN_SECS: i64 = 6;

/// Readings kept per node for smoothing (up to 60 s of them), at most.
const KEPT: usize = 64;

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
            smooth: Duration::seconds(SMOOTH_SECS),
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

    /// Whether it still counts for choosing a room; `edge`: how long a
    /// reading near the reach counts (see [`Locator::edge_for`]).
    pub fn counts(&self, now: DateTime<Utc>, t: &Tuning, edge: Duration) -> bool {
        let age = now - self.at;
        if edge > Duration::zero() && self.at_edge() && age > edge {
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
    /// Each node's recent readings, oldest first, for smoothing.
    recent: BTreeMap<String, VecDeque<(DateTime<Utc>, f64)>>,
    /// When any node last heard it; kept after `heard` empties (away).
    seen: Option<DateTime<Utc>>,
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
        self.seen = self.seen.max(Some(at));
        let recent = self.recent.entry(room.to_string()).or_default();
        recent.push_back((at, distance));
        while recent.len() > KEPT {
            recent.pop_front();
        }
    }

    /// A node's distance to compare: the median of its readings within
    /// `smooth` of its latest (the latest alone with smoothing off).
    pub fn smoothed(&self, room: &str, t: &Tuning) -> Option<f64> {
        let h = self.heard.get(room)?;
        if t.smooth <= Duration::zero() {
            return Some(h.distance);
        }
        let mut v: Vec<f64> = self
            .recent
            .get(room)
            .map(|r| {
                r.iter()
                    .filter(|(at, _)| *at <= h.at && h.at - *at < t.smooth)
                    .map(|(_, d)| *d)
                    .collect()
            })
            .unwrap_or_default();
        if v.is_empty() {
            return Some(h.distance);
        }
        v.sort_by(f64::total_cmp);
        let n = v.len();
        Some(if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        })
    }

    /// A node is gone: what it heard no longer counts.
    pub fn forget_room(&mut self, room: &str) {
        self.heard.remove(room);
        self.recent.remove(room);
    }

    /// When a node last heard it, even once it is away.
    pub fn last_seen(&self) -> Option<DateTime<Utc>> {
        self.seen
    }

    pub fn home(&self, now: DateTime<Utc>, t: &Tuning) -> bool {
        self.last_seen().is_some_and(|at| now - at <= t.away)
    }

    /// How long a reading near this node's reach counts: `edge`, or twice
    /// the node's usual gap between readings of it if longer. A node that
    /// reports every 7 s would otherwise drop someone sitting still near its
    /// reach after 5 s, between two readings, and move them next door.
    pub fn edge_for(&self, room: &str, t: &Tuning) -> Duration {
        if t.edge <= Duration::zero() {
            return t.edge;
        }
        // Two gaps at least: one alone may be someone sitting, then getting
        // up to leave.
        match self.usual_gap(room, 2) {
            Some(usual) => t.edge.max(usual * 2).min(t.edge * 3).min(t.timeout),
            None => t.edge,
        }
    }

    /// The node's usual (median) gap between readings of it, from at least
    /// `least` gaps.
    fn usual_gap(&self, room: &str, least: usize) -> Option<Duration> {
        let r = self.recent.get(room)?;
        let mut gaps: Vec<Duration> = r
            .iter()
            .zip(r.iter().skip(1))
            .map(|(a, b)| b.0 - a.0)
            .filter(|g| *g > Duration::zero())
            .collect();
        if gaps.len() < least {
            return None;
        }
        gaps.sort();
        Some(gaps[gaps.len() / 2])
    }

    /// The longest of the node's last `QUIET_RECENT` gaps between readings
    /// of it, leaving out absences (gaps over `ABSENCE_GAPS` usual ones):
    /// the longest it has lately gone between two readings while hearing it.
    fn longest_recent_gap(&self, room: &str) -> Option<Duration> {
        let usual = self.usual_gap(room, QUIET_LEAST)?;
        let r = self.recent.get(room)?;
        let gaps: Vec<Duration> = r
            .iter()
            .zip(r.iter().skip(1))
            .map(|(a, b)| b.0 - a.0)
            .filter(|g| *g > Duration::zero() && *g <= usual * ABSENCE_GAPS)
            .collect();
        gaps.iter()
            .rev()
            .take(QUIET_RECENT)
            .max()
            .copied()
            .or(Some(usual))
    }

    /// The node stopped reporting it while another node goes on hearing it:
    /// quiet for half as long again as the longest of its recent gaps (at
    /// least `QUIET_MIN_SECS`), with a reading from another node since.
    /// Walking out of a node's reach, its last reading can be anywhere
    /// inside it (a phone's distance jumps), so the edge rule alone left
    /// that reading counting for the whole timeout and kept them in the room
    /// they had left. The wait follows the node's own rhythm: one that
    /// reports every 2 s lets go after 6 s, one that alternates 2 s and 4 s
    /// too, and a slow one takes longer.
    pub fn went_quiet(&self, room: &str, now: DateTime<Utc>, t: &Tuning) -> bool {
        let Some(h) = self.heard.get(room) else {
            return false;
        };
        let Some(longest) = self.longest_recent_gap(room) else {
            return false;
        };
        let quiet = (longest * QUIET_NUM / QUIET_DEN)
            .max(Duration::seconds(QUIET_MIN_SECS))
            .min(t.timeout);
        now - h.at > quiet
            && self
                .heard
                .iter()
                .any(|(r, o)| r != room && o.at > h.at && o.counts(now, t, self.edge_for(r, t)))
    }

    /// A lone reading near the node's reach: the node heard it once at its
    /// edge and not again yet. Walking past a room does that, and so does a
    /// phone's signal jumping, so it moves nobody until a second reading
    /// follows. It waits two of the node's usual gaps (at least
    /// `LONE_MIN_SECS`) for one; the edge rule drops it after that anyway.
    pub fn lone_at_edge(&self, room: &str, t: &Tuning) -> bool {
        let Some(h) = self.heard.get(room) else {
            return false;
        };
        if !h.at_edge() {
            return false;
        }
        let wait = self
            .usual_gap(room, 2)
            .map_or(Duration::seconds(LONE_MIN_SECS), |g| {
                (g * 2).max(Duration::seconds(LONE_MIN_SECS))
            })
            .min(t.timeout);
        !self
            .recent
            .get(room)
            .is_some_and(|r| r.iter().any(|(at, _)| *at < h.at && h.at - *at <= wait))
    }

    /// Whether a room's last reading still counts for choosing a room.
    pub fn counts(&self, room: &str, now: DateTime<Utc>, t: &Tuning) -> bool {
        self.heard.get(room).is_some_and(|h| {
            h.counts(now, t, self.edge_for(room, t)) && !self.went_quiet(room, now, t)
        })
    }

    /// The rooms whose node heard it within `timeout` (`edge` for a reading
    /// near the node's reach), nearest first by smoothed distance.
    pub fn fresh(&self, now: DateTime<Utc>, t: &Tuning) -> Vec<(&str, f64)> {
        let mut v: Vec<(&str, f64)> = self
            .heard
            .iter()
            .filter(|(r, _)| self.counts(r, now, t))
            .map(|(r, h)| (r.as_str(), self.smoothed(r, t).unwrap_or(h.distance)))
            .collect();
        v.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(b.0)));
        v
    }

    /// Where it is now. Call after each sighting and every second or so.
    pub fn decide(&mut self, now: DateTime<Utc>, t: &Tuning) -> Option<String> {
        // Sightings older than `away` serve nothing any more.
        self.heard.retain(|_, h| now - h.at <= t.away);
        let heard = &self.heard;
        self.recent.retain(|r, _| heard.contains_key(r));
        let fresh: Vec<(String, f64)> = self
            .fresh(now, t)
            .into_iter()
            .map(|(r, d)| (r.to_string(), d))
            .collect();
        if fresh.is_empty() {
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
        }
        let current = self
            .room
            .as_deref()
            .and_then(|r| fresh.iter().find(|(f, _)| f == r).cloned());
        // A lone reading at a node's edge moves nobody (see `lone_at_edge`).
        let sure: Vec<&(String, f64)> = fresh
            .iter()
            .filter(|(r, _)| !self.lone_at_edge(r, t))
            .collect();
        let Some((cur, cur_d)) = current else {
            // In no room, or its room's node stopped hearing it: the nearest
            // room that is sure of it. With only lone readings at an edge,
            // someone already in a room waits there for a second reading
            // (walking past a room gives one and no more); someone in no
            // room takes the nearest, which beats nowhere.
            self.pending = None;
            if let Some((nearest, _)) = sure.first() {
                self.room = Some(nearest.clone());
            } else if self.room.is_none() {
                self.room = Some(fresh[0].0.clone());
            }
            return self.room.clone();
        };
        let Some((nearest, nearest_d)) = sure.first().map(|(r, d)| (r.clone(), *d)) else {
            self.pending = None;
            return self.room.clone();
        };
        if nearest == cur || nearest_d + t.margin_m > cur_d {
            self.pending = None;
            return self.room.clone();
        }
        if t.hold <= Duration::zero() {
            self.room = Some(nearest);
            self.pending = None;
            return self.room.clone();
        }
        match &self.pending {
            Some((p, since)) if *p == nearest => {
                if now - *since >= t.hold {
                    self.room = Some(nearest);
                    self.pending = None;
                }
            }
            _ => self.pending = Some((nearest, now)),
        }
        self.room.clone()
    }

    /// Distance to the node of the room it is in, smoothed as rooms are
    /// compared.
    pub fn distance(&self, t: &Tuning) -> Option<f64> {
        self.room.as_deref().and_then(|r| self.smoothed(r, t))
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
        assert_eq!(l.distance(&t), Some(2.0));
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

    /// Sitting where two nodes hear them (Erin's seat: 1.7 m from the
    /// living room node, 2 to 3 m from the family room's): one reading a
    /// metre off now and then doesn't move them.
    #[test]
    fn a_one_off_nearer_reading_does_not_move_them() {
        let t = Tuning {
            hold: Duration::seconds(2),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        let family = [2.3, 2.6, 0.9, 2.4, 2.2, 1.0, 2.6, 2.5, 0.8, 2.1];
        let mut room = Vec::new();
        for (i, f) in family.iter().enumerate() {
            let at = s(2 * i as i64);
            l.hear("living_room", 1.7, Some(3.0), at);
            l.hear("family_room", *f, Some(3.0), s(2 * i as i64 + 1));
            room.push(l.decide(s(2 * i as i64 + 1), &t));
            room.push(l.decide(s(2 * i as i64 + 2), &t));
        }
        assert!(
            room.iter().all(|r| r.as_deref() == Some("living_room")),
            "{room:?}"
        );
        // Without smoothing the same readings move them.
        let raw = Tuning {
            smooth: Duration::zero(),
            ..t
        };
        let mut l = Locator::default();
        let mut moved = false;
        for (i, f) in family.iter().enumerate() {
            l.hear("living_room", 1.7, Some(3.0), s(2 * i as i64));
            l.hear("family_room", *f, Some(3.0), s(2 * i as i64 + 1));
            l.decide(s(2 * i as i64 + 1), &raw);
            moved |= l.decide(s(2 * i as i64 + 3), &raw).as_deref() == Some("family_room");
        }
        assert!(moved);
    }

    /// Walking into a room both nodes still hear: the move comes a reading
    /// or two later than it would unsmoothed, not more.
    #[test]
    fn walking_into_a_room_still_moves_them_soon() {
        let t = Tuning {
            hold: Duration::seconds(2),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        l.hear("family_room", 1.0, Some(3.0), s(0));
        l.decide(s(0), &t);
        let walk = [
            (2, 1.4, 2.6),
            (4, 1.9, 1.8),
            (6, 2.3, 1.2),
            (8, 2.6, 0.8),
            (10, 2.8, 0.7),
        ];
        let mut moved_at = None;
        for (sec, fam, liv) in walk {
            l.hear("family_room", fam, Some(3.0), s(sec));
            l.hear("living_room", liv, Some(3.0), s(sec));
            for at in [sec, sec + 1] {
                if moved_at.is_none() && l.decide(s(at), &t).as_deref() == Some("living_room") {
                    moved_at = Some(at);
                }
            }
        }
        let at = moved_at.expect("never moved");
        // Unsmoothed they move at 8 s; smoothed, one reading (2 s) later.
        assert!(at <= 10, "moved at {at} s");
    }

    /// A node reporting every 7 s, someone sitting still near its reach:
    /// the 5 s edge time would drop them between readings and move them
    /// next door; it stretches to twice the node's gap instead (three times
    /// the edge time at most).
    #[test]
    fn a_slow_node_near_its_reach_keeps_them() {
        let t = Tuning {
            hold: Duration::seconds(2),
            stay: Duration::seconds(120),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        let mut rooms = Vec::new();
        for i in 0..10 {
            l.hear("living_room", 2.5, Some(3.0), s(7 * i));
            l.hear("family_room", 3.2, Some(6.0), s(7 * i + 1));
            for at in 7 * i..7 * i + 7 {
                rooms.push(l.decide(s(at), &t));
            }
        }
        assert!(
            rooms[16..]
                .iter()
                .all(|r| r.as_deref() == Some("living_room")),
            "{rooms:?}"
        );
        assert_eq!(l.edge_for("living_room", &t), Duration::seconds(14));
    }

    /// John's walk from the bathroom (1 m reach) to the office: the
    /// bathroom node's last reading was 0.4 m, nowhere near its reach, then
    /// nothing; the office node goes on hearing him at about 2 m. He was
    /// kept in the bathroom for the whole 30 s timeout; now he moves once
    /// the bathroom node has been quiet for 4 of its usual 2 s gaps.
    #[test]
    fn a_node_gone_quiet_while_another_hears_them_lets_go() {
        let t = Tuning {
            hold: Duration::seconds(2),
            stay: Duration::seconds(120),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        // Sitting in the bathroom for 20 s, both nodes reporting every 2 s.
        for i in 0..10 {
            l.hear("bathroom", 0.4, Some(1.0), s(2 * i));
            l.hear("office", 2.6, Some(3.0), s(2 * i + 1));
            l.decide(s(2 * i + 1), &t);
        }
        assert_eq!(l.room.as_deref(), Some("bathroom"));
        // Walks out at 20 s: the bathroom node goes quiet.
        let mut moved = None;
        for at in 20..60 {
            if at % 2 == 1 {
                l.hear("office", 2.2, Some(3.0), s(at));
            }
            if moved.is_none() && l.decide(s(at), &t).as_deref() == Some("office") {
                moved = Some(at);
            }
        }
        let at = moved.expect("never moved");
        assert!(at <= 28, "moved at {at} s");
    }

    /// Sitting still in a room whose node hears them every 2 s, with one
    /// reading missed: they stay.
    #[test]
    fn one_missed_reading_keeps_them() {
        let t = Tuning::default();
        let mut l = Locator::default();
        for i in 0..10 {
            if i != 6 {
                l.hear("office", 1.0, Some(3.0), s(2 * i));
            }
            l.hear("bedroom", 2.6, Some(3.0), s(2 * i + 1));
            assert_eq!(l.decide(s(2 * i + 1), &t).as_deref(), Some("office"));
        }
    }

    #[test]
    fn last_seen_outlasts_away() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 1.0, None, s(0));
        l.decide(s(0), &t);
        l.decide(s(400), &t);
        assert!(!l.home(s(400), &t));
        assert_eq!(l.last_seen(), Some(s(0)));
    }

    #[test]
    fn a_zero_hold_moves_at_once() {
        let t = Tuning {
            hold: Duration::zero(),
            smooth: Duration::zero(),
            ..Tuning::default()
        };
        let mut l = Locator::default();
        l.hear("office", 2.0, None, s(0));
        l.decide(s(0), &t);
        l.hear("bedroom", 0.5, None, s(1));
        assert_eq!(l.decide(s(1), &t).as_deref(), Some("bedroom"));
    }

    #[test]
    fn the_median_of_the_window() {
        let t = Tuning::default();
        let mut l = Locator::default();
        l.hear("office", 9.0, None, s(0));
        l.hear("office", 1.0, None, s(10));
        l.hear("office", 3.0, None, s(12));
        l.hear("office", 2.0, None, s(14));
        // 9.0 is older than the window; median of 1, 2, 3.
        assert_eq!(l.smoothed("office", &t), Some(2.0));
        l.hear("office", 4.0, None, s(15));
        assert_eq!(l.smoothed("office", &t), Some(2.5));
        let off = Tuning {
            smooth: Duration::zero(),
            ..t
        };
        assert_eq!(l.smoothed("office", &off), Some(4.0));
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
    /// The house's settings on 2026-12-29.
    fn house() -> Tuning {
        Tuning {
            timeout: Duration::seconds(30),
            stay: Duration::seconds(120),
            away: Duration::seconds(300),
            margin_m: 0.5,
            hold: Duration::seconds(2),
            edge: Duration::seconds(5),
            smooth: Duration::seconds(6),
        }
    }

    /// Plays readings `(second, room, distance, reach)` and decides every
    /// second up to `until`; the room at each second.
    fn play(
        l: &mut Locator,
        t: &Tuning,
        readings: &[(i64, &str, f64, f64)],
        from: i64,
        until: i64,
    ) -> Vec<(i64, Option<String>)> {
        let mut out = Vec::new();
        for sec in from..=until {
            for (at, room, d, reach) in readings.iter().filter(|r| r.0 == sec) {
                l.hear(room, *d, Some(*reach), s(*at));
            }
            out.push((sec, l.decide(s(sec), t)));
        }
        out
    }

    fn room_at(rooms: &[(i64, Option<String>)], sec: i64) -> Option<&str> {
        rooms
            .iter()
            .find(|(at, _)| *at == sec)
            .and_then(|(_, r)| r.as_deref())
    }

    /// The walk from the family room back to the office on 2026-12-29: the
    /// bathroom and the master bedroom each heard the phone once at their
    /// edge on the way past, and each took it for several seconds.
    #[test]
    fn walking_past_a_room_does_not_put_them_in_it() {
        let t = house();
        let mut l = Locator::default();
        let mut r: Vec<(i64, &str, f64, f64)> = Vec::new();
        for at in (0..=12).step_by(2) {
            r.push((at, "family_room", 1.8, 2.0));
        }
        r.extend([
            (14, "living_room", 2.9, 3.0),
            (16, "living_room", 2.7, 3.0),
            (19, "bathroom", 2.1, 2.5),
            (20, "office", 2.5, 3.0),
            (24, "office", 2.4, 3.0),
            (26, "office", 2.0, 3.0),
            (28, "master_bedroom", 1.8, 2.0),
            (30, "office", 1.7, 3.0),
            (32, "office", 1.7, 3.0),
            (36, "office", 2.0, 3.0),
            (38, "office", 2.0, 3.0),
        ]);
        let rooms = play(&mut l, &t, &r, 0, 40);
        for (at, room) in &rooms {
            assert_ne!(room.as_deref(), Some("bathroom"), "at {at}");
            assert_ne!(room.as_deref(), Some("master_bedroom"), "at {at}");
        }
        // The office's second reading (24) makes it sure; it was 17 s after
        // its first reading before.
        assert_eq!(room_at(&rooms, 25), Some("office"));
        assert_eq!(room_at(&rooms, 40), Some("office"));
    }

    /// Leaving the bathroom for the master bedroom on 2026-12-29: the plug
    /// reported about every 4 s, and held them 19 s after its last reading
    /// (four of its gaps).
    #[test]
    fn a_slower_node_lets_go_after_one_and_a_half_gaps() {
        let t = house();
        let mut l = Locator::default();
        let mut r: Vec<(i64, &str, f64, f64)> = (0..=24)
            .step_by(4)
            .map(|at| (at, "bathroom", 0.9, 2.5))
            .collect();
        r.extend([
            (26, "master_bedroom", 1.7, 2.0),
            (30, "master_bedroom", 1.8, 2.0),
            (32, "master_bedroom", 1.0, 2.0),
            (34, "master_bedroom", 1.0, 2.0),
            (36, "master_bedroom", 1.0, 2.0),
        ]);
        let rooms = play(&mut l, &t, &r, 0, 38);
        // Quiet past 6 s (24 + 6), with the bedroom sure of them since 30.
        assert_eq!(room_at(&rooms, 29), Some("bathroom"));
        assert_eq!(room_at(&rooms, 32), Some("master_bedroom"));
    }

    #[test]
    fn a_missed_reading_in_an_uneven_rhythm_keeps_them() {
        let t = house();
        let mut l = Locator::default();
        let mut r: Vec<(i64, &str, f64, f64)> = [0, 4, 6, 10, 12, 16, 18, 22, 24]
            .iter()
            .map(|at| (*at, "bathroom", 0.9, 2.5))
            .collect();
        // The 28 reading is missed; the bedroom hears them faintly meanwhile.
        r.extend([
            (26, "master_bedroom", 1.2, 2.0),
            (28, "master_bedroom", 1.2, 2.0),
            (30, "bathroom", 0.9, 2.5),
            (30, "master_bedroom", 1.2, 2.0),
        ]);
        let rooms = play(&mut l, &t, &r, 0, 32);
        for (at, room) in &rooms {
            assert_eq!(room.as_deref(), Some("bathroom"), "at {at}");
        }
    }

    /// Back in a room after a minute away, the minute is not the node's
    /// rhythm: leaving again is as quick as ever.
    #[test]
    fn an_absence_is_not_a_gap_between_readings() {
        let t = house();
        let mut l = Locator::default();
        let mut r: Vec<(i64, &str, f64, f64)> = Vec::new();
        for at in (0..=10).step_by(2) {
            r.push((at, "bathroom", 0.9, 2.5));
        }
        for at in (12..=68).step_by(2) {
            r.push((at, "office", 1.2, 3.0));
        }
        for at in (70..=80).step_by(2) {
            r.push((at, "bathroom", 0.9, 2.5));
        }
        for at in (82..=96).step_by(2) {
            r.push((at, "office", 1.2, 3.0));
        }
        let rooms = play(&mut l, &t, &r, 0, 96);
        assert_eq!(room_at(&rooms, 80), Some("bathroom"));
        assert_eq!(room_at(&rooms, 88), Some("office"));
    }

    #[test]
    fn a_lone_reading_at_the_edge_places_someone_who_is_nowhere() {
        let t = house();
        let mut l = Locator::default();
        l.hear("office", 2.8, Some(3.0), s(0));
        assert_eq!(l.decide(s(0), &t).as_deref(), Some("office"));
    }

    /// Walking in, a node's first reading may be at its edge: the second one
    /// moves them, not the first.
    #[test]
    fn a_second_reading_at_the_edge_moves_them() {
        let t = house();
        let mut l = Locator::default();
        let mut r: Vec<(i64, &str, f64, f64)> = Vec::new();
        for at in (0..=10).step_by(2) {
            r.push((at, "office", 1.2, 3.0));
        }
        r.extend([(13, "bathroom", 2.3, 2.5), (15, "bathroom", 2.2, 2.5)]);
        for at in (17..=30).step_by(2) {
            r.push((at, "bathroom", 0.8, 2.5));
        }
        let rooms = play(&mut l, &t, &r, 0, 30);
        assert_eq!(room_at(&rooms, 14), Some("office"));
        assert_eq!(room_at(&rooms, 20), Some("bathroom"));
    }
}
