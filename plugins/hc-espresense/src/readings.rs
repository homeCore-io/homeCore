//! Recent signals, room changes and unconfirmed settings: what tuning needs
//! beyond the latest reading.
//!
//! - [`Samples`]: each node's recent signals for one person, so a calibration
//!   or a comparison between nodes uses an average over half a minute rather
//!   than one reading, which swings by a few dBm.
//! - [`Moves`]: when someone's room changed, so a person who flips between
//!   two rooms shows as such.
//! - [`Pending`]: a live setting sent to a node and not yet echoed back by
//!   it. A node that has hung still looks online for a while, and ignores
//!   what it is sent; this is how that shows.

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use std::collections::VecDeque;

/// How far back signals are kept.
pub const KEEP_SECS: i64 = 300;
/// The most signals kept per person and node.
pub const KEEP_MAX: usize = 200;
/// The window `readings` averages over unless asked otherwise, and its bounds.
pub const WINDOW_SECS: i64 = 30;
pub const WINDOW_MIN: i64 = 5;
pub const WINDOW_MAX: i64 = KEEP_SECS;
/// A setting not echoed back after this long is unconfirmed.
pub const CONFIRM_SECS: i64 = 20;
/// An unconfirmed setting is given up on after this long.
pub const PENDING_KEEP_SECS: i64 = 3600;

/// One node's recent signals for one person.
#[derive(Default, Debug, Clone)]
pub struct Samples(VecDeque<(DateTime<Utc>, f64)>);

/// A node's signals over a window.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub avg: f64,
    pub min: f64,
    pub max: f64,
    pub count: usize,
}

impl Samples {
    pub fn push(&mut self, at: DateTime<Utc>, rssi: f64) {
        self.0.push_back((at, rssi));
        while self.0.len() > KEEP_MAX {
            self.0.pop_front();
        }
        self.trim(at);
    }

    fn trim(&mut self, now: DateTime<Utc>) {
        let keep = Duration::seconds(KEEP_SECS);
        while self.0.front().is_some_and(|(at, _)| now - *at > keep) {
            self.0.pop_front();
        }
    }

    /// The signals of the last `window_secs`, or `None` when there were none.
    pub fn summary(&self, now: DateTime<Utc>, window_secs: i64) -> Option<Summary> {
        let window = Duration::seconds(window_secs);
        let recent: Vec<f64> = self
            .0
            .iter()
            .filter(|(at, _)| now - *at <= window)
            .map(|(_, r)| *r)
            .collect();
        if recent.is_empty() {
            return None;
        }
        let sum: f64 = recent.iter().sum();
        Some(Summary {
            avg: sum / recent.len() as f64,
            min: recent.iter().copied().fold(f64::INFINITY, f64::min),
            max: recent.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            count: recent.len(),
        })
    }
}

/// When someone's room changed, for the last hour.
#[derive(Default, Debug, Clone)]
pub struct Moves(VecDeque<DateTime<Utc>>);

impl Moves {
    pub fn push(&mut self, at: DateTime<Utc>) {
        self.0.push_back(at);
        let hour = Duration::hours(1);
        while self.0.front().is_some_and(|t| at - *t > hour) {
            self.0.pop_front();
        }
    }

    /// Room changes in the hour before `now`.
    pub fn last_hour(&self, now: DateTime<Utc>) -> usize {
        let hour = Duration::hours(1);
        self.0.iter().filter(|t| now - **t <= hour).count()
    }
}

/// A live setting sent to a node and not yet echoed back.
#[derive(Debug, Clone)]
pub struct Pending {
    pub sent: Value,
    pub at: DateTime<Utc>,
    /// Whether the warning that it went unconfirmed was logged.
    pub warned: bool,
}

impl Pending {
    pub fn new(sent: Value, at: DateTime<Utc>) -> Self {
        Pending {
            sent,
            at,
            warned: false,
        }
    }

    /// Past the time a node takes to echo a setting back.
    pub fn overdue(&self, now: DateTime<Utc>) -> bool {
        now - self.at > Duration::seconds(CONFIRM_SECS)
    }

    /// Kept no longer: a node that never answers isn't reported forever.
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        now - self.at > Duration::seconds(PENDING_KEEP_SECS)
    }

    /// As `readings` and `status` show it, by its attribute.
    pub fn view(&self, key: &str, now: DateTime<Utc>) -> Value {
        json!({ "key": key, "sent": self.sent, "secs_ago": (now - self.at).num_seconds() })
    }
}

/// The window asked for, in seconds: the default when not given, kept
/// within bounds.
pub fn window(asked: Option<&Value>) -> i64 {
    asked
        .and_then(Value::as_f64)
        .map(|w| (w.round() as i64).clamp(WINDOW_MIN, WINDOW_MAX))
        .unwrap_or(WINDOW_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + s, 0).unwrap()
    }

    #[test]
    fn the_average_is_over_the_window_only() {
        let mut s = Samples::default();
        s.push(t(0), -80.0);
        s.push(t(40), -60.0);
        s.push(t(50), -62.0);
        s.push(t(60), -64.0);
        let w = s.summary(t(60), 30).unwrap();
        assert_eq!(w.count, 3);
        assert!((w.avg - -62.0).abs() < 1e-9);
        assert_eq!((w.min, w.max), (-64.0, -60.0));
        assert_eq!(s.summary(t(60), 120).unwrap().count, 4);
        assert_eq!(s.summary(t(200), 30), None);
    }

    #[test]
    fn signals_are_kept_five_minutes_and_two_hundred_at_most() {
        let mut s = Samples::default();
        s.push(t(0), -70.0);
        s.push(t(KEEP_SECS + 1), -60.0);
        assert_eq!(s.summary(t(KEEP_SECS + 1), WINDOW_MAX).unwrap().count, 1);
        let mut s = Samples::default();
        for i in 0..250 {
            s.push(t(i / 10), -70.0);
        }
        assert_eq!(s.0.len(), KEEP_MAX);
    }

    #[test]
    fn moves_count_the_last_hour() {
        let mut m = Moves::default();
        m.push(t(0));
        m.push(t(1800));
        m.push(t(3000));
        assert_eq!(m.last_hour(t(3000)), 3);
        assert_eq!(m.last_hour(t(3700)), 2);
        m.push(t(7000));
        assert_eq!(m.last_hour(t(7000)), 1);
        assert_eq!(m.0.len(), 1);
    }

    #[test]
    fn a_pending_setting_is_overdue_after_twenty_seconds_and_dropped_after_an_hour() {
        let p = Pending::new(json!(3.0), t(0));
        assert!(!p.overdue(t(CONFIRM_SECS)));
        assert!(p.overdue(t(CONFIRM_SECS + 1)));
        assert!(!p.expired(t(PENDING_KEEP_SECS)));
        assert!(p.expired(t(PENDING_KEEP_SECS + 1)));
        assert_eq!(
            p.view("max_distance_m", t(25)),
            json!({ "key": "max_distance_m", "sent": 3.0, "secs_ago": 25 })
        );
    }

    #[test]
    fn the_window_defaults_and_is_bounded() {
        assert_eq!(window(None), WINDOW_SECS);
        assert_eq!(window(Some(&json!(1))), WINDOW_MIN);
        assert_eq!(window(Some(&json!(10_000))), WINDOW_MAX);
        assert_eq!(window(Some(&json!(60))), 60);
        assert_eq!(window(Some(&json!("x"))), WINDOW_SECS);
    }
}
