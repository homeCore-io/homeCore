//! Whether a plugin can do its job, worked out by core from everything it
//! knows rather than taken from the plugin's word.
//!
//! A plugin's status says whether its process is alive. That is not health:
//! hc-hue ran for days heartbeating "active" while another connection under
//! its id knocked it off the broker every two seconds, so its lights took no
//! commands and the plugin's own error about its bridge raised no alert.
//! Health puts together:
//!
//! - **not running**: core runs it, and it has been down a minute or more;
//! - **knocked off**: the broker keeps dropping it because something else
//!   connected under its id (see `hc_broker::knocked`);
//! - **what it says**: its own notices, an error one meaning it can't work;
//! - **unconfirmed**: commands to its devices aren't seen to work (see
//!   [`crate::command_confirm`]).
//!
//! The answer is shown with the plugin, raised as alerts (the ones that mean
//! it can't work), and checked when a rule sends its devices a command.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use hc_types::alert::{Alert, AlertKind};
use hc_types::event::AlertSeverity;
use hc_types::plugin_notice::{NoticeLevel, PluginNotice};
use serde::{Deserialize, Serialize};

use crate::alerts::{Down, PluginAlerts, PLUGIN_DOWN_AFTER};

/// How far back knock-offs count.
pub const KNOCKED_WINDOW: Duration = Duration::minutes(5);
/// How many in [`KNOCKED_WINDOW`] mean a fight rather than a reconnect.
pub const KNOCKED_AT: usize = 3;

/// One id's knock-offs within [`KNOCKED_WINDOW`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Knocked {
    pub count: usize,
    pub first: DateTime<Utc>,
    pub last: DateTime<Utc>,
}

/// How well a plugin is doing, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    /// It can't do its job, or not reliably.
    Failing,
    /// Some of what it does is unavailable.
    Degraded,
    Ok,
}

/// One thing wrong with a plugin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthProblem {
    /// `not_running`, `knocked_off`, or the code of the plugin's own notice.
    pub code: String,
    pub state: HealthState,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remedy: Option<String>,
    /// Who found it: `homecore`, or `plugin` for the plugin's own notice.
    pub source: String,
    /// For `knocked_off`: how many times in the last [`KNOCKED_WINDOW`]. Kept
    /// out of `message` so the alert's words don't change every pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,
}

/// A plugin's health: the worst of its problems.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginHealth {
    pub state: HealthState,
    pub problems: Vec<HealthProblem>,
    /// What core did about it by itself, and whether it worked: see
    /// [`crate::plugin_remediation`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<crate::plugin_remediation::Remediation>,
}

impl PluginHealth {
    pub fn ok() -> Self {
        Self {
            state: HealthState::Ok,
            problems: Vec::new(),
            remediation: None,
        }
    }

    /// The first problem that makes it failing, for saying why in one line.
    pub fn failing(&self) -> Option<&HealthProblem> {
        self.problems
            .iter()
            .find(|p| p.state == HealthState::Failing)
    }
}

pub const NOT_RUNNING: &str = "not_running";
pub const KNOCKED_OFF: &str = "knocked_off";

/// `plugin_id`'s health from what core holds about plugins.
pub fn health(plugin_id: &str, plugins: &PluginAlerts, now: DateTime<Utc>) -> PluginHealth {
    let mut problems = Vec::new();
    let runs = plugins.runs.contains(plugin_id);
    if let Some(p) = not_running(plugins.down.get(plugin_id), runs, now) {
        problems.push(p);
    }
    if let Some(p) = knocked_off(plugins.knocked.get(plugin_id), runs, now) {
        problems.push(p);
    }
    if let Some(p) = unconfirmed(plugins.commands.get(plugin_id), now) {
        problems.push(p);
    }
    for n in plugins.notices.get(plugin_id).into_iter().flatten() {
        if let Some(p) = from_notice(n) {
            problems.push(p);
        }
    }
    problems.extend(watched(plugin_id, plugins, now));
    let problems = one_cause_once(problems);
    let state = problems
        .iter()
        .map(|p| p.state)
        .min()
        .unwrap_or(HealthState::Ok);
    let remediation = plugins
        .restarts
        .get(plugin_id)
        .and_then(|r| r.remediation(plugins.knocked.get(plugin_id), now));
    PluginHealth {
        state,
        problems,
        remediation,
    }
}

/// Every plugin core knows anything wrong about, with its health.
pub fn all_unwell(plugins: &PluginAlerts, now: DateTime<Utc>) -> BTreeMap<String, PluginHealth> {
    let ids = plugins
        .down
        .keys()
        .chain(plugins.knocked.keys())
        .chain(plugins.notices.keys())
        .chain(plugins.commands.keys())
        .chain(plugins.instances.keys())
        .chain(plugins.silent.keys());
    ids.filter_map(|id| {
        let h = health(id, plugins, now);
        (h.state != HealthState::Ok).then(|| (id.clone(), h))
    })
    .collect()
}

/// Problems from what core watches about a plugin's copies and devices:
/// `duplicate_instance` ([`crate::plugin_identity`]) and `silent`
/// ([`crate::plugin_silence`]).
fn watched(plugin_id: &str, plugins: &PluginAlerts, now: DateTime<Utc>) -> Vec<HealthProblem> {
    let duplicate = plugins
        .instances
        .get(plugin_id)
        .and_then(|i| i.duplicate(now));
    let silent = plugins.silent.get(plugin_id).map(|s| s.problem());
    duplicate.into_iter().chain(silent).collect()
}

/// The plugin SDKs' own notice for being pushed off the broker again and
/// again: what [`KNOCKED_OFF`] says, seen from inside the plugin.
pub const CONNECTION_REPLACED: &str = "connection_replaced";

/// Two copies of a plugin running at once show three ways: core sees two
/// instances (`duplicate_instance`), the broker knocks each off
/// ([`KNOCKED_OFF`]), and the plugin notices it ([`CONNECTION_REPLACED`]).
/// One cause is said once, by the most telling of them: `duplicate_instance`
/// names the processes, being knocked off says something else has the id,
/// and the plugin's own notice is the last resort.
fn one_cause_once(problems: Vec<HealthProblem>) -> Vec<HealthProblem> {
    let has = |code: &str| problems.iter().any(|p| p.code == code);
    let duplicate = has(crate::plugin_identity::DUPLICATE_INSTANCE);
    let knocked = has(KNOCKED_OFF);
    problems
        .into_iter()
        .filter(|p| match p.code.as_str() {
            KNOCKED_OFF => !duplicate,
            CONNECTION_REPLACED => !duplicate && !knocked,
            _ => true,
        })
        .collect()
}

fn not_running(down: Option<&Down>, runs: bool, now: DateTime<Utc>) -> Option<HealthProblem> {
    let d = down?;
    let long = (now - d.since)
        .to_std()
        .is_ok_and(|e| e >= PLUGIN_DOWN_AFTER);
    long.then(|| HealthProblem {
        code: NOT_RUNNING.into(),
        state: HealthState::Failing,
        message: match (runs, d.status == "not_responding") {
            (true, true) => {
                "Started, but hasn't connected to homeCore. homeCore keeps restarting it.".into()
            }
            (true, false) => "Keeps stopping. homeCore keeps restarting it.".into(),
            (false, true) => "Running, but hasn't connected to homeCore.".into(),
            (false, false) => "Not connected to homeCore.".into(),
        },
        remedy: Some(if runs {
            "Its log says why.".into()
        } else {
            "homeCore doesn't run this plugin itself, so it can't restart it. Start it where it \
             runs (another machine or a container) and read its log there."
                .into()
        }),
        source: "homecore".into(),
        count: None,
        since: Some(d.since),
    })
}

fn knocked_off(k: Option<&Knocked>, runs: bool, now: DateTime<Utc>) -> Option<HealthProblem> {
    let k = k?;
    let recent = now - k.last <= KNOCKED_WINDOW;
    (recent && k.count >= KNOCKED_AT).then(|| HealthProblem {
        code: KNOCKED_OFF.into(),
        state: HealthState::Failing,
        message: "Keeps being knocked off homeCore: something else keeps connecting under \
                  its id. Commands to its devices are mostly lost."
            .into(),
        remedy: Some(if runs {
            "Another copy of this plugin, or something else using its id, is connected to \
             homeCore's broker. Find it and stop it. homeCore restarts the plugin once in case \
             the other connection is its own."
                .into()
        } else {
            "Another copy of this plugin, or something else using its id, is connected to \
             homeCore's broker. Find it and stop it, or refuse it with the broker deny list."
                .into()
        }),
        source: "homecore".into(),
        count: Some(k.count),
        since: Some(k.first),
    })
}

/// How far back commands count for [`UNCONFIRMED`].
pub const COMMANDS_WINDOW: Duration = Duration::minutes(15);
/// Of a plugin's last [`crate::command_confirm::OUTCOMES_KEPT`] commands in
/// [`COMMANDS_WINDOW`], how many going wrong make it degraded.
pub const UNCONFIRMED_DEGRADED_AT: usize = 3;
/// How many of its latest commands, every one gone wrong, make it failing.
pub const UNCONFIRMED_FAILING_AT: usize = 5;

pub const UNCONFIRMED: &str = "unconfirmed";

/// Commands to its devices aren't seen to work (see
/// [`crate::command_confirm`]): degraded when at least
/// [`UNCONFIRMED_DEGRADED_AT`] of its last 10 in [`COMMANDS_WINDOW`] were
/// unconfirmed or failed, failing when its latest [`UNCONFIRMED_FAILING_AT`]
/// or more all were.
fn unconfirmed(
    log: Option<&std::collections::VecDeque<crate::command_confirm::CommandOutcome>>,
    now: DateTime<Utc>,
) -> Option<HealthProblem> {
    let recent: Vec<_> = log?
        .iter()
        .filter(|o| now - o.at <= COMMANDS_WINDOW)
        .collect();
    let bad: Vec<_> = recent.iter().filter(|o| !o.ok).collect();
    if bad.len() < UNCONFIRMED_DEGRADED_AT {
        return None;
    }
    let failing = recent.len() >= UNCONFIRMED_FAILING_AT && recent.iter().all(|o| !o.ok);
    Some(HealthProblem {
        code: UNCONFIRMED.into(),
        state: if failing {
            HealthState::Failing
        } else {
            HealthState::Degraded
        },
        message: if failing {
            "Commands to its devices aren't working: none of the latest ones was followed by a change on the device or a reply from the plugin."
                .into()
        } else {
            "Some commands to its devices didn't work: nothing changed on the device and the plugin didn't reply."
                .into()
        },
        remedy: Some(
            "Check that the plugin can reach its devices or hub, and read its log. If it is also being knocked off homeCore, deal with that first. Restarting the plugin often clears a stuck connection."
                .into(),
        ),
        source: "homecore".into(),
        count: Some(bad.len()),
        since: bad.first().map(|o| o.at),
    })
}

fn from_notice(n: &PluginNotice) -> Option<HealthProblem> {
    let state = match n.level {
        NoticeLevel::Error => HealthState::Failing,
        NoticeLevel::Warning => HealthState::Degraded,
        NoticeLevel::Info => return None,
    };
    Some(HealthProblem {
        code: n.code.clone(),
        state,
        message: n.message.clone(),
        remedy: n.remedy.clone(),
        source: "plugin".into(),
        count: None,
        since: None,
    })
}

/// The alerts health calls for: a plugin being knocked off, and a plugin
/// saying it can't work (an error notice) that hasn't raised an alert of its
/// own for it. Not running has its own alert already (`offline:`).
pub fn alerts(
    plugins: &PluginAlerts,
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    let mut out = BTreeMap::new();
    for (plugin_id, h) in all_unwell(plugins, now) {
        for p in h
            .problems
            .iter()
            .filter(|p| p.state == HealthState::Failing)
        {
            if p.code == NOT_RUNNING || says_so_itself(plugins, &plugin_id, &p.code) {
                continue;
            }
            let id = format!("plugin_health:{plugin_id}:{}", p.code);
            let name = crate::alerts::plugin_name(&plugin_id);
            let alert = Alert {
                raised_at: active
                    .get(&id)
                    .map_or(p.since.unwrap_or(now), |a| a.raised_at),
                id: id.clone(),
                kind: AlertKind::Plugin,
                device_id: plugin_id.clone(),
                rule_id: None,
                message: format!("{name}: {}", p.message),
                reason: p.remedy.clone().unwrap_or_default(),
                severity: AlertSeverity::Error,
                acknowledged: None,
                plugin_id: Some(plugin_id.clone()),
                topic: Some(p.code.clone()),
                key: None,
                action: None,
                device_plugin_id: Some(plugin_id.clone()),
            };
            out.insert(id, alert);
        }
    }
    out
}

/// Whether the plugin already raised an alert for what this notice says:
/// one of its alert topics begins the notice's code (hc-hue's
/// `bridge_unreachable` alert, for its `bridge_unreachable_<bridge>` notice).
fn says_so_itself(plugins: &PluginAlerts, plugin_id: &str, code: &str) -> bool {
    plugins
        .reported
        .values()
        .filter(|r| r.plugin_id == plugin_id)
        .flat_map(|r| &r.alerts)
        .any(|a| code.starts_with(a.topic.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::Reported;
    use hc_types::alert::PluginAlert;

    fn knocked(n: usize, now: DateTime<Utc>) -> Knocked {
        Knocked {
            count: n,
            first: now - Duration::seconds(2 * n as i64),
            last: now,
        }
    }

    #[test]
    fn nothing_known_is_ok() {
        let h = health("plugin.hue", &PluginAlerts::default(), Utc::now());
        assert_eq!(h, PluginHealth::ok());
    }

    #[test]
    fn being_knocked_off_again_and_again_is_failing() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.knocked.insert("plugin.hue".into(), knocked(150, now));
        let h = health("plugin.hue", &p, now);
        assert_eq!(h.state, HealthState::Failing);
        assert_eq!(h.problems[0].code, KNOCKED_OFF);
        assert_eq!(h.problems[0].count, Some(150));
    }

    #[test]
    fn a_knock_or_two_is_a_reconnect_not_a_fight() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.knocked.insert("plugin.hue".into(), knocked(2, now));
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Ok);
    }

    #[test]
    fn a_fight_that_ended_is_over() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.knocked.insert(
            "plugin.hue".into(),
            knocked(150, now - Duration::minutes(6)),
        );
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Ok);
    }

    #[test]
    fn the_plugins_own_words_count_by_level() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.notices.insert(
            "plugin.hue".into(),
            vec![
                PluginNotice::warning("no_rooms", "No rooms"),
                PluginNotice::info("mode", "Live updates off"),
            ],
        );
        let h = health("plugin.hue", &p, now);
        assert_eq!(h.state, HealthState::Degraded);
        assert_eq!(h.problems.len(), 1);

        p.notices
            .get_mut("plugin.hue")
            .unwrap()
            .push(PluginNotice::error(
                "bridge_unreachable_x",
                "Cannot reach the bridge",
            ));
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Failing);
    }

    #[test]
    fn being_knocked_off_and_an_error_notice_are_alerts() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.knocked.insert("plugin.hue".into(), knocked(150, now));
        p.notices.insert(
            "plugin.hue".into(),
            vec![
                PluginNotice::error("bridge_unreachable_x", "Cannot reach the bridge"),
                PluginNotice::warning("no_rooms", "No rooms"),
            ],
        );
        let a = alerts(&p, &BTreeMap::new(), now);
        let ids: Vec<_> = a.keys().cloned().collect();
        assert_eq!(
            ids,
            [
                "plugin_health:plugin.hue:bridge_unreachable_x",
                "plugin_health:plugin.hue:knocked_off"
            ]
        );
        assert_eq!(a.values().next().unwrap().severity, AlertSeverity::Error);
    }

    #[test]
    fn a_notice_the_plugin_already_alerts_on_is_not_said_twice() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.notices.insert(
            "plugin.hue".into(),
            vec![PluginNotice::error(
                "bridge_unreachable_x",
                "Cannot reach the bridge",
            )],
        );
        p.reported.insert(
            "hue_x_bridge".into(),
            Reported {
                plugin_id: "plugin.hue".into(),
                alerts: vec![PluginAlert {
                    topic: "bridge_unreachable".into(),
                    key: None,
                    reason: String::new(),
                    message: None,
                    severity: None,
                    action: None,
                    since: None,
                }],
            },
        );
        assert!(alerts(&p, &BTreeMap::new(), now).is_empty());
    }

    #[test]
    fn not_running_shows_in_health_but_keeps_its_own_alert() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.down.insert(
            "plugin.hue".into(),
            Down {
                since: now - Duration::minutes(5),
                status: "offline".into(),
            },
        );
        assert_eq!(health("plugin.hue", &p, now).problems[0].code, NOT_RUNNING);
        assert!(alerts(&p, &BTreeMap::new(), now).is_empty());
    }

    /// Only a plugin homeCore runs is said to be restarted by homeCore.
    #[test]
    fn a_plugin_run_elsewhere_isn_t_said_to_be_restarted() {
        let now = Utc::now();
        let mut p = PluginAlerts::default();
        p.down.insert(
            "plugin.roku".into(),
            Down {
                since: now - Duration::minutes(5),
                status: "offline".into(),
            },
        );
        p.knocked.insert("plugin.roku".into(), knocked(10, now));
        let h = health("plugin.roku", &p, now);
        assert_eq!(h.problems[0].message, "Not connected to homeCore.");
        assert!(h.problems[0]
            .remedy
            .as_deref()
            .unwrap()
            .starts_with("homeCore doesn't run this plugin itself"));
        assert!(!h.problems[1]
            .remedy
            .as_deref()
            .unwrap()
            .contains("restarts"));

        p.runs.insert("plugin.roku".into());
        let h = health("plugin.roku", &p, now);
        assert_eq!(
            h.problems[0].message,
            "Keeps stopping. homeCore keeps restarting it."
        );
        assert!(h.problems[1]
            .remedy
            .as_deref()
            .unwrap()
            .contains("restarts"));
    }

    /// Two copies running is said once, by the most telling problem.
    #[test]
    fn one_cause_is_said_once() {
        let problem = |code: &str| HealthProblem {
            code: code.into(),
            state: HealthState::Failing,
            message: String::new(),
            remedy: None,
            source: "homecore".into(),
            count: None,
            since: None,
        };
        let codes = |ps: Vec<HealthProblem>| ps.into_iter().map(|p| p.code).collect::<Vec<_>>();
        let dup = crate::plugin_identity::DUPLICATE_INSTANCE;
        assert_eq!(
            codes(one_cause_once(vec![
                problem(KNOCKED_OFF),
                problem(UNCONFIRMED),
                problem(CONNECTION_REPLACED),
                problem(dup),
            ])),
            vec![UNCONFIRMED, dup]
        );
        assert_eq!(
            codes(one_cause_once(vec![
                problem(KNOCKED_OFF),
                problem(CONNECTION_REPLACED)
            ])),
            vec![KNOCKED_OFF]
        );
        assert_eq!(
            codes(one_cause_once(vec![problem(CONNECTION_REPLACED)])),
            vec![CONNECTION_REPLACED]
        );
    }

    fn with_commands(oks: &[bool], now: DateTime<Utc>) -> PluginAlerts {
        let mut p = PluginAlerts::default();
        let n = oks.len() as i64;
        p.commands.insert(
            "plugin.hue".into(),
            oks.iter()
                .enumerate()
                .map(|(i, &ok)| crate::command_confirm::CommandOutcome {
                    at: now - Duration::seconds(n - i as i64),
                    ok,
                })
                .collect(),
        );
        p
    }

    #[test]
    fn a_couple_of_unconfirmed_commands_are_not_a_problem() {
        let now = Utc::now();
        let p = with_commands(&[true, false, true, false, true], now);
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Ok);
    }

    #[test]
    fn three_of_the_last_ten_unconfirmed_is_degraded() {
        let now = Utc::now();
        let p = with_commands(&[false, true, false, true, false, true], now);
        let h = health("plugin.hue", &p, now);
        assert_eq!(h.state, HealthState::Degraded);
        assert_eq!(h.problems[0].code, UNCONFIRMED);
        assert_eq!(h.problems[0].count, Some(3));
        assert!(alerts(&p, &BTreeMap::new(), now).is_empty());
    }

    #[test]
    fn every_one_of_the_last_five_unconfirmed_is_failing_and_an_alert() {
        let now = Utc::now();
        let p = with_commands(&[true, false, false, false, false, false], now);
        // The confirmed one is among the recent ones: not all went wrong.
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Degraded);
        let p = with_commands(&[false; 5], now);
        let h = health("plugin.hue", &p, now);
        assert_eq!(h.state, HealthState::Failing);
        assert!(
            alerts(&p, &BTreeMap::new(), now).contains_key("plugin_health:plugin.hue:unconfirmed")
        );
        // Four in a row isn't enough to say it can't work.
        let p = with_commands(&[false; 4], now);
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Degraded);
    }

    #[test]
    fn unconfirmed_commands_older_than_the_window_are_forgotten() {
        let now = Utc::now();
        let p = with_commands(&[false; 5], now - Duration::minutes(16));
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Ok);
    }
}
