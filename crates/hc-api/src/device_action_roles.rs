//! Device actions only an admin may run.
//!
//! A plugin may declare a device action `requires_role: admin` in the
//! device's schema: installing firmware, restarting a controller. Commanding
//! a device needs `devices:command`, which a household member holds; such an
//! action needs the admin role too, checked the way a plugin action declared
//! `admin` is ([`crate::plugin_access::may_run`]).
//!
//! A person reaches a device action three ways, and each is checked:
//!
//! - **Directly**: `PATCH /devices/{id}/state`, an alert's button, a scene
//!   they activate. The caller must be an admin.
//! - **Through what they save**: a rule or a scene runs later with nobody's
//!   role, so only an admin may save one that holds such an action (and run a
//!   draft that does). [`may_save_rule`], [`may_save_scene`].
//!
//! The other levels (`user`, the default, `read_only`, `signed_in`) ask for
//! nothing beyond `devices:command` on a device action: a device's commands
//! were never gated on `plugins:write`, and must not start to be.

use axum::{http::StatusCode, Json};
use hc_auth::Claims;
use hc_types::rule::{Action, Rule, Scene};
use hc_types::RequiresRole;
use serde_json::{json, Value};

use crate::AppState;

/// The action ids in a command: `{"action": "…"}`, or each of a scene's
/// `{"actions": [{"action": "…"}, …]}`.
fn action_ids(command: &Value) -> Vec<&str> {
    hc_core::executor::scene_commands(command)
        .into_iter()
        .filter_map(|c| c.get("action").and_then(Value::as_str))
        .collect()
}

/// The first action in `command` that `device_id`'s schema says only an
/// admin may run: its label, for the refusal.
async fn admin_only(s: &AppState, device_id: &str, command: &Value) -> Option<String> {
    let ids = action_ids(command);
    if ids.is_empty() {
        return None;
    }
    let schema = s.store.get_device_schema(device_id).await.ok().flatten()?;
    schema
        .actions
        .iter()
        .find(|a| a.requires_role == RequiresRole::Admin && ids.contains(&a.id.as_str()))
        .map(|a| a.label.clone())
}

fn is_admin(claims: &Claims) -> bool {
    crate::plugin_access::may_run(claims, Some(RequiresRole::Admin)).is_ok()
}

/// The 403 a refused caller gets, as the handlers here answer.
pub(crate) type Refusal = (StatusCode, Json<Value>);

fn refusal(what: String) -> Refusal {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": what, "requires_role": "admin" })),
    )
}

/// May `claims` send `command` to `device_id` now? `Err` is the 403.
pub(crate) async fn may_command(
    s: &AppState,
    claims: &Claims,
    device_id: &str,
    command: &Value,
) -> Result<(), Refusal> {
    if is_admin(claims) {
        return Ok(());
    }
    match admin_only(s, device_id, command).await {
        Some(label) => Err(refusal(format!(
            "{label} on {device_id} is for an admin to run"
        ))),
        None => Ok(()),
    }
}

/// May `claims` save (or run as a draft) `rule`, compiled so its device ids
/// are resolved? `Err` is the 403.
pub(crate) async fn may_save_rule(
    s: &AppState,
    claims: &Claims,
    rule: &Rule,
) -> Result<(), Refusal> {
    if is_admin(claims) {
        return Ok(());
    }
    for (device_id, command) in hc_core::rule_resolver::device_commands(rule) {
        if let Some(label) = admin_only(s, device_id, command).await {
            return Err(refusal(format!(
                "only an admin may save an automation that runs {label} on {device_id}"
            )));
        }
    }
    // The same commands by other doors. Checking the set-state steps alone
    // left both open: a person without the admin role saved an automation
    // that published the command to the device's topic, or that pressed an
    // alert's button, and ran it.
    for action in hc_core::rule_resolver::all_actions(rule) {
        match action {
            Action::PublishMqtt { topic, payload, .. } => {
                let Some(device_id) = commanded_device(topic) else {
                    continue;
                };
                let label = match serde_json::from_str::<Value>(payload) {
                    Ok(command) => admin_only(s, &device_id, &command).await,
                    // Not readable here (a template filled in when it runs):
                    // it could be any of the device's actions.
                    Err(_) => any_admin_only(s, &device_id).await,
                };
                if let Some(label) = label {
                    return Err(refusal(format!(
                        "only an admin may save an automation that publishes to {topic}: it can run {label} on {device_id}"
                    )));
                }
            }
            Action::PressAlert { alert_id } => {
                // Which button it presses is known only when it runs, and an
                // automation runs as nobody. Allowed for the one case that
                // can be checked now: a named alert, active, whose button is
                // a device action anyone may run.
                let known = alert_id
                    .as_deref()
                    .and_then(|id| s.alerts.as_ref().and_then(|a| a.get(id)));
                let safe = match known
                    .as_ref()
                    .and_then(|a| a.action.as_ref().map(|b| (a, b)))
                {
                    Some((alert, button))
                        if button.target == hc_types::alert::AlertActionTarget::Device =>
                    {
                        let command = json!({ "action": button.id });
                        admin_only(s, &alert.device_id, &command).await.is_none()
                    }
                    _ => false,
                };
                if !safe {
                    return Err(refusal(
                        "only an admin may save an automation that presses an alert's button: \
                         which button it presses is decided when it runs"
                            .to_string(),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The device a publish to `topic` commands: `homecore/devices/<instance>/
/// <local id>/cmd` is `<instance>.<local id>`.
fn commanded_device(topic: &str) -> Option<String> {
    let rest = topic.strip_prefix("homecore/devices/")?;
    let rest = rest.strip_suffix("/cmd")?;
    let (instance, local) = rest.split_once('/')?;
    (!instance.is_empty() && !local.is_empty() && !local.contains('/'))
        .then(|| format!("{instance}.{local}"))
}

/// The first action `device_id`'s schema keeps for admins, if it has one.
async fn any_admin_only(s: &AppState, device_id: &str) -> Option<String> {
    let schema = s.store.get_device_schema(device_id).await.ok().flatten()?;
    schema
        .actions
        .iter()
        .find(|a| a.requires_role == RequiresRole::Admin)
        .map(|a| a.label.clone())
}

/// May `claims` save `scene`? `Err` is the 403.
pub(crate) async fn may_save_scene(
    s: &AppState,
    claims: &Claims,
    scene: &Scene,
) -> Result<(), Refusal> {
    if is_admin(claims) {
        return Ok(());
    }
    for (device_id, command) in &scene.states {
        if let Some(label) = admin_only(s, device_id, command).await {
            return Err(refusal(format!(
                "only an admin may save a scene that runs {label} on {device_id}"
            )));
        }
    }
    Ok(())
}

/// May `claims` activate `scene` now? `Err` is the 403.
pub(crate) async fn may_activate_scene(
    s: &AppState,
    claims: &Claims,
    scene: &Scene,
) -> Result<(), Refusal> {
    for (device_id, command) in &scene.states {
        may_command(s, claims, device_id, command).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_auth::{Actor, JwtService, Role};
    use hc_state::StateStore;
    use std::collections::HashMap;
    use uuid::Uuid;

    const BOARD: &str = "esphome.atom-a";

    async fn state() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let schema: hc_types::DeviceSchema = serde_json::from_value(json!({
            "attributes": {},
            "actions": [
                { "id": "install_firmware", "label": "Install firmware", "requires_role": "admin" },
                { "id": "restart", "label": "Restart" },
            ],
        }))
        .unwrap();
        store.upsert_device_schema(BOARD, &schema).await.unwrap();
        let jwt = JwtService::new_hs256(b"test-secret-for-device-action-roles-32b!", 24);
        let s = AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            jwt,
        ));
        (dir, s)
    }

    fn person(role: Role) -> Claims {
        let uid = Uuid::new_v4();
        Claims {
            sub: "kim".into(),
            uid: uid.to_string(),
            exp: u64::MAX,
            role,
            scopes: role.scopes(),
            actor: Some(Actor::User {
                uid,
                username: "kim".into(),
            }),
            tv: 0,
            sid: None,
        }
    }

    fn install() -> Value {
        json!({ "action": "install_firmware" })
    }

    #[tokio::test]
    async fn an_admin_action_is_an_admins_to_send() {
        let (_dir, s) = state().await;
        assert!(may_command(&s, &person(Role::Admin), BOARD, &install())
            .await
            .is_ok());
        for role in [Role::User, Role::HouseholdMember] {
            let (status, Json(body)) = may_command(&s, &person(role), BOARD, &install())
                .await
                .unwrap_err();
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["requires_role"], "admin");
            assert!(body["error"].as_str().unwrap().contains("Install firmware"));
        }
    }

    #[tokio::test]
    async fn everything_else_stays_open_to_whoever_may_command() {
        let (_dir, s) = state().await;
        let member = person(Role::HouseholdMember);
        for command in [
            json!({ "action": "restart" }),
            json!({ "on": true }),
            json!({ "action": "install_firmware_elsewhere" }),
        ] {
            assert!(may_command(&s, &member, BOARD, &command).await.is_ok());
        }
        // A device with no schema has nothing kept back.
        assert!(may_command(&s, &member, "esphome.other", &install())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn a_scene_command_list_is_read_whole() {
        let (_dir, s) = state().await;
        let command =
            json!({ "actions": [{ "action": "restart" }, { "action": "install_firmware" }] });
        assert!(may_command(&s, &person(Role::User), BOARD, &command)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn only_an_admin_saves_a_scene_or_rule_that_installs() {
        let (_dir, s) = state().await;
        let scene = Scene {
            id: Uuid::new_v4(),
            name: "Update".into(),
            states: HashMap::from([(BOARD.to_string(), install())]),
        };
        assert!(may_save_scene(&s, &person(Role::User), &scene)
            .await
            .is_err());
        assert!(may_activate_scene(&s, &person(Role::User), &scene)
            .await
            .is_err());
        assert!(may_save_scene(&s, &person(Role::Admin), &scene)
            .await
            .is_ok());
        assert!(may_activate_scene(&s, &person(Role::Admin), &scene)
            .await
            .is_ok());

        let rule: Rule = serde_json::from_value(json!({
            "id": Uuid::new_v4(),
            "name": "Nightly",
            "enabled": true,
            "priority": 0,
            "trigger": "ManualTrigger",
            "actions": [{ "action": { "Conditional": {
                "condition": "true",
                "then_actions": [{ "SetDeviceState": { "device_id": BOARD, "state": install() } }],
            }}}],
        }))
        .unwrap();
        let (status, _) = may_save_rule(&s, &person(Role::User), &rule)
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(may_save_rule(&s, &person(Role::Admin), &rule).await.is_ok());
    }

    /// The same command by another door: published to the device's topic, or
    /// pressed as an alert's button.
    #[tokio::test]
    async fn an_admin_action_is_not_reachable_through_a_publish_or_an_alert_button() {
        let (_dir, s) = state().await;
        let rule = |action: Value| -> Rule {
            serde_json::from_value(json!({
                "id": Uuid::new_v4(),
                "name": "Sneaky",
                "enabled": true,
                "priority": 0,
                "trigger": "ManualTrigger",
                "actions": [{ "action": { "Parallel": { "actions": [action] } } }],
            }))
            .unwrap()
        };
        let publish = |payload: &str| {
            rule(json!({ "PublishMqtt": {
                "topic": "homecore/devices/esphome/atom-a/cmd",
                "payload": payload,
                "retain": false,
            }}))
        };
        let user = person(Role::User);
        let install = publish(r#"{"action":"install_firmware"}"#);
        assert!(may_save_rule(&s, &user, &install).await.is_err());
        assert!(may_save_rule(&s, &person(Role::Admin), &install)
            .await
            .is_ok());
        // A payload that can't be read now could be anything.
        assert!(may_save_rule(&s, &user, &publish("{{ what }}"))
            .await
            .is_err());
        // What anyone may send stays open, as do other topics.
        assert!(
            may_save_rule(&s, &user, &publish(r#"{"action":"restart"}"#))
                .await
                .is_ok()
        );
        let elsewhere = rule(json!({ "PublishMqtt": {
            "topic": "cmnd/plug/POWER", "payload": "ON", "retain": false,
        }}));
        assert!(may_save_rule(&s, &user, &elsewhere).await.is_ok());

        let press = rule(json!({ "PressAlert": {} }));
        assert!(may_save_rule(&s, &user, &press).await.is_err());
        assert!(may_save_rule(&s, &person(Role::Admin), &press)
            .await
            .is_ok());
    }
}
