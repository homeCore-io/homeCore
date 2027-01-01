//! Which running copies of a plugin core hears from, by the `instance_id`
//! in their heartbeats (core 0.1.133, see `hc_types::plugin_instance`).
//!
//! **duplicate_instance** (failing): two different instance ids for one
//! plugin, each heard from within the last two heartbeat intervals, whose
//! heartbeats overlap — each was heard again after the other first was.
//! A restart does not count: the old copy's last beat comes before the new
//! copy's first. The interval is the longest gap between one copy's beats,
//! early beats under 5 s left out (30 s when not yet known).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use hc_types::plugin_instance::PluginInstance;
use serde::Serialize;

use crate::plugin_health::{HealthProblem, HealthState};

pub const DUPLICATE_INSTANCE: &str = "duplicate_instance";
/// The heartbeat interval assumed until one is seen, and the shortest one
/// taken from what is seen. A plugin sends beats between its regular ones
/// (a second after a notice changes, 2 to 5 s after its devices change, at
/// any moment of its interval), so a short gap says nothing about the
/// interval: a plugin's first two beats are often its first regular one and
/// the one after it registered its devices. Taken as the interval, that gap
/// would let a duplicate clear mid-fight, or not show, until a whole
/// interval had passed.
pub const DEFAULT_INTERVAL: Duration = Duration::seconds(30);
/// How long a copy not heard from is remembered.
pub const KEPT_FOR: Duration = Duration::minutes(10);

/// One running copy, by its instance id.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Seen {
    pub instance_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// The longest gap seen between two of its heartbeats.
    #[serde(skip)]
    pub gap: Option<Duration>,
}

/// What one plugin's heartbeats said about who sent them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Instances {
    /// The fields of the latest heartbeat.
    pub latest: PluginInstance,
    pub last_heartbeat: Option<DateTime<Utc>>,
    /// Copies heard from in the last [`KEPT_FOR`], by instance id.
    pub seen: BTreeMap<String, Seen>,
}

impl Instances {
    /// A heartbeat arrived. Whether a copy not heard from before appeared,
    /// which can change health.
    pub fn beat(&mut self, inst: &PluginInstance, at: DateTime<Utc>) -> bool {
        self.latest = inst.clone();
        self.last_heartbeat = Some(at);
        self.seen.retain(|_, s| at - s.last_seen <= KEPT_FOR);
        let Some(id) = inst.instance_id.clone() else {
            return false;
        };
        match self.seen.get_mut(&id) {
            Some(s) => {
                let gap = at - s.last_seen;
                s.gap = Some(s.gap.map_or(gap, |g| g.max(gap)));
                s.last_seen = at;
                s.pid = inst.pid.or(s.pid);
                false
            }
            None => {
                self.seen.insert(
                    id.clone(),
                    Seen {
                        instance_id: id,
                        pid: inst.pid,
                        first_seen: at,
                        last_seen: at,
                        gap: None,
                    },
                );
                true
            }
        }
    }

    /// A copy said it is stopping (its last heartbeat, before its `offline`):
    /// it is forgotten at once, not after it has missed two intervals, so a
    /// duplicate ends the moment one of the two leaves. Whether it was
    /// known. A copy never heard from, or a beat without an instance id,
    /// changes nothing.
    pub fn leave(&mut self, inst: &PluginInstance) -> bool {
        inst.instance_id
            .as_ref()
            .is_some_and(|id| self.seen.remove(id).is_some())
    }

    /// Whether a copy was heard from within the window a running copy is
    /// heard in (two intervals).
    pub fn any_running(&self, now: DateTime<Utc>) -> bool {
        let window = self.interval() * 2;
        self.seen.values().any(|s| now - s.last_seen <= window)
    }

    /// The heartbeat interval: the longest gap seen between one copy's
    /// beats, and never less than [`DEFAULT_INTERVAL`], since the beats in
    /// between make short gaps (see there).
    pub fn interval(&self) -> Duration {
        self.seen
            .values()
            .filter_map(|s| s.gap)
            .max()
            .unwrap_or(DEFAULT_INTERVAL)
            .clamp(DEFAULT_INTERVAL, Duration::minutes(5))
    }

    /// The copies running at once, oldest first: empty unless there are two
    /// or more (see the module docs).
    pub fn running_together(&self, now: DateTime<Utc>) -> Vec<&Seen> {
        let window = self.interval() * 2;
        let recent: Vec<&Seen> = self
            .seen
            .values()
            .filter(|s| now - s.last_seen <= window)
            .collect();
        let overlaps =
            |a: &Seen, b: &Seen| a.first_seen < b.last_seen && b.first_seen < a.last_seen;
        let mut together: Vec<&Seen> = recent
            .iter()
            .filter(|a| {
                recent
                    .iter()
                    .any(|b| a.instance_id != b.instance_id && overlaps(a, b))
            })
            .copied()
            .collect();
        together.sort_by_key(|s| s.first_seen);
        together
    }

    pub fn duplicate(&self, now: DateTime<Utc>) -> Option<HealthProblem> {
        let together = self.running_together(now);
        if together.len() < 2 {
            return None;
        }
        let which: Vec<String> = together
            .iter()
            .map(|s| match s.pid {
                Some(pid) => format!("{} (pid {pid})", s.instance_id),
                None => s.instance_id.clone(),
            })
            .collect();
        Some(HealthProblem {
            code: DUPLICATE_INSTANCE.into(),
            state: HealthState::Failing,
            message: format!(
                "{} copies of this plugin are running at once: {}. They push each other off \
                 homeCore, and commands to its devices get lost.",
                together.len(),
                which.join(" and ")
            ),
            remedy: Some(
                "Stop every copy but one. A copy homeCore doesn't run may be on another machine \
                 or in a container; the process ids say which processes to look for. Restarting \
                 the plugin from its page ends a copy homeCore left behind."
                    .into(),
            ),
            source: "homecore".into(),
            count: Some(together.len()),
            since: together.iter().map(|s| s.first_seen).max(),
        })
    }
}

/// The copies of one plugin heard from, and whether one has just said it is
/// stopping: what tells one of two copies leaving from the plugin stopping.
/// Kept by whoever has to tell (the plugin registry for the plugin's own
/// `offline`, the state bridge for its devices'), each from the messages in
/// the order it reads them.
#[derive(Debug, Clone, Default)]
pub struct Copies {
    instances: Instances,
    /// When a copy's stopping heartbeat came; its goodbyes follow at once.
    left: Option<DateTime<Utc>>,
}

/// How long after a stopping heartbeat a plugin's `offline`, and its devices'
/// before it, are taken to be that copy's goodbye. The heartbeat is sent
/// first and a stop takes 2 s at most.
pub const GOODBYE_FOLLOWS_WITHIN: Duration = Duration::seconds(10);

impl Copies {
    /// A heartbeat. One that says its copy is stopping is no sign of life:
    /// the copy is forgotten, and its goodbyes are expected.
    pub fn beat(&mut self, instance: &PluginInstance, at: DateTime<Utc>, stopping: bool) {
        if stopping {
            self.instances.leave(instance);
            self.left = Some(at);
        } else {
            self.instances.beat(instance, at);
        }
    }

    /// Whether, at `now`, a copy has just said it is stopping while another
    /// copy still beats: what is said offline now is the leaving copy's
    /// word, not the plugin's. Never so without a stopping heartbeat (an
    /// older SDK, a Last Will) or for a plugin's only copy.
    pub fn a_copy_is_leaving(&self, now: DateTime<Utc>) -> bool {
        self.left
            .is_some_and(|at| now - at <= GOODBYE_FOLLOWS_WITHIN)
            && self.instances.any_running(now)
    }

    /// The plugin's `offline` arrived at `now`, which ends a copy's
    /// goodbyes. Whether it was a leaving copy's while another runs on
    /// ([`a_copy_is_leaving`](Self::a_copy_is_leaving)), so the plugin
    /// itself stays.
    pub fn goodbye(&mut self, now: DateTime<Utc>) -> bool {
        let leaving = self.a_copy_is_leaving(now);
        self.left = None;
        leaving
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hb(id: &str, pid: u32) -> PluginInstance {
        PluginInstance {
            instance_id: Some(id.into()),
            pid: Some(pid),
            ..Default::default()
        }
    }

    #[test]
    fn two_copies_beating_at_once_are_a_duplicate() {
        let t0 = Utc::now() - Duration::minutes(3);
        let mut i = Instances::default();
        for n in 0..6 {
            let at = t0 + Duration::seconds(30 * n);
            i.beat(&hb("aaaa", 10), at);
            i.beat(&hb("bbbb", 20), at + Duration::seconds(7));
        }
        let now = t0 + Duration::seconds(160);
        let p = i.duplicate(now).expect("a duplicate");
        assert_eq!(p.code, DUPLICATE_INSTANCE);
        assert_eq!(p.state, HealthState::Failing);
        assert_eq!(p.count, Some(2));
        assert!(
            p.message.contains("aaaa (pid 10) and bbbb (pid 20)"),
            "{}",
            p.message
        );
    }

    /// An early heartbeat (the SDK sends one a second after a notice
    /// changes, as being knocked off does) mustn't shrink the interval and
    /// clear the duplicate mid-fight.
    #[test]
    fn an_early_heartbeat_does_not_clear_a_duplicate() {
        let t0 = Utc::now() - Duration::minutes(3);
        let s = Duration::seconds;
        let mut i = Instances::default();
        let mut beats: Vec<(i64, &str)> = [0, 30, 60, 61]
            .into_iter()
            .map(|t| (t, "aaaa"))
            .chain([7, 37, 67, 68].into_iter().map(|t| (t, "bbbb")))
            .collect();
        beats.sort();
        for (t, id) in beats {
            i.beat(&hb(id, if id == "aaaa" { 10 } else { 20 }), t0 + s(t));
        }
        assert_eq!(i.interval(), s(30));
        for now in 69..=120 {
            assert!(
                i.duplicate(t0 + s(now)).is_some(),
                "duplicate cleared at t={now}"
            );
        }
    }

    /// A plugin's first minute: its first regular beat, then the one the
    /// SDK sends a few seconds after its devices are registered (2 to 5 s
    /// after the change, whenever that is). Those gaps are not its interval.
    #[test]
    fn the_beat_after_a_device_change_is_not_taken_as_the_interval() {
        let t0 = Utc::now() - Duration::minutes(3);
        let s = Duration::seconds;
        for extra in [2, 5, 6, 8, 12, 25] {
            let mut i = Instances::default();
            i.beat(&hb("aaaa", 10), t0);
            i.beat(&hb("aaaa", 10), t0 + s(extra));
            assert_eq!(i.interval(), DEFAULT_INTERVAL, "extra beat at {extra} s");
            // The regular beat a minute after the first: gaps of 60 - extra
            // and, a minute on with no extra beat, 60.
            i.beat(&hb("aaaa", 10), t0 + s(60));
            assert_eq!(i.interval(), s(60 - extra).max(DEFAULT_INTERVAL));
            i.beat(&hb("aaaa", 10), t0 + s(120));
            assert_eq!(i.interval(), s(60));
        }
    }

    /// Two copies in their first minute, each with its early beat: the
    /// duplicate shows and stays, though no regular gap has been seen yet.
    #[test]
    fn a_duplicate_shows_in_the_first_minute_despite_early_beats() {
        let t0 = Utc::now() - Duration::minutes(3);
        let s = Duration::seconds;
        let mut i = Instances::default();
        i.beat(&hb("aaaa", 10), t0);
        i.beat(&hb("bbbb", 20), t0 + s(3));
        i.beat(&hb("aaaa", 10), t0 + s(8));
        i.beat(&hb("bbbb", 20), t0 + s(9));
        for now in 9..=59 {
            assert!(
                i.duplicate(t0 + s(now)).is_some(),
                "duplicate not shown at t={now}"
            );
        }
    }

    /// One of two copies says it is stopping: the duplicate ends at once,
    /// and the other still counts as running.
    #[test]
    fn a_copy_that_says_it_is_stopping_ends_the_duplicate_at_once() {
        let t0 = Utc::now() - Duration::minutes(3);
        let mut i = Instances::default();
        for n in 0..3 {
            let at = t0 + Duration::seconds(60 * n);
            i.beat(&hb("aaaa", 10), at);
            i.beat(&hb("bbbb", 20), at + Duration::seconds(7));
        }
        let now = t0 + Duration::seconds(130);
        assert!(i.duplicate(now).is_some());
        assert!(i.leave(&hb("aaaa", 10)));
        assert!(i.duplicate(now).is_none());
        assert!(i.any_running(now), "bbbb still runs");
        // Said twice, by a copy never heard from, or with no id: harmless.
        assert!(!i.leave(&hb("aaaa", 10)));
        assert!(!i.leave(&hb("cccc", 30)));
        assert!(!i.leave(&PluginInstance::default()));
        assert!(i.any_running(now));
        // The last copy leaves too.
        assert!(i.leave(&hb("bbbb", 20)));
        assert!(!i.any_running(now));
    }

    #[test]
    fn a_restart_is_not_a_duplicate() {
        let t0 = Utc::now() - Duration::minutes(3);
        let mut i = Instances::default();
        for n in 0..3 {
            i.beat(&hb("old", 10), t0 + Duration::seconds(30 * n));
        }
        // The new copy starts a few seconds after the old one's last beat.
        for n in 0..3 {
            i.beat(&hb("new", 11), t0 + Duration::seconds(65 + 30 * n));
        }
        assert!(i.duplicate(t0 + Duration::seconds(130)).is_none());
    }

    #[test]
    fn a_copy_that_stopped_beating_ends_it() {
        let t0 = Utc::now() - Duration::minutes(10);
        let mut i = Instances::default();
        for n in 0..4 {
            let at = t0 + Duration::seconds(30 * n);
            i.beat(&hb("aaaa", 10), at);
            i.beat(&hb("bbbb", 20), at + Duration::seconds(5));
        }
        // Then only bbbb, for a few minutes.
        for n in 4..12 {
            i.beat(&hb("bbbb", 20), t0 + Duration::seconds(30 * n + 5));
        }
        assert!(i.duplicate(t0 + Duration::seconds(30 * 11 + 6)).is_none());
    }

    #[test]
    fn heartbeats_without_an_instance_id_say_nothing() {
        let mut i = Instances::default();
        let now = Utc::now();
        assert!(!i.beat(&PluginInstance::default(), now));
        assert!(i.duplicate(now).is_none());
        assert_eq!(i.last_heartbeat, Some(now));
    }
}

/// Through `PluginAlerts`, as health and the alerts engine see it.
#[cfg(test)]
mod health_tests {
    use super::*;
    use crate::alerts::PluginAlerts;
    use crate::plugin_health::{alerts, health, Knocked};
    use crate::plugin_remediation::{Restart, KNOCKED_OFF_REASON};
    use crate::plugin_silence::{judge, SILENT_AFTER};
    use hc_types::event::Event;

    fn heartbeat(id: &str, at: DateTime<Utc>) -> Event {
        Event::PluginHeartbeat {
            timestamp: at,
            plugin_id: "plugin.hue".into(),
            version: None,
            sdk_version: None,
            uptime_secs: None,
            device_count: None,
            notices: vec![],
            instance: PluginInstance {
                instance_id: Some(id.into()),
                pid: Some(1),
                ..Default::default()
            },
            stopping: false,
        }
    }

    /// Uninstalled and installed again, a plugin is a new program: nothing
    /// of the old one's process is shown for it.
    #[test]
    fn a_forgotten_plugin_shows_nothing_of_its_old_process() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.absorb(&heartbeat("aaaa", now));
        assert_eq!(p.instances["plugin.hue"].latest.pid, Some(1));
        assert!(p.forget("plugin.hue"));
        assert!(!p.instances.contains_key("plugin.hue"));
        assert!(!p.forget("plugin.hue"), "nothing left to forget");
    }

    #[test]
    fn two_copies_make_the_plugin_failing_and_raise_an_alert() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        assert!(p.absorb(&heartbeat("aaaa", now - Duration::seconds(40))));
        assert!(p.absorb(&heartbeat("bbbb", now - Duration::seconds(35))));
        assert!(!p.absorb(&heartbeat("aaaa", now - Duration::seconds(10))));
        p.absorb(&heartbeat("bbbb", now - Duration::seconds(5)));
        let h = health("plugin.hue", &p, now);
        assert_eq!(h.state, HealthState::Failing);
        assert_eq!(h.problems[0].code, DUPLICATE_INSTANCE);
        assert!(
            alerts(&p, &BTreeMap::new(), now).contains_key("plugin_health:plugin.hue:connection")
        );
    }

    /// One of the two says it is stopping: the plugin is well again at
    /// once, and the alert goes.
    #[test]
    fn a_copy_saying_it_is_stopping_ends_the_failing_at_once() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.absorb(&heartbeat("aaaa", now - Duration::seconds(40)));
        p.absorb(&heartbeat("bbbb", now - Duration::seconds(35)));
        p.absorb(&heartbeat("aaaa", now - Duration::seconds(10)));
        p.absorb(&heartbeat("bbbb", now - Duration::seconds(5)));
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Failing);
        let Event::PluginHeartbeat {
            timestamp,
            plugin_id,
            instance,
            ..
        } = heartbeat("aaaa", now)
        else {
            unreachable!()
        };
        let leaving = Event::PluginHeartbeat {
            timestamp,
            plugin_id,
            version: None,
            sdk_version: None,
            uptime_secs: None,
            device_count: None,
            notices: vec![],
            instance,
            stopping: true,
        };
        assert!(p.absorb(&leaving), "health changed");
        assert!(!p.absorb(&leaving), "said again, nothing changes");
        let h = health("plugin.hue", &p, now);
        assert!(
            h.problems.iter().all(|x| x.code != DUPLICATE_INSTANCE),
            "{:?}",
            h.problems
        );
        assert!(
            !alerts(&p, &BTreeMap::new(), now).contains_key("plugin_health:plugin.hue:connection")
        );
    }

    #[test]
    fn a_silent_plugin_shows_in_health() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        let s = judge(
            &[now - Duration::minutes(40)],
            None,
            &[now - Duration::minutes(5)],
            Some(now),
            now,
            SILENT_AFTER,
        )
        .unwrap();
        p.silent.insert("plugin.hue".into(), s);
        let h = health("plugin.hue", &p, now);
        assert_eq!(h.state, HealthState::Degraded);
        assert_eq!(h.problems[0].code, crate::plugin_silence::SILENT);
    }

    #[test]
    fn a_restart_shows_in_health_with_how_it_went() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.restarts.insert(
            "plugin.hue".into(),
            Restart {
                at: now - Duration::minutes(5),
                reason: KNOCKED_OFF_REASON.into(),
                sent: true,
            },
        );
        p.knocked.insert(
            "plugin.hue".into(),
            Knocked {
                count: 40,
                first: now - Duration::minutes(4),
                last: now,
            },
        );
        let h = health("plugin.hue", &p, now);
        let r = h.remediation.expect("remediation");
        assert_eq!(r.result, "knock_offs_continued");
        assert_eq!(r.last_restart_at, now - Duration::minutes(5));
        let v = serde_json::to_value(health("plugin.hue", &p, now)).unwrap();
        assert_eq!(v["remediation"]["result"], "knock_offs_continued");
        assert!(serde_json::to_value(health("plugin.x", &p, now))
            .unwrap()
            .get("remediation")
            .is_none());
    }
}
