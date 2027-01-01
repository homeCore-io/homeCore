//! Alerts (H4): homeCore decides what needs attention and announces it, so
//! every screen agrees and nothing waits for a screen to be open (M6).
//!
//! The engine works out the whole set of alerts the house's state calls for
//! — from the stored devices and the time rules — whenever something
//! relevant happens and every 30 seconds (time rules depend on the clock),
//! then announces the difference: `AlertRaised` for a new alert or one whose
//! words changed, `AlertCleared` for one whose condition ended. Working it
//! out whole, rather than tracking edges, means a missed event or a restart
//! can't leave a stale alert behind.
//!
//! "Held for" uses the device's persisted `attributes_changed_at`, so a rule
//! like "unlocked for 30 minutes" survives a restart. Being offline has no
//! such record, so it counts from when this engine first saw it.
//!
//! What a person ignored (stored) is left out before the difference is
//! announced, so an ignored alert clears. An acknowledgement is kept here,
//! for as long as its alert lasts — a restart forgets it, and the alert is
//! shown as new. A new alert is sent to its rule's channel, or for the
//! built-in kinds to `[alerts] notify_channel` (low batteries have
//! `[battery]`'s own); not on the first pass after a start, which would
//! re-send everything already true.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, NaiveTime, Utc};
use hc_notify::NotificationService;
use hc_state::StateStore;
use hc_types::alert::{
    plugin_severity, Acknowledged, Alert, AlertIgnore, AlertKind, AlertOp, AlertRule,
    AlertTopicSetting, PluginAlert, PluginAlertKind, NOTIFY_NONE,
};
use hc_types::device::DeviceState;
use hc_types::event::{AlertSeverity, Event};
use serde_json::Value;
use tokio::sync::{watch, Notify};
use tracing::{info, warn};

use crate::battery_watcher::BatteryConfig;
use crate::EventBus;

/// How long a device must be offline before it is an alert — long enough
/// that a bridge restarting doesn't raise one for every device behind it.
pub const OFFLINE_AFTER: Duration = Duration::from_secs(5 * 60);
/// How long a plugin must be down before it is an alert: long enough for a
/// crash and its restart to pass unremarked.
pub const PLUGIN_DOWN_AFTER: Duration = Duration::from_secs(60);
/// How long a plugin that kept stopping must stay up to be called back.
pub const PLUGIN_BACK_AFTER: Duration = Duration::from_secs(120);
/// Stops within this long of each other are one run of trouble.
const PLUGIN_DROPS_WITHIN: Duration = Duration::from_secs(600);
/// This many stops in [`PLUGIN_DROPS_WITHIN`] is a plugin that keeps stopping.
const PLUGIN_DROPS_LOOP: usize = 3;
/// How often the whole set is worked out again, for rules that depend on
/// the time of day or on how long something has lasted.
const TICK: Duration = Duration::from_secs(30);
/// After an event, wait this long for its neighbours before working the set
/// out, so a burst of state changes costs one pass.
const SETTLE: Duration = Duration::from_millis(300);

/// The active alerts, and a way to wake the engine when rules change. Shared
/// with the API, which lists the alerts and saves the rules.
#[derive(Clone)]
pub struct AlertsHandle {
    active: Arc<RwLock<BTreeMap<String, Alert>>>,
    /// Acknowledgements, by alert id, while their alerts last.
    acks: Arc<RwLock<HashMap<String, Acknowledged>>>,
    /// What plugins declared and reported, from their MQTT topics.
    plugins: Arc<RwLock<PluginAlerts>>,
    wake: Arc<Notify>,
    /// Commands awaiting confirmation: see [`crate::command_confirm`].
    commands: crate::command_confirm::CommandConfirm,
    /// The automations as written, for those a removed device turned off.
    automations: Arc<std::sync::OnceLock<Arc<crate::RuleSet>>>,
    /// The house's `[alerts]` channel, once the engine has started.
    notify_channel: Arc<std::sync::OnceLock<Option<String>>>,
    /// What each config file's last load left out, by file: see
    /// [`crate::config_problems`].
    config: Arc<RwLock<BTreeMap<String, Vec<crate::config_problems::ConfigProblem>>>>,
    /// The ecosystem profiles, for one whose instance is a plugin's too.
    profiles: Arc<std::sync::OnceLock<Arc<crate::profiles::ProfileSet>>>,
}

impl Default for AlertsHandle {
    fn default() -> Self {
        let plugins = Arc::new(RwLock::new(PluginAlerts::default()));
        let wake = Arc::new(Notify::new());
        Self {
            active: Default::default(),
            acks: Default::default(),
            commands: crate::command_confirm::CommandConfirm::new(
                Arc::clone(&plugins),
                Arc::clone(&wake),
            ),
            plugins,
            wake,
            automations: Default::default(),
            notify_channel: Default::default(),
            config: Default::default(),
            profiles: Default::default(),
        }
    }
}

/// Plugins' side of alerts: the kinds each declared, and what each device's
/// plugin last said is true of it.
#[derive(Debug, Clone, Default)]
pub struct PluginAlerts {
    /// By plugin id, from its capability manifest.
    pub kinds: BTreeMap<String, Vec<PluginAlertKind>>,
    /// How each plugin's last commands settled, oldest first: see
    /// [`crate::command_confirm`].
    pub commands:
        BTreeMap<String, std::collections::VecDeque<crate::command_confirm::CommandOutcome>>,
    /// By device id (a plugin's own id for its alerts about itself).
    pub reported: BTreeMap<String, Reported>,
    /// Plugins core runs that are down, by plugin id: exited, or running but
    /// not heard from. Starting again doesn't end it; being heard from does.
    pub down: BTreeMap<String, Down>,
    /// When each plugin lately stopped, to tell one that keeps stopping.
    pub drops: BTreeMap<String, Vec<DateTime<Utc>>>,
    /// Knocked off the broker lately, by plugin id: see [`crate::plugin_health`].
    pub knocked: BTreeMap<String, crate::plugin_health::Knocked>,
    /// When each plugin was last knocked off, kept past [`Self::knocked`]'s
    /// window: the plugin's own `connection_replaced` notice outlives the
    /// knock-offs by a heartbeat or so (see [`crate::plugin_health`]).
    pub last_knocked: BTreeMap<String, DateTime<Utc>>,
    /// What each plugin last said about itself, from its heartbeat.
    pub notices: BTreeMap<String, Vec<hc_types::plugin_notice::PluginNotice>>,
    /// Which running copies each plugin's heartbeats came from: see
    /// [`crate::plugin_identity`].
    pub instances: BTreeMap<String, crate::plugin_identity::Instances>,
    /// Plugins whose devices went quiet though commanded: see
    /// [`crate::plugin_silence`]. Worked out by core's plugin health watcher.
    pub silent: BTreeMap<String, crate::plugin_silence::Silent>,
    /// The last restart core made of each plugin for its health: see
    /// [`crate::plugin_remediation`].
    pub restarts: BTreeMap<String, crate::plugin_remediation::Restart>,
    /// The plugins homeCore runs itself (its `[[plugins]]`), so health can
    /// say whether homeCore restarts one or someone else has to.
    pub runs: std::collections::BTreeSet<String>,
    /// Plugins placed on a plugin runtime, with that runtime's name: the
    /// runtime starts and restarts those, so health says to look there.
    pub on_runtime: BTreeMap<String, String>,
    /// Plugins refused something that isn't theirs lately, by plugin id: see
    /// [`refusals`].
    pub refused: BTreeMap<String, Refusal>,
    /// Plugins someone stopped, until they start again. What one of these
    /// last reported no longer holds: see [`from_plugins`].
    pub stopped: std::collections::BTreeSet<String>,
}

/// A plugin refused something that isn't its own: the latest, and since when.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub since: DateTime<Utc>,
    pub last: DateTime<Utc>,
    pub what: String,
    pub owner: Option<String>,
    pub count: u64,
}

/// A plugin that is down: since when, and its last status ("offline",
/// "not_responding").
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Down {
    pub since: DateTime<Utc>,
    pub status: String,
    /// When it was last heard from again, for a plugin that keeps stopping:
    /// it is down still, until it has stayed up for [`PLUGIN_BACK_AFTER`].
    pub back: Option<DateTime<Utc>>,
}

impl Down {
    /// Down long enough to say so, and not back for good.
    pub fn is_down(&self, now: DateTime<Utc>) -> bool {
        let long = (now - self.since)
            .to_std()
            .is_ok_and(|e| e >= PLUGIN_DOWN_AFTER);
        let back = self
            .back
            .is_some_and(|b| (now - b).to_std().is_ok_and(|e| e >= PLUGIN_BACK_AFTER));
        long && !back
    }
}

/// One device's alerts, as its plugin last published them.
#[derive(Debug, Clone)]
pub struct Reported {
    pub plugin_id: String,
    pub alerts: Vec<PluginAlert>,
}

impl PluginAlerts {
    /// Take in a plugin event. Whether it changed anything.
    pub fn absorb(&mut self, e: &Event) -> bool {
        match e {
            Event::PluginRefused {
                timestamp,
                plugin_id,
                what,
                owner,
            } => {
                let r = self.refused.entry(plugin_id.clone()).or_insert(Refusal {
                    since: *timestamp,
                    last: *timestamp,
                    what: what.clone(),
                    owner: owner.clone(),
                    count: 0,
                });
                // After a quiet spell it is a new run of refusals.
                if timestamp.signed_duration_since(r.last) > REFUSED_FOR {
                    r.since = *timestamp;
                    r.count = 0;
                }
                r.last = *timestamp;
                r.what = what.clone();
                r.owner = owner.clone();
                r.count += 1;
                true
            }
            Event::PluginCapabilities {
                plugin_id,
                alert_kinds,
                ..
            } => {
                let before = self.kinds.get(plugin_id);
                if before.map(Vec::as_slice).unwrap_or_default() == alert_kinds.as_slice() {
                    return false;
                }
                if alert_kinds.is_empty() {
                    self.kinds.remove(plugin_id);
                } else {
                    self.kinds.insert(plugin_id.clone(), alert_kinds.clone());
                }
                true
            }
            Event::PluginAlerts {
                plugin_id,
                device_id,
                alerts,
                ..
            } => {
                let same = self
                    .reported
                    .get(device_id)
                    .is_some_and(|r| &r.plugin_id == plugin_id && &r.alerts == alerts);
                if same {
                    return false;
                }
                if alerts.is_empty() {
                    self.reported.remove(device_id);
                } else {
                    self.reported.insert(
                        device_id.clone(),
                        Reported {
                            plugin_id: plugin_id.clone(),
                            alerts: alerts.clone(),
                        },
                    );
                }
                true
            }
            Event::PluginHeartbeat {
                plugin_id,
                notices,
                instance,
                timestamp,
                stopping,
                ..
            } => {
                // A copy's last beat as it stops: it leaves, which can end a
                // duplicate. Its notices are no longer anybody's to hear.
                if *stopping {
                    return self
                        .instances
                        .get_mut(plugin_id)
                        .is_some_and(|i| i.leave(instance));
                }
                let new_copy = self
                    .instances
                    .entry(plugin_id.clone())
                    .or_default()
                    .beat(instance, *timestamp);
                if self
                    .notices
                    .get(plugin_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    == notices.as_slice()
                {
                    return new_copy;
                }
                if notices.is_empty() {
                    self.notices.remove(plugin_id);
                } else {
                    self.notices.insert(plugin_id.clone(), notices.clone());
                }
                true
            }
            Event::DeviceRemoved { device_id, .. } => self.reported.remove(device_id).is_some(),
            Event::PluginStatusChanged {
                plugin_id,
                status,
                timestamp,
                ..
            } => match status.as_str() {
                // Running again: what it reports counts once more.
                "starting" => self.stopped.remove(plugin_id),
                "offline" | "not_responding" => {
                    // A stop after being up (or the first) is counted: a
                    // plugin that starts, connects and dies every half
                    // minute was "back" each time it connected, never down
                    // for the minute an alert takes, and nobody was told.
                    let was_up = self.down.get(plugin_id).is_none_or(|d| d.back.is_some());
                    let drops = self.drops.entry(plugin_id.clone()).or_default();
                    if was_up {
                        drops.push(*timestamp);
                    }
                    drops.retain(|t| {
                        (*timestamp - *t)
                            .to_std()
                            .is_ok_and(|e| e <= PLUGIN_DROPS_WITHIN)
                    });
                    let since = match drops.first() {
                        Some(first) if drops.len() >= PLUGIN_DROPS_LOOP => *first,
                        _ => *timestamp,
                    };
                    let d = self.down.entry(plugin_id.clone()).or_insert(Down {
                        since,
                        status: status.clone(),
                        back: None,
                    });
                    d.status = status.clone();
                    d.back = None;
                    true
                }
                // Stopped by someone is not down; active is back, unless it
                // keeps stopping: then only staying up is (see `settle`).
                "active" => {
                    let restarted = self.stopped.remove(plugin_id);
                    let looping = self
                        .drops
                        .get(plugin_id)
                        .is_some_and(|d| d.len() >= PLUGIN_DROPS_LOOP);
                    let back = match self.down.get_mut(plugin_id) {
                        Some(d) if looping => {
                            d.back = Some(*timestamp);
                            true
                        }
                        Some(_) => self.down.remove(plugin_id).is_some(),
                        None => false,
                    };
                    back || restarted
                }
                // And what a stopped plugin last said no longer holds: its
                // notices, and its alerts. The alerts stayed for good: only
                // the plugin could clear a storm warning or a "bridge
                // unreachable" it had raised, and it was not running. They
                // are kept (the broker keeps them too, and gives them back
                // at any restart) but not shown until it runs again.
                "stopped" => {
                    self.drops.remove(plugin_id);
                    let down = self.down.remove(plugin_id).is_some();
                    let stopped = self.stopped.insert(plugin_id.clone());
                    self.notices.remove(plugin_id).is_some() || down || stopped
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Let go of plugins that kept stopping and have now stayed up.
    pub fn settle(&mut self, now: DateTime<Utc>) {
        let back = |d: &Down| {
            d.back
                .is_some_and(|b| (now - b).to_std().is_ok_and(|e| e >= PLUGIN_BACK_AFTER))
        };
        let gone: Vec<String> = self
            .down
            .iter()
            .filter(|(_, d)| back(d))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.down.remove(&id);
            self.drops.remove(&id);
        }
    }

    /// Who the broker has been knocking off lately, replacing what was held,
    /// and when each was last knocked off.
    /// Drop what was heard from `plugin_id`'s processes; whether anything
    /// was held. See [`AlertsHandle::forget_plugin`].
    pub fn forget(&mut self, plugin_id: &str) -> bool {
        let a = self.instances.remove(plugin_id).is_some();
        let b = self.notices.remove(plugin_id).is_some();
        let c = self.commands.remove(plugin_id).is_some();
        let d = self.silent.remove(plugin_id).is_some();
        let e = self.restarts.remove(plugin_id).is_some();
        a || b || c || d || e
    }

    pub fn record_knocked(&mut self, knocked: BTreeMap<String, crate::plugin_health::Knocked>) {
        for (id, k) in &knocked {
            let last = self.last_knocked.entry(id.clone()).or_insert(k.last);
            *last = (*last).max(k.last);
        }
        // Long past mattering: health looks back minutes, not hours.
        let now = Utc::now();
        self.last_knocked
            .retain(|_, at| now - *at < chrono::Duration::hours(1));
        self.knocked = knocked;
    }

    /// When a command to each plugin's devices last worked: see
    /// [`crate::command_confirm`].
    pub fn last_ok_commands(&self) -> BTreeMap<String, DateTime<Utc>> {
        self.commands
            .iter()
            .filter_map(|(id, log)| {
                let at = log.iter().filter(|o| o.ok).map(|o| o.at).max()?;
                Some((id.clone(), at))
            })
            .collect()
    }

    /// Every plugin homeCore knows of: the ones it runs, and any other heard
    /// from (one on a runtime elsewhere).
    pub fn known_ids(&self) -> impl Iterator<Item = &str> {
        self.runs
            .iter()
            .chain(self.instances.keys())
            .chain(self.kinds.keys())
            .map(String::as_str)
    }

    fn kind(&self, plugin_id: &str, topic: &str) -> Option<&PluginAlertKind> {
        self.kinds.get(plugin_id)?.iter().find(|k| k.topic == topic)
    }
}

impl AlertsHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Active alerts, most serious first, then newest.
    pub fn list(&self) -> Vec<Alert> {
        let mut out: Vec<Alert> = self
            .active
            .read()
            .map(|a| a.values().cloned().collect())
            .unwrap_or_default();
        out.sort_by(|a, b| {
            rank(a.severity)
                .cmp(&rank(b.severity))
                .then(b.raised_at.cmp(&a.raised_at))
        });
        out
    }

    /// Watch these automations (as written) for ones a removed device turned
    /// off: see [`automations_off`].
    pub fn watch_automations(&self, rules: Arc<crate::RuleSet>) {
        let _ = self.automations.set(rules);
        self.wake.notify_one();
    }

    /// Watch these ecosystem profiles for one in a plugin's instance: see
    /// [`crate::config_problems::profile_instance_problems`].
    pub fn watch_profiles(&self, profiles: Arc<crate::profiles::ProfileSet>) {
        // Set once; a second call (tests) keeps the first.
        let _ = self.profiles.set(profiles);
        self.wake.notify_one();
    }

    /// What loading `file` just left out, replacing what its last load did
    /// (empty: nothing). Wakes the engine if it changed. See
    /// [`crate::config_problems`].
    pub fn set_config_problems(
        &self,
        file: &str,
        problems: Vec<crate::config_problems::ConfigProblem>,
    ) {
        let changed = match self.config.write() {
            Ok(mut c) => {
                let before = c.get(file).cloned().unwrap_or_default();
                if problems.is_empty() {
                    c.remove(file);
                } else {
                    c.insert(file.to_string(), problems.clone());
                }
                before != problems
            }
            Err(_) => false,
        };
        if changed {
            self.wake.notify_one();
        }
    }

    /// Every config problem held, by file.
    pub fn list_config_problems(&self) -> Vec<crate::config_problems::ConfigProblem> {
        self.config
            .read()
            .map(|c| c.values().flatten().cloned().collect())
            .unwrap_or_default()
    }

    /// The time rules changed: work the alerts out again now.
    pub fn rules_changed(&self) {
        self.wake.notify_one();
    }

    /// Forget what was heard from a plugin's processes: which copies sent its
    /// heartbeats and how their connections went, what it last said of
    /// itself, and how its commands settled. For a plugin that is being
    /// uninstalled, or installed afresh: the next one under that id is a new
    /// program, and showed the old one's process id and connection counts
    /// until its own first heartbeat.
    pub fn forget_plugin(&self, plugin_id: &str) {
        let changed = match self.plugins.write() {
            Ok(mut p) => p.forget(plugin_id),
            Err(_) => false,
        };
        if changed {
            self.wake.notify_one();
        }
    }

    /// The plugins placed on a plugin runtime, each with its runtime's name.
    /// Wakes the engine if it changed.
    pub fn set_on_runtime(&self, on_runtime: BTreeMap<String, String>) {
        let changed = match self.plugins.write() {
            Ok(mut p) if p.on_runtime != on_runtime => {
                p.on_runtime = on_runtime;
                true
            }
            _ => false,
        };
        if changed {
            self.wake.notify_one();
        }
    }

    /// The plugins homeCore runs itself. Wakes the engine if it changed.
    pub fn set_runs(&self, runs: std::collections::BTreeSet<String>) {
        let changed = match self.plugins.write() {
            Ok(mut p) if p.runs != runs => {
                p.runs = runs;
                true
            }
            _ => false,
        };
        if changed {
            self.wake.notify_one();
        }
    }

    /// Who the broker has been knocking off lately, replacing what was held.
    /// Wakes the engine if it changed.
    pub fn set_knocked(&self, knocked: BTreeMap<String, crate::plugin_health::Knocked>) {
        let changed = match self.plugins.write() {
            Ok(mut p) if p.knocked != knocked => {
                p.record_knocked(knocked);
                true
            }
            _ => false,
        };
        if changed {
            self.wake.notify_one();
        }
    }

    /// The commands awaiting confirmation: see [`crate::command_confirm`].
    pub fn commands(&self) -> &crate::command_confirm::CommandConfirm {
        &self.commands
    }

    /// The plugins whose devices went quiet though commanded, replacing what
    /// was held: see [`crate::plugin_silence`]. Wakes the engine if it changed.
    pub fn set_silent(&self, silent: BTreeMap<String, crate::plugin_silence::Silent>) {
        let changed = match self.plugins.write() {
            Ok(mut p) if p.silent != silent => {
                p.silent = silent;
                true
            }
            _ => false,
        };
        if changed {
            self.wake.notify_one();
        }
    }

    /// Core restarted `plugin_id` for its health: see [`crate::plugin_remediation`].
    pub fn record_restart(&self, plugin_id: &str, restart: crate::plugin_remediation::Restart) {
        if let Ok(mut p) = self.plugins.write() {
            p.restarts.insert(plugin_id.to_string(), restart);
        }
        self.wake.notify_one();
    }

    /// When a command to each plugin's devices was last confirmed (a change
    /// on the device or a reply from the plugin): word back from its devices
    /// for [`crate::plugin_silence`].
    pub fn last_ok_commands(&self) -> BTreeMap<String, DateTime<Utc>> {
        self.plugins
            .read()
            .map(|p| p.last_ok_commands())
            .unwrap_or_default()
    }

    /// When each plugin last sent a heartbeat.
    pub fn last_heartbeats(&self) -> BTreeMap<String, DateTime<Utc>> {
        self.plugins
            .read()
            .map(|p| {
                p.instances
                    .iter()
                    .filter_map(|(id, i)| Some((id.clone(), i.last_heartbeat?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// What a plugin's heartbeats said about which copy sent them.
    pub fn plugin_instances(&self, plugin_id: &str) -> Option<crate::plugin_identity::Instances> {
        self.plugins.read().ok()?.instances.get(plugin_id).cloned()
    }

    /// A plugin's health now: see [`crate::plugin_health`].
    pub fn plugin_health(&self, plugin_id: &str) -> crate::plugin_health::PluginHealth {
        self.plugins
            .read()
            .map(|p| crate::plugin_health::health(plugin_id, &p, Utc::now()))
            .unwrap_or_else(|_| crate::plugin_health::PluginHealth::ok())
    }

    /// Every plugin that isn't ok, with its health: see
    /// [`crate::plugin_health::all_unwell`].
    pub fn unwell_plugins(&self) -> BTreeMap<String, crate::plugin_health::PluginHealth> {
        self.plugins
            .read()
            .map(|p| crate::plugin_health::all_unwell(&p, Utc::now()))
            .unwrap_or_default()
    }

    /// The restarts core made for plugins' health that are still shown (the
    /// last [`crate::plugin_remediation::SHOWN_FOR`]), by plugin id, with
    /// whether they worked.
    pub fn recent_restarts(&self) -> BTreeMap<String, crate::plugin_remediation::Remediation> {
        let now = Utc::now();
        self.plugins
            .read()
            .map(|p| {
                p.restarts
                    .iter()
                    .filter_map(|(id, r)| {
                        Some((id.clone(), r.remediation(p.knocked.get(id), now)?))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The house's `[alerts]` channel, where the built-in kinds (and plugin
    /// kinds declared `notify_by_default`) are sent; None if unset.
    pub fn notify_channel(&self) -> Option<String> {
        self.notify_channel
            .get()
            .cloned()
            .flatten()
            .filter(|c| !c.trim().is_empty())
    }

    pub fn plugin_kinds(&self) -> BTreeMap<String, Vec<PluginAlertKind>> {
        self.plugins
            .read()
            .map(|p| p.kinds.clone())
            .unwrap_or_default()
    }

    /// Take in a plugin event; true when it changed what plugins say.
    pub fn absorb(&self, e: &Event) -> bool {
        self.plugins.write().is_ok_and(|mut p| p.absorb(e))
    }

    /// Put these alerts in place as the active set — for tests of what acts
    /// on alerts, which have no engine to raise them.
    #[doc(hidden)]
    pub fn set_active_for_test(&self, alerts: impl IntoIterator<Item = Alert>) {
        if let Ok(mut a) = self.active.write() {
            *a = alerts.into_iter().map(|x| (x.id.clone(), x)).collect();
        }
    }

    /// One active alert.
    pub fn get(&self, id: &str) -> Option<Alert> {
        self.active.read().ok()?.get(id).cloned()
    }

    /// Mark an active alert seen. The alert as it now is, or None when no
    /// such alert is active. Acknowledging it again keeps the first.
    pub fn acknowledge(&self, id: &str, by: &str) -> Option<Alert> {
        let mut active = self.active.write().ok()?;
        let alert = active.get_mut(id)?;
        if alert.acknowledged.is_none() {
            let ack = Acknowledged {
                by: by.to_string(),
                at: Utc::now(),
            };
            if let Ok(mut acks) = self.acks.write() {
                acks.insert(id.to_string(), ack.clone());
            }
            alert.acknowledged = Some(ack);
        }
        Some(alert.clone())
    }
}

/// Where new alerts are sent, besides a rule's own channel.
#[derive(Clone, Default)]
pub struct AlertNotify {
    pub service: Option<Arc<NotificationService>>,
    /// For the built-in kinds other than a low battery.
    pub channel: Option<String>,
    /// Where the alerts already standing are noted, so a restart doesn't
    /// send them again.
    pub sent_file: Option<std::path::PathBuf>,
}

/// After a start, how long alerts noted as standing are kept though not seen
/// yet: a plugin's alerts come back only once it has started and reported.
const STANDING_GRACE: Duration = Duration::from_secs(300);

/// The alerts standing, each with when it was raised (unknown for one noted
/// by a homeCore that kept only the ids, until it is seen again).
type Standing = BTreeMap<String, Option<DateTime<Utc>>>;

/// The counts in progress: an offline device not yet offline long enough,
/// or an alert rule's "for N minutes" not yet run out, each under the id its
/// alert will have (`offline:<device>`, `rule:<rule>:<device>`) with when the
/// count began.
type Counting = BTreeMap<String, DateTime<Utc>>;

/// What the engine notes on disk for the run after this one.
#[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Note {
    /// The alerts standing: not sent again, and they keep their age.
    standing: Standing,
    /// The counts still running. Only raised alerts were noted, so a count
    /// that was running when homeCore stopped began again at the start:
    /// "above 30 for 20 minutes", 15 minutes in, was raised 20 minutes after
    /// the restart instead of 5.
    #[serde(default)]
    counting: Counting,
}

/// The note as written: now the standing alerts and the counts in progress;
/// before that each alert's id with when it was raised; and first the ids
/// alone. All three still read. (No alert id is `standing` or `counting`,
/// and those hold objects, not times, so the forms can't be mistaken.)
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StandingNote {
    Timed(Standing),
    Counting(Note),
    Ids(std::collections::BTreeSet<String>),
}

/// The alerts noted as standing by an earlier run, and the counts it had
/// running.
fn read_standing(path: &std::path::Path) -> Note {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(StandingNote::Timed(standing)) => Note {
                standing,
                counting: Counting::new(),
            },
            Ok(StandingNote::Counting(note)) => note,
            Ok(StandingNote::Ids(ids)) => Note {
                standing: ids.into_iter().map(|id| (id, None)).collect(),
                counting: Counting::new(),
            },
            Err(e) => {
                warn!(file = %path.display(), error = %e, "The note of alerts already sent ({}) can't be read: {e}. Alerts still standing from before this start may be sent once more and count their age from this start, and a wait that was running (\"for N minutes\", offline) begins again; the note is rewritten at the next change", path.display());
                Default::default()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => {
            warn!(file = %path.display(), error = %e, "Could not read the note of alerts already sent ({}): {e}. Alerts still standing from before this start may be sent once more and count their age from this start, and a wait that was running (\"for N minutes\", offline) begins again", path.display());
            Default::default()
        }
    }
}

fn rank(s: AlertSeverity) -> u8 {
    match s {
        AlertSeverity::Critical => 0,
        AlertSeverity::Error => 1,
        AlertSeverity::Warning => 2,
        AlertSeverity::Info => 3,
    }
}

/// What the engine remembers between passes that the store doesn't.
#[derive(Default)]
pub struct Memory {
    /// When each device was first seen offline.
    offline_since: HashMap<String, DateTime<Utc>>,
    /// When a rule's state was first seen on a device whose attribute has no
    /// change time recorded.
    held_since: HashMap<String, DateTime<Utc>>,
}

impl Memory {
    /// What the run before this one remembered, as far as its note of
    /// standing alerts says: since when each offline device was offline, and
    /// since when each alert rule's state held. Both began again at every
    /// start, so a device offline since yesterday read "offline for 2
    /// minutes" after a restart, and its alert went away for those minutes.
    /// An entry whose device is back, or whose state no longer holds, is
    /// dropped by the first pass like any other.
    ///
    /// `counting` is the same for the waits that had not run out: only
    /// raised alerts were remembered, so a device offline for 4 minutes, or
    /// a reading over its line for 15 of its 20, counted from nothing after
    /// a restart and its alert came that much late. A count is taken over a
    /// raised time for the same id: it is the later of the two (the alert
    /// cleared and its state came back before homeCore stopped).
    ///
    /// Not covered: what happened while homeCore was down. A reading that
    /// went back under its line and over again in that time, or a device
    /// that came back and dropped again, keeps the start from before, so
    /// its alert can come early by up to the wait. homeCore can't tell that
    /// from a state that held throughout; a state that no longer holds at
    /// the first pass is dropped, and counts afresh if it returns.
    fn remembered(
        raised: &BTreeMap<String, DateTime<Utc>>,
        counting: &Counting,
        now: DateTime<Utc>,
    ) -> Self {
        let mut memory = Self::default();
        // A count that began after now (the clock was set back) would not
        // run out until that time came round again, plus the wait.
        let counting = counting.iter().filter(|(id, at)| {
            let sound = **at <= now;
            if !sound {
                warn!(alert = %id, began = %at, "The count noted for alert {id} began at {at}, which is after the time now (was the clock set back?). It is not used: the wait for this alert counts from this start");
            }
            sound
        });
        for (id, at) in raised.iter().chain(counting) {
            if let Some(device_id) = id
                .strip_prefix(AlertKind::Offline.as_str())
                .and_then(|rest| rest.strip_prefix(':'))
            {
                memory.offline_since.insert(device_id.to_string(), *at);
            } else if id.starts_with("rule:") {
                memory.held_since.insert(id.clone(), *at);
            }
        }
        memory
    }

    /// The counts running that have raised nothing yet, for the note: each
    /// under its alert's id, with when it began. `raised` is what the note
    /// holds as standing from this pass; those carry their own time.
    fn counting(&self, raised: &BTreeMap<String, Alert>) -> Counting {
        let offline = self
            .offline_since
            .iter()
            .map(|(device_id, at)| (format!("{}:{device_id}", AlertKind::Offline.as_str()), *at));
        let held = self.held_since.iter().map(|(id, at)| (id.clone(), *at));
        offline
            .chain(held)
            .filter(|(id, _)| !raised.contains_key(id))
            .collect()
    }
}

/// Give an alert standing since before this start the time it was raised
/// then, the first time it is seen again, when nothing better is known: its
/// time fell to `now`, as it does for a plugin alert that carries no `since`.
/// Those began again at every start, so the alert showed as new and "active
/// for 30 minutes" ran once more half an hour after each restart. A time
/// that comes from the device or the plugin is left alone: it is the truth,
/// and may be later than the note's if the alert ended and began again while
/// homeCore was down. Each remembered time is used once: an alert that
/// clears and comes back in this run is a new one.
fn restore_raised(
    after: &mut BTreeMap<String, Alert>,
    before: &BTreeMap<String, Alert>,
    raised: &mut BTreeMap<String, DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    if raised.is_empty() {
        return;
    }
    for (id, alert) in after.iter_mut() {
        if before.contains_key(id) {
            continue;
        }
        if let Some(at) = raised.remove(id) {
            if alert.raised_at == now && at < now {
                alert.raised_at = at;
            }
        }
    }
}

/// Start the engine. It reads the store, so it needs nothing from before it
/// started; it listens to the bus only to know when to look again.
pub fn spawn(
    pub_bus: EventBus,
    state: StateStore,
    handle: AlertsHandle,
    battery: Option<watch::Receiver<BatteryConfig>>,
    notify: AlertNotify,
) {
    tokio::spawn(run(pub_bus, state, handle, battery, notify));
}

async fn run(
    pub_bus: EventBus,
    state: StateStore,
    handle: AlertsHandle,
    battery: Option<watch::Receiver<BatteryConfig>>,
    notify: AlertNotify,
) {
    info!("Alerts starting: device, battery and plugin alerts are checked on every change and every {} s", TICK.as_secs());
    // Set once, here; a second engine on the same handle (tests) keeps the first.
    let _ = handle.notify_channel.set(notify.channel.clone());
    let mut rx = pub_bus.subscribe();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Automations a removed device turned off, as of an edit count.
    let mut off_seen: Option<(u64, Vec<RuleOff>)> = None;
    let mut primed = false;
    // Alerts already standing, from this run or the one before. Only the
    // first look after a start was held back, so anything that took longer
    // to come back (a plugin's alerts, "open for 10 minutes") was sent again
    // at every restart.
    let started = tokio::time::Instant::now();
    let Note {
        mut standing,
        mut counting,
    } = notify
        .sent_file
        .as_deref()
        .map(read_standing)
        .unwrap_or_default();
    // When each of those was raised, for the first time it is seen again:
    // kept as long as the alerts themselves are (`STANDING_GRACE`).
    let mut raised: BTreeMap<String, DateTime<Utc>> = standing
        .iter()
        .filter_map(|(id, at)| Some((id.clone(), (*at)?)))
        .collect();
    let mut memory = Memory::remembered(&raised, &counting, Utc::now());
    let (outbox, inbox) = tokio::sync::mpsc::unbounded_channel::<Outgoing>();
    if let Some(svc) = notify.service.clone() {
        tokio::spawn(sender(svc, inbox));
    }
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = handle.wake.notified() => {}
            event = rx.recv() => match event {
                Ok(e) if handle.absorb(&e) || relevant(&e) => {
                    tokio::time::sleep(SETTLE).await;
                    // Whatever else arrived meanwhile is covered by this pass
                    // — but what plugins said must still be taken in.
                    while let Ok(e) = rx.try_recv() {
                        handle.absorb(&e);
                    }
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(missed = n, "Alerts fell behind the event bus and missed {n} events; plugin alerts among them are lost, device alerts are checked again now");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    info!("Alerts stopped: the event bus closed (homeCore is shutting down)");
                    return;
                }
            },
        }

        let devices = match state.list_devices().await {
            Ok(d) => d,
            Err(e) => {
                warn!(error = %e, "Alerts could not read the devices from the state store: {e}. Alerts are not updated this time; the next change or tick tries again");
                continue;
            }
        };
        // Going on with no rules cleared every rule's alert, and announced
        // each as cleared, on one failed read.
        let rules = match state.list_alert_rules().await {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "Alerts could not read the alert rules: {e}. Alerts are not updated this time; the next change or tick tries again");
                continue;
            }
        };
        let cfg = battery
            .as_ref()
            .map(|b| b.borrow().clone())
            .unwrap_or_default();
        let ignores = state.list_alert_ignores().await.unwrap_or_else(|e| {
            warn!(error = %e, "Alerts could not read the ignored alerts list: {e}. This check ignores nothing, so ignored alerts may show until the next check");
            Vec::new()
        });
        let topics = state.list_alert_topic_settings().await.unwrap_or_else(|e| {
            warn!(error = %e, "Alerts could not read the plugin alert settings: {e}. This check uses each plugin's defaults");
            Vec::new()
        });
        let before = handle.active.read().map(|a| a.clone()).unwrap_or_default();
        let now = Utc::now();
        let mut after = desired(
            &devices,
            &rules,
            &before,
            now,
            hc_time::now_local().time(),
            &cfg,
            &mut memory,
        );
        if let Ok(mut p) = handle.plugins.write() {
            p.settle(now);
        }
        let plugins = handle.plugins.read().map(|p| p.clone()).unwrap_or_default();
        after.extend(from_plugins(&devices, &plugins, &topics, &before, now));
        after.extend(plugins_down(&plugins.down, &before, now));
        after.extend(crate::plugin_health::alerts(&plugins, &before, now));
        after.extend(refusals(&plugins.refused, now));
        if let Ok(config) = handle.config.read() {
            after.extend(crate::config_problems::alerts(&config, &before, now));
        }
        if let Some(profiles) = handle.profiles.get() {
            let files = profiles.files();
            if !files.is_empty() {
                let problems =
                    crate::config_problems::profile_instance_problems(&files, plugins.known_ids());
                if !problems.is_empty() {
                    let by_file = BTreeMap::from([(String::new(), problems)]);
                    after.extend(crate::config_problems::alerts(&by_file, &before, now));
                }
            }
        }
        if let Some(automations) = handle.automations.get() {
            // Which automations a removed device turned off changes only when
            // the automations do: look again only after an edit, not on
            // every pass (a pass runs after any device report).
            let edits = automations.edits();
            if off_seen.as_ref().is_none_or(|(at, _)| *at != edits) {
                off_seen = Some((edits, rules_off(&automations.read().await)));
            }
            if let Some((_, off)) = &off_seen {
                after.extend(alerts_for_rules_off(off, &before, now));
            }
        }
        if started.elapsed() >= STANDING_GRACE {
            raised.clear();
        }
        restore_raised(&mut after, &before, &mut raised, now);
        let unhidden: std::collections::BTreeSet<String> = after.keys().cloned().collect();
        unignored(&mut after, &ignores, now);
        if let Ok(mut acks) = handle.acks.write() {
            acks.retain(|id, _| after.contains_key(id));
            for (id, alert) in after.iter_mut() {
                alert.acknowledged = acks.get(id).cloned();
            }
        }

        // What to send is decided here; the sending is the sender's, after
        // the alerts are published and stored below. Sent from this loop, a
        // provider that did not answer held everything behind it: the alerts
        // page stayed empty and "on a leak, close the valve" ran when the
        // provider's timeout ran out, minutes late.
        if primed {
            for alert in after
                .values()
                .filter(|a| !before.contains_key(&a.id) && !standing.contains_key(&a.id))
            {
                if let Some(out) = outgoing(&notify, &rules, &topics, &plugins, alert) {
                    let _ = outbox.send(out);
                }
            }
        }
        primed = true;
        // An alert standing since before this start is not a new one to an
        // automation either. Each was announced as new at every start, so
        // "on a leak alert, announce it" ran again whenever homeCore
        // restarted with the leak still there. Clients still get the event.
        let stood: std::collections::BTreeSet<&String> = after
            .keys()
            .filter(|id| !before.contains_key(*id) && standing.contains_key(*id))
            .collect();
        let stood: std::collections::BTreeSet<String> = stood.into_iter().cloned().collect();
        // Each with when it was raised, so the run after this one can show
        // the same age and count "active for" from the same moment.
        let mut now_standing: Standing = after
            .iter()
            .map(|(id, a)| (id.clone(), Some(a.raised_at)))
            .collect();
        if started.elapsed() < STANDING_GRACE {
            for (id, at) in &standing {
                now_standing.entry(id.clone()).or_insert(*at);
            }
        }
        // And the waits still running, so the next run goes on counting
        // from where they began. This is the alerts engine's own pass, not
        // the path from an event to an automation, and the note is written
        // only when a count begins or ends or an alert comes or goes: a
        // count's start does not move while it runs.
        let now_counting = memory.counting(&after);
        if now_standing != standing || now_counting != counting {
            standing = now_standing;
            counting = now_counting;
            if let Some(path) = &notify.sent_file {
                let written = serde_json::to_string(&Note {
                    standing: standing.clone(),
                    counting: counting.clone(),
                })
                .map_err(std::io::Error::other)
                .and_then(|text| std::fs::write(path, text));
                if let Err(e) = written {
                    warn!(file = %path.display(), error = %e, "Could not note the alerts already sent in {}: {e}. Alerts are unaffected now; after a restart, ones still standing may be sent once more and a wait that was running begins again. Written again at the next change", path.display());
                }
            }
        }

        for (id, alert) in &after {
            if before.get(id) != Some(alert) {
                let _ = pub_bus.publish(Event::AlertRaised {
                    timestamp: now,
                    alert: alert.clone(),
                    update: before.contains_key(id) || stood.contains(id),
                });
            }
        }
        for (id, alert) in &before {
            if !after.contains_key(id) {
                let _ = pub_bus.publish(Event::AlertCleared {
                    timestamp: now,
                    alert_id: id.clone(),
                    device_id: alert.device_id.clone(),
                    alert: Some(Box::new(alert.clone())),
                    reason: hidden_why(alert, &unhidden, &rules).map(str::to_string),
                });
            }
        }
        if let Ok(mut active) = handle.active.write() {
            *active = after;
        }
    }
}

/// Why an alert left the list though its condition did not end, if that is
/// what happened: it is still wanted but ignored, or its alert rule is off
/// or gone.
fn hidden_why(
    alert: &Alert,
    unhidden: &std::collections::BTreeSet<String>,
    rules: &[AlertRule],
) -> Option<&'static str> {
    if unhidden.contains(&alert.id) {
        return Some("ignored");
    }
    let rule = alert.rule_id.as_deref()?;
    (!rules.iter().any(|r| r.id == rule && r.enabled)).then_some("rule_off")
}

/// Leave out what a person chose not to see.
pub fn unignored(
    alerts: &mut BTreeMap<String, Alert>,
    ignores: &[AlertIgnore],
    now: DateTime<Utc>,
) {
    alerts.retain(|_, a| !ignores.iter().any(|i| i.covers(a, now)));
}

/// The channel a new alert goes to, if any. `plugin_default` is whether the
/// plugin declared the alert's kind `notify_by_default`.
pub fn channel_for<'a>(
    alert: &Alert,
    rules: &'a [AlertRule],
    topics: &'a [AlertTopicSetting],
    builtin: Option<&'a str>,
    plugin_default: bool,
) -> Option<&'a str> {
    // A quiet kind is listed, never sent.
    if alert.quiet {
        return None;
    }
    match alert.kind {
        // Where someone chose to send it (`none`: nowhere). Otherwise a
        // plugin's news is not the house's `[alerts]` channel's business,
        // unless the plugin says its kind must be heard.
        AlertKind::Plugin => match topics
            .iter()
            .find(|t| {
                Some(t.plugin_id.as_str()) == alert.plugin_id.as_deref()
                    && Some(t.topic.as_str()) == alert.topic.as_deref()
            })
            .and_then(|t| t.notify.as_deref())
        {
            Some(NOTIFY_NONE) => None,
            Some(chosen) => Some(chosen),
            None if plugin_default => builtin,
            None => None,
        },
        AlertKind::Rule => rules
            .iter()
            .find(|r| Some(r.id.as_str()) == alert.rule_id.as_deref())
            .and_then(|r| r.notify.as_deref()),
        // `[battery]` has its own notification.
        AlertKind::LowBattery => None,
        _ => builtin,
    }
    .filter(|c| !c.trim().is_empty())
}

/// One alert on its way to a notification channel.
struct Outgoing {
    alert_id: String,
    channel: String,
    title: &'static str,
    message: String,
}

/// The notification a new alert calls for, if any.
fn outgoing(
    notify: &AlertNotify,
    rules: &[AlertRule],
    topics: &[AlertTopicSetting],
    plugins: &PluginAlerts,
    alert: &Alert,
) -> Option<Outgoing> {
    notify.service.as_ref()?;
    let plugin_default = match (alert.plugin_id.as_deref(), alert.topic.as_deref()) {
        (Some(p), Some(t)) => plugins.kind(p, t).is_some_and(|k| k.notify_by_default),
        _ => false,
    };
    let channel = channel_for(
        alert,
        rules,
        topics,
        notify.channel.as_deref(),
        plugin_default,
    )?;
    let title = match alert.severity {
        AlertSeverity::Critical => "Alert",
        AlertSeverity::Info => "For your information",
        _ => "Needs attention",
    };
    Some(Outgoing {
        alert_id: alert.id.clone(),
        channel: channel.to_string(),
        title,
        message: alert.message.clone(),
    })
}

/// How long to wait before each further try at sending an alert.
const SEND_RETRY_WAITS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(30)];

/// Sends alerts, in the order they were raised, apart from the engine's
/// loop. A send that fails is tried again twice: a provider's hiccup used to
/// lose the one message about a leak.
async fn sender(
    svc: Arc<NotificationService>,
    mut inbox: tokio::sync::mpsc::UnboundedReceiver<Outgoing>,
) {
    while let Some(out) = inbox.recv().await {
        let Outgoing {
            alert_id,
            channel,
            title,
            message,
        } = out;
        let tries = SEND_RETRY_WAITS.len() + 1;
        for attempt in 1..=tries {
            match svc.notify(&channel, title, &message).await {
                Ok(()) => break,
                Err(e) if attempt < tries => {
                    let wait = SEND_RETRY_WAITS[attempt - 1];
                    warn!(channel, alert = %alert_id, error = %e, attempt, "Could not send alert {alert_id} to notification channel {channel} (try {attempt} of {tries}): {e}. The alert is on the alerts page; sending is tried again in {} s", wait.as_secs());
                    tokio::time::sleep(wait).await;
                }
                Err(e) => {
                    warn!(channel, alert = %alert_id, error = %e, "Could not send alert {alert_id} to notification channel {channel} after {tries} tries: {e}. The alert stays on the alerts page; it is not sent again. Check the channel under Settings and its provider");
                }
            }
        }
    }
}

/// An alert for each plugin down for [`PLUGIN_DOWN_AFTER`]: an offline alert
/// whose subject is the plugin, so it goes where offline alerts go.
pub fn plugins_down(
    down: &BTreeMap<String, Down>,
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    down.iter()
        .filter(|(_, d)| d.is_down(now))
        .map(|(id, d)| {
            let name = plugin_name(id);
            let reason = if d.status == "not_responding" {
                "Started, but hasn't connected to homeCore. homeCore keeps restarting it; its log says why."
            } else {
                "Keeps stopping. homeCore keeps restarting it; its log says why."
            };
            let alert_id = format!("offline:{id}");
            let alert = Alert {
                raised_at: active.get(&alert_id).map_or(d.since, |a| a.raised_at),
                id: alert_id,
                kind: AlertKind::Offline,
                device_id: id.clone(),
                rule_id: None,
                message: format!("{name} isn't running: {}", lower_first(reason)),
                reason: reason.to_string(),
                severity: AlertSeverity::Error,
                acknowledged: None,
                plugin_id: Some(id.clone()),
                topic: Some("not_running".into()),
                key: None,
                action: None,
                device_plugin_id: Some(id.clone()),
                quiet: false,
            };
            (alert.id.clone(), alert)
        })
        .collect()
}

/// Events that can change what is alarming. The engine's own are not.
fn relevant(e: &Event) -> bool {
    matches!(
        e,
        Event::DeviceStateChanged { .. }
            | Event::DeviceAvailabilityChanged { .. }
            | Event::DeviceAdded { .. }
            | Event::DeviceRemoved { .. }
            | Event::DeviceMetadataChanged { .. }
            | Event::DeviceNameChanged { .. }
    )
}

/// Every alert the house's state calls for now. `active` is the set from
/// the last pass: an alert still called for keeps when it was raised, and a
/// low battery stays low until it has recovered past the band.
pub fn desired(
    devices: &[DeviceState],
    rules: &[AlertRule],
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
    local: NaiveTime,
    battery: &BatteryConfig,
    memory: &mut Memory,
) -> BTreeMap<String, Alert> {
    let mut out = BTreeMap::new();
    let mut add = |mut alert: Alert| {
        if let Some(was) = active.get(&alert.id) {
            alert.raised_at = was.raised_at;
        }
        out.insert(alert.id.clone(), alert);
    };
    let since = |d: &DeviceState, attr: &str| d.attributes_changed_at.get(attr).copied();

    for d in devices {
        let id = &d.device_id;
        let name = d.effective_name();
        let built_in =
            |kind: AlertKind, severity, reason: String, at: Option<DateTime<Utc>>| Alert {
                id: format!("{}:{id}", kind.as_str()),
                kind,
                device_id: id.clone(),
                rule_id: None,
                message: format!("{name}: {}", lower_first(&reason)),
                reason,
                severity,
                raised_at: at.unwrap_or(now),
                acknowledged: None,
                plugin_id: None,
                topic: None,
                key: None,
                action: None,
                device_plugin_id: Some(d.plugin_id.clone()),
                quiet: false,
            };

        // ---- offline ----
        if d.available {
            memory.offline_since.remove(id);
        } else {
            let from = *memory.offline_since.entry(id.clone()).or_insert(now);
            if now.signed_duration_since(from).to_std().unwrap_or_default() >= OFFLINE_AFTER {
                add(Alert {
                    message: format!("{name} is offline"),
                    ..built_in(
                        AlertKind::Offline,
                        AlertSeverity::Warning,
                        "Offline".into(),
                        Some(from),
                    )
                });
            }
        }

        // ---- wet, smoke, jammed ----
        if let Some(attr) = first_true(d, &["water_detected", "leak", "wet"]) {
            add(built_in(
                AlertKind::Wet,
                AlertSeverity::Critical,
                "Wet".into(),
                since(d, attr),
            ));
        }
        if let Some(attr) = first_true(d, &["smoke", "smoke_detected"]) {
            add(built_in(
                AlertKind::Smoke,
                AlertSeverity::Critical,
                "Smoke".into(),
                since(d, attr),
            ));
        }
        if let Some(attr) = first_true(d, &["co_detected"]) {
            add(built_in(
                AlertKind::CarbonMonoxide,
                AlertSeverity::Critical,
                "Carbon monoxide".into(),
                since(d, attr),
            ));
        }
        let jammed = d.attributes.get("jammed") == Some(&Value::Bool(true))
            || d.attributes
                .get("last_alert")
                .and_then(Value::as_str)
                .is_some_and(|s| s.to_ascii_lowercase().contains("jam"));
        if jammed {
            add(Alert {
                message: format!("{name} is jammed"),
                ..built_in(
                    AlertKind::Jammed,
                    AlertSeverity::Critical,
                    "Jammed".into(),
                    since(d, "last_alert").or(since(d, "jammed")),
                )
            });
        }

        // ---- low battery, with the battery watcher's thresholds ----
        let pct = ["battery_pct", "battery", "battery_level"]
            .iter()
            .find_map(|k| d.attributes.get(*k).and_then(Value::as_f64));
        let flagged = d.attributes.get("battery_low") == Some(&Value::Bool(true));
        let was_low = active.contains_key(&format!("low_battery:{id}"));
        let low = flagged
            || pct.is_some_and(|p| {
                p <= battery.threshold_pct
                    || (was_low && p < battery.threshold_pct + battery.recover_band_pct)
            });
        if low {
            let reason = match pct {
                Some(p) => format!("Battery low ({}%)", p.round()),
                None => "Battery low".into(),
            };
            add(built_in(
                AlertKind::LowBattery,
                AlertSeverity::Warning,
                reason,
                since(d, "battery_low").or(since(d, "battery")),
            ));
        }
    }

    // ---- time rules ----
    let by_id: HashMap<&str, &DeviceState> =
        devices.iter().map(|d| (d.device_id.as_str(), d)).collect();
    // What is held now. A first-seen time kept for a rule that was then
    // turned off (or whose device went away) was still there when it came
    // back: "above 30 for 10 minutes" raised at once, on a time from before.
    let mut holding: std::collections::HashSet<String> = std::collections::HashSet::new();
    for rule in rules.iter().filter(|r| r.enabled) {
        for device_id in &rule.device_ids {
            let Some(d) = by_id.get(device_id.as_str()) else {
                continue;
            };
            let id = format!("rule:{}:{device_id}", rule.id);
            let matches = d
                .attributes
                .get(&rule.attribute)
                .is_some_and(|v| rule.matches(v));
            if !matches {
                memory.held_since.remove(&id);
                continue;
            }
            // An attribute's change time says when it became the value, which
            // is when "is" began — but a temperature above a line changes
            // while staying above it, so the rest count from when this
            // engine first saw it so.
            let changed = match rule.op {
                AlertOp::Eq => since(d, &rule.attribute),
                _ => None,
            };
            holding.insert(id.clone());
            let from =
                changed.unwrap_or_else(|| *memory.held_since.entry(id.clone()).or_insert(now));
            let held = rule
                .for_minutes
                .is_none_or(|m| now.signed_duration_since(from).num_seconds() >= i64::from(m) * 60);
            if !held || !rule.in_window(local) || !rule.in_mode(mode_is_on(rule, &by_id)) {
                continue;
            }
            let reason = rule.describe_in(crate::household::temperature_unit());
            add(Alert {
                id,
                kind: AlertKind::Rule,
                device_id: device_id.clone(),
                rule_id: Some(rule.id.clone()),
                message: format!("{} {}", d.effective_name(), lower_first(&reason)),
                reason,
                severity: rule.severity,
                raised_at: from,
                acknowledged: None,
                plugin_id: None,
                topic: None,
                key: None,
                action: None,
                device_plugin_id: Some(d.plugin_id.clone()),
                quiet: false,
            });
        }
    }
    memory.held_since.retain(|id, _| holding.contains(id));
    memory
        .offline_since
        .retain(|id, _| by_id.contains_key(id.as_str()));
    out
}

/// What a rule's mode says now: on, off, or None when the rule names no mode
/// or the mode's device is gone.
fn mode_is_on(rule: &AlertRule, by_id: &HashMap<&str, &DeviceState>) -> Option<bool> {
    let mode = rule.mode.as_deref()?;
    by_id.get(mode)?.attributes.get("on")?.as_bool()
}

/// What trying a rule against one of its devices found.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RuleTry {
    pub device_id: String,
    /// The device's name, or None when the house has no such device.
    pub name: Option<String>,
    /// `raises`: it would be an alert now. `waiting`: the state counts but
    /// has not lasted `for_minutes` yet. `outside`: the state counts but the
    /// time of day or the mode rules it out. `no`: the state doesn't count.
    /// `missing`: no such device.
    pub outcome: &'static str,
    /// The device's value for the rule's attribute, as it is now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    /// With `waiting`: how many minutes are left, when homeCore can tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes_left: Option<i64>,
    /// With `outside`: `time`, `mode` or `time and mode`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<&'static str>,
}

/// Try a rule, saved or not, against the house as it is, raising nothing:
/// one answer per device it names. A rule that is off is tried as if on.
/// How long a state has lasted is known when the rule compares for equality
/// (the attribute's change time); a reading above or below a line is counted
/// from now, as the engine would for one it has just seen.
pub fn try_rule(
    rule: &AlertRule,
    devices: &[DeviceState],
    now: DateTime<Utc>,
    local: NaiveTime,
) -> Vec<RuleTry> {
    let by_id: HashMap<&str, &DeviceState> =
        devices.iter().map(|d| (d.device_id.as_str(), d)).collect();
    let in_window = rule.in_window(local);
    let in_mode = rule.in_mode(mode_is_on(rule, &by_id));
    rule.device_ids
        .iter()
        .map(|device_id| {
            let Some(d) = by_id.get(device_id.as_str()) else {
                return RuleTry {
                    device_id: device_id.clone(),
                    name: None,
                    outcome: "missing",
                    value: None,
                    minutes_left: None,
                    why: None,
                };
            };
            let value = d.attributes.get(&rule.attribute).cloned();
            let mut out = RuleTry {
                device_id: device_id.clone(),
                name: Some(d.effective_name().to_string()),
                outcome: "no",
                value: value.clone(),
                minutes_left: None,
                why: None,
            };
            if !value.as_ref().is_some_and(|v| rule.matches(v)) {
                return out;
            }
            if !in_window || !in_mode {
                out.outcome = "outside";
                out.why = Some(match (in_window, in_mode) {
                    (false, false) => "time and mode",
                    (false, true) => "time",
                    _ => "mode",
                });
                return out;
            }
            let from = match rule.op {
                AlertOp::Eq => d
                    .attributes_changed_at
                    .get(&rule.attribute)
                    .copied()
                    .unwrap_or(now),
                _ => now,
            };
            let left = rule.for_minutes.map_or(0, |m| {
                i64::from(m) * 60 - now.signed_duration_since(from).num_seconds()
            });
            if left > 0 {
                out.outcome = "waiting";
                out.minutes_left = Some((left + 59) / 60);
            } else {
                out.outcome = "raises";
            }
            out
        })
        .collect()
}

/// The alerts plugins say are true now, as the house chose to see them: a
/// kind turned off (or off by default and never turned on) raises nothing,
/// a severity is never above `error`, and an alert for a device that is gone
/// or from a plugin someone stopped is dropped. An alert still called for
/// keeps when it was raised.
pub fn from_plugins(
    devices: &[DeviceState],
    plugins: &PluginAlerts,
    topics: &[AlertTopicSetting],
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    let by_id: HashMap<&str, &DeviceState> =
        devices.iter().map(|d| (d.device_id.as_str(), d)).collect();
    let mut out = BTreeMap::new();
    for (device_id, reported) in &plugins.reported {
        let plugin_id = &reported.plugin_id;
        if plugins.stopped.contains(plugin_id) {
            continue;
        }
        // A plugin speaks for its own devices, and for itself.
        let name = match by_id.get(device_id.as_str()) {
            Some(d) if &d.plugin_id == plugin_id => d.effective_name().to_string(),
            None if device_id == plugin_id => plugin_name(plugin_id),
            _ => continue,
        };
        for pa in &reported.alerts {
            let kind = plugins.kind(plugin_id, &pa.topic);
            let setting = topics
                .iter()
                .find(|t| &t.plugin_id == plugin_id && t.topic == pa.topic);
            let on = setting
                .and_then(|t| t.enabled)
                .or(kind.map(|k| k.default_on))
                .unwrap_or(true);
            if !on {
                continue;
            }
            let severity = plugin_severity(
                pa.severity
                    .or(kind.map(|k| k.severity))
                    .unwrap_or(AlertSeverity::Warning),
            );
            let mut id = format!("plugin:{plugin_id}:{}:{device_id}", pa.topic);
            if let Some(key) = &pa.key {
                id.push(':');
                id.push_str(key);
            }
            let raised_at = active
                .get(&id)
                .map(|a| a.raised_at)
                .or(pa.since)
                .unwrap_or(now);
            out.insert(
                id.clone(),
                Alert {
                    message: pa
                        .message
                        .clone()
                        .unwrap_or_else(|| format!("{name}: {}", lower_first(&pa.reason))),
                    id,
                    kind: AlertKind::Plugin,
                    device_id: device_id.clone(),
                    rule_id: None,
                    reason: pa.reason.clone(),
                    severity,
                    raised_at,
                    acknowledged: None,
                    plugin_id: Some(plugin_id.clone()),
                    topic: Some(pa.topic.clone()),
                    key: pa.key.clone(),
                    action: pa.action.clone(),
                    device_plugin_id: Some(plugin_id.clone()),
                    quiet: setting.and_then(|t| t.quiet).unwrap_or(false),
                },
            );
        }
    }
    out
}

/// How long after its last refusal a plugin's `refused` alert lasts.
pub const REFUSED_FOR: chrono::Duration = chrono::Duration::minutes(10);

/// One alert per plugin refused something that isn't its own (another
/// plugin's device, or a topic its login may not use), while it keeps
/// happening: until [`REFUSED_FOR`] after the last refusal.
pub fn refusals(
    refused: &BTreeMap<String, Refusal>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    let mut out = BTreeMap::new();
    for (plugin_id, r) in refused {
        if now.signed_duration_since(r.last) > REFUSED_FOR {
            continue;
        }
        let name = plugin_name(plugin_id);
        let whose = match &r.owner {
            Some(owner) => format!(", which belongs to {}", plugin_name(owner)),
            None => String::new(),
        };
        let times = if r.count == 1 {
            String::new()
        } else {
            format!(" ({} times)", r.count)
        };
        let reason = format!("Refused {}{whose}{times}", r.what);
        let id = format!("refused:{plugin_id}");
        out.insert(
            id.clone(),
            Alert {
                id,
                kind: AlertKind::Refused,
                device_id: plugin_id.clone(),
                rule_id: None,
                message: format!("{name}: {}", lower_first(&reason)),
                reason,
                severity: AlertSeverity::Warning,
                raised_at: r.since,
                acknowledged: None,
                plugin_id: Some(plugin_id.clone()),
                topic: None,
                key: None,
                action: None,
                device_plugin_id: Some(plugin_id.clone()),
                quiet: false,
            },
        );
    }
    out
}

/// An automation a removed device turned off, and the devices it used.
#[derive(Debug, Clone)]
pub struct RuleOff {
    id: String,
    name: String,
    gone: Vec<String>,
}

/// The automations a removed device or mode turned off: each names it by a
/// `DELETED:<id>` placeholder (see `hc_api::rule_file_store`) until someone
/// points it at another or deletes it, and is off until then.
pub fn rules_off(rules: &[hc_types::rule::Rule]) -> Vec<RuleOff> {
    let mut out = Vec::new();
    for rule in rules {
        let mut gone: Vec<String> = Vec::new();
        let refs = crate::rule_resolver::device_refs(rule)
            .into_iter()
            .chain(crate::rule_resolver::mode_refs(rule));
        for r in refs {
            if let Some(id) = r.strip_prefix(hc_types::alert::DELETED_RULE) {
                if !gone.iter().any(|g| g == id) {
                    gone.push(id.to_string());
                }
            }
        }
        if !gone.is_empty() {
            out.push(RuleOff {
                id: rule.id.to_string(),
                name: rule.name.clone(),
                gone,
            });
        }
    }
    out
}

/// One alert per automation in `off`, kept from when it was first raised.
pub fn alerts_for_rules_off(
    off: &[RuleOff],
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    let mut out = BTreeMap::new();
    for rule in off {
        let which = match rule.gone.as_slice() {
            [one] => format!("{one}, which was removed"),
            many => format!("{}, which were removed", many.join(", ")),
        };
        let modes = rule
            .gone
            .iter()
            .all(|g| crate::core_ids::is_core_kind(g, crate::mode_manager::MODE_PREFIX));
        let what = if modes { "mode" } else { "device" };
        let reason = format!("Off: it used {which}. Choose another {what} for it, or delete it.");
        let id = format!("automation:{}", rule.id);
        out.insert(
            id.clone(),
            Alert {
                raised_at: active.get(&id).map(|a| a.raised_at).unwrap_or(now),
                id,
                kind: AlertKind::Automation,
                device_id: rule.gone[0].clone(),
                rule_id: None,
                message: format!("{} is off: it used {which}", rule.name),
                reason,
                severity: AlertSeverity::Warning,
                acknowledged: None,
                plugin_id: None,
                topic: None,
                key: Some(rule.id.clone()),
                action: None,
                device_plugin_id: None,
                quiet: false,
            },
        );
    }
    out
}

/// Automations a removed device turned off, as alerts: [`rules_off`] then
/// [`alerts_for_rules_off`].
pub fn automations_off(
    rules: &[hc_types::rule::Rule],
    active: &BTreeMap<String, Alert>,
    now: DateTime<Utc>,
) -> BTreeMap<String, Alert> {
    alerts_for_rules_off(&rules_off(rules), active, now)
}

/// A plugin's name for a person, from its id: `plugin.wled` → `WLED` would
/// need a registry; `Wled` is what can be said without one.
pub fn plugin_name(plugin_id: &str) -> String {
    let bare = plugin_id.strip_prefix("plugin.").unwrap_or(plugin_id);
    let mut c = bare.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => plugin_id.to_string(),
    }
}

fn first_true<'a>(d: &DeviceState, attrs: &[&'a str]) -> Option<&'a str> {
    attrs
        .iter()
        .copied()
        .find(|a| d.attributes.get(*a) == Some(&Value::Bool(true)))
}

/// "Battery low" → "battery low", to follow a name. A title ("Severe
/// Thunderstorm Warning") or an abbreviation ("NWS outage") keeps its case.
fn lower_first(s: &str) -> String {
    let mut words = s.split_whitespace();
    let first = words.next().unwrap_or("");
    let upper = |w: &str| w.chars().next().is_some_and(char::is_uppercase);
    let abbreviation = first.chars().filter(|c| c.is_alphabetic()).count() > 1
        && first
            .chars()
            .filter(|c| c.is_alphabetic())
            .all(char::is_uppercase);
    if abbreviation || words.next().is_some_and(upper) {
        return s.to_string();
    }
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A channel whose provider never answers.
    struct Stuck;
    #[async_trait::async_trait]
    impl hc_notify::NotifyChannel for Stuck {
        async fn send(&self, _title: &str, _message: &str) -> anyhow::Result<()> {
            std::future::pending().await
        }
    }

    /// A channel that keeps what it was asked to send.
    struct Kept(Arc<std::sync::Mutex<Vec<String>>>);
    #[async_trait::async_trait]
    impl hc_notify::NotifyChannel for Kept {
        async fn send(&self, _title: &str, message: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(message.to_string());
            Ok(())
        }
    }

    /// An alert that was standing before a restart and comes back a little
    /// after it is not news; one that is new is.
    #[tokio::test]
    async fn an_alert_standing_before_a_restart_is_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let sent_file = dir.path().join("alerts.sent");
        std::fs::write(&sent_file, r#"["config:glue.toml:two"]"#).unwrap();
        let bus = EventBus::new(64);
        let mut events = bus.subscribe();
        let handle = AlertsHandle::new();
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut svc = NotificationService::new();
        svc.register("phone", Kept(sent.clone()));
        spawn(
            bus.clone(),
            state,
            handle.clone(),
            None,
            AlertNotify {
                service: Some(Arc::new(svc)),
                channel: Some("phone".into()),
                sent_file: Some(sent_file.clone()),
            },
        );
        let problem = |entry: &str| crate::config_problems::ConfigProblem {
            file: "glue.toml".into(),
            entry: entry.into(),
            what: "helper".into(),
            problem: "its id is not a timer id".into(),
            fix: "use core.timer_tea".into(),
        };
        let listed = |n: usize| {
            let handle = handle.clone();
            async move {
                let until = tokio::time::Instant::now() + Duration::from_secs(5);
                while handle.list().len() != n && tokio::time::Instant::now() < until {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert_eq!(handle.list().len(), n);
            }
        };
        handle.set_config_problems("glue.toml", vec![problem("one")]);
        listed(1).await;
        // "two" comes back a moment after the start, and "three" is new.
        handle.set_config_problems("glue.toml", vec![problem("one"), problem("two")]);
        listed(2).await;
        handle.set_config_problems(
            "glue.toml",
            vec![problem("one"), problem("two"), problem("three")],
        );
        listed(3).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("three"));
        let noted = std::fs::read_to_string(&sent_file).unwrap();
        assert!(noted.contains("three") && noted.contains("two"));
        // Nor is the standing one new to an automation: it was announced as
        // a new alert at every start, so "when an alert is raised" ran again.
        let mut new_to_rules = BTreeMap::new();
        while let Ok(e) = events.try_recv() {
            if let Event::AlertRaised { alert, update, .. } = e {
                new_to_rules.entry(alert.id).or_insert(!update);
            }
        }
        assert_eq!(
            new_to_rules,
            BTreeMap::from([
                ("config:glue.toml:one".to_string(), true),
                ("config:glue.toml:two".to_string(), false),
                ("config:glue.toml:three".to_string(), true),
            ])
        );
    }

    /// When an alert was raised began again at every start for the alerts
    /// whose time only the engine knew (here one with no time of its own,
    /// like a plugin alert without a `since`), so each showed as new and
    /// "active for N minutes" ran again N minutes after every restart. The
    /// note of standing alerts now carries the time, and the next run takes
    /// it up and writes it on.
    #[tokio::test]
    async fn an_alert_standing_before_a_restart_keeps_when_it_was_raised() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let sent_file = dir.path().join("alerts.sent");
        std::fs::write(
            &sent_file,
            r#"{"config:glue.toml:two":"2026-01-02T03:04:05Z","config:glue.toml:gone":"2026-01-02T03:04:05Z"}"#,
        )
        .unwrap();
        let then: DateTime<Utc> = "2026-01-02T03:04:05Z".parse().unwrap();
        let handle = AlertsHandle::new();
        spawn(
            EventBus::new(64),
            state,
            handle.clone(),
            None,
            AlertNotify {
                service: None,
                channel: None,
                sent_file: Some(sent_file.clone()),
            },
        );
        let problem = |entry: &str| crate::config_problems::ConfigProblem {
            file: "glue.toml".into(),
            entry: entry.into(),
            what: "helper".into(),
            problem: "its id is not a timer id".into(),
            fix: "use core.timer_tea".into(),
        };
        let started = Utc::now();
        handle.set_config_problems("glue.toml", vec![problem("one"), problem("two")]);
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        while handle.list().len() != 2 && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The one from before keeps its time; the new one is new.
        assert_eq!(handle.get("config:glue.toml:two").unwrap().raised_at, then);
        assert!(handle.get("config:glue.toml:one").unwrap().raised_at >= started);
        // And the note says so for the run after this one.
        let noted = || -> Standing {
            serde_json::from_str::<Note>(&std::fs::read_to_string(&sent_file).unwrap())
                .unwrap()
                .standing
        };
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        while !noted().contains_key("config:glue.toml:one") && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let noted = noted();
        assert_eq!(noted["config:glue.toml:two"], Some(then));
        assert!(noted["config:glue.toml:one"].is_some_and(|at| at >= started));
        // One not seen yet is kept, with its time, while it may still come back.
        assert_eq!(noted["config:glue.toml:gone"], Some(then));
    }

    /// The note written by a homeCore that kept only the ids still reads:
    /// those alerts are not sent again, they only have no time to restore.
    #[test]
    fn the_note_of_standing_alerts_reads_in_all_its_forms() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("alerts.sent");
        assert_eq!(read_standing(&file), Note::default());
        std::fs::write(&file, r#"["offline:hue.lamp","wet:yolink.sink"]"#).unwrap();
        assert!(read_standing(&file).counting.is_empty());
        assert_eq!(
            read_standing(&file).standing,
            BTreeMap::from([
                ("offline:hue.lamp".to_string(), None),
                ("wet:yolink.sink".to_string(), None),
            ])
        );
        std::fs::write(
            &file,
            r#"{"offline:hue.lamp":"2026-01-02T03:04:05Z","wet:yolink.sink":null}"#,
        )
        .unwrap();
        let timed = BTreeMap::from([
            (
                "offline:hue.lamp".to_string(),
                Some("2026-01-02T03:04:05Z".parse().unwrap()),
            ),
            ("wet:yolink.sink".to_string(), None),
        ]);
        assert!(read_standing(&file).counting.is_empty());
        assert_eq!(read_standing(&file).standing, timed);
        // An empty one of that form is not taken for the newest.
        std::fs::write(&file, "{}").unwrap();
        assert_eq!(read_standing(&file), Note::default());
        // The form with the counts in progress, and as it is written back.
        std::fs::write(
            &file,
            r#"{"standing":{"offline:hue.lamp":"2026-01-02T03:04:05Z","wet:yolink.sink":null},"counting":{"rule:r3:freezer":"2026-01-02T04:00:00Z"}}"#,
        )
        .unwrap();
        let note = read_standing(&file);
        assert_eq!(note.standing, timed);
        assert_eq!(
            note.counting,
            BTreeMap::from([(
                "rule:r3:freezer".to_string(),
                "2026-01-02T04:00:00Z".parse().unwrap()
            )])
        );
        std::fs::write(&file, serde_json::to_string(&note).unwrap()).unwrap();
        assert_eq!(read_standing(&file), note);
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(read_standing(&file), Note::default());
    }

    fn freezer_rule() -> AlertRule {
        AlertRule {
            error: None,
            id: "r3".into(),
            device_ids: vec!["freezer".into()],
            attribute: "temperature".into(),
            value: json!(-10),
            op: AlertOp::Above,
            state_label: None,
            after: None,
            until: None,
            for_minutes: Some(15),
            mode: None,
            mode_on: true,
            ..garage_rule()
        }
    }

    /// A wait that had not run out when homeCore stopped began again at the
    /// start: only raised alerts were noted. A freezer too warm for 10 of
    /// its 15 minutes was reported 15 minutes after the restart, not 5, and
    /// a device 4 minutes offline took another 5.
    #[test]
    fn a_count_still_running_goes_on_from_where_it_began_after_a_restart() {
        let began = Utc::now();
        let mut bridge = device("hue.bridge", json!({}));
        bridge.available = false;
        let mut lamp = device("hue.lamp", json!({}));
        lamp.available = false;
        let freezer = device("freezer", json!({"temperature": -4.0}));
        let mut fridge = device("fridge", json!({"temperature": -4.0}));
        let rules = [
            freezer_rule(),
            AlertRule {
                error: None,
                id: "r4".into(),
                device_ids: vec!["fridge".into()],
                ..freezer_rule()
            },
        ];
        let none = BTreeMap::new();

        // The run before: everything starts counting, nothing is raised.
        let mut memory = Memory::default();
        let devices = [
            bridge.clone(),
            lamp.clone(),
            freezer.clone(),
            fridge.clone(),
        ];
        let out = pass(&devices, &rules, &none, began, at(3, 0), &mut memory);
        assert!(out.is_empty());
        let counting = memory.counting(&out);
        assert_eq!(
            counting,
            BTreeMap::from([
                ("offline:hue.bridge".to_string(), began),
                ("offline:hue.lamp".to_string(), began),
                ("rule:r3:freezer".to_string(), began),
                ("rule:r4:fridge".to_string(), began),
            ])
        );

        // The restart, 4 minutes in. The lamp is back and the fridge is
        // cold again: their counts are dropped, as they would have been.
        let start = began + Span::minutes(4);
        let mut memory = Memory::remembered(&BTreeMap::new(), &counting, start);
        lamp.available = true;
        fridge.attributes.insert("temperature".into(), json!(-18.0));
        let devices = [
            bridge.clone(),
            lamp.clone(),
            freezer.clone(),
            fridge.clone(),
        ];
        let out = pass(&devices, &rules, &none, start, at(3, 4), &mut memory);
        assert!(out.is_empty());
        assert_eq!(
            memory.counting(&out),
            BTreeMap::from([
                ("offline:hue.bridge".to_string(), began),
                ("rule:r3:freezer".to_string(), began),
            ])
        );

        // 6 minutes from when it began the bridge is offline long enough,
        // though this run has seen it so for 2.
        let out = pass(
            &devices,
            &rules,
            &out,
            began + Span::minutes(6),
            at(3, 6),
            &mut memory,
        );
        assert_eq!(out["offline:hue.bridge"].raised_at, began);
        assert!(!out.contains_key("rule:r3:freezer"));
        // Raised, it is the standing alerts' to note, not a count.
        assert_eq!(
            memory.counting(&out),
            BTreeMap::from([("rule:r3:freezer".to_string(), began)])
        );

        // The lamp and the fridge go wrong again: their waits are whole.
        lamp.available = false;
        fridge.attributes.insert("temperature".into(), json!(-4.0));
        let devices = [bridge, lamp, freezer, fridge];
        let later = began + Span::minutes(16);
        let out = pass(&devices, &rules, &out, later, at(3, 16), &mut memory);
        assert_eq!(out["rule:r3:freezer"].raised_at, began);
        assert!(!out.contains_key("offline:hue.lamp"));
        assert!(!out.contains_key("rule:r4:fridge"));
        assert_eq!(
            memory.counting(&out),
            BTreeMap::from([
                ("offline:hue.lamp".to_string(), later),
                ("rule:r4:fridge".to_string(), later),
            ])
        );
    }

    /// A count noted as beginning after the time now (the clock was set
    /// back) is not taken up: it would not run out until that time came.
    #[test]
    fn a_count_from_the_future_begins_again() {
        let now = Utc::now();
        let counting = BTreeMap::from([("offline:hue.bridge".to_string(), now + Span::hours(2))]);
        let mut memory = Memory::remembered(&BTreeMap::new(), &counting, now);
        let mut bridge = device("hue.bridge", json!({}));
        bridge.available = false;
        let none = BTreeMap::new();
        assert!(pass(
            std::slice::from_ref(&bridge),
            &[],
            &none,
            now,
            at(3, 0),
            &mut memory
        )
        .is_empty());
        let later = now + Span::minutes(6);
        let out = pass(&[bridge], &[], &none, later, at(3, 6), &mut memory);
        assert_eq!(out["offline:hue.bridge"].raised_at, now);
    }

    /// The engine itself: it notes a count when it begins, and the run
    /// after takes it up, so a device offline 4 minutes before a restart is
    /// reported a minute after it. It was reported 5 minutes after.
    #[tokio::test]
    async fn the_engine_notes_a_running_count_and_the_next_run_takes_it_up() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let mut bridge = device("hue.bridge", json!({}));
        bridge.available = false;
        state.upsert_device(&bridge).await.unwrap();
        let mut lamp = device("hue.lamp", json!({}));
        lamp.available = false;
        state.upsert_device(&lamp).await.unwrap();
        let sent_file = dir.path().join("alerts.sent");
        // The run before stopped while the bridge's 5 minutes were still
        // running; they have run out since.
        let began = Utc::now() - chrono::Duration::minutes(6);
        std::fs::write(
            &sent_file,
            serde_json::to_string(&Note {
                standing: Standing::new(),
                counting: BTreeMap::from([("offline:hue.bridge".to_string(), began)]),
            })
            .unwrap(),
        )
        .unwrap();
        let handle = AlertsHandle::new();
        let started = Utc::now();
        spawn(
            EventBus::new(64),
            state,
            handle.clone(),
            None,
            AlertNotify {
                service: None,
                channel: None,
                sent_file: Some(sent_file.clone()),
            },
        );
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        while handle.list().is_empty() && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The bridge's count went on and has run out; the lamp's begins.
        assert_eq!(handle.get("offline:hue.bridge").unwrap().raised_at, began);
        assert!(handle.get("offline:hue.lamp").is_none());
        let noted = || read_standing(&sent_file);
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        while noted().counting.contains_key("offline:hue.bridge")
            && tokio::time::Instant::now() < until
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let noted = noted();
        assert_eq!(noted.standing["offline:hue.bridge"], Some(began));
        assert_eq!(
            noted.counting.keys().collect::<Vec<_>>(),
            ["offline:hue.lamp"]
        );
        assert!(noted.counting["offline:hue.lamp"] >= started);
    }

    /// Since when a device was offline, and since when a reading was past
    /// its line, were kept in memory only. After a restart the offline alert
    /// went away for five minutes and came back as new, and "above for 15
    /// minutes" counted its minutes again.
    #[test]
    fn offline_and_held_alerts_count_from_before_a_restart() {
        let now = Utc::now();
        let since = now - Span::hours(3);
        let mut bridge = device("hue.bridge", json!({}));
        bridge.available = false;
        let mut back = device("hue.lamp", json!({}));
        back.available = true;
        let freezer = device("freezer", json!({"temperature": -4.0}));
        let rule = AlertRule {
            error: None,
            id: "r3".into(),
            device_ids: vec!["freezer".into()],
            attribute: "temperature".into(),
            value: json!(-10),
            op: AlertOp::Above,
            state_label: None,
            after: None,
            until: None,
            for_minutes: Some(15),
            mode: None,
            mode_on: true,
            ..garage_rule()
        };
        let raised = BTreeMap::from([
            ("offline:hue.bridge".to_string(), since),
            ("offline:hue.lamp".to_string(), since),
            ("rule:r3:freezer".to_string(), since),
            ("wet:yolink.sink".to_string(), since),
        ]);
        let mut memory = Memory::remembered(&raised, &Counting::new(), now);
        let devices = [bridge, back.clone(), freezer];
        let out = pass(
            &devices,
            std::slice::from_ref(&rule),
            &BTreeMap::new(),
            now,
            at(3, 0),
            &mut memory,
        );
        assert_eq!(out["offline:hue.bridge"].raised_at, since);
        assert_eq!(out["rule:r3:freezer"].raised_at, since);
        // The lamp came back while homeCore was down: no alert, and if it
        // drops again its five minutes count from then.
        assert!(!out.contains_key("offline:hue.lamp"));
        back.available = false;
        let out = pass(&[back], &[], &out, now, at(3, 0), &mut memory);
        assert!(!out.contains_key("offline:hue.lamp"));
    }

    /// A plugin alert that carries no `since` took the time of the pass that
    /// first saw it, so it was a new alert after every restart.
    #[test]
    fn a_plugin_alert_without_a_since_keeps_its_time_across_a_restart() {
        let devices = [wled("wled_1")];
        let now = Utc::now();
        let then = now - Span::hours(2);
        let told = now - Span::minutes(40);
        let mut timed = PluginAlert::new("restarted", "Restarted");
        timed.key = Some("timed".into());
        timed.since = Some(told);
        let p = plugins_saying(
            "wled_1",
            "plugin.wled",
            vec![PluginAlert::new("restarted", "Restarted"), timed],
        );
        let plain_id = "plugin:plugin.wled:restarted:wled_1".to_string();
        let timed_id = format!("{plain_id}:timed");
        let mut raised = BTreeMap::from([(plain_id.clone(), then), (timed_id.clone(), then)]);
        let before = BTreeMap::new();
        let mut after = from_plugins(&devices, &p, &[], &before, now);
        restore_raised(&mut after, &before, &mut raised, now);
        assert_eq!(after[&plain_id].raised_at, then);
        // The plugin's own time is the truth: the alert may have ended and
        // begun again while homeCore was down.
        assert_eq!(after[&timed_id].raised_at, told);
        // Used once: cleared and back in this run, it is a new alert.
        assert!(raised.is_empty());
        let later = now + Span::minutes(3);
        let mut again = from_plugins(&devices, &p, &[], &before, later);
        restore_raised(&mut again, &before, &mut raised, later);
        assert_eq!(again[&plain_id].raised_at, later);
    }

    /// A provider that does not answer holds up its own message only: the
    /// alert is still published (automations) and listed (the alerts page).
    #[tokio::test]
    async fn a_stuck_notification_does_not_hold_up_the_alert() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let bus = EventBus::new(64);
        let mut rx = bus.subscribe();
        let handle = AlertsHandle::new();
        let mut svc = NotificationService::new();
        svc.register("phone", Stuck);
        spawn(
            bus.clone(),
            state,
            handle.clone(),
            None,
            AlertNotify {
                service: Some(Arc::new(svc)),
                channel: Some("phone".into()),
                sent_file: None,
            },
        );
        let problem = |entry: &str| crate::config_problems::ConfigProblem {
            file: "glue.toml".into(),
            entry: entry.into(),
            what: "helper".into(),
            problem: "its id is not a timer id".into(),
            fix: "use core.timer_tea".into(),
        };
        async fn raised(rx: &mut tokio::sync::broadcast::Receiver<Event>, want: &str) -> bool {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(Event::AlertRaised { alert, .. }) = rx.recv().await {
                        if alert.id.ends_with(want) {
                            break;
                        }
                    }
                }
            })
            .await
            .is_ok()
        }
        // The first look sends nothing (what stands at start is not news).
        handle.set_config_problems("glue.toml", vec![problem("one")]);
        assert!(raised(&mut rx, ":one").await);
        // These two are sent, and the first send never returns.
        handle.set_config_problems("glue.toml", vec![problem("one"), problem("two")]);
        assert!(
            raised(&mut rx, ":two").await,
            "the alert waited on its notification"
        );
        handle.set_config_problems(
            "glue.toml",
            vec![problem("one"), problem("two"), problem("three")],
        );
        assert!(
            raised(&mut rx, ":three").await,
            "a later alert waited on an earlier send"
        );
        assert_eq!(handle.list().len(), 3);
    }

    /// A config file's entry left out is an alert from the engine, sent to
    /// the house's channel like the other built-in kinds, and cleared when
    /// a load no longer leaves it out.
    #[tokio::test]
    async fn a_config_problem_is_raised_and_cleared_by_the_engine() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let bus = EventBus::new(64);
        let mut rx = bus.subscribe();
        let handle = AlertsHandle::new();
        spawn(
            bus.clone(),
            state,
            handle.clone(),
            None,
            AlertNotify::default(),
        );
        let problem = crate::config_problems::ConfigProblem {
            file: "glue.toml".into(),
            entry: "timer_tea".into(),
            what: "helper".into(),
            problem: "its id is not a timer id".into(),
            fix: "use core.timer_tea".into(),
        };
        handle.set_config_problems("glue.toml", vec![problem]);
        let raised = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Event::AlertRaised { alert, .. }) = rx.recv().await {
                    break alert;
                }
            }
        })
        .await
        .expect("raised");
        assert_eq!(raised.id, "config:glue.toml:timer_tea");
        assert_eq!(raised.kind, AlertKind::Config);
        assert_eq!(raised.severity, AlertSeverity::Warning);
        assert_eq!(
            raised.message,
            "glue.toml: helper \"timer_tea\" is left out: its id is not a timer id. \
             Use core.timer_tea."
        );
        assert_eq!(
            channel_for(&raised, &[], &[], Some("phone"), false),
            Some("phone"),
            "notified like the other built-in kinds"
        );
        assert_eq!(handle.list().len(), 1);

        handle.set_config_problems("glue.toml", Vec::new());
        let cleared = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Event::AlertCleared { alert_id, .. }) = rx.recv().await {
                    break alert_id;
                }
            }
        })
        .await
        .expect("cleared");
        assert_eq!(cleared, "config:glue.toml:timer_tea");
    }

    #[test]
    fn a_plugin_refused_lately_is_an_alert_until_it_stops() {
        let mut plugins = PluginAlerts::default();
        let t0 = Utc::now();
        for i in 0..3 {
            plugins.absorb(&Event::PluginRefused {
                timestamp: t0 + chrono::Duration::seconds(i),
                plugin_id: "plugin.copycat".into(),
                what: format!("registering hue_{i}"),
                owner: Some("plugin.hue".into()),
            });
        }
        let out = refusals(&plugins.refused, t0 + chrono::Duration::minutes(1));
        let a = &out["refused:plugin.copycat"];
        assert_eq!(a.kind, AlertKind::Refused);
        assert_eq!(a.raised_at, t0);
        assert_eq!(
            a.reason,
            "Refused registering hue_2, which belongs to Hue (3 times)"
        );
        // Quiet for longer than REFUSED_FOR: gone.
        let later = t0 + REFUSED_FOR + chrono::Duration::minutes(1);
        assert!(refusals(&plugins.refused, later).is_empty());
        // A new run starts its own count and time.
        plugins.absorb(&Event::PluginRefused {
            timestamp: later,
            plugin_id: "plugin.copycat".into(),
            what: "registering hue_9".into(),
            owner: Some("plugin.hue".into()),
        });
        let a = refusals(&plugins.refused, later)["refused:plugin.copycat"].clone();
        assert_eq!(a.raised_at, later);
        assert_eq!(a.reason, "Refused registering hue_9, which belongs to Hue");
    }

    #[test]
    fn an_automation_a_removed_device_turned_off_is_an_alert_until_fixed() {
        let rule = |name: &str, devices: &[&str]| -> hc_types::rule::Rule {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4(),
                "name": name,
                "enabled": false,
                "priority": 0,
                "trigger": { "DeviceStateChanged": { "device_id": devices[0], "attribute": "on" } },
                "conditions": devices[1..].iter().map(|d| serde_json::json!({
                    "DeviceState": { "device_id": d, "attribute": "on", "op": "Eq", "value": true }
                })).collect::<Vec<_>>(),
                "actions": [],
            }))
            .unwrap()
        };
        let broken = rule(
            "Hall at night",
            &["DELETED:lamp_1", "DELETED:lamp_2", "DELETED:lamp_1"],
        );
        let fine = rule("Porch", &["porch_1"]);
        let now = Utc::now();
        let out = automations_off(&[broken.clone(), fine], &BTreeMap::new(), now);
        assert_eq!(out.len(), 1);
        let a = &out[&format!("automation:{}", broken.id)];
        assert_eq!(a.kind, AlertKind::Automation);
        assert_eq!(a.device_id, "lamp_1");
        assert_eq!(a.key.as_deref(), Some(broken.id.to_string().as_str()));
        assert!(
            a.message
                .starts_with("Hall at night is off: it used lamp_1, lamp_2, which were removed"),
            "{}",
            a.message
        );

        // Kept from when it was raised.
        let later = now + chrono::Duration::minutes(5);
        let again = automations_off(std::slice::from_ref(&broken), &out, later);
        assert_eq!(again[&a.id].raised_at, now);

        // Pointed at another device: gone.
        let fixed = rule("Hall at night", &["lamp_3"]);
        assert!(automations_off(&[fixed], &out, later).is_empty());
    }
    use chrono::Duration as Span;
    use hc_types::alert::same;
    use serde_json::json;

    fn status(id: &str, status: &str, at: DateTime<Utc>) -> Event {
        Event::PluginStatusChanged {
            timestamp: at,
            plugin_id: id.into(),
            status: status.into(),
            previous_status: String::new(),
        }
    }

    #[test]
    fn a_plugin_down_a_minute_is_an_alert_until_it_is_heard_from() {
        let t0 = Utc::now();
        let mut p = PluginAlerts::default();
        assert!(p.absorb(&status("plugin.lutron", "not_responding", t0)));
        let none = BTreeMap::new();
        assert!(plugins_down(&p.down, &none, t0 + Span::seconds(30)).is_empty());
        let out = plugins_down(&p.down, &none, t0 + Span::seconds(61));
        let a = &out["offline:plugin.lutron"];
        assert!(a
            .message
            .starts_with("Lutron isn't running: started, but hasn't connected"));
        assert_eq!(a.raised_at, t0);
        // Starting again isn't back; a heartbeat (active) is.
        assert!(!p.absorb(&status("plugin.lutron", "starting", t0 + Span::seconds(70))));
        assert_eq!(
            plugins_down(&p.down, &none, t0 + Span::seconds(80)).len(),
            1
        );
        assert!(p.absorb(&status("plugin.lutron", "active", t0 + Span::seconds(90))));
        assert!(plugins_down(&p.down, &none, t0 + Span::seconds(100)).is_empty());
        // One that keeps stopping is down though it connects each time:
        // three stops, each followed by a heartbeat within seconds.
        let mut p = PluginAlerts::default();
        for n in 0..3 {
            p.absorb(&status(
                "plugin.zwave",
                "offline",
                t0 + Span::seconds(n * 25),
            ));
            p.absorb(&status(
                "plugin.zwave",
                "active",
                t0 + Span::seconds(n * 25 + 5),
            ));
        }
        let out = plugins_down(&p.down, &none, t0 + Span::seconds(61));
        assert!(
            out.contains_key("offline:plugin.zwave"),
            "a crash loop is not an alert"
        );
        assert_eq!(out["offline:plugin.zwave"].raised_at, t0);
        // It stays up: back after two minutes, and let go of.
        let up = t0 + Span::seconds(55 + 121);
        assert!(plugins_down(&p.down, &none, up).is_empty());
        p.settle(up);
        assert!(p.down.is_empty());
        // One restart is not a loop.
        p.absorb(&status("plugin.sonos", "offline", t0));
        p.absorb(&status("plugin.sonos", "active", t0 + Span::seconds(5)));
        assert!(plugins_down(&p.down, &none, t0 + Span::seconds(61)).is_empty());
        // Stopped by someone is not an alert.
        p.absorb(&status("plugin.hue", "offline", t0));
        p.absorb(&status("plugin.hue", "stopped", t0 + Span::seconds(1)));
        assert!(plugins_down(&p.down, &none, t0 + Span::seconds(120)).is_empty());
    }

    fn device(id: &str, attrs: Value) -> DeviceState {
        let mut d = DeviceState::new(id, id.replace('_', " "), "test");
        d.attributes = serde_json::from_value(attrs).unwrap();
        d.available = true;
        d
    }
    fn wled(id: &str) -> DeviceState {
        let mut d = DeviceState::new(id, "Eaves lights", "plugin.wled");
        d.available = true;
        d
    }

    fn plugins_saying(device: &str, plugin: &str, alerts: Vec<PluginAlert>) -> PluginAlerts {
        let mut p = PluginAlerts::default();
        p.kinds.insert(
            "plugin.wled".into(),
            vec![
                PluginAlertKind {
                    topic: "firmware_update".into(),
                    label: "Firmware update available".into(),
                    description: None,
                    severity: AlertSeverity::Info,
                    default_on: false,
                    notify_by_default: false,
                },
                PluginAlertKind {
                    topic: "restarted".into(),
                    label: "Restarted by itself".into(),
                    description: None,
                    severity: AlertSeverity::Critical,
                    default_on: true,
                    notify_by_default: false,
                },
            ],
        );
        p.absorb(&Event::PluginAlerts {
            timestamp: Utc::now(),
            plugin_id: plugin.into(),
            device_id: device.into(),
            alerts,
        });
        p
    }

    #[test]
    fn a_plugin_alert_is_shown_as_the_house_chose() {
        let devices = [wled("wled_1")];
        let p = plugins_saying(
            "wled_1",
            "plugin.wled",
            vec![
                PluginAlert::new("firmware_update", "Firmware 17.0.0 is out").key("17.0.0"),
                PluginAlert::new("restarted", "Restarted by itself"),
            ],
        );
        let now = Utc::now();
        // The update is off by default; the restart is on, and capped at error.
        let out = from_plugins(&devices, &p, &[], &BTreeMap::new(), now);
        assert_eq!(out.len(), 1);
        let restart = &out["plugin:plugin.wled:restarted:wled_1"];
        assert_eq!(restart.severity, AlertSeverity::Error);
        assert_eq!(restart.message, "Eaves lights: restarted by itself");
        assert_eq!(restart.kind, AlertKind::Plugin);

        // Turned on, the update shows, keyed by its version; turned off, the
        // restart doesn't.
        let topics = [
            AlertTopicSetting {
                quiet: None,
                plugin_id: "plugin.wled".into(),
                topic: "firmware_update".into(),
                enabled: Some(true),
                notify: Some("phone".into()),
            },
            AlertTopicSetting {
                quiet: None,
                plugin_id: "plugin.wled".into(),
                topic: "restarted".into(),
                enabled: Some(false),
                notify: None,
            },
        ];
        let out = from_plugins(&devices, &p, &topics, &BTreeMap::new(), now);
        let update = &out["plugin:plugin.wled:firmware_update:wled_1:17.0.0"];
        assert_eq!(update.key.as_deref(), Some("17.0.0"));
        assert_eq!(update.severity, AlertSeverity::Info);
        assert_eq!(out.len(), 1);
        // It goes where it was told to, and nowhere by default.
        assert_eq!(
            channel_for(update, &[], &topics, Some("all"), false),
            Some("phone")
        );
        assert_eq!(channel_for(update, &[], &[], Some("all"), false), None);
        // A kind the plugin says must be heard goes to the house's channel
        // with no setting, and nowhere once someone says `none`.
        assert_eq!(
            channel_for(update, &[], &[], Some("all"), true),
            Some("all")
        );
        let off = [AlertTopicSetting {
            quiet: None,
            plugin_id: update.plugin_id.clone().unwrap(),
            topic: update.topic.clone().unwrap(),
            enabled: None,
            notify: Some(NOTIFY_NONE.into()),
        }];
        assert_eq!(channel_for(update, &[], &off, Some("all"), true), None);
    }

    #[test]
    fn a_plugin_speaks_only_for_its_own_devices_and_itself() {
        let devices = [wled("wled_1"), device("lock", json!({}))];
        let now = Utc::now();
        let alert = || vec![PluginAlert::new("restarted", "Restarted")];
        // Another plugin's device: nothing.
        let p = plugins_saying("lock", "plugin.wled", alert());
        assert!(from_plugins(&devices, &p, &[], &BTreeMap::new(), now).is_empty());
        // A device that is gone: nothing.
        let p = plugins_saying("wled_9", "plugin.wled", alert());
        assert!(from_plugins(&devices, &p, &[], &BTreeMap::new(), now).is_empty());
        // Itself: shown under its own name.
        let p = plugins_saying("plugin.wled", "plugin.wled", alert());
        let out = from_plugins(&devices, &p, &[], &BTreeMap::new(), now);
        assert_eq!(
            out["plugin:plugin.wled:restarted:plugin.wled"].message,
            "Wled: restarted"
        );
        // An empty list clears what it said before.
        let mut p = plugins_saying("wled_1", "plugin.wled", alert());
        assert!(p.absorb(&Event::PluginAlerts {
            timestamp: now,
            plugin_id: "plugin.wled".into(),
            device_id: "wled_1".into(),
            alerts: vec![],
        }));
        assert!(from_plugins(&devices, &p, &[], &BTreeMap::new(), now).is_empty());
    }

    /// A plugin's alerts stayed after someone stopped it: only the plugin
    /// could clear its storm warning or "bridge unreachable", and it was not
    /// running. They go while it is stopped, and are back when it runs.
    #[test]
    fn a_stopped_plugin_s_alerts_are_not_shown_until_it_runs_again() {
        let devices = [wled("wled_1")];
        let now = Utc::now();
        let alert = || vec![PluginAlert::new("restarted", "Restarted")];
        let mut p = plugins_saying("wled_1", "plugin.wled", alert());
        p.absorb(&Event::PluginAlerts {
            timestamp: now,
            plugin_id: "plugin.wled".into(),
            device_id: "plugin.wled".into(),
            alerts: alert(),
        });
        let shown = |p: &PluginAlerts| from_plugins(&devices, p, &[], &BTreeMap::new(), now).len();
        assert_eq!(shown(&p), 2);

        assert!(p.absorb(&status("plugin.wled", "stopped", now)));
        assert_eq!(shown(&p), 0, "its own alert and its device's both go");
        // The broker hands its kept alerts back (homeCore restarted): still stopped.
        p.absorb(&Event::PluginAlerts {
            timestamp: now,
            plugin_id: "plugin.wled".into(),
            device_id: "wled_1".into(),
            alerts: vec![PluginAlert::new("restarted", "Restarted again")],
        });
        assert_eq!(shown(&p), 0);
        // Going offline on its way down does not bring them back.
        p.absorb(&status("plugin.wled", "offline", now));
        assert!(p.stopped.contains("plugin.wled"));

        assert!(p.absorb(&status("plugin.wled", "active", now)));
        assert_eq!(shown(&p), 2, "running again, what it says counts");
        // Another plugin's stop changes nothing here.
        p.absorb(&status("plugin.hue", "stopped", now));
        assert_eq!(shown(&p), 2);
    }

    #[test]
    fn a_plugin_alert_still_called_for_keeps_when_it_was_raised() {
        let devices = [wled("wled_1")];
        let p = plugins_saying(
            "wled_1",
            "plugin.wled",
            vec![PluginAlert::new("restarted", "Restarted")],
        );
        let first = Utc::now() - chrono::Duration::hours(1);
        let was = from_plugins(&devices, &p, &[], &BTreeMap::new(), first);
        let again = from_plugins(&devices, &p, &[], &was, Utc::now());
        assert_eq!(again.values().next().unwrap().raised_at, first);
    }

    fn at(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }
    fn garage_rule() -> AlertRule {
        AlertRule {
            error: None,
            id: "r1".into(),
            name: "Garage at night".into(),
            enabled: true,
            device_ids: vec!["garage_door".into()],
            attribute: "open".into(),
            value: json!(true),
            state_label: Some("Open".into()),
            after: Some("22:00".into()),
            until: Some("06:00".into()),
            for_minutes: None,
            mode: None,
            mode_on: true,
            severity: AlertSeverity::Warning,
            op: AlertOp::Eq,
            notify: None,
        }
    }
    fn pass(
        devices: &[DeviceState],
        rules: &[AlertRule],
        active: &BTreeMap<String, Alert>,
        now: DateTime<Utc>,
        local: NaiveTime,
        memory: &mut Memory,
    ) -> BTreeMap<String, Alert> {
        desired(
            devices,
            rules,
            active,
            now,
            local,
            &BatteryConfig::default(),
            memory,
        )
    }

    #[test]
    fn nothing_alarming_is_no_alerts() {
        let d = [device("door", json!({"open": false, "battery": 90}))];
        let out = pass(
            &d,
            &[],
            &BTreeMap::new(),
            Utc::now(),
            at(12, 0),
            &mut Memory::default(),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn wet_and_smoke_are_urgent_and_say_where() {
        let d = [
            device("kitchen_leak", json!({"water_detected": true})),
            device("hall_smoke", json!({"smoke": true})),
        ];
        let out = pass(
            &d,
            &[],
            &BTreeMap::new(),
            Utc::now(),
            at(12, 0),
            &mut Memory::default(),
        );
        let wet = &out["wet:kitchen_leak"];
        assert_eq!(wet.severity, AlertSeverity::Critical);
        assert_eq!(wet.message, "kitchen leak: wet");
        assert_eq!(wet.reason, "Wet");
        assert!(out.contains_key("smoke:hall_smoke"));
    }

    #[test]
    fn carbon_monoxide_is_urgent_too() {
        let d = [device(
            "hall_alarm",
            json!({"smoke": false, "co_detected": true}),
        )];
        let out = pass(
            &d,
            &[],
            &BTreeMap::new(),
            Utc::now(),
            at(12, 0),
            &mut Memory::default(),
        );
        let co = &out["carbon_monoxide:hall_alarm"];
        assert_eq!(co.severity, AlertSeverity::Critical);
        assert_eq!(co.reason, "Carbon monoxide");
        assert!(!out.contains_key("smoke:hall_alarm"));
    }

    #[test]
    fn a_jammed_lock_by_flag_or_by_its_last_alert() {
        let d = [
            device("front", json!({"locked": false, "last_alert": "Jammed"})),
            device("back", json!({"jammed": true})),
            device("side", json!({"last_alert": "UnLockFailed"})),
        ];
        let out = pass(
            &d,
            &[],
            &BTreeMap::new(),
            Utc::now(),
            at(12, 0),
            &mut Memory::default(),
        );
        assert!(out.contains_key("jammed:front"));
        assert!(out.contains_key("jammed:back"));
        assert!(!out.contains_key("jammed:side"));
    }

    #[test]
    fn low_battery_has_hysteresis() {
        let mut memory = Memory::default();
        let now = Utc::now();
        let low = [device("sensor", json!({"battery": 15}))];
        let active = pass(&low, &[], &BTreeMap::new(), now, at(12, 0), &mut memory);
        assert_eq!(active["low_battery:sensor"].reason, "Battery low (15%)");
        // 22% is above the threshold but inside the band: still low.
        let mid = [device("sensor", json!({"battery": 22}))];
        let still = pass(&mid, &[], &active, now, at(12, 0), &mut memory);
        assert!(still.contains_key("low_battery:sensor"));
        // Not low before, 22% isn't low now.
        assert!(pass(&mid, &[], &BTreeMap::new(), now, at(12, 0), &mut memory).is_empty());
        // 26% has recovered.
        let up = [device("sensor", json!({"battery": 26}))];
        assert!(pass(&up, &[], &still, now, at(12, 0), &mut memory).is_empty());
        // A device that only says it is low.
        let flag = [device("th", json!({"battery_low": true}))];
        let out = pass(&flag, &[], &BTreeMap::new(), now, at(12, 0), &mut memory);
        assert_eq!(out["low_battery:th"].reason, "Battery low");
    }

    #[test]
    fn offline_only_once_it_has_lasted() {
        let mut memory = Memory::default();
        let mut d = device("bridge", json!({}));
        d.available = false;
        let t0 = Utc::now();
        assert!(pass(
            &[d.clone()],
            &[],
            &BTreeMap::new(),
            t0,
            at(12, 0),
            &mut memory
        )
        .is_empty());
        let later = t0 + Span::minutes(6);
        let out = pass(
            &[d.clone()],
            &[],
            &BTreeMap::new(),
            later,
            at(12, 0),
            &mut memory,
        );
        assert_eq!(out["offline:bridge"].message, "bridge is offline");
        assert_eq!(out["offline:bridge"].raised_at, t0);
        // Back online, and the clock starts again.
        d.available = true;
        assert!(pass(&[d.clone()], &[], &out, later, at(12, 0), &mut memory).is_empty());
        d.available = false;
        assert!(pass(&[d], &[], &BTreeMap::new(), later, at(12, 0), &mut memory).is_empty());
    }

    #[test]
    fn a_time_rule_only_inside_its_window() {
        let d = [device("garage_door", json!({"open": true}))];
        let rules = [garage_rule()];
        let mut memory = Memory::default();
        let now = Utc::now();
        assert!(pass(&d, &rules, &BTreeMap::new(), now, at(21, 59), &mut memory).is_empty());
        let out = pass(&d, &rules, &BTreeMap::new(), now, at(22, 30), &mut memory);
        let a = &out["rule:r1:garage_door"];
        assert_eq!(a.message, "garage door open between 22:00 and 06:00");
        assert_eq!(a.reason, "Open between 22:00 and 06:00");
        assert_eq!(a.rule_id.as_deref(), Some("r1"));
        // Closed: cleared.
        let shut = [device("garage_door", json!({"open": false}))];
        assert!(pass(&shut, &rules, &out, now, at(22, 31), &mut memory).is_empty());
    }

    #[test]
    fn held_for_uses_when_the_state_changed() {
        let mut d = device("front", json!({"locked": false}));
        let now = Utc::now();
        d.attributes_changed_at
            .insert("locked".into(), now - Span::minutes(20));
        let rule = AlertRule {
            error: None,
            id: "r2".into(),
            device_ids: vec!["front".into()],
            attribute: "locked".into(),
            value: json!(false),
            state_label: Some("Unlocked".into()),
            after: None,
            until: None,
            for_minutes: Some(30),
            mode: None,
            mode_on: true,
            ..garage_rule()
        };
        let mut memory = Memory::default();
        let rules = [rule];
        assert!(pass(
            &[d.clone()],
            &rules,
            &BTreeMap::new(),
            now,
            at(12, 0),
            &mut memory
        )
        .is_empty());
        let later = now + Span::minutes(11);
        let out = pass(
            &[d],
            &rules,
            &BTreeMap::new(),
            later,
            at(12, 11),
            &mut memory,
        );
        assert_eq!(out["rule:r2:front"].message, "front unlocked for 30 min");
        assert_eq!(out["rule:r2:front"].raised_at, now - Span::minutes(20));
    }

    #[test]
    fn a_disabled_rule_or_a_missing_device_raises_nothing() {
        let d = [device("garage_door", json!({"open": true}))];
        let mut off = garage_rule();
        off.enabled = false;
        let mut elsewhere = garage_rule();
        elsewhere.device_ids = vec!["gone".into()];
        let out = pass(
            &d,
            &[off, elsewhere],
            &BTreeMap::new(),
            Utc::now(),
            at(23, 0),
            &mut Memory::default(),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn an_alert_still_called_for_keeps_when_it_was_raised() {
        let d = [device("leak", json!({"water_detected": true}))];
        let mut memory = Memory::default();
        let t0 = Utc::now();
        let first = pass(&d, &[], &BTreeMap::new(), t0, at(12, 0), &mut memory);
        let again = pass(
            &d,
            &[],
            &first,
            t0 + Span::minutes(5),
            at(12, 5),
            &mut memory,
        );
        assert_eq!(first, again);
    }

    /// A rule turned off and on again counts "for 15 minutes" afresh.
    #[test]
    fn a_rule_turned_back_on_counts_its_minutes_again() {
        let now = Utc::now();
        let d = device("freezer", json!({"temperature": -4.0}));
        let mut rule = AlertRule {
            error: None,
            id: "r4".into(),
            device_ids: vec!["freezer".into()],
            attribute: "temperature".into(),
            value: json!(-10),
            op: AlertOp::Above,
            state_label: None,
            after: None,
            until: None,
            for_minutes: Some(15),
            mode: None,
            mode_on: true,
            ..garage_rule()
        };
        let mut memory = Memory::default();
        let mut look = |rule: &AlertRule, when| {
            pass(
                std::slice::from_ref(&d),
                std::slice::from_ref(rule),
                &BTreeMap::new(),
                when,
                at(3, 0),
                &mut memory,
            )
        };
        assert!(look(&rule, now).is_empty());
        rule.enabled = false;
        assert!(look(&rule, now + Span::minutes(1)).is_empty());
        rule.enabled = true;
        let back = now + Span::minutes(60);
        assert!(
            look(&rule, back).is_empty(),
            "raised on a time from before it was off"
        );
        assert_eq!(look(&rule, back + Span::minutes(16)).len(), 1);
    }

    #[test]
    fn a_reading_above_a_line_counts_from_when_it_was_first_seen_there() {
        // The freezer warms: its temperature changes every reading, so its
        // change time can't say how long it has been too warm.
        let now = Utc::now();
        let mut d = device("freezer", json!({"temperature": -4.0}));
        d.attributes_changed_at
            .insert("temperature".into(), now - Span::seconds(30));
        let rule = AlertRule {
            error: None,
            id: "r3".into(),
            device_ids: vec!["freezer".into()],
            attribute: "temperature".into(),
            value: json!(-10),
            op: AlertOp::Above,
            state_label: None,
            after: None,
            until: None,
            for_minutes: Some(15),
            mode: None,
            mode_on: true,
            ..garage_rule()
        };
        let rules = [rule];
        let mut memory = Memory::default();
        assert!(pass(
            &[d.clone()],
            &rules,
            &BTreeMap::new(),
            now,
            at(3, 0),
            &mut memory
        )
        .is_empty());
        let later = now + Span::minutes(16);
        d.attributes_changed_at.insert("temperature".into(), later);
        let out = pass(
            &[d],
            &rules,
            &BTreeMap::new(),
            later,
            at(3, 16),
            &mut memory,
        );
        assert_eq!(
            out["rule:r3:freezer"].reason,
            "temperature above -10 °C for 15 min"
        );
        assert_eq!(out["rule:r3:freezer"].raised_at, now);
    }

    #[test]
    fn an_ignored_alert_is_left_out() {
        let d = [
            device("lock", json!({"battery_pct": 5})),
            device("remote", json!({"battery_pct": 4})),
            device("leak", json!({"water_detected": true})),
        ];
        let now = Utc::now();
        let mut out = pass(
            &d,
            &[],
            &BTreeMap::new(),
            now,
            at(12, 0),
            &mut Memory::default(),
        );
        assert_eq!(out.len(), 3);
        let ignore = AlertIgnore {
            id: "i".into(),
            kind: Some(AlertKind::LowBattery),
            device_id: Some("lock".into()),
            rule_id: None,
            plugin_id: None,
            topic: None,
            key: None,
            until: None,
            note: None,
            by: None,
            created_at: now,
        };
        unignored(&mut out, &[ignore], now);
        assert!(!out.contains_key("low_battery:lock"));
        assert!(out.contains_key("low_battery:remote"));
        assert!(out.contains_key("wet:leak"));
    }

    #[test]
    fn a_new_alert_goes_to_its_rules_channel_or_the_built_in_one() {
        let d = [
            device("garage_door", json!({"open": true})),
            device("lock", json!({"battery_pct": 5})),
            device("leak", json!({"water_detected": true})),
        ];
        let mut rule = garage_rule();
        rule.notify = Some("telegram".into());
        let rules = [rule];
        let out = pass(
            &d,
            &rules,
            &BTreeMap::new(),
            Utc::now(),
            at(23, 0),
            &mut Memory::default(),
        );
        let ch = |id: &str, builtin| channel_for(&out[id], &rules, &[], builtin, false);
        assert_eq!(ch("rule:r1:garage_door", Some("all")), Some("telegram"));
        assert_eq!(ch("wet:leak", Some("all")), Some("all"));
        assert_eq!(ch("wet:leak", None), None);
        // A low battery has [battery]'s own notification.
        assert_eq!(ch("low_battery:lock", Some("all")), None);
    }

    #[test]
    fn an_acknowledgement_marks_the_active_alert_and_keeps_the_first() {
        let handle = AlertsHandle::new();
        let d = [device("leak", json!({"water_detected": true}))];
        let out = pass(
            &d,
            &[],
            &BTreeMap::new(),
            Utc::now(),
            at(12, 0),
            &mut Memory::default(),
        );
        *handle.active.write().unwrap() = out;
        assert!(handle.acknowledge("wet:nothing", "sam").is_none());
        let a = handle.acknowledge("wet:leak", "sam").unwrap();
        assert_eq!(a.acknowledged.as_ref().unwrap().by, "sam");
        let again = handle.acknowledge("wet:leak", "alex").unwrap();
        assert_eq!(again.acknowledged.unwrap().by, "sam");
        assert_eq!(handle.list()[0].acknowledged.as_ref().unwrap().by, "sam");
    }

    #[test]
    fn a_rule_tied_to_a_mode_raises_only_while_the_mode_says_so() {
        let mut rule = garage_rule();
        rule.after = None;
        rule.until = None;
        rule.for_minutes = None;
        rule.mode = Some("core.mode_night".into());
        let door = device("garage_door", json!({ "open": true }));
        let night = |on: bool| device("core.mode_night", json!({ "on": on }));
        let raised = |devices: &[DeviceState], rule: &AlertRule| {
            !pass(
                devices,
                std::slice::from_ref(rule),
                &BTreeMap::new(),
                Utc::now(),
                at(12, 0),
                &mut Memory::default(),
            )
            .is_empty()
        };
        assert!(raised(&[door.clone(), night(true)], &rule));
        assert!(!raised(&[door.clone(), night(false)], &rule));
        // A mode that is gone raises nothing, rather than everything.
        assert!(!raised(std::slice::from_ref(&door), &rule));
        rule.mode_on = false;
        assert!(raised(&[door.clone(), night(false)], &rule));
        assert!(!raised(&[door, night(true)], &rule));
    }

    #[test]
    fn trying_a_rule_says_what_each_device_would_do_and_raises_nothing() {
        let mut rule = garage_rule();
        rule.device_ids = vec!["garage_door".into(), "side".into(), "gone".into()];
        rule.for_minutes = None;
        let devices = [
            device("garage_door", json!({ "open": true })),
            device("side", json!({ "open": false })),
        ];
        let now = Utc::now();
        let inside = try_rule(&rule, &devices, now, at(23, 0));
        assert_eq!(
            inside.iter().map(|t| t.outcome).collect::<Vec<_>>(),
            ["raises", "no", "missing"]
        );
        let outside = try_rule(&rule, &devices, now, at(12, 0));
        assert_eq!(outside[0].outcome, "outside");
        assert_eq!(outside[0].why, Some("time"));
        rule.for_minutes = Some(10);
        let waiting = try_rule(&rule, &devices, now, at(23, 0));
        assert_eq!(waiting[0].outcome, "waiting");
        assert_eq!(waiting[0].minutes_left, Some(10));
    }

    #[test]
    fn a_quiet_kind_is_listed_and_never_sent() {
        let devices = [wled("porch")];
        let plugins = plugins_saying(
            "porch",
            "plugin.wled",
            vec![PluginAlert::new("firmware_update", "Firmware 17 is out")],
        );
        let quiet = [AlertTopicSetting {
            quiet: Some(true),
            plugin_id: "plugin.wled".into(),
            topic: "firmware_update".into(),
            enabled: Some(true),
            notify: Some("phone".into()),
        }];
        let got = from_plugins(&devices, &plugins, &quiet, &BTreeMap::new(), Utc::now());
        let alert = got.values().next().expect("still listed");
        assert!(alert.quiet);
        assert_eq!(channel_for(alert, &[], &quiet, Some("house"), true), None);
    }

    #[test]
    fn numbers_compare_as_numbers() {
        assert!(same(&json!(1), &json!(1.0)));
        assert!(same(&json!("on"), &json!("on")));
        assert!(!same(&json!(true), &json!(1)));
    }

    #[test]
    fn a_reason_follows_a_name_in_its_own_case_when_it_is_a_title() {
        assert_eq!(lower_first("Battery low"), "battery low");
        assert_eq!(
            lower_first("Lost connection to the bridge"),
            "lost connection to the bridge"
        );
        assert_eq!(
            lower_first("Severe Thunderstorm Warning until 7:45 PM"),
            "Severe Thunderstorm Warning until 7:45 PM"
        );
        assert_eq!(lower_first("NWS can't be reached"), "NWS can't be reached");
        assert_eq!(lower_first("A"), "a");
        assert_eq!(lower_first(""), "");
    }
}
