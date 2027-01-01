//! Alerts (H4): the active list, and the time rules an admin writes.
//!
//! Reading alerts takes `devices:read` — they are about devices, and anyone
//! who can see the house can see what needs attention in it. Rules are
//! authoring, like automations, so they take `automations:read` / `:write`.
//! Every rule change wakes the engine, which works the alerts out again and
//! announces the difference on the event stream.
//!
//! Acknowledging takes `devices:command` — whoever may act in the house,
//! a display included, may say they've seen what needs attention. Ignoring
//! hides alerts from everyone, so it is authoring: `automations:write`.
//!
//! Plugins' kinds of alert are listed to anyone who can read devices, and
//! turned on or off, or sent somewhere, with `automations:write` like an
//! ignore. Pressing an alert's button is a command: `devices:command` for a
//! device's action, and `plugins:write` besides for a plugin's.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use hc_auth::{Actor, Claims};
use hc_core::alert_links::{self, Detached};
use hc_types::alert::{AlertActionTarget, AlertIgnore, AlertRule, AlertTopicSetting};
use serde_json::json;
use uuid::Uuid;

use crate::auth_middleware::{
    AuthUser, AutomationsRead, AutomationsWrite, DevicesCommand, DevicesRead,
};
use crate::AppState;

fn wake(s: &AppState) {
    if let Some(alerts) = &s.alerts {
        alerts.rules_changed();
    }
}

fn failed(e: anyhow::Error) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": e.to_string() })),
    )
        .into_response()
}

/// A button's command that wasn't sent: 503 while homeCore isn't connected
/// to its broker (try again shortly), as any device command answers; 500
/// otherwise. It used to be 500 for both, so a client that retries a 503 gave
/// up on a press that would have worked a few seconds later.
fn press_failed(e: anyhow::Error) -> axum::response::Response {
    (
        crate::handlers::command_status(&e),
        Json(json!({ "error": e.to_string() })),
    )
        .into_response()
}

fn invalid(msg: String) -> axum::response::Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
}

/// `GET /alerts` — what needs attention now, most serious first.
pub async fn list_alerts(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    Json(s.alerts.as_ref().map(|a| a.list()).unwrap_or_default())
}

/// `GET /alert-rules`
pub async fn list_alert_rules(State(s): State<AppState>, _: AutomationsRead) -> impl IntoResponse {
    match s.store.list_alert_rules().await {
        Ok(rules) => Json(rules).into_response(),
        Err(e) => failed(e),
    }
}

/// `POST /alert-rules` — homeCore names it.
pub async fn create_alert_rule(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Json(mut rule): Json<AlertRule>,
) -> impl IntoResponse {
    rule.id = Uuid::new_v4().to_string();
    // homeCore's to set, when it turns a rule off.
    rule.error = None;
    if let Err(msg) = rule.validate() {
        return invalid(msg);
    }
    if let Err(e) = s.store.upsert_alert_rule(rule.clone()).await {
        return failed(e);
    }
    wake(&s);
    (StatusCode::CREATED, Json(rule)).into_response()
}

/// `PUT /alert-rules/{id}` — the whole rule, replaced.
pub async fn put_alert_rule(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path(id): Path<String>,
    Json(mut rule): Json<AlertRule>,
) -> impl IntoResponse {
    match s.store.get_alert_rule(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no such rule" })),
            )
                .into_response()
        }
        Err(e) => return failed(e),
    }
    rule.id = id;
    // A saved rule is one a person has looked at: whatever homeCore turned it
    // off for (its only device removed) is theirs to have fixed.
    rule.error = None;
    if rule
        .device_ids
        .iter()
        .any(|d| d.starts_with(hc_types::alert::DELETED_DEVICE))
    {
        return invalid(
            "it still names a removed device: choose the devices it watches".to_string(),
        );
    }
    if let Err(msg) = rule.validate() {
        return invalid(msg);
    }
    if let Err(e) = s.store.upsert_alert_rule(rule.clone()).await {
        return failed(e);
    }
    wake(&s);
    Json(rule).into_response()
}

/// `POST /alert-rules/try` — try a rule, saved or not, against the house as
/// it is now. Raises nothing and saves nothing: one answer per device.
pub async fn try_alert_rule(
    State(s): State<AppState>,
    _: AutomationsRead,
    Json(mut rule): Json<AlertRule>,
) -> impl IntoResponse {
    // A draft has no name yet; the answer doesn't need one.
    if rule.name.trim().is_empty() {
        rule.name = "draft".into();
    }
    if let Err(msg) = rule.validate() {
        return invalid(msg);
    }
    let devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => return failed(e),
    };
    let devices = hc_core::alerts::try_rule(
        &rule,
        &devices,
        chrono::Utc::now(),
        hc_time::now_local().time(),
    );
    let would_raise = devices.iter().any(|d| d.outcome == "raises");
    Json(json!({ "would_raise": would_raise, "devices": devices })).into_response()
}

/// What becomes of the automations a deleted rule started.
#[derive(serde::Deserialize, Default)]
pub struct DeleteRuleQuery {
    /// `delete`: they go too. `disable`: they stay, turned off and marked
    /// "its alert was deleted". Either way one with another trigger keeps
    /// running on that and only loses the rule's.
    #[serde(default)]
    automations: Option<String>,
}

/// `DELETE /alert-rules/{id}[?automations=delete|disable]` — its alerts clear
/// on the engine's next pass. A rule that starts automations isn't deleted
/// until the caller says what becomes of them: without `automations`, a 409
/// lists them, and nothing changes.
pub async fn delete_alert_rule(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path(id): Path<String>,
    Query(q): Query<DeleteRuleQuery>,
) -> impl IntoResponse {
    match s.store.get_alert_rule(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no such rule" })),
            )
                .into_response()
        }
        Err(e) => return failed(e),
    }
    let keep = match q.automations.as_deref() {
        None => None,
        Some("delete") => Some(false),
        Some("disable") => Some(true),
        Some(other) => {
            return invalid(format!(
                "`automations` is `delete` or `disable`, not `{other}`"
            ))
        }
    };
    let started = started_by(&s, &id).await;
    let mut report = json!({ "deleted": [], "disabled": [], "kept": [] });
    if !started.is_empty() {
        let Some(keep) = keep else {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "it starts automations: say whether they go too (?automations=delete) or stay turned off (?automations=disable)",
                    "automations": started.iter().map(|r| starts_json(r, &id)).collect::<Vec<_>>(),
                })),
            )
                .into_response();
        };
        let mut changed = Vec::new();
        for mut rule in started {
            let name = rule.name.clone();
            let outcome = alert_links::detach(&mut rule, &id, keep);
            let done = match outcome {
                Detached::Untouched => continue,
                Detached::Delete => remove_rule(&s, rule.id).await.map(|_| "deleted"),
                Detached::TurnedOff => store_rule(&s, rule.clone()).await.map(|_| "disabled"),
                Detached::LostTriggers => store_rule(&s, rule.clone()).await.map(|_| "kept"),
            };
            match done {
                Ok(list) => {
                    if let Some(a) = report[list].as_array_mut() {
                        a.push(json!({ "id": rule.id, "name": name }));
                    }
                    changed.push(rule.id);
                }
                Err(e) => {
                    crate::handlers::announce_rules(&s, &changed).await;
                    return failed(e);
                }
            }
        }
        crate::handlers::announce_rules(&s, &changed).await;
    }
    match s.store.delete_alert_rule(&id).await {
        Ok(_) => {
            wake(&s);
            if keep.is_some() {
                Json(report).into_response()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
        Err(e) => failed(e),
    }
}

/// The automations with a trigger naming this time rule.
async fn started_by(s: &AppState, alert_rule_id: &str) -> Vec<hc_types::rule::Rule> {
    let Some(h) = &s.source_rules_handle else {
        return Vec::new();
    };
    h.read()
        .await
        .iter()
        .filter(|r| alert_links::starts_from_rule(r, alert_rule_id))
        .cloned()
        .collect()
}

fn starts_json(r: &hc_types::rule::Rule, alert_rule_id: &str) -> serde_json::Value {
    json!({
        "id": r.id,
        "name": r.name,
        "enabled": r.enabled,
        // It has another trigger, and runs on without this rule's.
        "keeps_running": alert_links::keeps_running_without(r, alert_rule_id),
    })
}

/// `GET /alert-rules/{id}/automations` — what deleting it would touch: each
/// automation with a trigger naming it, and whether it has another.
pub async fn alert_rule_automations(
    State(s): State<AppState>,
    _: AutomationsRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match s.store.get_alert_rule(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no such rule" })),
            )
                .into_response()
        }
        Err(e) => return failed(e),
    }
    let list: Vec<_> = started_by(&s, &id)
        .await
        .iter()
        .map(|r| starts_json(r, &id))
        .collect();
    Json(list).into_response()
}

/// `GET /alerts/automations` — every automation with an alert trigger: for
/// each trigger what can raise its alert (`rule:{id}`, `kind:{kind}`,
/// `plugin:{plugin_id}/{topic}`) and whether it is waiting because none can
/// now; for the automation, whether it is waiting, and whether it was kept
/// when its rule was deleted. Worked out from the triggers each time.
pub async fn list_alert_automations(
    State(s): State<AppState>,
    _: AutomationsRead,
) -> impl IntoResponse {
    let rules = match s.store.list_alert_rules().await {
        Ok(r) => r,
        Err(e) => return failed(e),
    };
    let topics = match s.store.list_alert_topic_settings().await {
        Ok(t) => t,
        Err(e) => return failed(e),
    };
    let ignores = match s.store.list_alert_ignores().await {
        Ok(i) => i,
        Err(e) => return failed(e),
    };
    let devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => return failed(e),
    };
    let kinds = s
        .alerts
        .as_ref()
        .map(|a| a.plugin_kinds())
        .unwrap_or_default();
    let automations = match &s.source_rules_handle {
        Some(h) => h.read().await.clone(),
        None => Vec::new(),
    };
    let sources = alert_links::Sources {
        rules: &rules,
        kinds: &kinds,
        topics: &topics,
        ignores: &ignores,
        devices: &devices,
        now: Utc::now(),
    };
    Json(sources.automations(&automations)).into_response()
}

/// Write an automation changed on a rule's behalf: its file, and the live
/// rules. One that can't run (its alert deleted) is held off with why.
async fn store_rule(s: &AppState, rule: hc_types::rule::Rule) -> anyhow::Result<()> {
    if let Some(fs) = &s.rule_file_store {
        fs.write_rule(&rule)?;
    }
    if let Some(h) = &s.source_rules_handle {
        let mut rules = h.write().await;
        if let Some(r) = rules.iter_mut().find(|r| r.id == rule.id) {
            *r = rule.clone();
        }
    }
    if let Some(h) = &s.rules_handle {
        let compiled = match hc_core::rule_resolver::compile_rule_for_store(&s.store, &rule).await {
            Ok(c) => c,
            Err(e) => {
                let mut held = rule.clone();
                held.enabled = false;
                held.error = Some(e.to_string());
                held
            }
        };
        let mut rules = h.write().await;
        if let Some(r) = rules.iter_mut().find(|r| r.id == rule.id) {
            *r = compiled;
        }
    }
    Ok(())
}

async fn remove_rule(s: &AppState, id: Uuid) -> anyhow::Result<()> {
    if let Some(fs) = &s.rule_file_store {
        fs.delete_rule(id)?;
    }
    if let Some(h) = &s.source_rules_handle {
        h.write().await.retain(|r| r.id != id);
    }
    if let Some(h) = &s.rules_handle {
        h.write().await.retain(|r| r.id != id);
    }
    Ok(())
}

/// A person's name for an alert's record: who they signed in as, or the
/// display's name.
fn who(claims: &Claims) -> String {
    match claims.actor() {
        Actor::User { username, .. } => username,
        Actor::ApiKey { label, .. } => label,
        Actor::LocalAdmin { .. } => "local admin".into(),
    }
}

/// `POST /alerts/{id}/acknowledge` — seen; it stays until its condition ends.
pub async fn acknowledge_alert(
    State(s): State<AppState>,
    DevicesCommand(claims): DevicesCommand,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Some(alerts) = &s.alerts else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such alert" })),
        )
            .into_response();
    };
    match alerts.acknowledge(&id, &who(&claims)) {
        Some(alert) => {
            // An active alert that now says more: announced as raised, as any
            // change to what an alert says is.
            let _ = s.event_bus.publish(hc_types::event::Event::AlertRaised {
                timestamp: Utc::now(),
                alert: alert.clone(),
                update: true,
            });
            // …and as seen, for an automation waiting on that.
            let _ = s
                .event_bus
                .publish(hc_types::event::Event::AlertAcknowledged {
                    timestamp: Utc::now(),
                    alert: alert.clone(),
                });
            Json(alert).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such alert — it may have cleared" })),
        )
            .into_response(),
    }
}

/// `GET /alert-ignores` — including any that have run out, until removed.
pub async fn list_alert_ignores(
    State(s): State<AppState>,
    _: AutomationsRead,
) -> impl IntoResponse {
    match s.store.list_alert_ignores().await {
        Ok(all) => Json(all).into_response(),
        Err(e) => failed(e),
    }
}

/// `POST /alert-ignores` — homeCore names it and says who asked.
pub async fn create_alert_ignore(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    Json(mut ignore): Json<AlertIgnore>,
) -> impl IntoResponse {
    ignore.id = Uuid::new_v4().to_string();
    ignore.by = Some(who(&claims));
    ignore.created_at = Utc::now();
    if let Err(msg) = ignore.validate() {
        return invalid(msg);
    }
    if let Err(e) = s.store.upsert_alert_ignore(ignore.clone()).await {
        return failed(e);
    }
    wake(&s);
    (StatusCode::CREATED, Json(ignore)).into_response()
}

/// `DELETE /alert-ignores/{id}` — what it hid is shown again at once.
pub async fn delete_alert_ignore(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match s.store.delete_alert_ignore(&id).await {
        Ok(true) => {
            wake(&s);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such ignore" })),
        )
            .into_response(),
        Err(e) => failed(e),
    }
}

/// `GET /alerts/kinds` — every kind of alert a plugin declared, with what the
/// house decided about it: `enabled` is the setting or the plugin's default,
/// `notify` the channel it is sent to, if any — for a kind the plugin
/// declared `notify_by_default`, the house's `[alerts]` channel unless
/// someone chose otherwise (`none` reads back as no channel).
pub async fn list_alert_kinds(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    let kinds = s
        .alerts
        .as_ref()
        .map(|a| a.plugin_kinds())
        .unwrap_or_default();
    let settings = match s.store.list_alert_topic_settings().await {
        Ok(t) => t,
        Err(e) => return failed(e),
    };
    let mut out = Vec::new();
    for (plugin_id, list) in kinds {
        for k in list {
            let setting = settings
                .iter()
                .find(|t| t.plugin_id == plugin_id && t.topic == k.topic);
            out.push(json!({
                "plugin_id": plugin_id,
                "topic": k.topic,
                "label": k.label,
                "description": k.description,
                "severity": hc_types::alert::plugin_severity(k.severity),
                "default_on": k.default_on,
                "enabled": setting.and_then(|t| t.enabled).unwrap_or(k.default_on),
                "notify": match setting.and_then(|t| t.notify.as_deref()) {
                    Some(hc_types::alert::NOTIFY_NONE) => None,
                    Some(chosen) => Some(chosen.to_string()),
                    None if k.notify_by_default => {
                        s.alerts.as_ref().and_then(|a| a.notify_channel())
                    }
                    None => None,
                },
                "notify_by_default": k.notify_by_default,
                "quiet": setting.and_then(|t| t.quiet).unwrap_or(false),
            }));
        }
    }
    Json(out).into_response()
}

/// The body of `PUT /alerts/kinds/{plugin_id}/{topic}`: `null` (or left out)
/// is the plugin's default.
#[derive(serde::Deserialize)]
pub struct TopicSettingBody {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    notify: Option<String>,
    /// Listed, but not counted, not on Home and not sent.
    #[serde(default)]
    quiet: Option<bool>,
}

/// `PUT /alerts/kinds/{plugin_id}/{topic}` — on or off, and where it's sent.
pub async fn put_alert_kind(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path((plugin_id, topic)): Path<(String, String)>,
    Json(body): Json<TopicSettingBody>,
) -> impl IntoResponse {
    let notify = body
        .notify
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty());
    let setting = AlertTopicSetting {
        quiet: body.quiet.filter(|q| *q),
        plugin_id,
        topic,
        enabled: body.enabled,
        notify,
    };
    if let Err(e) = s.store.put_alert_topic_setting(setting.clone()).await {
        return failed(e);
    }
    wake(&s);
    Json(setting).into_response()
}

/// `POST /alerts/{id}/press` — run the alert's button: the device action it
/// names on the alert's device, or the plugin action. Accepted, like any
/// command; the alert clears when the plugin says it's done.
pub async fn press_alert(
    State(s): State<AppState>,
    DevicesCommand(claims): DevicesCommand,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Some(alert) = s.alerts.as_ref().and_then(|a| a.get(&id)) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such alert — it may have cleared" })),
        )
            .into_response();
    };
    let Some(action) = alert.action.clone() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "this alert has no button" })),
        )
            .into_response();
    };
    let mut body = match action.params {
        serde_json::Value::Object(m) => serde_json::Value::Object(m),
        _ => json!({}),
    };
    body["action"] = json!(action.id);
    match action.target {
        AlertActionTarget::Device => {
            // An alert's button runs a device action as its presser: one
            // kept for admins (installing firmware) needs an admin.
            if let Err(no) =
                crate::device_action_roles::may_command(&s, &claims, &alert.device_id, &body).await
            {
                return no.into_response();
            }
            let change = hc_types::device::DeviceChange::homecore("alert")
                .with_actor(Some(claims.uid), Some(claims.sub))
                .with_correlation_id(Some(Uuid::new_v4().to_string()));
            match crate::handlers::publish_device_command(&s, &alert.device_id, body, change).await
            {
                Ok(()) => (
                    StatusCode::ACCEPTED,
                    Json(json!({ "status": "accepted", "alert": alert.id })),
                )
                    .into_response(),
                Err(e) => press_failed(e),
            }
        }
        AlertActionTarget::Plugin => {
            if !claims.has_scope("plugins:write") {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "scope 'plugins:write' required" })),
                )
                    .into_response();
            }
            let Some(plugin_id) = alert.plugin_id.clone() else {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({ "error": "this alert names no plugin" })),
                )
                    .into_response();
            };
            crate::handlers::post_plugin_command(
                State(s),
                AuthUser(claims),
                Path(plugin_id),
                Json(body),
            )
            .await
            .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pressing an alert's button while homeCore had lost its broker was
    /// answered 500, where the same command sent to the device is 503.
    #[test]
    fn a_press_that_cannot_reach_the_broker_is_503_and_other_failures_are_500() {
        let down = press_failed(hc_mqtt_client::BrokerUnavailable.into());
        assert_eq!(down.status(), StatusCode::SERVICE_UNAVAILABLE);
        let other = press_failed(anyhow::anyhow!("not a device id"));
        assert_eq!(other.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
