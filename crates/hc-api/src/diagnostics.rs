//! `GET /api/v1/diagnostics` (core 0.1.133): one "what's wrong" view, so a
//! remote operator (a person, the app, or an assistant through hc-mcp) can
//! see in one call what needed `docker top`, `ss` and the logs before.
//! Admins only.
//!
//! It gathers what core already works out elsewhere and adds nothing new to
//! judge:
//!
//! - `plugins`: every plugin that isn't ok, with its health
//!   ([`hc_core::plugin_health`]) and `instance` (as on `/plugins`);
//! - `broker`: who the embedded broker keeps knocking off and the deny list,
//!   in the shapes of `/broker/connections` and `/broker/deny`;
//!   `available: false` with an external broker;
//! - `logs`: warnings and errors from the last hour, newest first;
//! - `silent_devices`: the devices of each plugin with the `silent` problem
//!   ([`hc_core::plugin_silence`]: running, commanded, and none of its
//!   devices heard from), with when each was last heard from;
//! - `commands`: commands from the last hour that went unconfirmed or failed
//!   ([`hc_core::command_confirm`]), each with the fields of its
//!   `device_command_unconfirmed` event;
//! - `rule_steps`: rule steps with a warning or error in the last 24 hours;
//! - `restarts`: the restarts homeCore made for plugins' health in the last
//!   24 hours, and whether they helped ([`hc_core::plugin_remediation`]);
//! - `summary`: all of that in plain sentences, most serious first.
//!
//! Assembly ([`assemble`]) is a pure function of [`Inputs`], so it is tested
//! without a running core; [`get_diagnostics`] only gathers the inputs.

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Duration, Utc};
use hc_core::engine::RuleFiring;
use hc_core::executor::ActionOutcome;
use hc_core::plugin_health::{HealthState, PluginHealth};
use hc_core::plugin_remediation::Remediation;
use hc_types::event::Event;
use hc_types::LogLine;
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::broker_handlers::KnockedOffEntry;
use crate::{auth_middleware::AuthUser, AppState};

/// How far back logs and commands are looked at.
pub const RECENT: Duration = Duration::hours(1);
/// How far back rule steps and restarts are looked at.
pub const DAY: Duration = Duration::hours(24);
/// The most log lines, commands of each kind, and rule steps listed.
pub const MAX_LISTED: usize = 50;
/// The most devices listed for one silent plugin.
pub const MAX_SILENT_DEVICES: usize = 100;

// ── Inputs ──────────────────────────────────────────────────────────────────

/// Everything [`assemble`] needs, gathered from core.
#[derive(Debug, Clone)]
pub struct Inputs {
    pub now: DateTime<Utc>,
    pub version: String,
    pub started_at: DateTime<Utc>,
    /// The plugins that aren't ok.
    pub plugins: Vec<PluginIn>,
    /// `None` with an external broker.
    pub broker: Option<BrokerIn>,
    /// Log lines, oldest first; any level and age (filtered here).
    pub logs: Vec<LogLine>,
    /// Devices of the plugins that may be silent (filtered here).
    pub devices: Vec<DeviceIn>,
    /// `device_command_unconfirmed` events, any age.
    pub commands: Vec<Event>,
    pub rules: Vec<RuleRuns>,
    /// Health restarts still shown, by plugin id.
    pub restarts: BTreeMap<String, Remediation>,
}

#[derive(Debug, Clone)]
pub struct PluginIn {
    pub plugin_id: String,
    /// Its status in the registry, when it is registered.
    pub status: Option<String>,
    pub health: PluginHealth,
    pub instance: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct BrokerIn {
    pub knocked_off: Vec<KnockedOffEntry>,
    /// As `GET /broker/deny` answers.
    pub deny: Value,
}

#[derive(Debug, Clone)]
pub struct DeviceIn {
    pub plugin_id: String,
    pub device_id: String,
    pub name: String,
    pub last_seen: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct RuleRuns {
    pub rule_id: Uuid,
    pub rule_name: String,
    pub firings: Vec<RuleFiring>,
}

// ── Output ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostics {
    pub generated_at: DateTime<Utc>,
    pub core: CoreOut,
    pub summary: Vec<String>,
    pub plugins: Vec<PluginOut>,
    pub broker: BrokerOut,
    pub logs: LogsOut,
    pub silent_devices: Vec<SilentPlugin>,
    pub commands: CommandsOut,
    pub rule_steps: Vec<RuleStep>,
    pub restarts: Vec<RestartOut>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoreOut {
    pub version: String,
    pub started_at: DateTime<Utc>,
    pub uptime_secs: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginOut {
    pub plugin_id: String,
    pub name: String,
    /// The registry's status, or `unknown` for a plugin core has heard of
    /// but that isn't registered.
    pub status: String,
    pub health: PluginHealth,
    pub instance: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrokerOut {
    /// False with an external broker: ask that broker.
    pub available: bool,
    pub knocked_off: Vec<KnockedOffEntry>,
    pub deny: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsOut {
    pub counts: LogCounts,
    pub recent: Vec<LogLine>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LogCounts {
    pub warn: usize,
    pub error: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SilentPlugin {
    pub plugin_id: String,
    pub devices: Vec<SilentDevice>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SilentDevice {
    pub device_id: String,
    pub name: String,
    pub last_seen: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandsOut {
    pub unconfirmed: Vec<Value>,
    pub failed: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleStep {
    pub rule_id: Uuid,
    pub rule_name: String,
    pub run_at: DateTime<Utc>,
    /// What the step did, as the run trace describes it.
    pub step: String,
    pub step_index: usize,
    pub action_type: String,
    /// `warning` or `error`.
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestartOut {
    pub plugin_id: String,
    pub at: DateTime<Utc>,
    pub reason: String,
    /// As `remediation.result` in health.
    pub result: String,
}

// ── Assembly ────────────────────────────────────────────────────────────────

/// The view, from `inputs`.
pub fn assemble(inputs: Inputs) -> Diagnostics {
    let now = inputs.now;

    let mut plugins: Vec<PluginOut> = inputs
        .plugins
        .into_iter()
        .filter(|p| p.health.state != HealthState::Ok)
        .map(|p| PluginOut {
            name: hc_core::alerts::plugin_name(&p.plugin_id),
            status: p.status.unwrap_or_else(|| "unknown".into()),
            plugin_id: p.plugin_id,
            health: p.health,
            instance: p.instance,
        })
        .collect();
    plugins.sort_by(|a, b| {
        a.health
            .state
            .cmp(&b.health.state)
            .then(a.plugin_id.cmp(&b.plugin_id))
    });

    let broker = match inputs.broker {
        Some(b) => BrokerOut {
            available: true,
            knocked_off: b.knocked_off,
            deny: b.deny,
        },
        None => BrokerOut {
            available: false,
            knocked_off: Vec::new(),
            deny: json!({ "enforced": false, "entries": [] }),
        },
    };

    // Logs: warn and above, last hour, newest first.
    let mut counts = LogCounts::default();
    let mut recent_logs: Vec<LogLine> = inputs
        .logs
        .into_iter()
        .filter(|l| now - l.timestamp <= RECENT)
        .filter(|l| match l.level.to_ascii_uppercase().as_str() {
            "WARN" => {
                counts.warn += 1;
                true
            }
            "ERROR" => {
                counts.error += 1;
                true
            }
            _ => false,
        })
        .collect();
    recent_logs.sort_by_key(|l| std::cmp::Reverse(l.timestamp));
    recent_logs.truncate(MAX_LISTED);

    // Silent devices: every device of a plugin with the `silent` problem.
    let silent_ids: BTreeSet<&str> = plugins
        .iter()
        .filter(|p| {
            p.health
                .problems
                .iter()
                .any(|pr| pr.code == hc_core::plugin_silence::SILENT)
        })
        .map(|p| p.plugin_id.as_str())
        .collect();
    let mut by_plugin: BTreeMap<String, Vec<SilentDevice>> = BTreeMap::new();
    for d in inputs.devices {
        if silent_ids.contains(d.plugin_id.as_str()) {
            by_plugin
                .entry(d.plugin_id)
                .or_default()
                .push(SilentDevice {
                    device_id: d.device_id,
                    name: d.name,
                    last_seen: d.last_seen,
                });
        }
    }
    let silent_devices: Vec<SilentPlugin> = by_plugin
        .into_iter()
        .map(|(plugin_id, mut devices)| {
            devices.sort_by(|a, b| {
                b.last_seen
                    .cmp(&a.last_seen)
                    .then(a.device_id.cmp(&b.device_id))
            });
            devices.truncate(MAX_SILENT_DEVICES);
            SilentPlugin { plugin_id, devices }
        })
        .collect();

    // Commands: last hour, newest first, split by how they settled.
    let mut commands: Vec<(DateTime<Utc>, String, Value)> = inputs
        .commands
        .iter()
        .filter_map(|e| match e {
            Event::DeviceCommandUnconfirmed {
                timestamp, status, ..
            } if now - *timestamp <= RECENT => {
                let mut v = serde_json::to_value(e).ok()?;
                if let Some(o) = v.as_object_mut() {
                    o.remove("type");
                }
                Some((*timestamp, status.clone(), v))
            }
            _ => None,
        })
        .collect();
    commands.sort_by_key(|c| std::cmp::Reverse(c.0));
    let pick = |status: &str| -> Vec<Value> {
        commands
            .iter()
            .filter(|c| c.1 == status)
            .take(MAX_LISTED)
            .map(|c| c.2.clone())
            .collect()
    };
    // Counted before the lists are cut to MAX_LISTED, for the summary.
    let count = |status: &str| commands.iter().filter(|c| c.1 == status).count();
    let command_counts = (count("unconfirmed"), count("failed"));
    let commands = CommandsOut {
        unconfirmed: pick("unconfirmed"),
        failed: pick("failed"),
    };

    // Rule steps with a warning or an error, last 24 h, newest first.
    let mut rule_steps: Vec<RuleStep> = Vec::new();
    for r in &inputs.rules {
        for f in r.firings.iter().filter(|f| now - f.timestamp <= DAY) {
            for a in &f.actions {
                let (status, message) = match &a.outcome {
                    ActionOutcome::Warning { message } => ("warning", message),
                    ActionOutcome::Error { message } => ("error", message),
                    _ => continue,
                };
                rule_steps.push(RuleStep {
                    rule_id: r.rule_id,
                    rule_name: r.rule_name.clone(),
                    run_at: f.timestamp,
                    step: a.description.clone(),
                    step_index: a.index,
                    action_type: a.action_type.clone(),
                    status: status.into(),
                    message: message.clone(),
                });
            }
        }
    }
    rule_steps.sort_by(|a, b| {
        b.run_at
            .cmp(&a.run_at)
            .then(a.step_index.cmp(&b.step_index))
    });
    let rule_step_counts = (
        rule_steps.iter().filter(|s| s.status == "error").count(),
        rule_steps.iter().filter(|s| s.status == "warning").count(),
    );
    rule_steps.truncate(MAX_LISTED);

    let mut restarts: Vec<RestartOut> = inputs
        .restarts
        .into_iter()
        .filter(|(_, r)| now - r.last_restart_at <= DAY)
        .map(|(plugin_id, r)| RestartOut {
            plugin_id,
            at: r.last_restart_at,
            reason: r.reason,
            result: r.result,
        })
        .collect();
    restarts.sort_by_key(|r| std::cmp::Reverse(r.at));

    let summary = summary(&SummaryFacts {
        now,
        plugins: &plugins,
        knocked_off: &broker.knocked_off,
        commands: &commands,
        command_counts,
        rule_step_counts,
        restarts: &restarts,
        log_counts: &counts,
    });

    Diagnostics {
        generated_at: now,
        core: CoreOut {
            version: inputs.version,
            started_at: inputs.started_at,
            uptime_secs: (now - inputs.started_at).num_seconds().max(0),
        },
        summary,
        plugins,
        broker,
        logs: LogsOut {
            counts,
            recent: recent_logs,
        },
        silent_devices,
        commands,
        rule_steps,
        restarts,
    }
}

// ── Summary ─────────────────────────────────────────────────────────────────

struct SummaryFacts<'a> {
    now: DateTime<Utc>,
    plugins: &'a [PluginOut],
    knocked_off: &'a [KnockedOffEntry],
    commands: &'a CommandsOut,
    /// (unconfirmed, failed) over the whole hour, not only those listed.
    command_counts: (usize, usize),
    /// (errors, warnings) over the whole 24 h, not only those listed.
    rule_step_counts: (usize, usize),
    restarts: &'a [RestartOut],
    log_counts: &'a LogCounts,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn ago(now: DateTime<Utc>, t: DateTime<Utc>) -> String {
    let mins = (now - t).num_minutes();
    if mins < 1 {
        "just now".into()
    } else if mins < 120 {
        format!("{mins} min ago")
    } else {
        format!("{} h ago", mins / 60)
    }
}

fn device_of(c: &Value) -> String {
    c.get("device_name")
        .and_then(Value::as_str)
        .or_else(|| c.get("device_id").and_then(Value::as_str))
        .unwrap_or("a device")
        .to_string()
}

/// The view in plain sentences for a person, most serious first; empty when
/// all is well.
fn summary(f: &SummaryFacts) -> Vec<String> {
    let mut out = Vec::new();
    let named: BTreeMap<&str, &PluginOut> = f
        .plugins
        .iter()
        .map(|p| (p.plugin_id.as_str(), p))
        .collect();

    // Plugins that can't do their job.
    for p in f
        .plugins
        .iter()
        .filter(|p| p.health.state == HealthState::Failing)
    {
        let why = p
            .health
            .failing()
            .map(|pr| pr.message.as_str())
            .unwrap_or("it is failing");
        out.push(format!("{} can't do its job: {why}", p.name));
    }

    // Broker connections being fought over that no plugin above explains.
    for k in f.knocked_off.iter().filter(|k| {
        k.count >= hc_core::plugin_health::KNOCKED_AT
            && f.now - k.last <= hc_core::plugin_health::KNOCKED_WINDOW
            && !named.contains_key(k.client_id.as_str())
    }) {
        out.push(format!(
            "The broker keeps dropping the connection \"{}\" ({} in the last {}): something \
             else connects under the same id. Find it, or refuse it with the deny list.",
            k.client_id,
            plural(k.count, "time", "times"),
            plural(
                ((f.now - k.first).num_minutes().max(1)) as usize,
                "minute",
                "minutes"
            ),
        ));
    }

    // Plugins partly working.
    for p in f
        .plugins
        .iter()
        .filter(|p| p.health.state == HealthState::Degraded)
    {
        let why = p
            .health
            .problems
            .iter()
            .find(|pr| pr.state == HealthState::Degraded)
            .map(|pr| pr.message.as_str())
            .unwrap_or("some of what it does is unavailable");
        out.push(format!("{} isn't fully working: {why}", p.name));
    }

    if let Some(latest) = f.commands.failed.first() {
        let n = f.command_counts.1;
        let msg = latest
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("its plugin said it failed");
        out.push(format!(
            "{} failed in the last hour. The latest, to {}: {msg}",
            plural(n, "command", "commands"),
            device_of(latest),
        ));
    }
    if let Some(latest) = f.commands.unconfirmed.first() {
        let n = f.command_counts.0;
        out.push(format!(
            "{} in the last hour got no response: nothing changed on the device and its \
             plugin didn't reply. The latest went to {}.",
            plural(n, "command", "commands"),
            device_of(latest),
        ));
    }

    let name_of = |id: &str| {
        named
            .get(id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| hc_core::alerts::plugin_name(id))
    };
    for r in f.restarts {
        let when = ago(f.now, r.at);
        let name = name_of(&r.plugin_id);
        let line = match r.result.as_str() {
            "knock_offs_continued" => format!(
                "homeCore restarted {name} {when} because it {}, but that didn't help: the \
                 other connection isn't its own. Find it, or refuse it with the deny list.",
                r.reason
            ),
            "restart_failed" => format!(
                "homeCore tried to restart {name} {when} because it {}, but couldn't.",
                r.reason
            ),
            _ => continue,
        };
        out.push(line);
    }

    let (errors, warnings) = f.rule_step_counts;
    if errors > 0 {
        out.push(format!(
            "{} failed in the last 24 hours.",
            plural(errors, "rule step", "rule steps")
        ));
    }
    if warnings > 0 {
        out.push(format!(
            "{} had warnings in the last 24 hours.",
            plural(warnings, "rule step", "rule steps")
        ));
    }

    for r in f.restarts {
        let when = ago(f.now, r.at);
        let name = name_of(&r.plugin_id);
        let line = match r.result.as_str() {
            "knock_offs_stopped" => format!(
                "homeCore restarted {name} {when} because it {}; that fixed it.",
                r.reason
            ),
            "checking" => format!(
                "homeCore restarted {name} {when} because it {}; it's too soon to say whether \
                 that helped.",
                r.reason
            ),
            _ => continue,
        };
        out.push(line);
    }

    let LogCounts { warn, error } = *f.log_counts;
    let logged = match (error, warn) {
        (0, 0) => None,
        (e, 0) => Some(plural(e, "error", "errors")),
        (0, w) => Some(plural(w, "warning", "warnings")),
        (e, w) => Some(format!(
            "{} and {}",
            plural(e, "error", "errors"),
            plural(w, "warning", "warnings")
        )),
    };
    if let Some(logged) = logged {
        out.push(format!("{logged} logged in the last hour."));
    }
    out
}

// ── Handler ─────────────────────────────────────────────────────────────────

/// `GET /api/v1/diagnostics`.
pub async fn get_diagnostics(State(s): State<AppState>, AuthUser(claims): AuthUser) -> Response {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }
    let inputs = gather(&s).await;
    Json(assemble(inputs)).into_response()
}

async fn gather(s: &AppState) -> Inputs {
    let now = Utc::now();
    let unwell = s
        .alerts
        .as_ref()
        .map(|a| a.unwell_plugins())
        .unwrap_or_default();
    let statuses: BTreeMap<String, String> = s
        .plugins
        .read()
        .await
        .iter()
        .map(|(id, r)| (id.clone(), r.status.clone()))
        .collect();
    let plugins: Vec<PluginIn> = unwell
        .into_iter()
        .map(|(id, health)| PluginIn {
            status: statuses.get(&id).cloned(),
            instance: s
                .alerts
                .as_ref()
                .and_then(|a| a.plugin_instances(&id))
                .map(|i| crate::handlers::instance_json(&i)),
            plugin_id: id,
            health,
        })
        .collect();

    let broker = s.broker.as_ref().map(|b| BrokerIn {
        knocked_off: crate::broker_handlers::knocked_off_entries(
            &b.knocked.since(now - hc_broker::knocked::KEPT_FOR),
        ),
        deny: crate::broker_handlers::deny_list_json(b),
    });

    // The ring, and the lines kept on disk when the ring doesn't reach back
    // a whole hour.
    let ring = s
        .log_stream
        .as_ref()
        .map(crate::logs::ring_snapshot)
        .unwrap_or_default();
    let reaches = ring.first().is_some_and(|l| now - l.timestamp >= RECENT);
    let logs = match (&s.warn_log, reaches) {
        (Some(w), false) => {
            let w = w.clone();
            let persisted = tokio::task::spawn_blocking(move || w.read())
                .await
                .unwrap_or_default();
            crate::logs::with_older_persisted(ring, persisted)
        }
        _ => ring,
    };

    // Devices only for plugins that are silent.
    let silent: BTreeSet<&str> = plugins
        .iter()
        .filter(|p| {
            p.health
                .problems
                .iter()
                .any(|pr| pr.code == hc_core::plugin_silence::SILENT)
        })
        .map(|p| p.plugin_id.as_str())
        .collect();
    let devices = if silent.is_empty() {
        Vec::new()
    } else {
        s.store
            .list_devices()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|d| silent.contains(d.plugin_id.as_str()))
            .map(|d| DeviceIn {
                name: d.effective_name().to_string(),
                plugin_id: d.plugin_id,
                device_id: d.device_id,
                last_seen: d.last_seen,
            })
            .collect()
    };

    let commands = s
        .alerts
        .as_ref()
        .map(|a| a.commands().not_confirmed())
        .unwrap_or_default();

    let rule_names: BTreeMap<Uuid, String> = match &s.rules_handle {
        Some(h) => h
            .read()
            .await
            .iter()
            .map(|r| (r.id, r.name.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    let rules: Vec<RuleRuns> = s
        .fire_history
        .as_ref()
        .map(|h| {
            h.iter()
                .map(|e| RuleRuns {
                    rule_id: *e.key(),
                    rule_name: rule_names
                        .get(e.key())
                        .cloned()
                        .unwrap_or_else(|| e.key().to_string()),
                    firings: e
                        .value()
                        .iter()
                        .filter(|f| now - f.timestamp <= DAY)
                        .cloned()
                        .collect(),
                })
                .collect()
        })
        .unwrap_or_default();

    let restarts = s
        .alerts
        .as_ref()
        .map(|a| a.recent_restarts())
        .unwrap_or_default();

    Inputs {
        now,
        version: s.homecore_version.to_string(),
        started_at: s.started_at,
        plugins,
        broker,
        logs,
        devices,
        commands,
        rules,
        restarts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_core::executor::ActionTrace;
    use hc_core::plugin_health::HealthProblem;

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn empty(now: DateTime<Utc>) -> Inputs {
        Inputs {
            now,
            version: "0.1.133".into(),
            started_at: now - Duration::seconds(90),
            plugins: vec![],
            broker: Some(BrokerIn {
                knocked_off: vec![],
                deny: json!({"enforced": true, "entries": []}),
            }),
            logs: vec![],
            devices: vec![],
            commands: vec![],
            rules: vec![],
            restarts: BTreeMap::new(),
        }
    }

    fn problem(code: &str, state: HealthState, message: &str) -> HealthProblem {
        HealthProblem {
            code: code.into(),
            state,
            message: message.into(),
            remedy: None,
            source: "homecore".into(),
            count: None,
            since: None,
        }
    }

    fn plugin(id: &str, problems: Vec<HealthProblem>) -> PluginIn {
        let state = problems
            .iter()
            .map(|p| p.state)
            .min()
            .unwrap_or(HealthState::Ok);
        PluginIn {
            plugin_id: id.into(),
            status: Some("active".into()),
            health: PluginHealth {
                state,
                problems,
                remediation: None,
            },
            instance: Some(json!({"instance_id": "a1", "pid": 7})),
        }
    }

    fn log(level: &str, msg: &str, at: DateTime<Utc>) -> LogLine {
        LogLine {
            timestamp: at,
            level: level.into(),
            target: "hc_core".into(),
            message: msg.into(),
            fields: Value::Null,
        }
    }

    fn command(status: &str, device: &str, at: DateTime<Utc>) -> Event {
        Event::DeviceCommandUnconfirmed {
            timestamp: at,
            device_id: device.into(),
            device_name: Some(format!("{device} lamp")),
            plugin_id: Some("plugin.hue".into()),
            status: status.into(),
            message: if status == "failed" {
                "bridge unreachable".into()
            } else {
                hc_core::command_confirm::UNCONFIRMED_MESSAGE.into()
            },
            code: None,
            command: json!({"on": true}),
            source: "rule".into(),
            source_id: None,
            correlation_id: None,
            sent_at: at - Duration::seconds(5),
        }
    }

    fn firing(at: DateTime<Utc>, outcomes: Vec<ActionOutcome>) -> RuleFiring {
        RuleFiring {
            timestamp: at,
            trigger_type: "manual".into(),
            trigger_context: Default::default(),
            outcome: hc_core::engine::FireOutcome::Fired,
            conditions: vec![],
            actions: outcomes
                .into_iter()
                .enumerate()
                .map(|(index, outcome)| ActionTrace {
                    index,
                    action_type: "SetDeviceState".into(),
                    description: format!("step {index}"),
                    outcome,
                    duration_ms: 1,
                    confirmation: None,
                })
                .collect(),
            eval_ms: 0,
        }
    }

    #[test]
    fn all_well_is_empty_and_says_nothing() {
        let n = now();
        let d = assemble(empty(n));
        assert!(d.summary.is_empty());
        assert!(d.plugins.is_empty());
        assert!(d.broker.available);
        assert_eq!(d.core.uptime_secs, 90);
        let v = serde_json::to_value(&d).unwrap();
        for key in [
            "generated_at",
            "core",
            "summary",
            "plugins",
            "broker",
            "logs",
            "silent_devices",
            "commands",
            "rule_steps",
            "restarts",
        ] {
            assert!(v.get(key).is_some(), "{key}");
        }
        assert_eq!(v["core"]["version"], "0.1.133");
        assert_eq!(v["logs"]["counts"], json!({"warn": 0, "error": 0}));
        assert_eq!(v["commands"], json!({"unconfirmed": [], "failed": []}));
        assert_eq!(v["broker"]["deny"]["enforced"], true);
    }

    #[test]
    fn an_external_broker_is_not_available() {
        let mut i = empty(now());
        i.broker = None;
        let v = serde_json::to_value(assemble(i)).unwrap();
        assert_eq!(v["broker"]["available"], false);
        assert_eq!(v["broker"]["knocked_off"], json!([]));
        assert_eq!(v["broker"]["deny"]["entries"], json!([]));
    }

    #[test]
    fn gathers_each_section_within_its_window() {
        let n = now();
        let mut i = empty(n);
        i.plugins = vec![
            plugin(
                "plugin.hue",
                vec![
                    problem(
                        "knocked_off",
                        HealthState::Failing,
                        "Keeps being knocked off homeCore.",
                    ),
                    problem("silent", HealthState::Degraded, "Its devices went quiet."),
                ],
            ),
            plugin("plugin.fine", vec![]),
        ];
        i.devices = vec![
            DeviceIn {
                plugin_id: "plugin.hue".into(),
                device_id: "hue_1".into(),
                name: "Desk".into(),
                last_seen: n - Duration::hours(2),
            },
            DeviceIn {
                plugin_id: "plugin.hue".into(),
                device_id: "hue_2".into(),
                name: "Hall".into(),
                last_seen: n - Duration::hours(1),
            },
            DeviceIn {
                plugin_id: "plugin.wled".into(),
                device_id: "wled_1".into(),
                name: "Strip".into(),
                last_seen: n - Duration::hours(5),
            },
        ];
        i.logs = vec![
            log("ERROR", "too old", n - Duration::hours(2)),
            log("INFO", "fine", n - Duration::minutes(3)),
            log("WARN", "careful", n - Duration::minutes(2)),
            log("ERROR", "broken", n - Duration::minutes(1)),
        ];
        i.commands = vec![
            command("unconfirmed", "hue_1", n - Duration::hours(2)),
            command("unconfirmed", "hue_1", n - Duration::minutes(10)),
            command("failed", "hue_2", n - Duration::minutes(5)),
            command("unconfirmed", "hue_2", n - Duration::minutes(1)),
        ];
        let rule_id = Uuid::new_v4();
        i.rules = vec![RuleRuns {
            rule_id,
            rule_name: "Evening lights".into(),
            firings: vec![
                firing(
                    n - Duration::hours(30),
                    vec![ActionOutcome::Error {
                        message: "old".into(),
                    }],
                ),
                firing(
                    n - Duration::hours(1),
                    vec![
                        ActionOutcome::Ok,
                        ActionOutcome::Warning {
                            message: "no state change followed within 5 s: Desk".into(),
                        },
                    ],
                ),
                firing(
                    n - Duration::minutes(5),
                    vec![ActionOutcome::Error {
                        message: "Desk: bridge unreachable".into(),
                    }],
                ),
            ],
        }];
        i.restarts.insert(
            "plugin.hue".into(),
            Remediation {
                last_restart_at: n - Duration::minutes(20),
                reason: hc_core::plugin_remediation::KNOCKED_OFF_REASON.into(),
                result: "knock_offs_continued".into(),
            },
        );
        let d = assemble(i);

        assert_eq!(d.plugins.len(), 1, "an ok plugin isn't listed");
        assert_eq!(d.plugins[0].name, "Hue");
        assert_eq!(d.plugins[0].status, "active");
        assert_eq!(d.plugins[0].instance.as_ref().unwrap()["pid"], 7);

        assert_eq!(d.logs.counts.warn, 1);
        assert_eq!(d.logs.counts.error, 1);
        let msgs: Vec<_> = d.logs.recent.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(msgs, ["broken", "careful"]);

        assert_eq!(d.silent_devices.len(), 1);
        assert_eq!(d.silent_devices[0].plugin_id, "plugin.hue");
        let ids: Vec<_> = d.silent_devices[0]
            .devices
            .iter()
            .map(|x| x.device_id.as_str())
            .collect();
        assert_eq!(ids, ["hue_2", "hue_1"]);

        assert_eq!(d.commands.unconfirmed.len(), 2);
        assert_eq!(d.commands.unconfirmed[0]["device_id"], "hue_2");
        assert!(d.commands.unconfirmed[0].get("type").is_none());
        assert!(d.commands.unconfirmed[0]["sent_at"].is_string());
        assert_eq!(d.commands.failed.len(), 1);
        assert_eq!(d.commands.failed[0]["message"], "bridge unreachable");

        assert_eq!(d.rule_steps.len(), 2);
        assert_eq!(d.rule_steps[0].status, "error");
        assert_eq!(d.rule_steps[0].rule_name, "Evening lights");
        assert_eq!(d.rule_steps[0].rule_id, rule_id);
        assert_eq!(d.rule_steps[1].status, "warning");
        assert_eq!(d.rule_steps[1].step, "step 1");

        assert_eq!(d.restarts.len(), 1);
        assert_eq!(d.restarts[0].result, "knock_offs_continued");
    }

    #[test]
    fn lists_are_capped_newest_first() {
        let n = now();
        let mut i = empty(n);
        i.logs = (0..80)
            .map(|k| log("WARN", &format!("w{k}"), n - Duration::seconds(80 - k)))
            .collect();
        i.commands = (0..80)
            .map(|k| command("failed", &format!("d{k}"), n - Duration::seconds(80 - k)))
            .collect();
        let d = assemble(i);
        assert_eq!(d.logs.recent.len(), MAX_LISTED);
        assert_eq!(d.logs.counts.warn, 80, "counts cover everything");
        assert_eq!(d.logs.recent[0].message, "w79");
        assert_eq!(d.commands.failed.len(), MAX_LISTED);
        assert_eq!(d.commands.failed[0]["device_id"], "d79");
        assert!(
            d.summary
                .iter()
                .any(|s| s.starts_with("80 commands failed")),
            "the summary counts them all: {:?}",
            d.summary
        );
        assert!(
            d.summary
                .contains(&"80 warnings logged in the last hour.".to_string()),
            "no \"0 errors\": {:?}",
            d.summary
        );
    }

    #[test]
    fn summary_puts_the_most_serious_first() {
        let n = now();
        let mut i = empty(n);
        i.plugins = vec![
            plugin(
                "plugin.wled",
                vec![problem(
                    "unconfirmed",
                    HealthState::Degraded,
                    "Some commands to its devices didn't work.",
                )],
            ),
            plugin(
                "plugin.hue",
                vec![problem(
                    "knocked_off",
                    HealthState::Failing,
                    "Keeps being knocked off homeCore.",
                )],
            ),
        ];
        i.broker = Some(BrokerIn {
            knocked_off: vec![
                KnockedOffEntry {
                    client_id: "plugin.hue".into(),
                    count: 40,
                    first: n - Duration::minutes(10),
                    last: n,
                },
                KnockedOffEntry {
                    client_id: "shelly-garage".into(),
                    count: 5,
                    first: n - Duration::minutes(4),
                    last: n - Duration::seconds(30),
                },
                KnockedOffEntry {
                    client_id: "once".into(),
                    count: 1,
                    first: n,
                    last: n,
                },
            ],
            deny: json!({"enforced": true, "entries": []}),
        });
        i.commands = vec![
            command("failed", "hue_2", n - Duration::minutes(5)),
            command("unconfirmed", "hue_1", n - Duration::minutes(1)),
            command("unconfirmed", "hue_3", n - Duration::minutes(2)),
        ];
        i.rules = vec![RuleRuns {
            rule_id: Uuid::new_v4(),
            rule_name: "r".into(),
            firings: vec![firing(
                n - Duration::minutes(5),
                vec![
                    ActionOutcome::Error {
                        message: "x".into(),
                    },
                    ActionOutcome::Warning {
                        message: "y".into(),
                    },
                ],
            )],
        }];
        i.restarts.insert(
            "plugin.hue".into(),
            Remediation {
                last_restart_at: n - Duration::minutes(20),
                reason: hc_core::plugin_remediation::KNOCKED_OFF_REASON.into(),
                result: "knock_offs_continued".into(),
            },
        );
        i.restarts.insert(
            "plugin.sonos".into(),
            Remediation {
                last_restart_at: n - Duration::minutes(30),
                reason: "kept stopping".into(),
                result: "knock_offs_stopped".into(),
            },
        );
        i.logs = vec![
            log("ERROR", "a", n - Duration::minutes(1)),
            log("WARN", "b", n - Duration::minutes(1)),
            log("WARN", "c", n - Duration::minutes(1)),
        ];
        let s = assemble(i).summary;
        let expected_starts = [
            "Hue can't do its job: Keeps being knocked off homeCore.",
            "The broker keeps dropping the connection \"shelly-garage\" (5 times in the last 4 minutes)",
            "Wled isn't fully working: Some commands to its devices didn't work.",
            "1 command failed in the last hour. The latest, to hue_2 lamp: bridge unreachable",
            "2 commands in the last hour got no response",
            "homeCore restarted Hue 20 min ago because it kept being knocked off",
            "1 rule step failed in the last 24 hours.",
            "1 rule step had warnings in the last 24 hours.",
            "homeCore restarted Sonos 30 min ago because it kept stopping; that fixed it.",
            "1 error and 2 warnings logged in the last hour.",
        ];
        assert_eq!(s.len(), expected_starts.len(), "{s:#?}");
        for (got, want) in s.iter().zip(expected_starts) {
            assert!(got.starts_with(want), "{got:?} should start {want:?}");
        }
        assert!(
            s[1].contains("deny list"),
            "a stranger's fight says what to do"
        );
        assert!(s[4].contains("hue_1 lamp"), "the latest is named: {}", s[4]);
        assert!(s[5].contains("didn't help"));
    }
}

#[cfg(test)]
mod route_tests {
    //! Through the router: who may ask, and what comes back from a core
    //! with something wrong.
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use hc_auth::{Role, User};
    use serde_json::Value;
    use tower::ServiceExt;
    use uuid::Uuid;

    const SECRET: &[u8] = b"unit-test-secret-32-bytes-minimum!";

    async fn app() -> (axum::Router, String, String, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("hc_api_diag_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let jwt = hc_auth::JwtService::new_hs256(SECRET, 24);
        let mut tokens = Vec::new();
        for (name, role) in [("ada", Role::Admin), ("bob", Role::User)] {
            let u = User {
                id: Uuid::new_v4(),
                username: name.into(),
                password_hash: hc_auth::hash_pin("correct horse").unwrap(),
                role,
                created_at: chrono::Utc::now(),
                token_version: 0,
                pin_hash: None,
            };
            store.create_user(&u).await.unwrap();
            tokens.push(
                jwt.issue(&u.id.to_string(), &u.username, u.role, 0)
                    .unwrap(),
            );
        }
        let alerts = hc_core::alerts::AlertsHandle::new();
        let now = chrono::Utc::now();
        alerts.set_knocked(std::collections::BTreeMap::from([(
            "plugin.hue".to_string(),
            hc_core::plugin_health::Knocked {
                count: 50,
                first: now - chrono::Duration::seconds(60),
                last: now,
            },
        )]));
        let warn = hc_logging::WarnFile::open(base.join("logs"), 1 << 20).unwrap();
        for (i, msg) in [
            "Duplicate client_id, connection_id: 16",
            "bridge refresh failed",
        ]
        .iter()
        .enumerate()
        {
            warn.append(&hc_types::LogLine {
                timestamp: now - chrono::Duration::seconds(10 - i as i64),
                level: "ERROR".into(),
                target: "rumqttd::router".into(),
                message: msg.to_string(),
                fields: Value::Null,
            });
        }
        let state = crate::AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            jwt,
        ))
        .with_alerts(alerts)
        .with_warn_log(Some(warn));
        let admin = tokens.remove(0);
        let user = tokens.remove(0);
        (crate::router(state, None), admin, user, base)
    }

    async fn get(app: &axum::Router, token: &str, uri: &str) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from((
                [10, 9, 8, 7],
                1234,
            ))));
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn diagnostics_is_for_admins_and_says_whats_wrong() {
        let (app, admin, user, base) = app().await;
        let (st, _) = get(&app, &user, "/api/v1/diagnostics").await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, v) = get(&app, &admin, "/api/v1/diagnostics").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["plugins"][0]["plugin_id"], "plugin.hue");
        assert_eq!(v["plugins"][0]["status"], "unknown");
        assert_eq!(v["plugins"][0]["health"]["state"], "failing");
        assert!(v["summary"][0]
            .as_str()
            .unwrap()
            .starts_with("Hue can't do its job"));
        // No embedded broker in this state.
        assert_eq!(v["broker"]["available"], false);
        // No ring: the hour's errors come from disk.
        assert_eq!(v["logs"]["counts"]["error"], 2);
        assert_eq!(v["logs"]["recent"][0]["message"], "bridge refresh failed");
        let _ = std::fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn persisted_logs_filter_by_q_and_summarise() {
        let (app, admin, user, base) = app().await;
        let (st, v) = get(&app, &admin, "/api/v1/logs?persisted=true&q=DUPLICATE").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["count"], 1);
        assert_eq!(v["persisted"], true);
        assert_eq!(
            v["lines"][0]["message"],
            "Duplicate client_id, connection_id: 16"
        );
        // Without a ring, the plain tail isn't available.
        let (st, _) = get(&app, &admin, "/api/v1/logs").await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

        let (st, v) = get(&app, &admin, "/api/v1/logs/summary?persisted=true").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["window_secs"], 3600);
        assert_eq!(v["groups"].as_array().unwrap().len(), 2);
        assert!(v["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["message"] == "Duplicate client_id, connection_id: #"));
        let (st, _) = get(&app, &user, "/api/v1/logs/summary").await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(base);
    }
}
