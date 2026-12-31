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

use crate::alerts::{Down, PluginAlerts};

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
    let runtime = plugins.on_runtime.get(plugin_id).map(String::as_str);
    if let Some(p) = not_running(plugins.down.get(plugin_id), runs, runtime, now) {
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
    let problems = one_cause_once(problems, knocked_lately(plugin_id, plugins, now));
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

/// The three signs of one connection cause, each of which can come and go
/// during one fight: see [`one_cause_once`].
pub const CONNECTION_CODES: [&str; 3] = [
    crate::plugin_identity::DUPLICATE_INSTANCE,
    KNOCKED_OFF,
    CONNECTION_REPLACED,
];

/// The one alert id for a plugin's connection cause, whichever of
/// [`CONNECTION_CODES`] is saying it: so the alert isn't raised afresh (and
/// notified again, and its acknowledgement lost) each time the most telling
/// sign changes.
pub const CONNECTION_ALERT: &str = "connection";

/// Whether the broker knocked `plugin_id` off within the last
/// [`KNOCKED_WINDOW`] and one heartbeat interval: the plugin's own
/// `connection_replaced` notice lasts that much longer than the knock-offs.
fn knocked_lately(plugin_id: &str, plugins: &PluginAlerts, now: DateTime<Utc>) -> bool {
    let interval = plugins.instances.get(plugin_id).map_or(
        crate::plugin_identity::DEFAULT_INTERVAL,
        crate::plugin_identity::Instances::interval,
    );
    plugins
        .last_knocked
        .get(plugin_id)
        .is_some_and(|last| now - *last <= KNOCKED_WINDOW + interval)
}

/// Two copies of a plugin running at once show three ways: core sees two
/// instances (`duplicate_instance`), the broker knocks each off
/// ([`KNOCKED_OFF`]), and the plugin notices it ([`CONNECTION_REPLACED`]).
/// One cause is said once, by the most telling of them: `duplicate_instance`
/// names the processes, being knocked off says something else has the id,
/// and the plugin's own notice is the last resort. The notice is left out
/// while the broker knocked the plugin off lately at all (`knocked_lately`),
/// since it says no more than that and outlives it.
///
/// Commands not working ([`UNCONFIRMED`]) and devices gone quiet
/// ([`crate::plugin_silence::SILENT`]) are usually consequences of that
/// cause. They stay listed, but raise no alert of their own while it is
/// present: see [`alerts`].
fn one_cause_once(problems: Vec<HealthProblem>, knocked_lately: bool) -> Vec<HealthProblem> {
    let has = |code: &str| problems.iter().any(|p| p.code == code);
    let duplicate = has(crate::plugin_identity::DUPLICATE_INSTANCE);
    let knocked = has(KNOCKED_OFF);
    problems
        .into_iter()
        .filter(|p| match p.code.as_str() {
            KNOCKED_OFF => !duplicate,
            CONNECTION_REPLACED => !duplicate && !knocked && !knocked_lately,
            _ => true,
        })
        .collect()
}

/// Whether `code` is a consequence of a connection cause, raising no alert
/// of its own while one is present.
fn follows_from_connection(code: &str) -> bool {
    code == UNCONFIRMED || code == crate::plugin_silence::SILENT
}

fn not_running(
    down: Option<&Down>,
    runs: bool,
    runtime: Option<&str>,
    now: DateTime<Utc>,
) -> Option<HealthProblem> {
    let d = down?;
    d.is_down(now).then(|| HealthProblem {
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
        } else if let Some(runtime) = runtime {
            // Placed on a plugin runtime: nobody starts it by hand.
            format!(
                "It runs on {runtime}, a plugin runtime, which starts it and restarts it when \
                 it stops. Check that {runtime} is running and connected, under Settings, \
                 Plugins, Plugin runtimes; its own page there has this plugin's log."
            )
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
             homeCore's broker. Find it and stop it. In case the other connection is the \
             plugin's own, homeCore restarts the plugin, at most once an hour."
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
    // One device that doesn't answer (unplugged, out of range) is that
    // device's trouble, and each command to it is announced as such. While
    // the plugin's other devices take their commands, it is not the plugin
    // failing: an automation retrying a dead bulb made its whole plugin read
    // Failing and raised a plugin alert.
    let one_device = bad.iter().all(|o| o.device_id == bad[0].device_id);
    let others_work = recent
        .iter()
        .any(|o| o.ok && o.device_id != bad[0].device_id);
    if one_device && others_work {
        return None;
    }
    // The newest few, all gone wrong: a confirmed one before them doesn't
    // make it work now. `recent` is oldest first.
    let failing = recent.len() >= UNCONFIRMED_FAILING_AT
        && recent
            .iter()
            .rev()
            .take(UNCONFIRMED_FAILING_AT)
            .all(|o| !o.ok);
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

/// The alerts health calls for: each failing problem except not running,
/// which has its own alert already (`offline:`), and a plugin's error notice
/// it has raised an alert of its own for. Ids are
/// `plugin_health:{plugin}:{code}`, but the three signs of a connection
/// cause ([`CONNECTION_CODES`]) share `plugin_health:{plugin}:connection`,
/// carrying the most telling one's words, and while that cause is present
/// `unconfirmed` and `silent` raise none (they stay in the plugin's health).
pub fn alerts(
    plugins: &PluginAlerts,
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    let mut out = BTreeMap::new();
    for (plugin_id, h) in all_unwell(plugins, now) {
        let connection = h
            .problems
            .iter()
            .any(|p| CONNECTION_CODES.contains(&p.code.as_str()));
        for p in h
            .problems
            .iter()
            .filter(|p| p.state == HealthState::Failing)
        {
            if p.code == NOT_RUNNING
                || (connection && follows_from_connection(&p.code))
                || says_so_itself(plugins, &plugin_id, &p.code)
            {
                continue;
            }
            // `one_cause_once` leaves at most one of the connection codes.
            let topic = if CONNECTION_CODES.contains(&p.code.as_str()) {
                CONNECTION_ALERT
            } else {
                p.code.as_str()
            };
            let id = format!("plugin_health:{plugin_id}:{topic}");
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
                topic: Some(topic.to_string()),
                key: None,
                action: None,
                device_plugin_id: Some(plugin_id.clone()),
                quiet: false,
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
    // A stopped plugin's own alerts are not shown, so they say nothing.
    !plugins.stopped.contains(plugin_id)
        && plugins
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
                "plugin_health:plugin.hue:connection"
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

    /// A stopped plugin's own alerts are not shown, so its alert on a notice
    /// says nothing for it: a notice it still has (the broker hands a kept
    /// one back after a restart) had no alert at all while its plugin was
    /// stopped, its own being hidden and health's held back for it.
    #[test]
    fn a_stopped_plugin_s_own_alert_does_not_speak_for_its_notice() {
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
                alerts: vec![PluginAlert::new("bridge_unreachable", "Unreachable")],
            },
        );
        // Another plugin being stopped changes nothing for this one.
        p.stopped.insert("plugin.wled".into());
        assert!(alerts(&p, &BTreeMap::new(), now).is_empty());

        p.stopped.insert("plugin.hue".into());
        let out = alerts(&p, &BTreeMap::new(), now);
        assert_eq!(
            out.keys().collect::<Vec<_>>(),
            ["plugin_health:plugin.hue:bridge_unreachable_x"]
        );

        // Running again, its own alert is shown and says it.
        p.stopped.remove("plugin.hue");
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
                back: None,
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
                back: None,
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

        // Placed on a plugin runtime, it is not started by hand: its runtime
        // is where to look.
        p.on_runtime
            .insert("plugin.roku".into(), "Node upstairs".into());
        let h = health("plugin.roku", &p, now);
        assert_eq!(h.problems[0].message, "Not connected to homeCore.");
        let remedy = h.problems[0].remedy.as_deref().unwrap();
        assert!(
            remedy.starts_with("It runs on Node upstairs, a plugin runtime, which starts it"),
            "{remedy}"
        );
        assert!(!remedy.contains("Start it where it runs"), "{remedy}");
        p.on_runtime.clear();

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
            codes(one_cause_once(
                vec![
                    problem(KNOCKED_OFF),
                    problem(UNCONFIRMED),
                    problem(CONNECTION_REPLACED),
                    problem(dup),
                ],
                true
            )),
            vec![UNCONFIRMED, dup]
        );
        assert_eq!(
            codes(one_cause_once(
                vec![problem(KNOCKED_OFF), problem(CONNECTION_REPLACED)],
                true
            )),
            vec![KNOCKED_OFF]
        );
        assert_eq!(
            codes(one_cause_once(vec![problem(CONNECTION_REPLACED)], false)),
            vec![CONNECTION_REPLACED]
        );
        // Knocked off lately, though no longer a fight: the notice says no more.
        assert!(one_cause_once(vec![problem(CONNECTION_REPLACED)], true).is_empty());
    }

    fn error(code: &str) -> PluginNotice {
        PluginNotice::error(code, "Another connection keeps replacing this one")
    }

    /// One fight's signs come and go; its alert stays the same one, carrying
    /// the most telling sign's words, and commands not working (a
    /// consequence) raise none of their own meanwhile.
    #[test]
    fn one_fight_is_one_alert_whichever_sign_says_it() {
        let now = Utc::now();
        let id = "plugin_health:plugin.hue:connection";
        let mut p = PluginAlerts::default();
        p.record_knocked(BTreeMap::from([("plugin.hue".into(), knocked(150, now))]));
        p.commands.insert(
            "plugin.hue".into(),
            (0..5)
                .map(|i| crate::command_confirm::CommandOutcome {
                    at: now - Duration::seconds(10 - i),
                    ok: false,
                    device_id: String::new(),
                })
                .collect(),
        );
        let a = alerts(&p, &BTreeMap::new(), now);
        assert_eq!(a.keys().collect::<Vec<_>>(), [id]);
        assert_eq!(a[id].topic.as_deref(), Some(CONNECTION_ALERT));
        assert!(a[id].message.contains("knocked off"), "{}", a[id].message);
        // Still listed in its health.
        assert!(health("plugin.hue", &p, now)
            .problems
            .iter()
            .any(|q| q.code == UNCONFIRMED));

        // The knock-offs drop out of the window; the plugin's own notice is
        // still up a heartbeat later. Not said while it was knocked off lately.
        let later = now + Duration::minutes(5) + Duration::seconds(10);
        p.commands.clear();
        p.record_knocked(BTreeMap::new());
        p.notices
            .insert("plugin.hue".into(), vec![error(CONNECTION_REPLACED)]);
        assert!(alerts(&p, &BTreeMap::new(), later).is_empty());
        // Long after, the notice alone says it, under the same id.
        let much_later = now + Duration::minutes(7);
        let a = alerts(&p, &BTreeMap::new(), much_later);
        assert_eq!(a.keys().collect::<Vec<_>>(), [id]);
        assert_eq!(a[id].topic.as_deref(), Some(CONNECTION_ALERT));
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
                    device_id: String::new(),
                })
                .collect(),
        );
        p
    }

    /// A dead bulb is not a failing plugin while the other lamps answer.
    #[test]
    fn one_device_that_does_not_answer_is_not_the_plugin_failing() {
        let now = Utc::now();
        let outcome = |i: i64, device: &str, ok| crate::command_confirm::CommandOutcome {
            at: now - Duration::seconds(20 - i),
            ok,
            device_id: device.into(),
        };
        let mut p = PluginAlerts::default();
        let mut log: std::collections::VecDeque<_> =
            (0..6).map(|i| outcome(i, "hue.dead", false)).collect();
        log.push_front(outcome(-1, "hue.lamp", true));
        p.commands.insert("plugin.hue".into(), log.clone());
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Ok);
        // Two devices not answering, or nothing else heard from: the plugin.
        log.push_back(outcome(7, "hue.other", false));
        p.commands.insert("plugin.hue".into(), log);
        assert_ne!(health("plugin.hue", &p, now).state, HealthState::Ok);
        let only: std::collections::VecDeque<_> =
            (0..6).map(|i| outcome(i, "hue.dead", false)).collect();
        p.commands.insert("plugin.hue".into(), only);
        assert_ne!(health("plugin.hue", &p, now).state, HealthState::Ok);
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
        // A confirmed one before the newest five doesn't save it.
        let p = with_commands(&[true, false, false, false, false, false], now);
        assert_eq!(health("plugin.hue", &p, now).state, HealthState::Failing);
        // One confirmed among the newest five does.
        let p = with_commands(&[false, false, true, false, false, false], now);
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
