//! What homeCore did by itself about a plugin's health, and whether it
//! worked: shown in health as `remediation`.
//!
//! The one thing it does today is restart a plugin core runs that keeps
//! being knocked off the broker (at most once an hour, see
//! `homecore/src/plugin_health_watch.rs`). The restart helps when the other
//! connection was the plugin's own; when it is somewhere else, the
//! knock-offs carry on, and `result` says so.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::plugin_health::Knocked;

/// How long a restart is shown for.
pub const SHOWN_FOR: Duration = Duration::hours(24);
/// Knock-offs this soon after a restart are the old process going.
pub const SETTLE: Duration = Duration::seconds(30);
/// How long without knock-offs, after a restart, before they count as stopped.
pub const CHECK_FOR: Duration = Duration::minutes(2);

/// A restart homeCore made.
#[derive(Debug, Clone, PartialEq)]
pub struct Restart {
    pub at: DateTime<Utc>,
    pub reason: String,
    /// Whether the restart was handed to the plugin's supervisor.
    pub sent: bool,
}

/// `remediation` in a plugin's health.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Remediation {
    pub last_restart_at: DateTime<Utc>,
    /// Why, in plain words.
    pub reason: String,
    /// `restart_failed` (it could not be handed over), `checking` (too soon
    /// to say), `knock_offs_stopped`, or `knock_offs_continued` (the other
    /// connection is not the plugin's own: find it).
    pub result: String,
}

pub const KNOCKED_OFF_REASON: &str =
    "kept being knocked off the broker by another connection under its id";

impl Restart {
    pub fn remediation(
        &self,
        knocked: Option<&Knocked>,
        now: DateTime<Utc>,
    ) -> Option<Remediation> {
        if now - self.at > SHOWN_FOR {
            return None;
        }
        let result = if !self.sent {
            "restart_failed"
        } else if knocked.is_some_and(|k| k.last > self.at + SETTLE) {
            "knock_offs_continued"
        } else if now - self.at < CHECK_FOR {
            "checking"
        } else {
            "knock_offs_stopped"
        };
        Some(Remediation {
            last_restart_at: self.at,
            reason: self.reason.clone(),
            result: result.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restart(ago: Duration, now: DateTime<Utc>) -> Restart {
        Restart {
            at: now - ago,
            reason: KNOCKED_OFF_REASON.into(),
            sent: true,
        }
    }

    fn knocked_at(last: DateTime<Utc>) -> Knocked {
        Knocked {
            count: 10,
            first: last - Duration::minutes(1),
            last,
        }
    }

    #[test]
    fn a_restart_says_whether_the_knock_offs_stopped() {
        let now = Utc::now();
        let r = restart(Duration::seconds(40), now);
        assert_eq!(r.remediation(None, now).unwrap().result, "checking");
        // The old process going doesn't count.
        let k = knocked_at(r.at + Duration::seconds(5));
        assert_eq!(r.remediation(Some(&k), now).unwrap().result, "checking");

        let r = restart(Duration::minutes(5), now);
        assert_eq!(
            r.remediation(None, now).unwrap().result,
            "knock_offs_stopped"
        );
        let k = knocked_at(now - Duration::seconds(10));
        assert_eq!(
            r.remediation(Some(&k), now).unwrap().result,
            "knock_offs_continued"
        );
    }

    #[test]
    fn a_restart_not_handed_over_or_long_ago() {
        let now = Utc::now();
        let mut r = restart(Duration::minutes(5), now);
        r.sent = false;
        assert_eq!(r.remediation(None, now).unwrap().result, "restart_failed");
        assert!(restart(Duration::hours(25), now)
            .remediation(None, now)
            .is_none());
    }
}
