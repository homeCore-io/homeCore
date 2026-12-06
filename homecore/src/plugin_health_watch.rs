//! Tells the alerts engine who the broker keeps knocking off, and restarts a
//! plugin core runs, once, when it is one of them.
//!
//! The restart is for the case where the other connection is the plugin's
//! own (a second client inside it, or a copy core left behind): a fresh
//! process ends that. When the other connection is somewhere else, a restart
//! changes nothing, so it is not repeated for [`RESTART_EVERY`]; the alert
//! stays up and says what to look for. See `hc_core::plugin_health`.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hc_api::{PluginCommand, PluginCommandChannels};
use hc_broker::KnockedOff;
use hc_core::alerts::AlertsHandle;
use hc_core::plugin_health::{Knocked, KNOCKED_AT, KNOCKED_WINDOW};
use tokio::sync::watch;
use tracing::warn;

/// How often the broker's knock-offs are looked at.
const EVERY: Duration = Duration::from_secs(10);
/// The least time between two restarts of one plugin for being knocked off.
const RESTART_EVERY: chrono::Duration = chrono::Duration::hours(1);

pub fn spawn(
    knocked: KnockedOff,
    alerts: AlertsHandle,
    commands: PluginCommandChannels,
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

            let channels = commands.read().await;
            for id in to_restart(&recent, &restarted, now, |id| channels.contains_key(id)) {
                let Some(tx) = channels.get(&id) else {
                    continue;
                };
                warn!(
                    plugin_id = %id,
                    knocked_off = recent[&id].count,
                    "Plugin keeps being knocked off the broker by another connection under its id; \
                     restarting it once in case that connection is its own"
                );
                if tx.send(PluginCommand::Restart).await.is_ok() {
                    restarted.insert(id, now);
                }
            }
        }
    });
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
}
