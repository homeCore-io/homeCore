//! Scheduler — fires time-based triggers onto the event bus.
//!
//! Watches all enabled `TimeOfDay` and `SunEvent` rules and emits a synthetic
//! event at the right moment so the rule engine can evaluate them normally.
//!
//! Solar event support (sunrise/sunset) is computed locally from lat/lon
//! without any cloud dependency.
//!
//! # Catch-up on restart
//!
//! On startup the scheduler performs a one-time catch-up pass before entering
//! the main loop.  Any rule whose trigger time falls within the configured
//! `catchup_window_minutes` window (i.e. `[now - window, this minute)` in
//! local time) is fired immediately. The current minute is left to the main
//! loop's first tick, so a trigger due in it fires once, not twice.  This handles the common case of a process restart
//! shortly after a solar or time-of-day trigger was due.

use crate::calendar_store::CalendarHandle;
use crate::EventBus;
use crate::RuleSet;
use chrono::{Datelike, NaiveTime, Offset, Timelike};
use cron::Schedule;
use dashmap::DashMap;
use hc_types::event::Event;
use hc_types::rule::{PeriodicUnit, Rule, SunEventType, Trigger};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use uuid::Uuid;

pub struct Scheduler {
    pub_bus: EventBus,
    latitude: f64,
    longitude: f64,
    /// Shared rule set — reads the live handle each tick so hot-reloaded
    /// time-based rules take effect immediately without a restart.
    rules: Arc<RuleSet>,
    /// How many minutes back from now to search for missed triggers on startup.
    /// Set to 0 to disable catch-up entirely.
    catchup_window_minutes: u32,
    /// Tracks when each Periodic rule last fired so we can compare elapsed time.
    pub(crate) last_periodic_fire: Arc<DashMap<Uuid, Instant>>,
    /// Optional calendar store for `CalendarEvent` triggers.
    calendar: Option<CalendarHandle>,
    /// The active alerts, for `AlertActiveFor` triggers.
    alerts: Option<crate::alerts::AlertsHandle>,
    /// `(rule, alert)` pairs an `AlertActiveFor` has fired for — each alert
    /// fires a rule once, however long it then lasts.
    alert_fired: Arc<DashMap<(Uuid, String), ()>>,
    /// Where the scheduler notes the last minute it looked at, so a start
    /// knows how long it was really away.
    alive_file: Option<std::path::PathBuf>,
    /// The last minute the run before this one looked at, read at start:
    /// what was due by then, that run saw to.
    earlier_run: Option<chrono::DateTime<chrono::Utc>>,
}

impl Scheduler {
    pub fn new(
        pub_bus: EventBus,
        latitude: f64,
        longitude: f64,
        rules: Arc<RuleSet>,
        catchup_window_minutes: u32,
    ) -> Self {
        Self {
            pub_bus,
            latitude,
            longitude,
            rules,
            catchup_window_minutes,
            last_periodic_fire: Arc::new(DashMap::new()),
            calendar: None,
            alerts: None,
            alert_fired: Arc::new(DashMap::new()),
            alive_file: None,
            earlier_run: None,
        }
    }

    /// Keep the last minute looked at in this file. Without it a start
    /// assumes it was away for the whole catch-up window.
    pub fn with_alive_file(mut self, path: std::path::PathBuf) -> Self {
        self.alive_file = Some(path);
        self
    }

    /// The last minute an earlier run looked at, if it left word.
    fn last_alive(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let path = self.alive_file.as_ref()?;
        match std::fs::read_to_string(path) {
            Ok(text) => match chrono::DateTime::parse_from_rfc3339(text.trim()) {
                Ok(t) => Some(t.with_timezone(&chrono::Utc)),
                Err(e) => {
                    warn!(file = %path.display(), error = %e, "The scheduler's note of when it last ran ({}) is not a time: {e}. This start assumes homeCore was away for the whole catch-up window; the note is rewritten within a minute", path.display());
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                warn!(file = %path.display(), error = %e, "Could not read the scheduler's note of when it last ran ({}): {e}. This start assumes homeCore was away for the whole catch-up window", path.display());
                None
            }
        }
    }

    /// Attach the alerts, so `AlertActiveFor` triggers are evaluated.
    pub fn with_alerts(mut self, handle: crate::alerts::AlertsHandle) -> Self {
        self.alerts = Some(handle);
        self
    }

    /// Fire each rule whose `AlertActiveFor` an alert has now lasted long
    /// enough for — once per alert. The alert rides in the tick, so the rule
    /// acts on it as on any alert that started it.
    fn fire_alerts_active_for(&self, rules: &[Rule]) {
        let Some(handle) = &self.alerts else {
            return;
        };
        let active = handle.list();
        // Forget the pairs whose alert has cleared: if it comes back, it is
        // a new alert, and may fire again.
        self.alert_fired
            .retain(|(_, id), _| active.iter().any(|a| &a.id == id));
        let now = chrono::Utc::now();
        for rule in rules.iter().filter(|r| r.enabled) {
            for t in rule.all_triggers() {
                let Trigger::AlertActiveFor { filter, minutes } = t else {
                    continue;
                };
                for alert in active.iter().filter(|a| filter.matches(a)) {
                    let lasted = now.signed_duration_since(alert.raised_at).num_minutes();
                    let key = (rule.id, alert.id.clone());
                    if lasted < i64::from(*minutes) || self.alert_fired.contains_key(&key) {
                        continue;
                    }
                    self.alert_fired.insert(key, ());
                    // Which pairs have fired is kept in memory only, so after
                    // a restart every alert still standing fired its rules
                    // again: a leak since yesterday shut the valve and sent
                    // its message at each start. What was already due when
                    // the run before this one last looked, that run fired.
                    //
                    // That holds for the alerts whose time only the alerts
                    // engine knows too (a device offline, an alert rule on
                    // "above"/"below", a plugin alert without a `since`):
                    // it notes each standing alert's `raised_at` and takes
                    // it up again at start (`alerts::restore_raised`). Only
                    // when that note is lost does such an alert start over,
                    // and fire again once it has lasted its minutes anew.
                    if fired_by_earlier_run(alert.raised_at, *minutes, self.earlier_run) {
                        debug!(rule_id = %rule.id, alert = %alert.id, "Scheduler: AlertActiveFor was due before this start; the run before fired it");
                        continue;
                    }
                    debug!(rule_id = %rule.id, alert = %alert.id, "Scheduler firing AlertActiveFor");
                    let _ = self.pub_bus.publish(Event::Custom {
                        timestamp: now,
                        event_type: "scheduler_tick".into(),
                        payload: serde_json::json!({ "rule_id": rule.id, "alert": alert }),
                    });
                }
            }
        }
    }

    /// Attach a calendar handle so `CalendarEvent` triggers are evaluated.
    pub fn with_calendar(mut self, handle: CalendarHandle) -> Self {
        self.calendar = Some(handle);
        self
    }

    /// Drive the scheduler loop.  Ticks once per minute and fires any rules
    /// whose `TimeOfDay`, `SunEvent`, or `Cron` trigger matches the current time.
    ///
    /// Stops cleanly when `shutdown` receives `true`.
    pub async fn run(mut self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        info!(
            lat = self.latitude,
            lon = self.longitude,
            catchup_window_minutes = self.catchup_window_minutes,
            "Scheduler started: time, sun and cron triggers run at {:.4}, {:.4}; triggers missed up to {} minutes ago while homeCore was down are run now",
            self.latitude,
            self.longitude,
            self.catchup_window_minutes
        );

        // ── Startup catch-up ────────────────────────────────────────────────
        let last_alive = self.last_alive();
        self.earlier_run = last_alive;
        if self.catchup_window_minutes > 0 {
            self.fire_catchup(last_alive).await;
        }
        let mut note_failed = false;

        // The local minute the last tick looked at, and the local minute each
        // rule's time of day last fired at. Times of day go by the wall clock,
        // which daylight saving moves: going back, 01:30 came round twice and
        // fired twice; going forward, 02:30 never came and never fired.
        // A minute the earlier run already looked at is not looked at again
        // by this one: restarted at 07:00:20, "at 07:00" ran a second time.
        let mut prev_minute: Option<chrono::NaiveDateTime> = last_alive
            .map(|t| {
                let t = t.with_timezone(&hc_time::now_local().timezone());
                t.date_naive()
                    .and_time(t.time().with_second(0).unwrap_or(t.time()))
            })
            .filter(|m| {
                let now = hc_time::now_local();
                *m == now
                    .date_naive()
                    .and_time(now.time().with_second(0).unwrap_or(now.time()))
            });
        let mut fired_at: std::collections::HashMap<Uuid, chrono::NaiveDateTime> =
            std::collections::HashMap::new();
        // When the last tick looked, for cron: each tick takes up where the
        // one before stopped.
        let mut prev_tick: Option<chrono::DateTime<chrono_tz::Tz>> = None;

        // ── Main polling loop ───────────────────────────────────────────────
        loop {
            let now = hc_time::now_local();
            let current_time = now.time().with_second(0).unwrap_or(now.time());
            let current_day = now.weekday();
            let this_minute = now.date_naive().and_time(current_time);

            debug!(current_time = %current_time, "Scheduler tick");

            // A minute is looked at once: waking a hair early by the wall
            // clock would otherwise look at the one before again.
            if prev_minute != Some(this_minute) {
                if let Some(path) = &self.alive_file {
                    match std::fs::write(path, chrono::Utc::now().to_rfc3339()) {
                        Ok(()) => note_failed = false,
                        // Said once, not every minute.
                        Err(e) if !note_failed => {
                            note_failed = true;
                            warn!(file = %path.display(), error = %e, "The scheduler could not note when it last ran in {}: {e}. Triggers still run; after a restart, ones due in the last {} minutes may run a second time. It is tried again every minute", path.display(), self.catchup_window_minutes);
                        }
                        Err(_) => {}
                    }
                }
                // Hold the read lock only for the duration of the tick evaluation.
                {
                    let rules = self.rules.read().await;
                    for rule in rules.iter() {
                        if !rule.enabled {
                            continue;
                        }
                        let time_of_day_due = fired_at.get(&rule.id) != Some(&this_minute)
                            && rule.all_triggers().any(|trigger| match trigger {
                                Trigger::TimeOfDay { time, days } => {
                                    let on = |day: chrono::Weekday| {
                                        days.is_empty() || days.contains(&day)
                                    };
                                    (times_match(*time, current_time) && on(current_day))
                                        || skipped_over(*time, prev_minute, this_minute)
                                            .is_some_and(|at| on(at.weekday()))
                                }
                                _ => false,
                            });
                        let fires = rule.all_triggers().any(|trigger| match trigger {
                        Trigger::TimeOfDay { .. } => time_of_day_due,
                        Trigger::SunEvent {
                            event,
                            offset_minutes,
                        } => {
                            if let Some(sun_time) = solar_event_time(
                                self.latitude,
                                self.longitude,
                                now.date_naive(),
                                *event,
                                *offset_minutes,
                            ) {
                                debug!(
                                    rule_name    = %rule.name,
                                    event        = ?event,
                                    sun_time     = %sun_time,
                                    current_time = %current_time,
                                    matches      = times_match(sun_time, current_time),
                                    "Scheduler: SunEvent check"
                                );
                                sun_due(sun_time, current_time, prev_minute, this_minute)
                            } else {
                                debug!(rule_name = %rule.name, event = ?event, "Scheduler: SunEvent returned None (polar?)");
                                false
                            }
                        }
                        Trigger::Cron { expression } => {
                            cron_fires_since(expression, prev_tick.as_ref(), &now, &rule.name)
                        }
                        Trigger::Periodic { every_n, unit } => {
                            let period_secs = periodic_to_secs(*every_n, unit);
                            match self.last_periodic_fire.get(&rule.id) {
                                Some(last) => periodic_due(last.elapsed(), period_secs),
                                None => true, // never fired — fire immediately
                            }
                        }
                        _ => false,
                    });

                        if fires {
                            if time_of_day_due {
                                fired_at.insert(rule.id, this_minute);
                            }
                            if rule
                                .all_triggers()
                                .any(|t| matches!(t, Trigger::Periodic { .. }))
                            {
                                self.last_periodic_fire.insert(rule.id, Instant::now());
                            }
                            debug!(rule_id = %rule.id, "Scheduler firing time trigger");
                            // Emit a synthetic Custom event that the engine interprets as
                            // a manual fire for this specific rule.
                            let _ = self.pub_bus.publish(Event::Custom {
                                timestamp: chrono::Utc::now(),
                                event_type: "scheduler_tick".into(),
                                payload: serde_json::json!({ "rule_id": rule.id }),
                            });
                        }
                    }

                    // ── AlertActiveFor triggers ───────────────────────────────────
                    self.fire_alerts_active_for(&rules);

                    // ── CalendarEvent triggers ────────────────────────────────────
                    if let Some(cal_handle) = &self.calendar {
                        let calendars = cal_handle.read().await;
                        let utc_now = chrono::Utc::now();

                        for rule in rules.iter() {
                            if !rule.enabled {
                                continue;
                            }
                            // Every calendar moment the rule has: the first event any
                            // of them matches this minute fires it, once.
                            let matched = rule.all_triggers().find_map(|t| {
                                let Trigger::CalendarEvent {
                                    calendar_id,
                                    title_contains,
                                    offset_minutes,
                                } = t
                                else {
                                    return None;
                                };
                                // The event start that would fire it now, after the offset.
                                let target =
                                    utc_now - chrono::Duration::minutes(*offset_minutes as i64);
                                calendars
                                    .iter()
                                    .filter(|cal| {
                                        calendar_id.as_deref().is_none_or(|id| id == cal.id)
                                    })
                                    .flat_map(|cal| {
                                        cal.events.iter().map(move |ev| (cal.id.as_str(), ev))
                                    })
                                    .find(|(_, ev)| {
                                        let start = ev.start;
                                        start.date_naive() == target.date_naive()
                                            && start.hour() == target.hour()
                                            && start.minute() == target.minute()
                                            && title_contains.as_ref().is_none_or(|f| {
                                                ev.summary
                                                    .to_lowercase()
                                                    .contains(&f.to_lowercase())
                                            })
                                    })
                            });

                            if let Some((cal_id, ev)) = matched {
                                debug!(
                                    rule_id = %rule.id,
                                    cal_id,
                                    summary = %ev.summary,
                                    "Scheduler: CalendarEvent matched"
                                );
                                let payload = serde_json::json!({
                                    "rule_id":       rule.id,
                                    "calendar_id":   cal_id,
                                    "event_summary": ev.summary,
                                    "event_start":   ev.start,
                                });
                                debug!(rule_id = %rule.id, "Scheduler firing CalendarEvent trigger");
                                let _ = self.pub_bus.publish(Event::Custom {
                                    timestamp: chrono::Utc::now(),
                                    event_type: "scheduler_tick".into(),
                                    payload,
                                });
                            }
                        }
                    }
                } // read lock released here

                prev_minute = Some(this_minute);
                prev_tick = Some(now);
            }

            // Sleep until just after the next minute starts, waking early on
            // shutdown. Whole seconds kept the fraction of a second the
            // process started at, so times of day, sun times and cron fired
            // up to a second late.
            let until_next_minute = until_next_minute(&hc_time::now_local());
            tokio::select! {
                _ = tokio::time::sleep(until_next_minute) => {}
                changed = shutdown.changed() => {
                    match changed {
                        Ok(()) if *shutdown.borrow() => {
                            info!("Scheduler stopping: homeCore is shutting down; no more time triggers run");
                            return;
                        }
                        Ok(()) => {} // Value changed but still false
                        Err(_) => {
                            // Sender dropped — no more shutdown signals.
                            // Sleep out the rest of the minute normally.
                            tokio::time::sleep(until_next_minute).await;
                        }
                    }
                }
            }
        }
    }

    /// Catch-up pass: fire any time-based rules whose trigger window was missed
    /// while the process was down.
    ///
    /// Checks `[now - catchup_window_minutes, this minute)` in local
    /// wall-clock time. The current minute is the main loop's: its first tick
    /// runs straight after this, and a trigger due now fired from both.
    /// `SunEvent`, `TimeOfDay` and `Cron` triggers are considered.
    async fn fire_catchup(&self, last_alive: Option<chrono::DateTime<chrono::Utc>>) {
        let now = hc_time::now_local();
        // The window is the time homeCore was really away, at most the
        // configured one. Taken from the clock alone, a restart at 07:03
        // ran "at 07:00" again though it had run three minutes before.
        let Some(window_start_dt) = catchup_start(now, self.catchup_window_minutes, last_alive)
        else {
            let rules = self.rules.read().await;
            for rule in rules.iter() {
                if rule
                    .all_triggers()
                    .any(|t| matches!(t, Trigger::Periodic { .. }))
                {
                    self.last_periodic_fire.insert(rule.id, Instant::now());
                }
            }
            info!("Scheduler catch-up: homeCore was away for under a minute, so no time trigger was missed");
            return;
        };
        // Strip seconds and nanoseconds from both endpoints so in_catchup_window
        // comparisons are at minute granularity (matches how trigger times are stored).
        let now_time =
            NaiveTime::from_hms_opt(now.hour(), now.minute(), 0).unwrap_or_else(|| now.time());
        let away_secs = (now - window_start_dt).num_seconds().max(0) as u64;
        let window_start_naive =
            NaiveTime::from_hms_opt(window_start_dt.hour(), window_start_dt.minute(), 0)
                .unwrap_or_else(|| window_start_dt.time());
        let today = now.date_naive();
        let weekday = now.weekday();
        // Keep DateTime versions for cron window check. The main loop's first
        // tick looks at `(now - 1min, now]`, so catch-up stops where it starts.
        let now_dt = now - chrono::Duration::minutes(1);
        let window_start_dt_full = window_start_dt;

        let rules = self.rules.read().await;
        let mut fired: u32 = 0;

        for rule in rules.iter() {
            if !rule.enabled {
                continue;
            }

            // Every moment is looked at, so each periodic one is seeded.
            let mut fires = false;
            for trigger in rule.all_triggers() {
                fires |= match trigger {
                    Trigger::SunEvent {
                        event,
                        offset_minutes,
                    } => {
                        match solar_event_time(
                            self.latitude,
                            self.longitude,
                            today,
                            *event,
                            *offset_minutes,
                        ) {
                            Some(sun_time) => {
                                in_catchup_window(sun_time, window_start_naive, now_time)
                            }
                            None => false,
                        }
                    }
                    Trigger::TimeOfDay { time, days } => {
                        // A time later than now was due yesterday (the window
                        // crossed midnight), so it is yesterday's day that counts.
                        let due_on = if minute_of(*time) > now_time {
                            weekday.pred()
                        } else {
                            weekday
                        };
                        let day_ok = days.is_empty() || days.contains(&due_on);
                        day_ok && in_catchup_window(*time, window_start_naive, now_time)
                    }
                    Trigger::Cron { expression } => {
                        cron_fired_in_window(expression, &window_start_dt_full, &now_dt, &rule.name)
                    }
                    // Periodic triggers always fire on startup — they have no "missed" window
                    // to check because their period is relative to the last fire time (which
                    // is unknown after a restart).  Seeding last_periodic_fire to now prevents
                    // an immediate double-fire once the main loop starts.
                    Trigger::Periodic { every_n, unit } => {
                        let period_secs = periodic_to_secs(*every_n, unit);
                        if away_secs >= period_secs {
                            self.last_periodic_fire.insert(rule.id, Instant::now());
                            true
                        } else {
                            // Period longer than catchup window — seed to now so the main
                            // loop doesn't fire immediately; it will fire after one period.
                            self.last_periodic_fire.insert(rule.id, Instant::now());
                            false
                        }
                    }
                    _ => false,
                };
            }

            if fires {
                fired += 1;
                info!(
                    rule_name              = %rule.name,
                    rule_id               = %rule.id,
                    catchup_window_minutes = self.catchup_window_minutes,
                    "Rule {:?} ({}) had a time trigger due in the last {} minutes while homeCore was down; running it now",
                    rule.name,
                    rule.id,
                    self.catchup_window_minutes
                );
                if let Err(e) = self.pub_bus.publish(Event::Custom {
                    timestamp: chrono::Utc::now(),
                    event_type: "scheduler_tick".into(),
                    payload: serde_json::json!({ "rule_id": rule.id }),
                }) {
                    warn!(rule_id = %rule.id, error = %e, "Could not run missed rule {:?} ({}) at startup, its trigger event was not sent: {e}. It runs at its next scheduled time", rule.name, rule.id);
                }
            }
        }

        if fired > 0 {
            info!(
                count = fired,
                window_minutes = self.catchup_window_minutes,
                "Ran {fired} rules whose time triggers were missed in the last {} minutes while homeCore was down",
                self.catchup_window_minutes
            );
        } else {
            debug!(
                window_minutes = self.catchup_window_minutes,
                "Scheduler catch-up: no missed triggers found"
            );
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// `time` with its seconds and sub-seconds dropped.
fn minute_of(time: NaiveTime) -> NaiveTime {
    NaiveTime::from_hms_opt(time.hour(), time.minute(), 0).unwrap_or(time)
}

/// Returns true if `trigger` (seconds zeroed) falls within `[window_start, now)`,
/// handling the case where the window crosses midnight.
///
/// `now` itself is excluded: the scheduler's first tick matches the current
/// minute, and a trigger due in it was fired by both catch-up and that tick.
/// Where the catch-up window starts: the configured minutes back, or the
/// minute after the last one an earlier run looked at when that is later.
/// `None` when that leaves nothing before this minute. A note from the
/// future (the clock was set back) is no note.
fn catchup_start<Tz: chrono::TimeZone>(
    now: chrono::DateTime<Tz>,
    window_minutes: u32,
    last_alive: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<chrono::DateTime<Tz>> {
    let floor = |t: chrono::DateTime<Tz>| {
        t.clone()
            .with_second(0)
            .and_then(|t| t.with_nanosecond(0))
            .unwrap_or(t)
    };
    let this_minute = floor(now.clone());
    let mut start = floor(now.clone() - chrono::Duration::minutes(window_minutes as i64));
    if let Some(last) = last_alive.map(|t| t.with_timezone(&now.timezone())) {
        if last <= now {
            let after = floor(last) + chrono::Duration::minutes(1);
            if after > start {
                start = after;
            }
        }
    }
    (start < this_minute).then_some(start)
}

fn in_catchup_window(trigger: NaiveTime, window_start: NaiveTime, now: NaiveTime) -> bool {
    // Callers pass window_start and now already stripped to minute precision.
    // Strip trigger to minute precision too for a consistent comparison.
    let t = minute_of(trigger);
    if window_start <= now {
        // Normal case: window is contained within a single calendar day.
        t >= window_start && t < now
    } else {
        // Window crosses midnight (e.g. window_start = 23:55, now = 00:10).
        t >= window_start || t < now
    }
}

// ── Cron helpers ──────────────────────────────────────────────────────────────

/// Did this expression fire in the last minute?
///
/// Delegates to [`cron_fired_in_window`] over `(now - 1min, now]`, which is
/// what the tick interval means — and having one implementation is the point.
///
/// This used to compare `times_match(next.time(), current_time)`: the *time* of
/// the next occurrence against the current time, with the date thrown away. For
/// `0 0 8 * * Mon-Fri` evaluated on a Saturday at 08:00, the next occurrence is
/// Monday 08:00, the hours and minutes match, and the rule fired — on a day it
/// excludes. Every day-of-week and day-of-month restriction was silently
/// inert: `Sat,Sun` fired daily, and `0 0 0 1 * *` fired every midnight rather
/// than on the first. Only the time-of-day part of a Cron trigger worked.
///
/// The catch-up path never had the bug, because it compared datetimes. Two
/// implementations of one question, and only one of them was right.
fn cron_fires_now(
    expression: &str,
    now: &chrono::DateTime<chrono_tz::Tz>,
    rule_name: &str,
) -> bool {
    let prev = *now - chrono::Duration::minutes(1);
    cron_fired_in_window(expression, &prev, now, rule_name)
}

/// Did this expression fire since the last tick looked (`since`)?
///
/// A tick looked at the minute before it and no further. One that came more
/// than a minute late (the machine was paused, the clock stepped forward, the
/// process stalled) looked at `(now - 1min, now]` all the same, and a cron
/// time in the gap never fired; a time of day had [`skipped_over`] for
/// that, cron had nothing. Each tick now takes up where the one before
/// stopped, as far back as two hours: longer is a machine that was asleep,
/// which is startup catch-up's business. The first tick of a run has no tick
/// before it and looks at the last minute, where catch-up stopped.
fn cron_fires_since(
    expression: &str,
    since: Option<&chrono::DateTime<chrono_tz::Tz>>,
    now: &chrono::DateTime<chrono_tz::Tz>,
    rule_name: &str,
) -> bool {
    match since {
        Some(since) if since < now && *now - *since <= chrono::Duration::hours(2) => {
            cron_fired_in_window(expression, since, now, rule_name)
        }
        _ => cron_fires_now(expression, now, rule_name),
    }
}

/// Whether a sun time is this tick's: in its minute, or in the minutes a
/// late tick passed over (see [`skipped_over`]). Only the tick's own minute
/// counted, so a tick over a minute late lost that day's sunrise.
fn sun_due(
    sun_time: NaiveTime,
    current_time: NaiveTime,
    prev_minute: Option<chrono::NaiveDateTime>,
    this_minute: chrono::NaiveDateTime,
) -> bool {
    times_match(sun_time, current_time)
        || skipped_over(sun_time, prev_minute, this_minute).is_some()
}

/// Whether an alert had already lasted `minutes` when the run before this
/// one last looked (`earlier_run`): that run fired its `AlertActiveFor`.
fn fired_by_earlier_run(
    raised_at: chrono::DateTime<chrono::Utc>,
    minutes: u32,
    earlier_run: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    earlier_run
        .is_some_and(|seen| raised_at + chrono::Duration::minutes(i64::from(minutes)) <= seen)
}

/// Returns `true` if the cron expression fired at least once in `(window_start, now]`.
fn cron_fired_in_window(
    expression: &str,
    window_start: &chrono::DateTime<chrono_tz::Tz>,
    now: &chrono::DateTime<chrono_tz::Tz>,
    rule_name: &str,
) -> bool {
    match Schedule::from_str(expression) {
        Ok(schedule) => schedule
            .after(window_start)
            .next()
            .map(|next| next <= *now)
            .unwrap_or(false),
        Err(e) => {
            warn!(rule_name, expression, error = %e, "Rule {rule_name:?} has a cron trigger that is not valid ({expression}): {e}. That trigger never fires; fix the expression");
            false
        }
    }
}

/// When the wall clock jumped past `time` between the last tick and this one
/// (daylight saving going forward, or a tick that came late), the moment it
/// skipped. A jump of more than two hours is a machine that was asleep, not a
/// clock change, and catch-up at startup is the place for that.
fn skipped_over(
    time: NaiveTime,
    prev: Option<chrono::NaiveDateTime>,
    now: chrono::NaiveDateTime,
) -> Option<chrono::NaiveDateTime> {
    let prev = prev?;
    let gap = now - prev;
    if gap <= chrono::Duration::minutes(1) || gap > chrono::Duration::hours(2) {
        return None;
    }
    [prev.date(), now.date()]
        .into_iter()
        .map(|d| d.and_time(time.with_second(0).unwrap_or(time)))
        .find(|at| *at > prev && *at < now)
}

/// Returns true if `trigger_time` and `current_time` share the same hour and minute.
///
/// Intentionally ignores seconds and sub-second precision: the scheduler ticks
/// once per minute, so a minute-level comparison is both correct and sufficient.
/// Using `==` after `with_second(0)` would fail because `hc_time::now_local().time()` carries
/// non-zero nanoseconds that `with_second` preserves, while `solar_event_time` and
/// TOML-parsed times use `from_hms_opt` which produces zero nanoseconds.
fn times_match(trigger_time: NaiveTime, current_time: NaiveTime) -> bool {
    trigger_time.hour() == current_time.hour() && trigger_time.minute() == current_time.minute()
}

/// The configured zone's offset from UTC on `date`, in minutes, taken at
/// local noon. Today's offset was used for every date, so a sun time worked
/// out for a day across a DST change (ModeManager looks ahead) was an hour
/// out.
fn utc_offset_on(tz: chrono_tz::Tz, date: chrono::NaiveDate) -> f64 {
    use chrono::TimeZone;
    let noon = date.and_hms_opt(12, 0, 0).unwrap_or_default();
    tz.from_local_datetime(&noon)
        .earliest()
        .map(|t| t.offset().fix().local_minus_utc())
        .unwrap_or(0) as f64
        / 60.0
}

/// Compute the local time of a solar event using the sunrise equation.
///
/// Public to `crate` so `ModeManager` can reuse the calculation.
///
/// Returns `None` if the event doesn't occur on this day (polar regions).
pub(crate) fn solar_event_time(
    lat: f64,
    lon: f64,
    date: chrono::NaiveDate,
    event: SunEventType,
    offset_minutes: i32,
) -> Option<NaiveTime> {
    // Day of year.
    let day_of_year = date.ordinal() as f64;

    // Solar declination (radians).
    let decl = 0.006918 - 0.399912 * (2.0 * std::f64::consts::PI * day_of_year / 365.0).cos()
        + 0.070257 * (2.0 * std::f64::consts::PI * day_of_year / 365.0).sin()
        - 0.006758 * (4.0 * std::f64::consts::PI * day_of_year / 365.0).cos()
        + 0.000907 * (4.0 * std::f64::consts::PI * day_of_year / 365.0).sin();

    // Hour angle for the target zenith.
    let zenith_deg: f64 = match event {
        SunEventType::Sunrise | SunEventType::Sunset => 90.833,
        SunEventType::SolarNoon => {
            // Solar noon is just 12:00 adjusted for longitude (UTC result).
            let noon_min = 720.0 - 4.0 * lon - equation_of_time(day_of_year);
            let utc_offset_min = utc_offset_on(hc_time::configured_tz(), date);
            let total_min = (noon_min + offset_minutes as f64 + utc_offset_min).rem_euclid(1440.0);
            let h = (total_min / 60.0).floor() as u32;
            let m = (total_min % 60.0).abs() as u32;
            return NaiveTime::from_hms_opt(h % 24, m, 0);
        }
        SunEventType::CivilDawn | SunEventType::CivilDusk => 96.0,
    };

    let lat_rad = lat.to_radians();
    let cos_hour_angle =
        (zenith_deg.to_radians().cos() - decl.sin() * lat_rad.sin()) / (decl.cos() * lat_rad.cos());

    // No event this day (e.g. polar summer/winter).
    if !(-1.0..=1.0).contains(&cos_hour_angle) {
        return None;
    }

    let hour_angle_deg = cos_hour_angle.acos().to_degrees();

    let eot = equation_of_time(day_of_year);

    let event_minutes = match event {
        SunEventType::Sunrise | SunEventType::CivilDawn => {
            720.0 - 4.0 * (lon + hour_angle_deg) - eot
        }
        SunEventType::Sunset | SunEventType::CivilDusk => {
            720.0 - 4.0 * (lon - hour_angle_deg) - eot
        }
        SunEventType::SolarNoon => unreachable!(),
    };

    // event_minutes is UTC; convert to local wall-clock time so it can be
    // compared directly against hc_time::now_local().time() in the scheduler.
    let utc_offset_min = utc_offset_on(hc_time::configured_tz(), date);
    let total_minutes = (event_minutes + offset_minutes as f64 + utc_offset_min).rem_euclid(1440.0);
    let h = (total_minutes / 60.0) as u32;
    let m = (total_minutes % 60.0) as u32;
    NaiveTime::from_hms_opt(h, m, 0)
}

/// How long from `now` until just after the next minute begins: a few
/// milliseconds past it, so a tick never lands at the end of the minute
/// before by the wall clock.
fn until_next_minute(now: &impl Timelike) -> Duration {
    // A leap second shows as nanoseconds past one billion.
    let into_minute = Duration::from_secs(u64::from(now.second()))
        + Duration::from_nanos(u64::from(now.nanosecond().min(999_999_999)));
    Duration::from_secs(60).saturating_sub(into_minute) + Duration::from_millis(5)
}

/// Whether a periodic trigger last fired `elapsed` ago is due again.
///
/// Ticks come once a minute, so the tick a firing is due on can land a hair
/// under a whole period after it: the firing is stamped part-way through its
/// tick, and the next tick's sleep is worked out to whole seconds. Compared
/// exactly, `59.99 s >= 60 s` was false, and "every minute" fired every two
/// minutes, "every 5 minutes" every six. Half a tick of slack puts it on
/// the tick it belongs to.
fn periodic_due(elapsed: Duration, period_secs: u64) -> bool {
    elapsed + Duration::from_secs(30) >= Duration::from_secs(period_secs)
}

/// Converts a `Periodic` trigger's `every_n` + `unit` into a period in whole seconds.
fn periodic_to_secs(every_n: u32, unit: &PeriodicUnit) -> u64 {
    let n = every_n.max(1) as u64;
    match unit {
        PeriodicUnit::Minutes => n * 60,
        PeriodicUnit::Hours => n * 3600,
        PeriodicUnit::Days => n * 86400,
        PeriodicUnit::Weeks => n * 604800,
    }
}

/// NOAA equation of time in minutes.
fn equation_of_time(day_of_year: f64) -> f64 {
    let b = 2.0 * std::f64::consts::PI * (day_of_year - 81.0) / 364.0;
    9.87 * (2.0 * b).sin() - 7.53 * b.cos() - 1.5 * b.sin()
}

#[cfg(test)]
mod cron_tests {
    use chrono::NaiveDate;

    fn wall(h: u32, m: u32) -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2027, 3, 14)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    /// A sun time for another date uses that date's offset, not today's.
    #[test]
    fn the_offset_is_the_one_on_the_date() {
        let ny = chrono_tz::America::New_York;
        let jan = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();
        let jul = NaiveDate::from_ymd_opt(2027, 7, 15).unwrap();
        assert_eq!(super::utc_offset_on(ny, jan), -300.0);
        assert_eq!(super::utc_offset_on(ny, jul), -240.0);
    }

    /// Ticks land just after the minute begins, not at whatever fraction of
    /// a second the process happened to start at.
    #[test]
    fn a_tick_waits_until_just_after_the_minute() {
        let at = |s, ms| {
            NaiveDate::from_ymd_opt(2027, 3, 14)
                .unwrap()
                .and_hms_milli_opt(12, 0, s, ms)
                .unwrap()
        };
        assert_eq!(
            super::until_next_minute(&at(0, 700)),
            Duration::from_millis(59_305)
        );
        assert_eq!(
            super::until_next_minute(&at(59, 999)),
            Duration::from_millis(6)
        );
        assert_eq!(
            super::until_next_minute(&at(0, 0)),
            Duration::from_millis(60_005)
        );
    }

    /// Clocks going forward: 01:59 then 03:00, so 02:30 is never a tick.
    #[test]
    fn a_time_the_clock_jumped_over_is_found() {
        let t = NaiveTime::from_hms_opt(2, 30, 0).unwrap();
        assert_eq!(
            skipped_over(t, Some(wall(1, 59)), wall(3, 0)),
            Some(wall(2, 30))
        );
        // An ordinary minute skips nothing, and the minute itself is the
        // tick's own to match.
        assert_eq!(skipped_over(t, Some(wall(2, 29)), wall(2, 30)), None);
        // Hours asleep are for startup catch-up, not this.
        assert_eq!(skipped_over(t, Some(wall(0, 0)), wall(5, 0)), None);
        assert_eq!(skipped_over(t, None, wall(3, 0)), None);
    }

    use super::*;
    use chrono::TimeZone;

    /// Cron triggers decide when a user's automations run, and this crate had
    /// no test for that at all. Every expression below is one the docs promise
    /// works (`docs/devNotes.md`, "Expression quick reference"), so these are a
    /// contract with the operator rather than a snapshot of a library.
    ///
    /// Note the six fields: `{sec} {min} {hour} {dom} {month} {dow}`. The
    /// second is required — it is what distinguishes Cron from TimeOfDay — and
    /// a five-field expression is rejected, which the last test pins.
    fn at(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> chrono::DateTime<chrono_tz::Tz> {
        chrono_tz::America::New_York
            .with_ymd_and_hms(y, m, d, hh, mm, 0)
            .unwrap()
    }

    fn fires(expr: &str, when: chrono::DateTime<chrono_tz::Tz>) -> bool {
        cron_fires_now(expr, &when, "test-rule")
    }

    #[test]
    fn daily_at_a_fixed_time() {
        // 2026-08-04 is a Tuesday.
        assert!(fires("0 30 9 * * *", at(2026, 8, 4, 9, 30)));
        assert!(!fires("0 30 9 * * *", at(2026, 8, 4, 9, 31)));
        assert!(!fires("0 30 9 * * *", at(2026, 8, 4, 10, 30)));
    }

    #[test]
    fn step_values_fire_on_each_step() {
        for minute in [0, 15, 30, 45] {
            assert!(
                fires("0 */15 * * * *", at(2026, 8, 4, 13, minute)),
                "{minute}"
            );
        }
        for minute in [1, 14, 16, 44] {
            assert!(
                !fires("0 */15 * * * *", at(2026, 8, 4, 13, minute)),
                "{minute}"
            );
        }
    }

    #[test]
    fn named_day_ranges_respect_the_weekend() {
        // Mon-Fri at 08:00 — Tuesday fires, Saturday does not.
        assert!(fires("0 0 8 * * Mon-Fri", at(2026, 8, 4, 8, 0)));
        assert!(!fires("0 0 8 * * Mon-Fri", at(2026, 8, 8, 8, 0)));
    }

    #[test]
    fn day_lists_fire_only_on_listed_days() {
        // Sat,Sun at 10:00 — Saturday the 8th fires, Tuesday the 4th does not.
        assert!(fires("0 0 10 * * Sat,Sun", at(2026, 8, 8, 10, 0)));
        assert!(!fires("0 0 10 * * Sat,Sun", at(2026, 8, 4, 10, 0)));
    }

    #[test]
    fn hour_lists_fire_at_each_listed_hour() {
        assert!(fires("0 0 8,20 * * *", at(2026, 8, 4, 8, 0)));
        assert!(fires("0 0 8,20 * * *", at(2026, 8, 4, 20, 0)));
        assert!(!fires("0 0 8,20 * * *", at(2026, 8, 4, 14, 0)));
    }

    #[test]
    fn day_of_month_fires_only_on_that_day() {
        assert!(fires("0 0 0 1 * *", at(2026, 9, 1, 0, 0)));
        assert!(!fires("0 0 0 1 * *", at(2026, 9, 2, 0, 0)));
    }

    /// Catch-up after a restart: anything that should have fired inside the
    /// window fires immediately. Getting this wrong either double-fires
    /// automations or silently drops them across a restart.
    #[test]
    fn the_catch_up_window_sees_a_missed_firing() {
        let now = at(2026, 8, 4, 9, 40);
        let window_start = at(2026, 8, 4, 9, 25);
        assert!(cron_fired_in_window(
            "0 30 9 * * *",
            &window_start,
            &now,
            "t"
        ));

        // Nothing due in this window.
        let quiet_start = at(2026, 8, 4, 10, 5);
        let quiet_now = at(2026, 8, 4, 10, 20);
        assert!(!cron_fired_in_window(
            "0 30 9 * * *",
            &quiet_start,
            &quiet_now,
            "t"
        ));
    }

    /// Catch-up runs straight before the first tick, which matches the
    /// current minute. A trigger due in that minute fired from both, so the
    /// automation ran twice on a restart in its minute.
    #[test]
    fn catch_up_leaves_the_current_minute_to_the_first_tick() {
        let hm = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        // Restart at 07:00:20 with a 15-minute window: a 07:00 trigger is the
        // tick's, not catch-up's; 06:50 is catch-up's.
        // How far back a start looks: no further than it was away.
        let utc = |h, m, sec| chrono::Utc.with_ymd_and_hms(2026, 3, 4, h, m, sec).unwrap();
        let woke = utc(7, 3, 20);
        assert_eq!(catchup_start(woke, 15, None), Some(utc(6, 48, 0)));
        assert_eq!(
            catchup_start(woke, 15, Some(utc(6, 0, 0))),
            Some(utc(6, 48, 0))
        );
        // Last looked at 07:00: "at 07:00" ran then and is not run again.
        assert_eq!(
            catchup_start(woke, 15, Some(utc(7, 0, 30))),
            Some(utc(7, 1, 0))
        );
        assert_eq!(catchup_start(woke, 15, Some(utc(7, 2, 50))), None);
        assert_eq!(catchup_start(woke, 15, Some(utc(7, 3, 5))), None);
        // A note from the future is no note.
        assert_eq!(
            catchup_start(woke, 15, Some(utc(9, 0, 0))),
            Some(utc(6, 48, 0))
        );

        assert!(!in_catchup_window(hm(7, 0), hm(6, 45), hm(7, 0)));
        assert!(times_match(hm(7, 0), hm(7, 0)));
        assert!(in_catchup_window(hm(6, 50), hm(6, 45), hm(7, 0)));
        assert!(in_catchup_window(hm(6, 45), hm(6, 45), hm(7, 0)));
        // Across midnight too.
        assert!(!in_catchup_window(hm(0, 5), hm(23, 55), hm(0, 5)));
        assert!(in_catchup_window(hm(23, 58), hm(23, 55), hm(0, 5)));

        // Cron: catch-up ends where the first tick's `(now - 1min, now]` starts.
        let now = at(2026, 8, 4, 7, 0) + chrono::Duration::seconds(20);
        let start = now - chrono::Duration::minutes(15);
        let catch_up_end = now - chrono::Duration::minutes(1);
        assert!(!cron_fired_in_window(
            "0 0 7 * * *",
            &start,
            &catch_up_end,
            "t"
        ));
        assert!(cron_fires_now("0 0 7 * * *", &now, "t"));
        assert!(cron_fired_in_window(
            "0 50 6 * * *",
            &start,
            &catch_up_end,
            "t"
        ));
    }

    /// A tick over a minute late (the machine paused, the clock stepped)
    /// looked only at its own last minute: a 07:00 cron time or sunrise in
    /// the gap never ran. A time of day already had this.
    #[test]
    fn a_late_tick_still_fires_the_cron_and_sun_times_it_passed() {
        let prev = at(2026, 8, 4, 6, 59);
        let late = at(2026, 8, 4, 7, 1) + chrono::Duration::seconds(5);
        assert!(!cron_fires_now("0 0 7 * * *", &late, "t"));
        assert!(cron_fires_since("0 0 7 * * *", Some(&prev), &late, "t"));
        // On time, a tick still fires once: the next takes up where it stopped.
        let on_time = at(2026, 8, 4, 7, 0);
        let next = at(2026, 8, 4, 7, 1);
        assert!(cron_fires_since("0 0 7 * * *", Some(&prev), &on_time, "t"));
        assert!(!cron_fires_since("0 0 7 * * *", Some(&on_time), &next, "t"));
        // Hours away is not a late tick; and no tick before is the last minute.
        let asleep = at(2026, 8, 4, 12, 0);
        assert!(!cron_fires_since("0 0 7 * * *", Some(&prev), &asleep, "t"));
        assert!(cron_fires_since("0 0 7 * * *", None, &on_time, "t"));

        let hm = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        let day = |h, m| {
            chrono::NaiveDate::from_ymd_opt(2026, 8, 4)
                .unwrap()
                .and_time(hm(h, m))
        };
        assert!(sun_due(hm(7, 0), hm(7, 1), Some(day(6, 59)), day(7, 1)));
        assert!(sun_due(hm(7, 0), hm(7, 0), Some(day(6, 59)), day(7, 0)));
        assert!(!sun_due(hm(7, 0), hm(7, 1), Some(day(7, 0)), day(7, 1)));
    }

    /// Which alerts had fired a rule was kept in memory only, so each one
    /// still standing fired it again after every restart.
    #[tokio::test]
    async fn an_alert_that_fired_its_rule_before_a_restart_does_not_fire_it_again() {
        let now = chrono::Utc::now();
        let alert = |id: &str, mins_ago: i64| hc_types::alert::Alert {
            id: id.into(),
            kind: hc_types::alert::AlertKind::Wet,
            device_id: "test.sensor".into(),
            rule_id: None,
            message: "wet".into(),
            reason: "Wet".into(),
            severity: hc_types::event::AlertSeverity::Critical,
            raised_at: now - chrono::Duration::minutes(mins_ago),
            acknowledged: None,
            plugin_id: None,
            topic: None,
            key: None,
            action: None,
            device_plugin_id: None,
            quiet: false,
        };
        let rule: Rule = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(),
            "name": "Leak lasting",
            "enabled": true,
            "priority": 0,
            "tags": [],
            "trigger": { "AlertActiveFor": { "filter": {}, "minutes": 10 } },
            "actions": [],
        }))
        .unwrap();
        let rules = vec![rule];
        let handle = crate::alerts::AlertsHandle::new();
        // Since an hour ago (due 50 minutes ago), and since 12 minutes ago
        // (due 2 minutes ago, after the run before this one last looked).
        handle.set_active_for_test([alert("wet:old", 60), alert("wet:new", 12)]);
        let fired = |earlier_run| {
            let bus = EventBus::new(16);
            let mut rx = bus.subscribe();
            let mut s = Scheduler::new(bus, 0.0, 0.0, Arc::new(RuleSet::new(rules.clone())), 0)
                .with_alerts(handle.clone());
            s.earlier_run = earlier_run;
            s.fire_alerts_active_for(&rules);
            // A second tick fires nothing more either way.
            s.fire_alerts_active_for(&rules);
            let mut ids = Vec::new();
            while let Ok(Event::Custom { payload, .. }) = rx.try_recv() {
                ids.push(payload["alert"]["id"].as_str().unwrap().to_string());
            }
            ids.sort();
            ids
        };
        // The run before looked five minutes ago: the old one was its.
        assert_eq!(fired(Some(now - chrono::Duration::minutes(5))), ["wet:new"]);
        // No run before (a first start, or its note lost): both fire.
        assert_eq!(fired(None), ["wet:new", "wet:old"]);
    }

    /// "Every minute" checked a hair under 60 s after its last firing must
    /// fire on that tick, not wait for the next one.
    #[test]
    fn a_periodic_trigger_fires_on_the_tick_it_is_due() {
        let ms = Duration::from_millis;
        assert!(periodic_due(ms(59_990), 60));
        assert!(periodic_due(ms(299_990), 300));
        // The tick before it is not due.
        assert!(!periodic_due(ms(240_010), 300));
        assert!(!periodic_due(ms(1_000), 60));
    }

    /// An unparseable expression must be inert, never a panic and never a
    /// fire-every-tick — the rule is disabled and logged instead.
    #[test]
    fn a_broken_expression_never_fires() {
        assert!(!fires("not a cron expression", at(2026, 8, 4, 9, 30)));
        assert!(!fires("", at(2026, 8, 4, 9, 30)));
        // Five fields: valid in crontab(5), rejected here. The docs say the
        // second field is required, and this is what enforces it.
        assert!(!fires("30 9 * * *", at(2026, 8, 4, 9, 30)));
    }
}
