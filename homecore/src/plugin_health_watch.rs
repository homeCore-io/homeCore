//! Tells the alerts engine who the broker keeps knocking off, and restarts a
//! plugin core is running, at most once an hour, when it is one of them. A
//! plugin the operator stopped, never started or removed is left alone.
//!
//! The restart is for the case where the other connection is the plugin's
//! own (a second client inside it, or a copy core left behind): a fresh
//! process ends that. When the other connection is somewhere else, a restart
//! changes nothing, so it is not repeated for [`RESTART_EVERY`]; the alert
//! stays up and says what to look for. See `hc_core::plugin_health`.
//!
//! Each restart goes into the plugin's health as `remediation`, with whether
//! the knock-offs stopped after it (`hc_core::plugin_remediation`).
//!
//! [`spawn_silence`] works out which plugins are `silent`
//! (`hc_core::plugin_silence`): it counts the commands it sees go to each
//! device and reads when each device was last heard from.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hc_api::{PluginCommand, PluginCommandChannels, PluginRecord};
use hc_broker::KnockedOff;
use hc_core::alerts::AlertsHandle;
use hc_core::plugin_health::{Knocked, KNOCKED_AT, KNOCKED_WINDOW};
use hc_core::plugin_remediation::{Restart, KNOCKED_OFF_REASON};
use hc_core::plugin_silence::{judge, Silent};
use std::sync::Arc;
use tokio::sync::mpsc::Sender;
use tokio::sync::{watch, RwLock};
use tracing::warn;

/// How often the broker's knock-offs are looked at.
const EVERY: Duration = Duration::from_secs(10);
/// The least time between two restarts of one plugin for being knocked off.
const RESTART_EVERY: chrono::Duration = chrono::Duration::hours(1);

/// Each plugin placed on a plugin runtime, with that runtime's name.
fn on_runtime(store: &hc_state::StateStore) -> anyhow::Result<BTreeMap<String, String>> {
    let runtimes = store.plugin_runtimes();
    let names: HashMap<String, String> = runtimes
        .list()?
        .into_iter()
        .map(|r| (r.runtime_id, r.name))
        .collect();
    Ok(runtimes
        .all_placements()?
        .into_iter()
        .map(|p| {
            let name = names
                .get(&p.runtime_id)
                .cloned()
                .unwrap_or_else(|| "its runtime".into());
            (p.plugin_id, name)
        })
        .collect())
}

pub fn spawn(
    knocked: KnockedOff,
    alerts: AlertsHandle,
    commands: PluginCommandChannels,
    plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
    store: hc_state::StateStore,
    mut shutdown: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut restarted: HashMap<String, DateTime<Utc>> = HashMap::new();
        let mut tick = tokio::time::interval(EVERY);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.changed() => return,
            }
            let now = Utc::now();
            let recent: BTreeMap<String, Knocked> = knocked
                .since(now - KNOCKED_WINDOW)
                .into_iter()
                .map(|(id, k)| {
                    (
                        id,
                        Knocked {
                            count: k.count,
                            first: k.first,
                            last: k.last,
                        },
                    )
                })
                .collect();
            alerts.set_knocked(recent.clone());

            // The plugins core is running now, with a sender for each, cloned
            // so no lock is held while a send waits on a supervisor.
            let running: HashMap<String, Sender<PluginCommand>> = {
                let records = plugins.read().await;
                let channels = commands.read().await;
                channels
                    .iter()
                    .filter(|(id, _)| records.get(*id).is_some_and(supervised_and_running))
                    .map(|(id, tx)| (id.clone(), tx.clone()))
                    .collect()
            };
            alerts.set_runs(running.keys().cloned().collect());
            match on_runtime(&store) {
                Ok(placed) => alerts.set_on_runtime(placed),
                Err(e) => warn!(
                    error = %e,
                    "Could not read what is placed on the plugin runtimes ({e}), so a placed \
                     plugin that is not connected may be told to start by hand this time. It \
                     is read again in {} seconds",
                    EVERY.as_secs()
                ),
            }
            for id in to_restart(&recent, &restarted, now, |id| running.contains_key(id)) {
                let Some(tx) = running.get(&id) else {
                    continue;
                };
                warn!(
                    plugin_id = %id,
                    knocked_off = recent[&id].count,
                    "{id} keeps being knocked off the broker by another connection using its \
                     client id ({} times lately); restarting it (at most once an hour) in case \
                     that connection is its own. If not, find the other client using {id}",
                    recent[&id].count
                );
                // `RestartIfRunning`, not `Restart`: a plugin stopped since the
                // check above stays stopped. A full queue means its supervisor
                // is busy with another command; the attempt counts either way,
                // so it isn't tried again every pass.
                let sent = tx.try_send(PluginCommand::RestartIfRunning).is_ok();
                alerts.record_restart(
                    &id,
                    Restart {
                        at: now,
                        reason: KNOCKED_OFF_REASON.into(),
                        sent,
                    },
                );
                restarted.insert(id, now);
            }
        }
    });
}

/// Whether core's supervisor is running this plugin now: one core launches,
/// and not stopped (by the operator, by being disabled and never started, or
/// by being removed). `offline` counts: core is relaunching it after a crash.
fn supervised_and_running(r: &PluginRecord) -> bool {
    r.managed
        && matches!(
            r.status.as_str(),
            "active" | "starting" | "not_responding" | "offline"
        )
}

/// The plugins core runs that are being knocked off and haven't been
/// restarted for it within [`RESTART_EVERY`].
fn to_restart(
    recent: &BTreeMap<String, Knocked>,
    restarted: &HashMap<String, DateTime<Utc>>,
    now: DateTime<Utc>,
    runs: impl Fn(&str) -> bool,
) -> Vec<String> {
    recent
        .iter()
        .filter(|(id, k)| {
            k.count >= KNOCKED_AT
                && runs(id)
                && restarted
                    .get(*id)
                    .is_none_or(|at| now - *at >= RESTART_EVERY)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// How often silence is worked out.
const SILENCE_EVERY: Duration = Duration::from_secs(30);
/// The most command times kept: a busy house sends far fewer in the window.
const MOST_COMMANDS_KEPT: usize = 20_000;

/// Works out which plugins are silent every [`SILENCE_EVERY`] and hands the
/// answer to the alerts engine. Commands are counted from the MQTT traffic
/// core sees on `homecore/devices/{id}/cmd`, whoever sent them (rules, the
/// API, scenes, another client).
pub fn spawn_silence(
    store: hc_state::StateStore,
    mqtt: hc_core::EventBus,
    alerts: AlertsHandle,
    silent_after: chrono::Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut rx = mqtt.subscribe();
    tokio::spawn(async move {
        let mut commands: VecDeque<(String, DateTime<Utc>)> = VecDeque::new();
        let mut tick = tokio::time::interval(SILENCE_EVERY);
        loop {
            tokio::select! {
                _ = shutdown.changed() => return,
                got = rx.recv() => match got {
                    Ok(hc_types::event::Event::MqttMessage { topic, timestamp, .. }) => {
                        if let Some(device) = commanded_device(&topic) {
                            commands.push_back((device.to_string(), timestamp));
                            if commands.len() > MOST_COMMANDS_KEPT {
                                commands.pop_front();
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            missed = n,
                            "Plugin silence watch: fell behind the MQTT bus and missed {n} \
                             messages; device commands among them aren't counted when working \
                             out which plugins have gone silent"
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                _ = tick.tick() => {
                    let now = Utc::now();
                    while commands.front().is_some_and(|(_, t)| now - *t > silent_after) {
                        commands.pop_front();
                    }
                    let devices = match store.list_devices().await {
                        Ok(d) => d,
                        Err(e) => {
                            warn!(
                                error = %e,
                                "Plugin silence watch: the device list can't be read ({e}), so \
                                 which plugins have gone silent is not worked out this time; \
                                 trying again in {} s",
                                SILENCE_EVERY.as_secs()
                            );
                            continue;
                        }
                    };
                    let devices: Vec<(String, String, DateTime<Utc>)> = devices
                        .into_iter()
                        .map(|d| (d.device_id, d.plugin_id, d.last_seen))
                        .collect();
                    let silent = silent_plugins(
                        &devices,
                        &commands,
                        &alerts.last_heartbeats(),
                        &alerts.last_ok_commands(),
                        now,
                        silent_after,
                    );
                    alerts.set_silent(silent);
                }
            }
        }
    });
}

/// The device a command is for. Not `cmd/result`.
fn commanded_device(topic: &str) -> Option<String> {
    hc_types::device_id::parse_device_topic(topic)
        .filter(|t| t.kind == "cmd")
        .map(|t| t.device_id())
}

/// Every silent plugin, from `(device id, plugin id, last seen)` for each
/// device, the commands sent, each plugin's last heartbeat, and when a
/// command to each plugin's devices was last confirmed.
fn silent_plugins(
    devices: &[(String, String, DateTime<Utc>)],
    commands: &VecDeque<(String, DateTime<Utc>)>,
    heartbeats: &BTreeMap<String, DateTime<Utc>>,
    answered: &BTreeMap<String, DateTime<Utc>>,
    now: DateTime<Utc>,
    silent_after: chrono::Duration,
) -> BTreeMap<String, Silent> {
    let mut seen: HashMap<&str, Vec<DateTime<Utc>>> = HashMap::new();
    let mut owner: HashMap<&str, &str> = HashMap::new();
    for (device, plugin, last_seen) in devices {
        seen.entry(plugin).or_default().push(*last_seen);
        owner.insert(device, plugin);
    }
    let mut sent: HashMap<&str, Vec<DateTime<Utc>>> = HashMap::new();
    for (device, at) in commands {
        if let Some(plugin) = owner.get(device.as_str()) {
            sent.entry(plugin).or_default().push(*at);
        }
    }
    seen.iter()
        .filter_map(|(plugin, last_seen)| {
            let cmds = sent.get(plugin).map(Vec::as_slice).unwrap_or_default();
            let s = judge(
                last_seen,
                answered.get(*plugin).copied(),
                cmds,
                heartbeats.get(*plugin).copied(),
                now,
                silent_after,
            )?;
            Some((plugin.to_string(), s))
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn fight(n: usize, now: DateTime<Utc>) -> Knocked {
        Knocked {
            count: n,
            first: now,
            last: now,
        }
    }

    #[test]
    fn a_plugin_core_runs_that_keeps_being_knocked_off_is_restarted_once_an_hour() {
        let now = Utc::now();
        let recent = BTreeMap::from([
            ("plugin.hue".to_string(), fight(150, now)),
            ("plugin.once".to_string(), fight(1, now)),
            ("plugin.remote".to_string(), fight(150, now)),
        ]);
        let runs = |id: &str| id != "plugin.remote";
        assert_eq!(
            to_restart(&recent, &HashMap::new(), now, runs),
            ["plugin.hue"]
        );

        let restarted = HashMap::from([(
            "plugin.hue".to_string(),
            now - chrono::Duration::minutes(10),
        )]);
        assert!(to_restart(&recent, &restarted, now, runs).is_empty());

        let restarted = HashMap::from([(
            "plugin.hue".to_string(),
            now - chrono::Duration::minutes(61),
        )]);
        assert_eq!(to_restart(&recent, &restarted, now, runs), ["plugin.hue"]);
    }

    #[test]
    fn only_a_devices_own_command_topic_counts() {
        // The flat shape of before instances is no command topic.
        assert_eq!(commanded_device("homecore/devices/hue_1/cmd"), None);
        assert_eq!(commanded_device("homecore/devices/hue/x/cmd/result"), None);
        assert_eq!(commanded_device("homecore/devices/hue/x/state"), None);
        assert_eq!(commanded_device("homecore/devices//cmd"), None);
        assert_eq!(
            commanded_device("homecore/devices/hue/x/cmd"),
            Some("hue.x".into())
        );
        assert_eq!(commanded_device("homecore/devices/hue.x/cmd"), None);
    }

    #[test]
    fn a_plugin_whose_devices_ignore_commands_is_silent() {
        let now = Utc::now();
        let m = chrono::Duration::minutes;
        let devices = vec![
            ("hue_1".to_string(), "plugin.hue".to_string(), now - m(50)),
            ("hue_2".to_string(), "plugin.hue".to_string(), now - m(40)),
            ("wled_1".to_string(), "plugin.wled".to_string(), now - m(50)),
            (
                "yolink_1".to_string(),
                "plugin.yolink".to_string(),
                now - m(2),
            ),
        ];
        let commands = VecDeque::from([
            ("hue_1".to_string(), now - m(20)),
            ("hue_2".to_string(), now - m(10)),
            ("yolink_1".to_string(), now - m(10)),
            ("unknown".to_string(), now - m(10)),
        ]);
        let heartbeats = BTreeMap::from([
            ("plugin.hue".to_string(), now),
            ("plugin.wled".to_string(), now),
            ("plugin.yolink".to_string(), now),
        ]);
        let silent = silent_plugins(
            &devices,
            &commands,
            &heartbeats,
            &BTreeMap::new(),
            now,
            hc_core::plugin_silence::SILENT_AFTER,
        );
        // wled is quiet but was sent nothing; yolink answered.
        assert_eq!(silent.keys().collect::<Vec<_>>(), ["plugin.hue"]);
        assert_eq!(silent["plugin.hue"].commands, 2);
        assert_eq!(silent["plugin.hue"].devices, 2);

        // hue's devices answer with command results only: a confirmed
        // command is word back.
        let answered = BTreeMap::from([("plugin.hue".to_string(), now - m(9))]);
        let silent = silent_plugins(
            &devices,
            &commands,
            &heartbeats,
            &answered,
            now,
            hc_core::plugin_silence::SILENT_AFTER,
        );
        assert!(silent.is_empty());
    }

    /// Only a plugin core's supervisor is running now gets the automatic
    /// restart, and health's "homeCore restarts it".
    #[test]
    fn only_a_plugin_core_is_running_counts_as_run_by_core() {
        let rec = |status: &str, managed: bool| {
            let mut r = PluginRecord::managed_seed("plugin.x".into(), None, None, true, None);
            r.status = status.into();
            r.managed = managed;
            r
        };
        for status in ["active", "starting", "not_responding", "offline"] {
            assert!(supervised_and_running(&rec(status, true)), "{status}");
        }
        // Stopped by the operator, disabled and never started, or removed.
        assert!(!supervised_and_running(&rec("stopped", true)));
        // Run somewhere else.
        assert!(!supervised_and_running(&rec("active", false)));
    }
}
