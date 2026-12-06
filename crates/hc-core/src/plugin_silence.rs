//! **silent**: a plugin that is running but whose devices have stopped
//! answering.
//!
//! The rule, kept simple enough to say in one breath:
//!
//! > The plugin sent a heartbeat in the last [`HEARTBEAT_FRESH`], owns at
//! > least one device, **none** of its devices has been heard from (its
//! > `last_seen`) in the last `silent_after` (30 minutes unless
//! > `[alerts] plugin_silent_after_mins` says otherwise), and homeCore sent
//! > its devices at least one command in that time, at least [`GRACE`] ago.
//!
//! A command the plugin confirmed counts as word back from its devices too
//! (see [`crate::command_confirm`]): some answer only through a command
//! result, never a state change, so their `last_seen` stays old.
//!
//! Quiet devices alone don't count: plenty of devices only speak when
//! something changes, and a house can be still for hours. Commands that get
//! no word back from any device do. One or two such commands make it
//! **degraded**; [`FAILING_AT`] or more, **failing** — every one of them went
//! unconfirmed.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::plugin_health::{HealthProblem, HealthState};

pub const SILENT: &str = "silent";
/// The default for `silent_after`.
pub const SILENT_AFTER: Duration = Duration::minutes(30);
/// How recent a heartbeat must be for the plugin to count as running.
pub const HEARTBEAT_FRESH: Duration = Duration::minutes(3);
/// A command younger than this hasn't had its chance to be answered yet.
pub const GRACE: Duration = Duration::minutes(1);
/// Unanswered commands that make it failing.
pub const FAILING_AT: usize = 3;

/// A plugin judged silent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Silent {
    /// Commands sent to its devices in the window, none answered.
    pub commands: usize,
    /// Its devices.
    pub devices: usize,
    /// When any of its devices was last heard from, or a command to them
    /// last confirmed.
    pub last_seen: DateTime<Utc>,
    /// The window used.
    #[serde(skip)]
    pub silent_after: Duration,
}

/// Whether one plugin is silent, from its devices' `last_seen`, when a
/// command to them was last confirmed (`answered`), the times commands were
/// sent to them, and its last heartbeat.
pub fn judge(
    last_seen: &[DateTime<Utc>],
    answered: Option<DateTime<Utc>>,
    commands: &[DateTime<Utc>],
    heartbeat: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    silent_after: Duration,
) -> Option<Silent> {
    let running = heartbeat.is_some_and(|h| now - h <= HEARTBEAT_FRESH);
    let newest = (*last_seen.iter().max()?).max(answered.unwrap_or(DateTime::<Utc>::MIN_UTC));
    if !running || now - newest < silent_after {
        return None;
    }
    let unanswered = commands
        .iter()
        .filter(|t| now - **t <= silent_after && now - **t >= GRACE && **t > newest)
        .count();
    (unanswered > 0).then_some(Silent {
        commands: unanswered,
        devices: last_seen.len(),
        last_seen: newest,
        silent_after,
    })
}

impl Silent {
    pub fn problem(&self) -> HealthProblem {
        let mins = self.silent_after.num_minutes();
        HealthProblem {
            code: SILENT.into(),
            state: if self.commands >= FAILING_AT {
                HealthState::Failing
            } else {
                HealthState::Degraded
            },
            message: format!(
                "Running, but none of its devices has said anything in {mins} minutes, though \
                 homeCore sent them commands. Commands to its devices are probably not arriving."
            ),
            remedy: Some(
                "Check that the plugin can still reach its hub or devices (its notices and log say \
                 so), and that nothing else is connected under its id (see the broker's \
                 connections). Restarting the plugin often brings it back."
                    .into(),
            ),
            source: "homecore".into(),
            count: Some(self.commands),
            since: Some(self.last_seen),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mins(n: i64) -> Duration {
        Duration::minutes(n)
    }

    #[test]
    fn commands_with_no_word_back_make_a_plugin_silent() {
        let now = Utc::now();
        let seen = [now - mins(45), now - mins(50)];
        let s = judge(&seen, None, &[now - mins(10)], Some(now), now, SILENT_AFTER).unwrap();
        assert_eq!(s.commands, 1);
        assert_eq!(s.devices, 2);
        assert_eq!(s.problem().state, HealthState::Degraded);

        let many = [now - mins(20), now - mins(10), now - mins(5)];
        let s = judge(&seen, None, &many, Some(now), now, SILENT_AFTER).unwrap();
        assert_eq!(s.problem().state, HealthState::Failing);
        assert_eq!(s.problem().count, Some(3));
    }

    /// Devices that answer only with a command result never update their
    /// `last_seen`: a confirmed command is word back all the same.
    #[test]
    fn a_confirmed_command_is_word_back() {
        let now = Utc::now();
        let seen = [now - mins(300)];
        let cmds = [now - mins(20), now - mins(10), now - mins(5)];
        assert!(judge(
            &seen,
            Some(now - mins(5)),
            &cmds,
            Some(now),
            now,
            SILENT_AFTER
        )
        .is_none());
        // Only the commands since the last confirmed one count.
        let s = judge(
            &seen,
            Some(now - mins(15)),
            &cmds,
            Some(now),
            now,
            SILENT_AFTER,
        );
        assert!(s.is_none(), "answered 15 minutes ago is within the window");
        let s = judge(
            &seen,
            Some(now - mins(40)),
            &cmds,
            Some(now),
            now,
            SILENT_AFTER,
        )
        .unwrap();
        assert_eq!(s.commands, 3);
    }

    #[test]
    fn quiet_devices_alone_are_not_silent() {
        let now = Utc::now();
        let seen = [now - mins(300)];
        assert!(judge(&seen, None, &[], Some(now), now, SILENT_AFTER).is_none());
        // Nor a command too new to have been answered.
        let fresh = [now - Duration::seconds(20)];
        assert!(judge(&seen, None, &fresh, Some(now), now, SILENT_AFTER).is_none());
    }

    #[test]
    fn a_device_heard_from_lately_or_a_plugin_not_running_is_not_silent() {
        let now = Utc::now();
        let cmds = [now - mins(10)];
        let seen = [now - mins(45), now - mins(2)];
        assert!(judge(&seen, None, &cmds, Some(now), now, SILENT_AFTER).is_none());
        let old = [now - mins(45)];
        assert!(judge(&old, None, &cmds, Some(now - mins(10)), now, SILENT_AFTER).is_none());
        assert!(judge(&old, None, &cmds, None, now, SILENT_AFTER).is_none());
        // No devices: nothing to be silent about.
        assert!(judge(&[], None, &cmds, Some(now), now, SILENT_AFTER).is_none());
    }

    #[test]
    fn the_window_is_configurable() {
        let now = Utc::now();
        let seen = [now - mins(12)];
        let cmds = [now - mins(5)];
        assert!(judge(&seen, None, &cmds, Some(now), now, SILENT_AFTER).is_none());
        assert!(judge(&seen, None, &cmds, Some(now), now, mins(10)).is_some());
    }
}
