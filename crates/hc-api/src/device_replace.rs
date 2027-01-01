//! What uses a device, using another device in its place, and cleaning up
//! after one is removed.
//!
//! * `GET /devices/{id}/uses`: every place homeCore holds that names it.
//! * `POST /devices/{id}/replace-with/preview`: what using another device
//!   instead would change, and what the other device lacks. Changes nothing.
//! * `POST /devices/{id}/replace-with`: does it.
//! * [`clean_up_removed`]: what `DELETE /devices/{id}` does to the places
//!   that named the device, beyond the automations.
//!
//! The places are in separate stores with no transaction across them
//! (automations are files, scenes, alert rules and rotations their own
//! tables, helpers are devices). So replacing is a list of steps, each of
//! which only moves what still names the old device: a step that fails is
//! reported, the others still run, and the same request sent again finishes
//! what is left and changes nothing that was done.
//!
//! One way only: the old device keeps its history and is not changed apart
//! from its name, when the new one takes it. There is no undo.
//!
//! What finds and rewrites each place is `hc_core::device_uses`; this file
//! reads and writes the stores, announces and audits.

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use hc_core::device_uses::{self, House, NameChange, Uses};
use hc_types::device::{DeviceChange, DeviceState};
use hc_types::event::Event;
use hc_types::rule::Rule;
use hc_types::schema::DeviceSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

use crate::auth_middleware::{
    AutomationsRead, AutomationsWrite, DevicesRead, DevicesWrite, ScenesWrite,
};
use crate::handlers::DeviceIdPath;
use crate::plugin_references::{self, PluginPlaces, PluginReferences};
use crate::{audit, AppState};

fn failed(e: impl std::fmt::Display) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": e.to_string() })),
    )
        .into_response()
}

/// The house as the stores have it now.
struct Loaded {
    devices: Vec<DeviceState>,
    schemas: HashMap<String, DeviceSchema>,
    rules: Vec<Rule>,
    scenes: Vec<hc_types::rule::Scene>,
    alert_rules: Vec<hc_types::alert::AlertRule>,
    alert_ignores: Vec<hc_types::alert::AlertIgnore>,
    rotations: Vec<hc_types::rotation::Rotation>,
}

impl Loaded {
    fn house(&self) -> House<'_> {
        House {
            devices: &self.devices,
            schemas: &self.schemas,
            rules: &self.rules,
            scenes: &self.scenes,
            alert_rules: &self.alert_rules,
            alert_ignores: &self.alert_ignores,
            rotations: &self.rotations,
        }
    }

    fn device(&self, id: &str) -> Option<&DeviceState> {
        self.devices.iter().find(|d| d.device_id == id)
    }
}

/// Automations as written. From their files when they are kept in files, so
/// a rewrite made a moment ago is seen before the watcher has reloaded it.
async fn rules_as_written(s: &AppState) -> anyhow::Result<Vec<Rule>> {
    if let Some(rfs) = &s.rule_file_store {
        let dir = rfs.dir.clone();
        return tokio::task::spawn_blocking(move || crate::rule_file_store::read_rules(&dir))
            .await?;
    }
    Ok(match (&s.source_rules_handle, &s.rules_handle) {
        (Some(h), _) | (None, Some(h)) => h.read().await.clone(),
        (None, None) => Vec::new(),
    })
}

async fn load(s: &AppState) -> anyhow::Result<Loaded> {
    Ok(Loaded {
        devices: s.store.list_devices().await?,
        schemas: s.store.list_device_schemas().await?.into_iter().collect(),
        rules: rules_as_written(s).await?,
        scenes: s.store.list_scenes().await?,
        alert_rules: s.store.list_alert_rules().await?,
        alert_ignores: s.store.list_alert_ignores().await?,
        rotations: s.store.list_rotations().await?,
    })
}

/// What a device that is gone was called, if homeCore remembers removing it.
async fn remembered_name(s: &AppState, id: &str) -> Option<String> {
    match s.store.list_forgotten().await {
        Ok(list) => list.into_iter().find(|f| f.device_id == id).map(|f| f.name),
        Err(e) => {
            tracing::warn!(
                device_id = id,
                error = %e,
                "Could not read the removed devices to find what {id} was called ({e}); it is \
                 shown by its id"
            );
            None
        }
    }
}

async fn who(s: &AppState, loaded: &Loaded, id: &str) -> Value {
    match loaded.device(id) {
        Some(d) => json!({ "device_id": id, "exists": true, "name": d.effective_name() }),
        None => json!({ "device_id": id, "exists": false, "name": remembered_name(s, id).await }),
    }
}

/// `GET /api/v1/devices/{id}/uses`: every place that names the device: one
/// that exists, or one that is gone (what it left behind).
#[derive(Debug, Default, serde::Deserialize)]
pub struct UsesQuery {
    /// `false`: only what homeCore itself holds; no plugin is asked, so the
    /// answer does not wait for one. `plugins` and `plugin_count` are left out.
    pub plugins: Option<bool>,
}

pub async fn device_uses(
    State(s): State<AppState>,
    _: DevicesRead,
    _: AutomationsRead,
    DeviceIdPath(id): DeviceIdPath,
    axum::extract::Query(q): axum::extract::Query<UsesQuery>,
) -> Response {
    let loaded = match load(&s).await {
        Ok(l) => l,
        Err(e) => return failed(e),
    };
    let uses = device_uses::uses_of(&id, None, &loaded.house());
    let mut out = who(&s, &loaded, &id).await;
    out["count"] = json!(uses.count());
    out["by_hand_count"] = json!(uses.by_hand_count());
    merge(&mut out, json!(uses));
    if q.plugins == Some(false) {
        return Json(out).into_response();
    }
    // And the plugins whose own settings name it. Not part of `count`, which
    // stays what homeCore itself holds and can rewrite.
    let plugins = plugin_references::references(&s, std::slice::from_ref(&id)).await;
    out["plugin_count"] = json!(plugin_references::count_references(&plugins));
    out["plugins"] = json!(plugins);
    Json(out).into_response()
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(into), Value::Object(from)) = (into.as_object_mut(), from) {
        into.extend(from);
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReplaceBody {
    /// The device to use instead.
    pub to: String,
    /// The new device takes the old one's name, and its name in automations.
    #[serde(default)]
    pub take_name: bool,
    /// The new device takes the old one's room, and what a person set on it:
    /// whether it counts for security, its status icon, the kind it shows as.
    #[serde(default)]
    pub take_room: bool,
    /// Go ahead although the new device lacks something the old one's uses
    /// rely on (the preview's `compatibility` entries that `blocks`).
    #[serde(default)]
    pub accept_missing: bool,
}

/// What the new device's room and flags become with `take_room`.
struct RoomChange {
    from: Option<String>,
    /// Where the old device is afterwards: out of a room a person put it in,
    /// still in one its plugin reports.
    from_after: Option<String>,
    to_before: Option<String>,
    to_after: Option<String>,
    flags: Vec<&'static str>,
    note: Option<String>,
}

/// Everything worked out before anything changes: the preview, and what the
/// real call acts on.
struct Plan {
    from: String,
    to: String,
    loaded: Loaded,
    uses: Uses,
    problems: Vec<device_uses::Problem>,
    /// The old and the new device's names, before and after. The old one's
    /// are `None` when it is gone.
    names: (Option<NameChange>, NameChange),
    names_note: Option<String>,
    /// A name taken from a device that is gone: only what it was called.
    name_of_gone: Option<String>,
    room: RoomChange,
    /// What each plugin whose settings name the old device would do (its
    /// answer to a dry run), and the plugins that could not be asked.
    plugins: Vec<PluginPlaces>,
}

fn bad(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn plan(
    s: &AppState,
    claims: &hc_auth::Claims,
    from: &str,
    body: &ReplaceBody,
) -> Result<Plan, Box<Response>> {
    let to = body.to.trim();
    if hc_types::device_id::split(to).is_none() {
        return Err(Box::new(crate::handlers::not_a_device_id(to)));
    }
    if from == to {
        return Err(Box::new(bad(
            StatusCode::BAD_REQUEST,
            "name two different devices: the one in the path and `to`",
        )));
    }
    let loaded = load(s).await.map_err(|e| Box::new(failed(e)))?;
    let Some(new) = loaded.device(to).cloned() else {
        return Err(Box::new(bad(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("there is no device `{to}`"),
        )));
    };
    let old = loaded.device(from).cloned();
    let house = loaded.house();
    let uses = device_uses::uses_of(from, Some(to), &house);
    let mut needs = device_uses::needs_of(from, &house);
    // What plugins would do with it in their own settings. A place a plugin
    // would change, and says which attribute or action it uses, is checked
    // against the new device like homeCore's own places.
    let to_device = plugin_references::describe_device(&new, loaded.schemas.get(to));
    let plugins =
        plugin_references::replace(s, claims, from, old.is_some(), &to_device, true, &[]).await;
    needs.extend(plugin_needs(&plugins));
    let problems = device_uses::compatibility(
        &needs,
        loaded.schemas.get(from),
        &new,
        loaded.schemas.get(to),
    );

    let unchanged = |d: &DeviceState| NameChange {
        before: d.effective_name().to_string(),
        after: d.effective_name().to_string(),
        canonical_before: d.canonical_name.clone(),
        canonical_after: d.canonical_name.clone(),
    };
    let mut names = (old.as_ref().map(unchanged), unchanged(&new));
    let mut names_note = None;
    let mut name_of_gone = None;
    if body.take_name {
        match &old {
            Some(old) => {
                let (o, n) = device_uses::taken_names(old, &new, &loaded.devices);
                names = (Some(o), n);
            }
            None => {
                match remembered_name(s, from).await {
                    Some(name) => {
                        names.1.after = name.clone();
                        name_of_gone = Some(name);
                        names_note = Some(
                        "The old device is gone: the new one takes what it was called. Its name \
                         in automations stays its own."
                            .into(),
                    );
                    }
                    None => names_note = Some(
                        "The old device is gone and homeCore no longer knows what it was called, \
                         so there is no name to take."
                            .into(),
                    ),
                }
            }
        }
    }

    let mut room = RoomChange {
        from: old
            .as_ref()
            .and_then(|d| d.effective_area().map(str::to_string)),
        from_after: old
            .as_ref()
            .and_then(|d| d.effective_area().map(str::to_string)),
        to_before: new.effective_area().map(str::to_string),
        to_after: new.effective_area().map(str::to_string),
        flags: Vec::new(),
        note: None,
    };
    if body.take_room {
        match &old {
            Some(old) => {
                // A device in no room has none to give: the new one keeps its own.
                if let Some(area) = old.effective_area() {
                    room.to_after = Some(area.to_string());
                    if old.area_override.is_some() {
                        room.from_after = old.area.clone();
                    }
                }
                if old.security.is_some() {
                    room.flags.push("security");
                }
                if old.status_icon.is_some() {
                    room.flags.push("status_icon");
                }
                if old.ui_hint.is_some() {
                    room.flags.push("ui_hint");
                }
            }
            None => {
                room.note = Some(
                    "The old device is gone, so homeCore no longer knows its room or what was \
                     set on it."
                        .into(),
                )
            }
        }
    }

    Ok(Plan {
        from: from.to_string(),
        to: to.to_string(),
        loaded,
        uses,
        problems,
        names,
        names_note,
        name_of_gone,
        room,
        plugins,
    })
}

/// What the places plugins would change ask of the device, where they say.
fn plugin_needs(plugins: &[PluginPlaces]) -> Vec<device_uses::Need> {
    let mut out = Vec::new();
    for p in plugins {
        for place in p.places.iter().filter(|x| x.is("would_change")) {
            let by = device_uses::UsedBy {
                kind: "plugin",
                id: p.plugin_id.clone(),
                name: place.place.clone(),
            };
            if let Some(attribute) = &place.attribute {
                out.push(device_uses::Need {
                    ask: if place.access.as_deref() == Some("set") {
                        device_uses::Ask::Set
                    } else {
                        device_uses::Ask::Read
                    },
                    name: attribute.clone(),
                    used_by: vec![by.clone()],
                });
            }
            if let Some(action) = &place.action {
                out.push(device_uses::Need {
                    ask: device_uses::Ask::Action,
                    name: action.clone(),
                    used_by: vec![by],
                });
            }
        }
    }
    out
}

/// How many places plugins changed or would change.
fn plugin_count(plugins: &[PluginPlaces], result: &str) -> usize {
    plugins
        .iter()
        .flat_map(|p| &p.places)
        .filter(|x| x.is(result))
        .count()
}

impl Plan {
    fn by_hand(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for a in &self.uses.automations {
            for m in &a.by_hand {
                out.push(json!({
                    "automation": { "id": a.id, "name": a.name },
                    "part": m.part,
                    "kind": m.kind,
                    "field": m.field,
                }));
            }
        }
        out
    }

    fn names_json(&self) -> Value {
        // The old device, when it is gone, by what it was called if known.
        let from = match &self.names.0 {
            Some(n) => json!(n),
            None => json!({
                "before": self.name_of_gone, "after": self.name_of_gone,
                "canonical_before": null, "canonical_after": null,
            }),
        };
        json!({ "from": from, "to": self.names.1, "note": self.names_note })
    }

    fn room_json(&self) -> Value {
        json!({
            "from": self.room.from,
            "from_after": self.room.from_after,
            "to_before": self.room.to_before,
            "to_after": self.room.to_after,
            "flags": self.room.flags,
            "note": self.room.note,
        })
    }

    fn blocked(&self) -> bool {
        self.problems.iter().any(|p| p.blocks)
    }

    /// Every command that would be sent to the new device in the old one's
    /// place: scenes', rotations' and automations'.
    fn commands_moved(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for scene in &self.loaded.scenes {
            if let Some(state) = scene.states.get(&self.from) {
                out.push(state.clone());
            }
        }
        for r in self
            .loaded
            .rotations
            .iter()
            .filter(|r| r.device_id == self.from)
        {
            out.extend(r.choices.iter().map(|c| c.command.clone()));
        }
        let mut known = self.loaded.devices.clone();
        if !known.iter().any(|d| d.device_id == self.from) {
            known.push(DeviceState::new(&self.from, &self.from, "core.stand_in"));
        }
        let gone = device_uses::placeholder(&self.from);
        for rule in &self.loaded.rules {
            let Ok(v) = serde_json::to_value(rule) else {
                continue;
            };
            hc_core::vocabulary_check::walk_touches(&v, &mut |touch| {
                if let hc_core::vocabulary_check::Touch::Write { device, state } = touch {
                    if device == gone
                        || hc_core::rule_resolver::reference_points_to_device(
                            device, &self.from, &known,
                        )
                    {
                        out.push(state.clone());
                    }
                }
            });
        }
        out
    }
}

/// `POST /api/v1/devices/{id}/replace-with/preview`: what using `to` in
/// `{id}`'s place would change. Changes nothing.
pub async fn preview_replace(
    State(s): State<AppState>,
    DevicesWrite(claims): DevicesWrite,
    _: AutomationsWrite,
    _: ScenesWrite,
    DeviceIdPath(from): DeviceIdPath,
    Json(body): Json<ReplaceBody>,
) -> Response {
    let p = match plan(&s, &claims, &from, &body).await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    // Only what replacing rewrites: an automation that mentions the id in a
    // script alone is under `by_hand`.
    let mut changes = json!(p.uses);
    if let Some(list) = changes["automations"].as_array_mut() {
        list.retain(|a| a["parts"].as_array().is_some_and(|parts| !parts.is_empty()));
        for a in list {
            if let Some(o) = a.as_object_mut() {
                o.remove("by_hand");
            }
        }
    }
    Json(json!({
        "from": who(&s, &p.loaded, &p.from).await,
        "to": who(&s, &p.loaded, &p.to).await,
        "changes": changes,
        "count": p.uses.count(),
        "plugins": p.plugins,
        "plugin_count": plugin_count(&p.plugins, "would_change"),
        "by_hand": p.by_hand(),
        "names": p.names_json(),
        "room": p.room_json(),
        "compatibility": p.problems,
        "blocked": p.blocked(),
    }))
    .into_response()
}

/// What one call changed and what it could not.
#[derive(Default)]
struct Outcome {
    automations: Vec<Value>,
    rotations: Vec<Value>,
    scenes: Vec<Value>,
    alert_rules: Vec<Value>,
    alert_ignores: Vec<Value>,
    helpers: Vec<Value>,
    name: bool,
    room: bool,
    failed: Vec<Value>,
}

impl Outcome {
    fn fail(
        &mut self,
        step: &str,
        id: Option<&str>,
        name: Option<&str>,
        e: impl std::fmt::Display,
    ) {
        self.failed
            .push(json!({ "step": step, "id": id, "name": name, "error": e.to_string() }));
    }

    fn count(&self) -> usize {
        self.automations.len()
            + self.rotations.len()
            + self.scenes.len()
            + self.alert_rules.len()
            + self.alert_ignores.len()
            + self.helpers.len()
    }

    fn changed(&self) -> Value {
        json!({
            "automations": self.automations,
            "rotations": self.rotations,
            "scenes": self.scenes,
            "alert_rules": self.alert_rules,
            "alert_ignores": self.alert_ignores,
            "helpers": self.helpers,
            "name": self.name,
            "room": self.room,
        })
    }
}

fn announce_rule(s: &AppState, rule: &Rule) {
    let _ = s.event_bus.publish(Event::RuleChanged {
        timestamp: chrono::Utc::now(),
        rule: Box::new(rule.clone()),
    });
}

/// Write one helper's settings as `change` leaves them, say so on the event
/// stream and work the helper out again. `Ok(false)`: `change` changed
/// nothing.
async fn change_helper(
    s: &AppState,
    id: &str,
    source: &'static str,
    change: impl Fn(&mut DeviceState) -> bool + Send + Sync + 'static,
) -> anyhow::Result<bool> {
    let Some(before) = s.store.get_device(id).await? else {
        return Ok(false);
    };
    let mut probe = before.clone();
    if !change(&mut probe) {
        return Ok(false);
    }
    let Some(after) = s
        .store
        .update_device(id, move |d| {
            change(d);
        })
        .await?
    else {
        return Ok(false);
    };
    let changed: Vec<String> = after
        .attributes
        .iter()
        .filter(|(k, v)| before.attributes.get(*k) != Some(*v))
        .map(|(k, _)| k.clone())
        .collect();
    if !changed.is_empty() {
        let _ = s.event_bus.publish(Event::DeviceStateChanged {
            timestamp: chrono::Utc::now(),
            device_id: id.to_string(),
            device_name: Some(after.effective_name().to_string()),
            previous: before.attributes,
            current: after.attributes.clone(),
            changed,
            change: DeviceChange::homecore(source),
        });
    }
    if after.device_type.as_deref() == Some("group") {
        if let Err(e) = hc_core::glue::group::recalculate(&s.store, &s.event_bus, id).await {
            tracing::warn!(
                device_id = id,
                error = %e,
                "Group {id}'s members changed but its state could not be worked out again ({e}); \
                 it is the next time one of its members changes"
            );
        }
    } else {
        hc_core::glue::threshold::recalculate(&s.store, &s.event_bus, id).await;
    }
    Ok(true)
}

/// `POST /api/v1/devices/{id}/replace-with`: use `to` wherever `{id}` is
/// named. See the module's note for what a failure part way means.
pub async fn replace_device(
    State(s): State<AppState>,
    DevicesWrite(claims): DevicesWrite,
    _: AutomationsWrite,
    _: ScenesWrite,
    DeviceIdPath(from): DeviceIdPath,
    Json(body): Json<ReplaceBody>,
) -> Response {
    let p = match plan(&s, &claims, &from, &body).await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let to = p.to.clone();
    if p.blocked() && !body.accept_missing {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!(
                    "{to} lacks something {from}'s uses rely on; see `compatibility`, and send \
                     `accept_missing: true` to go ahead anyway"
                ),
                "compatibility": p.problems,
            })),
        )
            .into_response();
    }
    // A command a plugin keeps for admins stays an admin's to point at a device.
    for command in p.commands_moved() {
        if let Err(no) = crate::device_action_roles::may_command(&s, &claims, &to, &command).await {
            return no.into_response();
        }
    }
    let Some(rfs) = s.rule_file_store.clone() else {
        return bad(
            StatusCode::SERVICE_UNAVAILABLE,
            "rules aren't kept in files here",
        );
    };

    let mut out = Outcome::default();
    let devices = p.loaded.devices.clone();

    // 1. Automations, first and to ids: a rule naming either device by name
    //    must not find the other one once the names move.
    {
        let (dir, f, t, take_name) = (rfs.dir.clone(), from.clone(), to.clone(), body.take_name);
        let done =
            tokio::task::spawn_blocking(move || -> anyhow::Result<(Vec<Rule>, Vec<Rule>)> {
                let pinned = if take_name {
                    crate::rule_file_store::pin_device_refs(&dir, &t, &devices)?
                } else {
                    Vec::new()
                };
                let moved = crate::rule_file_store::repoint_rules(&dir, &f, &t, &devices)?;
                Ok((pinned, moved))
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r);
        match done {
            Ok((pinned, moved)) => {
                for r in pinned.iter().chain(&moved) {
                    announce_rule(&s, r);
                }
                out.automations = moved
                    .iter()
                    .map(|r| json!({ "id": r.id, "name": r.name }))
                    .collect();
            }
            Err(e) => out.fail("automations", None, None, format!("{e:#}")),
        }
    }

    // 2. Rotations made for the old device play on the new one.
    for mut r in p
        .loaded
        .rotations
        .iter()
        .filter(|r| r.device_id == from)
        .cloned()
    {
        r.device_id = to.clone();
        match hc_core::rotations::save(&s.store, &r, true).await {
            Ok(true) => out.rotations.push(json!({ "id": r.id, "name": r.name })),
            Ok(false) => {}
            Err(e) => out.fail("rotations", Some(&r.id.to_string()), Some(&r.name), e),
        }
    }

    // 3. Scenes.
    for mut scene in p.loaded.scenes.iter().cloned() {
        if !device_uses::replace_in_scene(&mut scene, &from, &to) {
            continue;
        }
        match s.store.upsert_scene(&scene).await {
            Ok(_) => out
                .scenes
                .push(json!({ "id": scene.id, "name": scene.name })),
            Err(e) => out.fail("scenes", Some(&scene.id.to_string()), Some(&scene.name), e),
        }
    }

    // 4. Alert rules and ignores; the engine works the alerts out again.
    for mut rule in p.loaded.alert_rules.iter().cloned() {
        if !device_uses::replace_in_alert_rule(&mut rule, &from, &to) {
            continue;
        }
        let (id, name) = (rule.id.clone(), rule.name.clone());
        match s.store.upsert_alert_rule(rule).await {
            Ok(_) => out.alert_rules.push(json!({ "id": id, "name": name })),
            Err(e) => out.fail("alert_rules", Some(&id), Some(&name), e),
        }
    }
    for mut ignore in p.loaded.alert_ignores.iter().cloned() {
        if !device_uses::replace_in_ignore(&mut ignore, &from, &to) {
            continue;
        }
        let id = ignore.id.clone();
        match s.store.upsert_alert_ignore(ignore).await {
            Ok(_) => out.alert_ignores.push(json!({ "id": id })),
            Err(e) => out.fail("alert_ignores", Some(&id), None, e),
        }
    }
    if !out.alert_rules.is_empty() || !out.alert_ignores.is_empty() {
        if let Some(alerts) = &s.alerts {
            alerts.rules_changed();
        }
    }

    // 5. Helper groups and thresholds.
    let from_canonical = p
        .loaded
        .device(&from)
        .and_then(|d| d.canonical_name.clone());
    let to_canonical = body
        .take_name
        .then(|| p.loaded.device(&to).and_then(|d| d.canonical_name.clone()))
        .flatten();
    for h in p.loaded.devices.iter().filter(|d| {
        d.plugin_id == hc_core::glue::GLUE_PLUGIN_ID
            && matches!(d.device_type.as_deref(), Some("group" | "threshold"))
    }) {
        let (f, t, fc, tc) = (
            from.clone(),
            to.clone(),
            from_canonical.clone(),
            to_canonical.clone(),
        );
        let done = change_helper(&s, &h.device_id, "device_replaced", move |d| {
            device_uses::replace_in_helper(d, &f, fc.as_deref(), &t, tc.as_deref())
        })
        .await;
        match done {
            Ok(true) => out
                .helpers
                .push(json!({ "id": h.device_id, "name": h.effective_name() })),
            Ok(false) => {}
            Err(e) => out.fail("helpers", Some(&h.device_id), Some(h.effective_name()), e),
        }
    }

    // 6. The name, once nothing names either device by it.
    if body.take_name {
        match take_name(&s, &p).await {
            Ok(changed) => out.name = changed,
            Err(e) => out.fail("name", None, None, e),
        }
    }

    // 7. The room, and what a person set on the old device.
    if body.take_room {
        if let Some(old) = p.loaded.device(&from).cloned() {
            match take_room(&s, &old, &to).await {
                Ok(changed) => out.room = changed,
                Err(e) => out.fail("room", None, None, e),
            }
        }
    }

    // 8. The plugins whose own settings name the old device, last: by now
    //    everything homeCore holds names the new one. Each answers for its
    //    own places; one that refuses, may not be changed by this caller or
    //    cannot be asked is said, and sending the request again once it can
    //    finishes it.
    //    The new device as it is now: it may just have taken the name, the
    //    room and whether it counts for security.
    let to_now = match s.store.get_device(&to).await {
        Ok(Some(d)) => Some(d),
        _ => p.loaded.device(&to).cloned(),
    };
    let to_device = to_now
        .as_ref()
        .map(|d| plugin_references::describe_device(d, p.loaded.schemas.get(&to)))
        .unwrap_or_else(|| json!({ "device_id": to }));
    let from_exists = matches!(s.store.get_device(&from).await, Ok(Some(_)));
    let plugins = plugin_references::replace(
        &s,
        &claims,
        &from,
        from_exists,
        &to_device,
        false,
        &p.plugins,
    )
    .await;
    for plugin in &plugins {
        if !plugin.asked {
            out.failed.push(json!({
                "step": "plugin",
                "plugin_id": plugin.plugin_id,
                "id": null,
                "name": null,
                "error": format!(
                    "could not be asked: {}",
                    plugin.reason.as_deref().unwrap_or("no reason given")
                ),
            }));
        }
        for place in plugin
            .places
            .iter()
            .filter(|x| x.is("refused") || x.is("not_allowed"))
        {
            out.failed.push(json!({
                "step": "plugin",
                "plugin_id": plugin.plugin_id,
                "id": place.id,
                "name": place.place,
                "error": place.reason.as_deref().unwrap_or("the plugin did not change it"),
            }));
        }
    }
    let plugins_changed = plugin_count(&plugins, "changed");

    let complete = out.failed.is_empty();
    if complete {
        tracing::info!(
            from = %from,
            to = %to,
            changed = out.count(),
            plugin_places = plugins_changed,
            "Device {to} is now used in place of {from}: {} place(s) changed{}{}{}",
            out.count(),
            if plugins_changed > 0 {
                format!(", {plugins_changed} more in plugins' own settings")
            } else {
                String::new()
            },
            if out.name { ", and it took the name" } else { "" },
            if out.room { ", and the room" } else { "" },
        );
    } else {
        tracing::warn!(
            from = %from,
            to = %to,
            failed = ?out.failed,
            "Using device {to} in place of {from} was only partly done: {} place(s) changed, {} \
             step(s) failed ({:?}). What changed stays changed; send the same request again to \
             finish the rest",
            out.count(),
            out.failed.len(),
            out.failed
        );
    }

    let by_hand = p.by_hand();
    let mut entry =
        audit::entry_from_claims(&claims, "device.replaced").with_target("device", from.clone());
    if !complete {
        entry = entry.with_result(hc_state::audit_store::AuditResult::Error);
    }
    entry.detail = json!({
        "to": to,
        "name": p.names.0.as_ref().map(|n| n.before.clone()),
        "take_name": body.take_name,
        "take_room": body.take_room,
        "accept_missing": body.accept_missing,
        "changed": out.changed(),
        "plugins": plugins,
        "failed": out.failed,
        "by_hand": by_hand,
    });
    audit::emit(&s, entry).await;

    // The names as they now are.
    let names = match load(&s).await {
        Ok(now) => {
            let n = |id: &str| {
                now.device(id).map(|d| {
                    json!({
                        "before": d.effective_name(), "after": d.effective_name(),
                        "canonical_before": d.canonical_name, "canonical_after": d.canonical_name,
                    })
                })
            };
            let gone = json!({
                "before": p.name_of_gone, "after": p.name_of_gone,
                "canonical_before": null, "canonical_after": null,
            });
            json!({ "from": n(&from).unwrap_or(gone), "to": n(&to), "note": p.names_note })
        }
        Err(_) => p.names_json(),
    };
    let now = load(&s).await.unwrap_or(p.loaded);
    Json(json!({
        "from": who(&s, &now, &from).await,
        "to": who(&s, &now, &to).await,
        "changed": out.changed(),
        "count": out.count(),
        "plugins": plugins,
        "plugin_count": plugins_changed,
        "by_hand": by_hand,
        "failed": out.failed,
        "names": names,
        "complete": complete,
    }))
    .into_response()
}

/// The override that makes a device read as `name`: none when that is what
/// its plugin calls it.
fn name_override(d: &DeviceState, name: &str) -> Option<String> {
    (d.name != name).then(|| name.to_string())
}

/// The new device takes the old one's names. In three writes, ordered so the
/// canonical names never collide and a failure between them is finished by
/// running it again ([`device_uses::taken_names`] works from the devices as
/// they are): the old device's name for automations moves aside, the new
/// device takes both names, the old device is renamed last.
async fn take_name(s: &AppState, p: &Plan) -> anyhow::Result<bool> {
    let (from, to) = (p.from.clone(), p.to.clone());
    let Some(old) = &p.names.0 else {
        // The old device is gone: only what it was called, if remembered.
        let Some(name) = p.name_of_gone.clone() else {
            return Ok(false);
        };
        if p.names.1.before == name {
            return Ok(false);
        }
        s.store
            .update_device(&to, move |d| d.name_override = name_override(d, &name))
            .await?;
        return Ok(true);
    };
    let new = &p.names.1;
    if !old.changes() && !new.changes() {
        return Ok(false);
    }
    if old.canonical_before != old.canonical_after {
        let canonical = old.canonical_after.clone();
        s.store
            .update_device(&from, move |d| d.canonical_name = canonical.clone())
            .await?;
    }
    if new.changes() {
        let (name, canonical) = (new.after.clone(), new.canonical_after.clone());
        s.store
            .update_device(&to, move |d| {
                d.name_override = name_override(d, &name);
                if canonical.is_some() {
                    d.canonical_name = canonical.clone();
                }
            })
            .await?;
    }
    if old.before != old.after {
        let name = old.after.clone();
        s.store
            .update_device(&from, move |d| d.name_override = name_override(d, &name))
            .await?;
    }
    Ok(true)
}

/// The new device takes the old one's room and what a person set on it.
/// Only what was set: a flag the old device left to its type stays the new
/// device's own, and an old device in no room leaves the new one where it
/// is (which is also what a second call finds once the first has finished).
///
/// The old device then leaves the room, when a person put it there. A room
/// its plugin reports is the plugin's to change: it stays in that one.
///
/// The new device is written first, so a call that stops between the two
/// leaves both in the room, and the next one finishes it.
async fn take_room(s: &AppState, old: &DeviceState, to: &str) -> anyhow::Result<bool> {
    let Some(before) = s.store.get_device(to).await? else {
        return Ok(false);
    };
    let room = old.effective_area().map(str::to_string);
    let takes_room = room.is_some();
    let leaves = takes_room && old.area_override.is_some();
    let (security, status_icon, ui_hint) =
        (old.security, old.status_icon.clone(), old.ui_hint.clone());
    let after = s
        .store
        .update_device(to, move |d| {
            // The room its plugin reports needs no override to be its room.
            if takes_room {
                d.area_override = match &room {
                    Some(r) if Some(r.as_str()) == d.area.as_deref() => None,
                    other => other.clone(),
                };
            }
            if security.is_some() {
                d.security = security;
            }
            if status_icon.is_some() {
                d.status_icon = status_icon.clone();
            }
            if ui_hint.is_some() {
                d.ui_hint = ui_hint.clone();
            }
        })
        .await?;
    if leaves {
        s.store
            .update_device(&old.device_id, |d| d.area_override = None)
            .await?;
    }
    Ok(leaves
        || after.is_some_and(|a| {
            a.effective_area() != before.effective_area()
                || a.security != before.security
                || a.status_icon != before.status_icon
                || a.ui_hint != before.ui_hint
        }))
}

/// A device was removed: the places that named it, beyond the automations
/// (which [`crate::rule_file_store::RuleFileStore::device_removed`] turns
/// off), let go of it, each in the way that fits:
///
/// * a **scene** loses its entry for the device (and may be left empty);
/// * an **alert rule** watching other devices too loses it; one that watched
///   nothing else keeps it as `DELETED:<id>`, is turned off and says why in
///   its `error`, so it can be pointed at another device later;
/// * an **alert ignore** for the device is removed: there is nothing left to
///   hide, and an ignore kept would hide the alerts of whatever took the id;
/// * a **group** loses the member (and may be left empty, which reads off);
/// * a **threshold** has nothing else to follow, so its source becomes
///   `DELETED:<id>` until it is pointed at another device; it keeps its
///   last state.
///
/// Rotations are left alone: one made for the device still holds its
/// choices, and is moved with `replace-with`.
///
/// Called for a device a person removes (`DELETE /devices/{id}` and the bulk
/// delete), not when a plugin unregisters one or is uninstalled: those
/// devices can come back, and a scene cannot get its entry back.
/// `canonical` is the device's name in automations as it was, which a group
/// may hold instead of the id. Returns the answer's `cleaned`.
pub(crate) async fn clean_up_removed(s: &AppState, id: &str, canonical: Option<&str>) -> Value {
    let mut scenes = Vec::new();
    let mut alert_rules = Vec::new();
    let mut alert_ignores = Vec::new();
    let mut helpers = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    let mut fail = |step: &str, id: Option<&str>, name: Option<&str>, e: &dyn std::fmt::Display| {
        failed.push(json!({ "step": step, "id": id, "name": name, "error": e.to_string() }));
    };

    match s.store.list_scenes().await {
        Ok(list) => {
            for mut scene in list {
                let Some(left_empty) = device_uses::remove_from_scene(&mut scene, id) else {
                    continue;
                };
                match s.store.upsert_scene(&scene).await {
                    Ok(_) => scenes.push(
                        json!({ "id": scene.id, "name": scene.name, "left_empty": left_empty }),
                    ),
                    Err(e) => fail("scenes", Some(&scene.id.to_string()), Some(&scene.name), &e),
                }
            }
        }
        Err(e) => fail("scenes", None, None, &e),
    }

    match s.store.list_alert_rules().await {
        Ok(list) => {
            for mut rule in list {
                let Some(turned_off) = device_uses::remove_from_alert_rule(&mut rule, id) else {
                    continue;
                };
                let (rid, name) = (rule.id.clone(), rule.name.clone());
                match s.store.upsert_alert_rule(rule).await {
                    Ok(_) => {
                        if turned_off {
                            tracing::warn!(
                                alert_rule = %rid,
                                device_id = id,
                                "Turned off alert rule {name:?} ({rid}): it watched only device \
                                 {id}, which was removed. Choose another device for it, or use \
                                 another device in {id}'s place, to turn it on again"
                            );
                        }
                        alert_rules
                            .push(json!({ "id": rid, "name": name, "turned_off": turned_off }));
                    }
                    Err(e) => fail("alert_rules", Some(&rid), Some(&name), &e),
                }
            }
        }
        Err(e) => fail("alert_rules", None, None, &e),
    }

    match s.store.list_alert_ignores().await {
        Ok(list) => {
            for ignore in list
                .into_iter()
                .filter(|i| i.device_id.as_deref() == Some(id))
            {
                match s.store.delete_alert_ignore(&ignore.id).await {
                    Ok(_) => alert_ignores.push(json!({ "id": ignore.id })),
                    Err(e) => fail("alert_ignores", Some(&ignore.id), None, &e),
                }
            }
        }
        Err(e) => fail("alert_ignores", None, None, &e),
    }
    if !alert_rules.is_empty() || !alert_ignores.is_empty() {
        if let Some(alerts) = &s.alerts {
            alerts.rules_changed();
        }
    }

    match s.store.list_devices().await {
        Ok(list) => {
            for h in list.iter().filter(|d| {
                d.plugin_id == hc_core::glue::GLUE_PLUGIN_ID
                    && matches!(d.device_type.as_deref(), Some("group" | "threshold"))
            }) {
                let mut probe = h.clone();
                let Some(left_empty) = device_uses::remove_from_helper(&mut probe, id, canonical)
                else {
                    continue;
                };
                let role = if h.device_type.as_deref() == Some("group") {
                    "group_member"
                } else {
                    "threshold_source"
                };
                let (gone, gone_canonical) = (id.to_string(), canonical.map(str::to_string));
                let done = change_helper(s, &h.device_id, "device_removed", move |d| {
                    device_uses::remove_from_helper(d, &gone, gone_canonical.as_deref()).is_some()
                })
                .await;
                match done {
                    Ok(_) => {
                        if left_empty {
                            tracing::warn!(
                                helper = %h.device_id,
                                device_id = id,
                                "Helper {} ({}) has nothing to follow now that device {id} was \
                                 removed: {}. Give it another device, or use another device in \
                                 {id}'s place",
                                h.effective_name(),
                                h.device_id,
                                if role == "group_member" {
                                    "the group has no members and reads off"
                                } else {
                                    "the threshold keeps its last state"
                                }
                            );
                        }
                        helpers.push(json!({
                            "id": h.device_id,
                            "name": h.effective_name(),
                            "role": role,
                            "left_empty": left_empty,
                        }));
                    }
                    Err(e) => fail("helpers", Some(&h.device_id), Some(h.effective_name()), &e),
                }
            }
        }
        Err(e) => fail("helpers", None, None, &e),
    }

    if !failed.is_empty() {
        tracing::warn!(
            device_id = id,
            failed = ?failed,
            "Device {id} was removed, but not every place naming it could be cleaned up \
             ({failed:?}). Those places keep its id; GET /devices/{id}/uses lists them"
        );
    }
    json!({
        "scenes": scenes,
        "alert_rules": alert_rules,
        "alert_ignores": alert_ignores,
        "helpers": helpers,
        "failed": failed,
    })
}

/// The plugins whose own settings name a device about to be removed, asked
/// while they can still answer for it. Removing tells no plugin to drop
/// anything: what a thermostat reads or switches is its owner's to decide,
/// so the places are said and stay.
pub async fn plugins_naming(s: &AppState, ids: &[String]) -> Vec<PluginReferences> {
    let plugins = plugin_references::references(s, ids).await;
    for p in &plugins {
        for r in &p.references {
            tracing::warn!(
                plugin_id = %p.plugin_id,
                device_id = %r.device_id,
                place = %r.place,
                "Device {} is to be deleted while plugin {} still names it ({}). The plugin keeps \
                 the id; give that place another device in the plugin's settings",
                r.device_id,
                p.plugin_id,
                r.place
            );
        }
    }
    plugins
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::rule_file_store::RuleFileStore;
    use hc_types::rule::Scene;

    const OLD: &str = "yolink.door1";
    const NEW: &str = "zigbee.door2";

    fn admin() -> hc_auth::Claims {
        let role = hc_auth::Role::Admin;
        hc_auth::Claims {
            sub: "kim".into(),
            uid: uuid::Uuid::new_v4().to_string(),
            exp: u64::MAX,
            role,
            scopes: role.scopes(),
            actor: None,
            tv: 0,
            sid: None,
        }
    }

    fn rule(name: &str, trigger: Value, actions: Value) -> Rule {
        serde_json::from_value(json!({
            "id": uuid::Uuid::new_v4(),
            "name": name,
            "enabled": true,
            "priority": 0,
            "trigger": trigger,
            "conditions": [],
            "actions": actions
                .as_array()
                .unwrap()
                .iter()
                .map(|a| json!({ "action": a, "enabled": true }))
                .collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn device(id: &str, name: &str, attrs: Value) -> DeviceState {
        let mut d = DeviceState::new(id, name, "plugin.test");
        d.attributes = serde_json::from_value(attrs).unwrap();
        d.available = true;
        d
    }

    fn helper(id: &str, kind: &str, attrs: Value) -> DeviceState {
        let mut d = DeviceState::new(id, id, hc_core::glue::GLUE_PLUGIN_ID);
        d.device_type = Some(kind.into());
        d.attributes = serde_json::from_value(attrs).unwrap();
        d
    }

    /// A house where the laundry room's door sensor is used everywhere a
    /// device can be: three automations (by id, by name, in a script), a
    /// scene, an alert rule, an ignore, a group, a threshold and a rotation.
    /// Someone of this role.
    fn may(role: hc_auth::Role) -> hc_auth::Claims {
        let mut c = admin();
        c.role = role;
        c.scopes = role.scopes();
        c
    }

    async fn house() -> (tempfile::TempDir, AppState) {
        let (dir, s, rules) = empty_house().await;
        fill(&s, &rules).await;
        (dir, s)
    }

    /// A house with nothing in it.
    pub(crate) async fn empty_state() -> (tempfile::TempDir, AppState) {
        let (dir, s, _) = empty_house().await;
        (dir, s)
    }

    async fn empty_house() -> (tempfile::TempDir, AppState, RuleFileStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = hc_state::StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let jwt = hc_auth::JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24);
        let mut params = crate::AppStateParams::new(store, hc_core::EventBus::new(256), jwt);
        let rules = RuleFileStore::new(dir.path().join("rules"));
        params.rule_file_store = Some(rules.clone());
        (dir, AppState::new(params), rules)
    }

    async fn fill(s: &AppState, rules: &RuleFileStore) {
        let mut old = device(
            OLD,
            "Laundry Door",
            json!({"open": false, "battery_pct": 80}),
        );
        old.canonical_name = Some("laundry_room.laundry_door".into());
        old.area_override = Some("laundry_room".into());
        old.security = Some(true);
        let mut new = device(NEW, "Contact 3", json!({"open": false, "battery_pct": 100}));
        new.canonical_name = Some("contact_3".into());
        for d in [
            old,
            new,
            device("hue.lamp", "Lamp", json!({"on": false})),
            helper(
                "core.group_doors",
                "group",
                json!({"member_ids": ["laundry_room.laundry_door"], "attribute": "open", "mode": "any"}),
            ),
            helper(
                "core.threshold_battery",
                "threshold",
                json!({"source_device_id": OLD, "source_attribute": "battery_pct", "threshold": 20.0, "above": true}),
            ),
        ] {
            s.store.upsert_device(&d).await.unwrap();
        }

        let lamp_on = json!([{"SetDeviceState": {"device_id": "hue.lamp", "state": {"on": true}}}]);
        rules
            .write_rule(&rule(
                "By id",
                json!({"DeviceStateChanged": {"device_id": OLD, "attribute": "open", "to": true}}),
                lamp_on.clone(),
            ))
            .unwrap();
        rules
            .write_rule(&rule(
                "By name",
                json!({"DeviceStateChanged": {"device_id": "Laundry Door", "attribute": "open"}}),
                lamp_on.clone(),
            ))
            .unwrap();
        rules
            .write_rule(&rule(
                "New by name",
                json!({"DeviceStateChanged": {"device_id": "Contact 3", "attribute": "open"}}),
                lamp_on,
            ))
            .unwrap();
        rules
            .write_rule(&rule(
                "Script",
                json!("ManualTrigger"),
                json!([{"RunScript": {"script": "device(\"yolink.door1\")"}}]),
            ))
            .unwrap();

        s.store
            .upsert_scene(&Scene {
                id: uuid::Uuid::new_v4(),
                name: "Night".into(),
                states: serde_json::from_value(
                    json!({OLD: {"on": false}, "hue.lamp": {"on": false}}),
                )
                .unwrap(),
            })
            .await
            .unwrap();
        s.store
            .upsert_alert_rule(
                serde_json::from_value(json!({
                    "id": "left-open", "name": "Left open", "device_ids": [OLD],
                    "attribute": "open", "value": true,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        s.store
            .upsert_alert_ignore(
                serde_json::from_value(json!({"id": "i1", "kind": "offline", "device_id": OLD}))
                    .unwrap(),
            )
            .await
            .unwrap();
        s.store
            .upsert_rotation(
                &serde_json::from_value(json!({
                    "id": uuid::Uuid::new_v4(), "name": "Chimes", "device_id": OLD,
                    "choices": [{"command": {"open": true}}],
                }))
                .unwrap(),
            )
            .await
            .unwrap();
    }

    async fn answer(res: Response) -> (StatusCode, Value) {
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn uses(s: &AppState, id: &str) -> Value {
        let (status, body) = answer(
            device_uses(
                State(s.clone()),
                DevicesRead(admin()),
                AutomationsRead(admin()),
                DeviceIdPath(id.into()),
                axum::extract::Query(Default::default()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    fn body(take: bool, accept: bool) -> ReplaceBody {
        ReplaceBody {
            to: NEW.into(),
            take_name: take,
            take_room: take,
            accept_missing: accept,
        }
    }

    async fn preview(s: &AppState, from: &str, b: ReplaceBody) -> (StatusCode, Value) {
        answer(
            preview_replace(
                State(s.clone()),
                DevicesWrite(admin()),
                AutomationsWrite(admin()),
                ScenesWrite(admin()),
                DeviceIdPath(from.into()),
                Json(b),
            )
            .await,
        )
        .await
    }

    async fn replace(s: &AppState, from: &str, b: ReplaceBody) -> (StatusCode, Value) {
        answer(
            replace_device(
                State(s.clone()),
                DevicesWrite(admin()),
                AutomationsWrite(admin()),
                ScenesWrite(admin()),
                DeviceIdPath(from.into()),
                Json(b),
            )
            .await,
        )
        .await
    }

    fn names(list: &Value) -> Vec<&str> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|x| x["name"].as_str().unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn uses_lists_every_place_that_names_the_device() {
        let (_dir, s) = house().await;
        let u = uses(&s, OLD).await;
        assert_eq!(u["exists"], json!(true));
        assert_eq!(u["name"], json!("Laundry Door"));
        assert_eq!(names(&u["automations"]), vec!["By id", "By name", "Script"]);
        assert_eq!(u["automations"][0]["parts"], json!(["trigger"]));
        assert_eq!(u["automations"][2]["parts"], json!([]));
        assert_eq!(u["automations"][2]["by_hand"][0]["kind"], json!("script"));
        assert_eq!(names(&u["scenes"]), vec!["Night"]);
        assert_eq!(u["alert_rules"][0]["attribute"], json!("open"));
        assert_eq!(u["alert_ignores"][0]["id"], json!("i1"));
        assert_eq!(u["helpers"][0]["role"], json!("group_member"));
        assert_eq!(u["helpers"][1]["role"], json!("threshold_source"));
        assert_eq!(names(&u["rotations"]), vec!["Chimes"]);
        assert_eq!(u["count"], json!(8));
        assert_eq!(u["by_hand_count"], json!(1));

        // One nothing names, and one that never was.
        let none = uses(&s, "hue.nothing").await;
        assert_eq!(none["exists"], json!(false));
        assert_eq!(none["count"], json!(0));
    }

    #[tokio::test]
    async fn the_preview_says_what_would_change_and_changes_nothing() {
        let (_dir, s) = house().await;
        let before = uses(&s, OLD).await;
        let (status, p) = preview(&s, OLD, body(true, false)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(p["count"], json!(8));
        // The script-only automation is by hand, not among the changes.
        assert_eq!(
            names(&p["changes"]["automations"]),
            vec!["By id", "By name"]
        );
        assert_eq!(p["by_hand"][0]["automation"]["name"], json!("Script"));
        assert_eq!(p["names"]["to"]["after"], json!("Laundry Door"));
        assert_eq!(
            p["names"]["from"]["after"],
            json!("Laundry Door (replaced)")
        );
        assert_eq!(
            p["names"]["to"]["canonical_after"],
            json!("laundry_room.laundry_door")
        );
        assert_eq!(p["room"]["to_after"], json!("laundry_room"));
        assert_eq!(p["room"]["from"], json!("laundry_room"));
        assert_eq!(p["room"]["from_after"], json!(null));
        assert_eq!(p["room"]["flags"], json!(["security"]));
        // The rotation sets `open`, which nothing says the new device takes
        // or refuses (it declares nothing): no problem, nothing blocks.
        assert_eq!(p["compatibility"], json!([]));
        assert_eq!(p["blocked"], json!(false));
        assert_eq!(uses(&s, OLD).await, before);
    }

    #[tokio::test]
    async fn replacing_moves_every_place_and_a_second_run_changes_nothing() {
        let (_dir, s) = house().await;
        let (status, r) = replace(&s, OLD, body(true, true)).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["complete"], json!(true), "{r}");
        assert_eq!(r["count"], json!(8));
        assert_eq!(r["changed"]["name"], json!(true));
        assert_eq!(r["changed"]["room"], json!(true));
        assert_eq!(r["by_hand"][0]["automation"]["name"], json!("Script"));

        // Nothing names the old device as a device any more; the new one is
        // named in all those places.
        let old = uses(&s, OLD).await;
        assert_eq!(old["count"], json!(0));
        assert_eq!(old["by_hand_count"], json!(1));
        let new = uses(&s, NEW).await;
        // The eight, and the rule that named the new device by its old name.
        assert_eq!(new["count"], json!(9));
        assert_eq!(
            names(&new["automations"]),
            vec!["By id", "By name", "New by name"]
        );

        // Every rule names it by id now, so none re-resolves by name.
        let rules =
            crate::rule_file_store::read_rules(&s.rule_file_store.as_ref().unwrap().dir).unwrap();
        for r in rules.iter().filter(|r| r.name != "Script") {
            assert_eq!(hc_core::rule_resolver::device_refs(r)[0], NEW, "{}", r.name);
        }

        let to = s.store.get_device(NEW).await.unwrap().unwrap();
        assert_eq!(to.effective_name(), "Laundry Door");
        assert_eq!(
            to.canonical_name.as_deref(),
            Some("laundry_room.laundry_door")
        );
        assert_eq!(to.effective_area(), Some("laundry_room"));
        assert_eq!(to.security, Some(true));
        let from = s.store.get_device(OLD).await.unwrap().unwrap();
        assert_eq!(from.effective_name(), "Laundry Door (replaced)");
        assert_eq!(
            from.canonical_name.as_deref(),
            Some("laundry_room.laundry_door_replaced")
        );
        // A person put it in the room, so it leaves it to the new one.
        assert_eq!(from.effective_area(), None);
        let group = s
            .store
            .get_device("core.group_doors")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(group.attributes["member_ids"], json!([NEW]));
        let threshold = s
            .store
            .get_device("core.threshold_battery")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(threshold.attributes["source_device_id"], json!(NEW));

        // It is in the audit, with what changed.
        let audit = s
            .store
            .query_audit(&hc_state::audit_store::AuditQuery::default())
            .await
            .unwrap();
        let entry = audit
            .iter()
            .find(|e| e.event_type == "device.replaced")
            .expect("an audit record");
        assert_eq!(entry.detail["to"], json!(NEW));
        assert_eq!(entry.detail["changed"]["scenes"][0]["name"], json!("Night"));

        // The same request again: nothing left to change, names as they are.
        let (status, again) = replace(&s, OLD, body(true, true)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["complete"], json!(true));
        assert_eq!(again["count"], json!(0));
        assert_eq!(again["changed"]["name"], json!(false));
        assert_eq!(again["changed"]["room"], json!(false));
        let from = s.store.get_device(OLD).await.unwrap().unwrap();
        assert_eq!(from.effective_name(), "Laundry Door (replaced)");
        let to = s.store.get_device(NEW).await.unwrap().unwrap();
        assert_eq!(to.effective_name(), "Laundry Door");
        // The old device has no room now, and that is not taken.
        assert_eq!(to.effective_area(), Some("laundry_room"));
    }

    #[tokio::test]
    async fn a_new_device_lacking_what_is_used_blocks_until_acknowledged() {
        let (_dir, s) = house().await;
        // The new sensor reports no battery, which the threshold reads.
        let mut new = s.store.get_device(NEW).await.unwrap().unwrap();
        new.attributes.remove("battery_pct");
        s.store.upsert_device(&new).await.unwrap();

        let (_, p) = preview(&s, OLD, body(false, false)).await;
        assert_eq!(p["blocked"], json!(true));
        assert_eq!(p["compatibility"][0]["problem"], json!("missing"));
        assert_eq!(p["compatibility"][0]["name"], json!("battery_pct"));
        assert_eq!(
            p["compatibility"][0]["used_by"][0]["id"],
            json!("core.threshold_battery")
        );

        let (status, refused) = replace(&s, OLD, body(false, false)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["compatibility"][0]["name"], json!("battery_pct"));
        assert_eq!(uses(&s, OLD).await["count"], json!(8));

        let (status, done) = replace(&s, OLD, body(false, true)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(done["count"], json!(8));
        // Not asked for: the names and room stay.
        let to = s.store.get_device(NEW).await.unwrap().unwrap();
        assert_eq!(to.effective_name(), "Contact 3");
        assert_eq!(to.effective_area(), None);
    }

    #[tokio::test]
    async fn the_same_device_or_one_that_is_not_there_is_refused() {
        let (_dir, s) = house().await;
        let mut b = body(false, false);
        b.to = OLD.into();
        assert_eq!(replace(&s, OLD, b).await.0, StatusCode::BAD_REQUEST);
        let mut b = body(false, false);
        b.to = "zigbee.nothing".into();
        assert_eq!(
            replace(&s, OLD, b).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test]
    async fn removing_a_device_cleans_each_place_and_replacing_it_later_restores_them() {
        let (_dir, s) = house().await;
        let res = crate::handlers::delete_device(
            State(s.clone()),
            DevicesWrite(admin()),
            DeviceIdPath(OLD.into()),
            axum::extract::Query(Default::default()),
        )
        .await
        .into_response();
        let (status, d) = answer(res).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(d["affected_rules"].as_array().unwrap().len(), 2);
        let c = &d["cleaned"];
        assert_eq!(c["scenes"][0]["name"], json!("Night"));
        assert_eq!(c["scenes"][0]["left_empty"], json!(false));
        assert_eq!(c["alert_rules"][0]["turned_off"], json!(true));
        assert_eq!(c["alert_ignores"][0]["id"], json!("i1"));
        assert_eq!(c["helpers"].as_array().unwrap().len(), 2);
        assert_eq!(c["failed"], json!([]));

        let scene = &s.store.list_scenes().await.unwrap()[0];
        assert!(!scene.states.contains_key(OLD));
        let rule = s.store.get_alert_rule("left-open").await.unwrap().unwrap();
        assert!(!rule.enabled && rule.error.is_some());
        assert!(s.store.list_alert_ignores().await.unwrap().is_empty());
        let group = s
            .store
            .get_device("core.group_doors")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(group.attributes["member_ids"], json!([]));

        // What it left behind is found by its id: two automations turned
        // off, the alert rule, the threshold and the rotation.
        let left = uses(&s, OLD).await;
        assert_eq!(left["exists"], json!(false));
        assert_eq!(left["name"], json!("Laundry Door"));
        assert_eq!(left["count"], json!(5));
        assert_eq!(left["automations"][0]["turns_on"], json!(true));

        // The new sensor in its place: the automations and the alert rule
        // come back on, the threshold follows it, and it takes the name
        // homeCore remembers.
        let (status, r) = replace(&s, OLD, body(true, true)).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["complete"], json!(true), "{r}");
        assert_eq!(r["count"], json!(5));
        let rule = s.store.get_alert_rule("left-open").await.unwrap().unwrap();
        assert!(rule.enabled && rule.error.is_none());
        assert_eq!(rule.device_ids, vec![NEW.to_string()]);
        let rules =
            crate::rule_file_store::read_rules(&s.rule_file_store.as_ref().unwrap().dir).unwrap();
        assert!(rules.iter().all(|r| r.enabled && r.error.is_none()));
        let to = s.store.get_device(NEW).await.unwrap().unwrap();
        assert_eq!(to.effective_name(), "Laundry Door");
        assert_eq!(uses(&s, OLD).await["count"], json!(0));
    }

    // ── Plugins whose own settings name the device ──────────────────────

    use crate::management_rpc::ManagementRpc;
    use crate::plugin_references::tests::add_plugin;
    use crate::plugin_references::{LIST_ACTION, REPLACE_ACTION};
    use std::sync::{Arc, Mutex};

    /// A stand-in thermostat plugin: it reads `sensor` (an attribute it
    /// names) and switches `switch`, and refuses a switch until `takes`.
    #[derive(Clone)]
    struct Thermo {
        sensor: Arc<Mutex<String>>,
        switch: Arc<Mutex<String>>,
        /// Whether it accepts the new device as its switch.
        takes: Arc<Mutex<bool>>,
        attribute: &'static str,
    }

    impl Thermo {
        fn new(attribute: &'static str) -> Self {
            Self {
                sensor: Arc::new(Mutex::new(OLD.into())),
                switch: Arc::new(Mutex::new(OLD.into())),
                takes: Arc::new(Mutex::new(false)),
                attribute,
            }
        }

        fn rpc(&self) -> ManagementRpc {
            let t = self.clone();
            ManagementRpc::answered_by(move |plugin, cmd| {
                if plugin != "plugin.thermo" {
                    return None;
                }
                let sensor = t.sensor.lock().unwrap().clone();
                let switch = t.switch.lock().unwrap().clone();
                if cmd["action"] == json!(LIST_ACTION) {
                    return Some(json!({ "status": "ok", "references": [
                        { "id": "office:sensor", "device_id": sensor,
                          "where": "Office thermostat, sensor",
                          "attribute": t.attribute, "access": "read" },
                        { "id": "office:switch", "device_id": switch,
                          "where": "Office thermostat, switch",
                          "attribute": "open", "access": "set" },
                    ]}));
                }
                assert_eq!(cmd["action"], json!(REPLACE_ACTION));
                let (from, to) = (cmd["from"].as_str().unwrap(), cmd["to"].as_str().unwrap());
                let dry = cmd["dry_run"] == json!(true);
                let mut places = Vec::new();
                if sensor == from {
                    if !dry {
                        *t.sensor.lock().unwrap() = to.into();
                    }
                    places.push(json!({
                        "id": "office:sensor", "where": "Office thermostat, sensor",
                        "result": if dry { "would_change" } else { "changed" },
                        "attribute": t.attribute, "access": "read",
                    }));
                }
                if switch == from {
                    if *t.takes.lock().unwrap() {
                        if !dry {
                            *t.switch.lock().unwrap() = to.into();
                        }
                        places.push(json!({
                            "id": "office:switch", "where": "Office thermostat, switch",
                            "result": if dry { "would_change" } else { "changed" },
                        }));
                    } else {
                        places.push(json!({
                            "id": "office:switch", "where": "Office thermostat, switch",
                            "result": "refused",
                            "reason": "Contact 3 does not take on and off",
                        }));
                    }
                }
                Some(json!({ "status": "ok", "places": places }))
            })
        }
    }

    #[tokio::test]
    async fn a_plugins_own_settings_are_listed_replaced_and_finished_by_a_second_run() {
        let (_dir, s) = house().await;
        let thermo = Thermo::new("battery_pct");
        let s = s.with_management_rpc(thermo.rpc());
        add_plugin(
            &s,
            "plugin.thermo",
            "active",
            &[LIST_ACTION, REPLACE_ACTION],
        )
        .await;
        add_plugin(
            &s,
            "plugin.bridge",
            "stopped",
            &[LIST_ACTION, REPLACE_ACTION],
        )
        .await;

        // Uses: the plugin's places beside homeCore's own, which `count`
        // still is; the stopped plugin is named, not left out.
        let u = uses(&s, OLD).await;
        assert_eq!(u["count"], json!(8));
        assert_eq!(u["plugin_count"], json!(2));
        assert_eq!(u["plugins"][0]["plugin_id"], json!("plugin.bridge"));
        assert_eq!(u["plugins"][0]["asked"], json!(false));
        assert_eq!(u["plugins"][0]["reason"], json!("it is stopped"));
        assert_eq!(
            u["plugins"][1]["references"][0]["where"],
            json!("Office thermostat, sensor")
        );

        // The preview: one place would change, one is refused with why.
        let (status, p) = preview(&s, OLD, body(false, false)).await;
        assert_eq!(status, StatusCode::OK, "{p}");
        assert_eq!(p["plugin_count"], json!(1));
        let places = &p["plugins"][1]["places"];
        assert_eq!(places[0]["result"], json!("would_change"));
        assert_eq!(places[1]["result"], json!("refused"));
        assert_eq!(
            places[1]["reason"],
            json!("Contact 3 does not take on and off")
        );
        assert_eq!(
            *thermo.sensor.lock().unwrap(),
            OLD,
            "a preview changes nothing"
        );

        // Replacing: homeCore's places all move, the sensor moves, the
        // switch is refused and the stopped plugin could not be asked. None
        // of that stops the rest, and all of it is said.
        let (status, r) = replace(&s, OLD, body(false, false)).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["count"], json!(8));
        assert_eq!(r["plugin_count"], json!(1));
        assert_eq!(r["complete"], json!(false));
        let failed = r["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 2, "{r}");
        assert!(failed.iter().all(|f| f["step"] == json!("plugin")));
        assert_eq!(failed[0]["plugin_id"], json!("plugin.bridge"));
        assert!(failed[0]["error"]
            .as_str()
            .unwrap()
            .contains("could not be asked"));
        assert_eq!(failed[1]["name"], json!("Office thermostat, switch"));
        assert_eq!(*thermo.sensor.lock().unwrap(), NEW);
        assert_eq!(*thermo.switch.lock().unwrap(), OLD);
        // homeCore's own places are done, which is what the app's own
        // documents wait for.
        assert_eq!(uses(&s, OLD).await["count"], json!(0));
        assert_eq!(uses(&s, OLD).await["plugin_count"], json!(1));

        // Later the plugin takes it and the other plugin runs again (and
        // names nothing): the same request finishes the job.
        *thermo.takes.lock().unwrap() = true;
        s.plugins.write().await.remove("plugin.bridge");
        s.reference_memory.forget("plugin.bridge");
        let (status, r) = replace(&s, OLD, body(false, false)).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["complete"], json!(true), "{r}");
        assert_eq!(r["count"], json!(0));
        assert_eq!(r["plugin_count"], json!(1));
        assert_eq!(*thermo.switch.lock().unwrap(), NEW);
        let u = uses(&s, OLD).await;
        assert_eq!(u["plugin_count"], json!(0));
        assert_eq!(u["plugins"], json!([]));

        // The audit entry carries what the plugins did.
        let log = s
            .store
            .query_audit(&hc_state::audit_store::AuditQuery::default())
            .await
            .unwrap();
        let entry = log
            .iter()
            .find(|e| e.event_type == "device.replaced")
            .unwrap();
        assert!(entry.detail["plugins"].is_array(), "{:?}", entry.detail);
    }

    #[tokio::test]
    async fn what_a_plugin_reads_is_checked_against_the_new_device() {
        let (_dir, s) = house().await;
        // The new device reports no temperature.
        let thermo = Thermo::new("temperature");
        let s = s.with_management_rpc(thermo.rpc());
        add_plugin(
            &s,
            "plugin.thermo",
            "active",
            &[LIST_ACTION, REPLACE_ACTION],
        )
        .await;
        let (_, p) = preview(&s, OLD, body(false, false)).await;
        let problem = p["compatibility"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == json!("temperature"))
            .unwrap_or_else(|| panic!("{p}"));
        assert_eq!(problem["problem"], json!("missing"));
        assert_eq!(problem["used_by"][0]["kind"], json!("plugin"));
        assert_eq!(problem["used_by"][0]["id"], json!("plugin.thermo"));
        assert_eq!(
            problem["used_by"][0]["name"],
            json!("Office thermostat, sensor")
        );
    }

    #[tokio::test]
    async fn removing_a_device_says_which_plugins_still_name_it_and_tells_them_nothing() {
        let (_dir, s) = house().await;
        let thermo = Thermo::new("battery_pct");
        let s = s.with_management_rpc(thermo.rpc());
        add_plugin(
            &s,
            "plugin.thermo",
            "active",
            &[LIST_ACTION, REPLACE_ACTION],
        )
        .await;
        let res = crate::handlers::delete_device(
            State(s.clone()),
            DevicesWrite(admin()),
            DeviceIdPath(OLD.into()),
            axum::extract::Query(Default::default()),
        )
        .await
        .into_response();
        let (status, r) = answer(res).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["plugins"][0]["plugin_id"], json!("plugin.thermo"));
        assert_eq!(r["plugins"][0]["references"].as_array().unwrap().len(), 2);
        // The plugin keeps what it names: only a person changes that.
        assert_eq!(*thermo.sensor.lock().unwrap(), OLD);
        assert_eq!(uses(&s, OLD).await["plugin_count"], json!(2));
    }
    // ── Deleting a switch a plugin controls ──────────────────────────────

    const PLUG: &str = "zigbee.plug";

    /// A plugin that says it switches [`PLUG`] (`how`: the attribute it
    /// sets, if it says), and a house holding the plug, on or off.
    ///
    /// homeCore publishes for real here, through a handle that keeps what
    /// it is given instead of a broker: `Wire` is what came out of it.
    async fn heated(on: Value, how: Option<&'static str>) -> (tempfile::TempDir, AppState, Wire) {
        let (dir, mut s) = house().await;
        let (ph, wire) = hc_mqtt_client::PublishHandle::keeping();
        s.publish = Some(ph);
        let mut attrs = json!({});
        if !on.is_null() {
            attrs["on"] = on;
        }
        s.store
            .upsert_device(&device(PLUG, "Heater Plug", attrs))
            .await
            .unwrap();
        let rpc = ManagementRpc::answered_by(move |plugin, cmd| {
            (plugin == "plugin.thermo" && cmd["action"] == json!(LIST_ACTION)).then(|| {
                let mut r = json!({ "id": "garage:switch", "device_id": PLUG,
                    "where": "Garage thermostat, switch", "access": "set" });
                if let Some(a) = how {
                    r["attribute"] = json!(a);
                }
                json!({ "status": "ok", "references": [r] })
            })
        });
        let s = s.with_management_rpc(rpc);
        add_plugin(&s, "plugin.thermo", "active", &[LIST_ACTION]).await;
        (dir, s, wire)
    }

    type Wire = tokio::sync::mpsc::UnboundedReceiver<hc_mqtt_client::Published>;

    /// What turns the plug back on the moment it goes off.
    #[derive(Clone)]
    enum Fight {
        Nobody,
        /// The plugin that switches it, through the API.
        Api,
        Scene(uuid::Uuid),
        Rotation(uuid::Uuid),
        /// A rule step that writes straight to the plug's command topic.
        Publish,
    }

    /// Whether the fight's command reached the plug.
    async fn fight(s: &AppState, how: &Fight) -> Option<bool> {
        Some(match how {
            Fight::Nobody => return None,
            Fight::Api => crate::handlers::publish_device_command(
                s,
                PLUG,
                json!({ "on": true }),
                hc_types::device::DeviceChange::homecore("api"),
            )
            .await
            .is_ok(),
            Fight::Scene(id) => {
                let (status, r) = answer(
                    crate::handlers::activate_scene(
                        State(s.clone()),
                        crate::auth_middleware::ScenesRun(admin()),
                        axum::extract::Path(*id),
                    )
                    .await
                    .into_response(),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{r}");
                match r.get("not_sent") {
                    None => true,
                    Some(n) => {
                        // The scene says which device it left out, and why.
                        assert_eq!(n[0]["device_id"], json!(PLUG), "{r}");
                        assert!(
                            n[0]["reason"].as_str().unwrap().contains("being deleted"),
                            "{r}"
                        );
                        false
                    }
                }
            }
            Fight::Rotation(id) => {
                let (status, r) = answer(
                    crate::rotation_handlers::play_rotation(
                        State(s.clone()),
                        crate::auth_middleware::DevicesCommand(admin()),
                        axum::extract::Path(*id),
                        None,
                    )
                    .await,
                )
                .await;
                if status == StatusCode::OK {
                    true
                } else {
                    assert_eq!(status, StatusCode::CONFLICT, "{r}");
                    assert_eq!(r["not_sent"][0]["device_id"], json!(PLUG), "{r}");
                    assert!(r["error"].as_str().unwrap().contains("being deleted"));
                    false
                }
            }
            Fight::Publish => s
                .publish
                .as_ref()
                .unwrap()
                .publish(
                    "homecore/devices/zigbee/plug/cmd",
                    br#"{"on":true}"#.to_vec(),
                )
                .await
                .is_ok(),
        })
    }

    /// The plug itself, and the commands it was sent. `controller`: what the
    /// plugin that switches it does the moment it sees the plug go off;
    /// its answers are kept.
    #[derive(Clone, Default)]
    struct Plug {
        sent: Arc<Mutex<Vec<Value>>>,
        turned_back_on: Arc<Mutex<Vec<bool>>>,
    }

    fn plug(s: &AppState, wire: Wire, obeys: bool, fights: bool) -> Plug {
        let how = if fights { Fight::Api } else { Fight::Nobody };
        plug_fought(s, wire, obeys, false, how)
    }

    /// `through_core`: the plug reports its state as a plugin does, on its
    /// state topic, for a running core to take in (and its rules to see);
    /// otherwise the state is written to the store directly.
    fn plug_fought(
        s: &AppState,
        mut wire: Wire,
        obeys: bool,
        through_core: bool,
        how: Fight,
    ) -> Plug {
        let p = Plug::default();
        let (s, plug) = (s.clone(), p.clone());
        tokio::spawn(async move {
            while let Some(m) = wire.recv().await {
                if m.topic != "homecore/devices/zigbee/plug/cmd" {
                    continue;
                }
                let cmd: Value = serde_json::from_slice(&m.payload).unwrap();
                let on = cmd["on"].as_bool().unwrap();
                plug.sent.lock().unwrap().push(json!({ "on": on }));
                if obeys && through_core {
                    let _ = s.event_bus.publish(hc_types::event::Event::MqttMessage {
                        timestamp: chrono::Utc::now(),
                        topic: "homecore/devices/zigbee/plug/state".into(),
                        payload: serde_json::to_vec(&json!({ "on": on })).unwrap(),
                        retain: true,
                    });
                } else if obeys {
                    s.store
                        .update_device(PLUG, move |d| {
                            d.attributes.insert("on".into(), json!(on));
                        })
                        .await
                        .unwrap();
                }
                // Off is answered with on, at once.
                if !on {
                    if let Some(got_through) = fight(&s, &how).await {
                        plug.turned_back_on.lock().unwrap().push(got_through);
                    }
                }
            }
        });
        p
    }

    impl Plug {
        /// What the plug was sent, once it has been sent `n` commands.
        async fn sent_soon(&self, n: usize) -> Vec<Value> {
            for _ in 0..100 {
                if self.sent.lock().unwrap().len() >= n {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let sent = self.sent.lock().unwrap().clone();
            assert!(
                sent.len() >= n,
                "the plug was sent {sent:?}, fewer than {n}"
            );
            sent
        }
    }

    async fn delete(s: &AppState, who: hc_auth::Claims, may_stay_on: bool) -> (StatusCode, Value) {
        let res = crate::handlers::delete_device(
            State(s.clone()),
            DevicesWrite(who),
            DeviceIdPath(PLUG.into()),
            axum::extract::Query(crate::handlers::DeleteDeviceQuery { may_stay_on }),
        )
        .await
        .into_response();
        answer(res).await
    }

    async fn there(s: &AppState) -> bool {
        s.store.get_device(PLUG).await.unwrap().is_some()
    }

    /// The race itself: the plugin that switches the plug turns it back on
    /// the instant it goes off. It must not get through, and the plug's
    /// last command is the off.
    #[tokio::test]
    async fn a_switch_a_plugin_controls_is_turned_off_and_stays_off_until_it_is_gone() {
        let (_dir, s, wire) = heated(json!(true), Some("on")).await;
        let p = plug(&s, wire, true, true);
        let (status, r) = delete(&s, admin(), false).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["turned_off"], json!({ "sent": true, "confirmed": true }));
        assert!(!there(&s).await);
        assert_eq!(*p.sent.lock().unwrap(), vec![json!({ "on": false })]);
        // The controller tried, at once, and was refused.
        assert_eq!(*p.turned_back_on.lock().unwrap(), vec![false]);
        // And the plug takes commands again once nothing is being deleted.
        assert!(!s.publish.as_ref().unwrap().leaving(PLUG));
    }

    #[tokio::test]
    async fn a_switch_that_does_not_go_off_is_kept_unless_the_caller_says_so() {
        let (_dir, s, wire) = heated(json!(true), Some("on")).await;
        let p = plug(&s, wire, false, false);
        let (status, r) = delete(&s, admin(), false).await;
        assert_eq!(status, StatusCode::CONFLICT, "{r}");
        assert_eq!(r["code"], json!("may_still_be_on"));
        assert_eq!(r["off_sent"], json!(true));
        assert_eq!(
            r["controlled_by"][0]["where"],
            json!("Garage thermostat, switch")
        );
        // Readable by a client that knows nothing of this.
        let said = r["error"].as_str().unwrap();
        assert!(
            said.contains("Heater Plug")
                && said.contains("may still be on")
                && said.contains("Thermo"),
            "{said}"
        );
        assert!(there(&s).await);
        assert!(
            fight(&s, &Fight::Api).await.unwrap(),
            "it takes commands again"
        );
        assert_eq!(p.sent_soon(2).await[1], json!({ "on": true }));
        // Said so, it goes; the off is tried once more.
        let (status, r) = delete(&s, admin(), true).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["turned_off"]["confirmed"], json!(false));
        assert!(!there(&s).await);
        assert_eq!(p.sent_soon(3).await[2], json!({ "on": false }));
    }

    /// Offline, state unknown, a way of switching homeCore is not told, and
    /// a caller who may not command: none is called safe, none is commanded.
    #[tokio::test]
    async fn what_cannot_be_turned_off_is_said_and_nothing_is_sent() {
        for (on, how, offline, who, why) in [
            (json!(true), Some("on"), true, admin(), "offline"),
            (
                Value::Null,
                Some("on"),
                false,
                admin(),
                "does not report whether it is on",
            ),
            (
                json!(true),
                None,
                false,
                admin(),
                "in a way homeCore is not told",
            ),
            (
                json!(true),
                Some("on"),
                false,
                may(hc_auth::Role::ReadOnly),
                "not command it",
            ),
        ] {
            let (_dir, s, wire) = heated(on, how).await;
            if offline {
                s.store
                    .update_device(PLUG, |d| d.available = false)
                    .await
                    .unwrap();
            }
            let p = plug(&s, wire, true, false);
            let (status, r) = delete(&s, who, false).await;
            assert_eq!(status, StatusCode::CONFLICT, "{why}: {r}");
            assert!(r["reason"].as_str().unwrap().contains(why), "{why}: {r}");
            assert_eq!(r["off_sent"], json!(false));
            assert!(there(&s).await);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(p.sent.lock().unwrap().is_empty(), "{why}");
        }
    }

    /// Off already, or something other than on and off is what the plugin
    /// sets (a lock, a cover: never commanded): deleted at once, nothing sent.
    #[tokio::test]
    async fn a_switch_that_is_off_goes_at_once_and_nothing_but_on_is_ever_commanded() {
        for (on, how) in [(json!(false), "on"), (json!(true), "locked")] {
            let (_dir, s, wire) = heated(on, Some(how)).await;
            let p = plug(&s, wire, true, false);
            let began = std::time::Instant::now();
            let (status, r) = delete(&s, admin(), false).await;
            assert_eq!(status, StatusCode::OK, "{r}");
            assert!(r.get("turned_off").is_none());
            assert!(began.elapsed() < std::time::Duration::from_millis(300));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(p.sent.lock().unwrap().is_empty());
        }
    }

    /// In a bulk delete the others go, and the one that may still be on is
    /// reported and kept.
    #[tokio::test]
    async fn a_bulk_delete_keeps_what_may_still_be_on_and_deletes_the_rest() {
        let (_dir, s, wire) = heated(json!(true), Some("on")).await;
        let _p = plug(&s, wire, false, false);
        let bulk = |may_stay_on: bool| {
            let s = s.clone();
            async move {
                let res = crate::handlers::bulk_delete_devices(
                    State(s),
                    DevicesWrite(admin()),
                    Json(json!({ "ids": [PLUG, "hue.lamp"], "may_stay_on": may_stay_on })),
                )
                .await
                .into_response();
                answer(res).await
            }
        };
        let (status, r) = bulk(false).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["deleted"], json!(1));
        assert_eq!(r["may_still_be_on"][0]["device_id"], json!(PLUG));
        assert!(there(&s).await);
        let (_, r) = bulk(true).await;
        assert_eq!(r["deleted"], json!(1), "{r}");
        assert_eq!(r["turned_off"][PLUG]["confirmed"], json!(false));
        assert!(!there(&s).await);
    }

    /// A scene, a rotation and a step that writes to the plug's command
    /// topic each try to turn it back on the moment it goes off. None gets
    /// through, each says why in its own answer, the off is the plug's last
    /// command, and each works again once the delete is over.
    #[tokio::test]
    async fn a_scene_a_rotation_and_a_publish_step_cannot_turn_it_back_on_either() {
        for which in ["scene", "rotation", "publish"] {
            let (_dir, s, wire) = heated(json!(true), Some("on")).await;
            let scene = Scene {
                id: uuid::Uuid::new_v4(),
                name: "Warm".into(),
                states: [
                    (PLUG.to_string(), json!({ "on": true })),
                    ("zigbee.lamp".to_string(), json!({ "on": true })),
                ]
                .into(),
            };
            s.store.upsert_scene(&scene).await.unwrap();
            let rotation: hc_types::rotation::Rotation = serde_json::from_value(json!({
                "id": uuid::Uuid::new_v4(),
                "name": "Heat",
                "device_id": PLUG,
                "choices": [{ "command": { "on": true } }],
            }))
            .unwrap();
            s.store.upsert_rotation(&rotation).await.unwrap();
            let how = match which {
                "scene" => Fight::Scene(scene.id),
                "rotation" => Fight::Rotation(rotation.id),
                _ => Fight::Publish,
            };
            // The plug does not go off, so the delete is refused and the
            // plug is still there to command afterwards.
            let p = plug_fought(&s, wire, false, false, how.clone());
            let (status, r) = delete(&s, admin(), false).await;
            assert_eq!(status, StatusCode::CONFLICT, "{which}: {r}");
            assert_eq!(
                *p.sent.lock().unwrap(),
                vec![json!({ "on": false })],
                "{which}: the off is all the plug was sent"
            );
            assert_eq!(*p.turned_back_on.lock().unwrap(), vec![false], "{which}");
            // The delete is over: the same thing goes through now.
            assert_eq!(fight(&s, &how).await, Some(true), "{which}");
            assert_eq!(p.sent_soon(2).await[1], json!({ "on": true }), "{which}");
        }
    }

    /// The rule the hold is for: "when the heater plug goes off, turn it
    /// on", run by the real engine on the off that the delete sends. Its
    /// step fails and its history says why; the plug's last command is the
    /// off; and the rule works again once nothing is being deleted.
    #[tokio::test]
    async fn a_rule_that_turns_the_plug_on_when_it_goes_off_is_refused_during_the_delete() {
        let (_dir, s, wire) = heated(json!(true), Some("on")).await;
        let keep_on = rule(
            "Keep the heater on",
            json!({ "DeviceStateChanged": { "device_id": PLUG, "attribute": "on", "to": false } }),
            json!([{ "SetDeviceState": { "device_id": PLUG, "state": { "on": true } } }]),
        );
        let core = hc_core::Core::new(
            s.event_bus.clone(),
            s.event_bus.clone(),
            s.store.clone(),
            s.publish.clone(),
        )
        .with_startup_delay(0);
        let (_rules, history, _, _) = core.start(vec![keep_on.clone()]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let runs = || -> Vec<hc_core::executor::ActionOutcome> {
            history
                .get(&keep_on.id)
                .map(|h| {
                    h.iter()
                        .flat_map(|f| f.actions.iter().map(|a| a.outcome.clone()))
                        .collect()
                })
                .unwrap_or_default()
        };
        let p = plug_fought(&s, wire, true, true, Fight::Nobody);

        // First, with no delete: off is answered with on.
        crate::handlers::publish_device_command(
            &s,
            PLUG,
            json!({ "on": false }),
            hc_types::device::DeviceChange::homecore("api"),
        )
        .await
        .unwrap();
        assert_eq!(p.sent_soon(2).await[1], json!({ "on": true }));
        // Let it settle: the plug is on again and the rule has run.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(
            s.store.get_device(PLUG).await.unwrap().unwrap().attributes["on"],
            json!(true)
        );
        let before = runs();
        assert!(
            !before.is_empty()
                && before
                    .iter()
                    .all(|o| matches!(o, hc_core::executor::ActionOutcome::Ok)),
            "{before:?}"
        );
        let sent_before = p.sent.lock().unwrap().len();

        // Now the delete: the rule fires on its off, and is refused.
        let (status, r) = delete(&s, admin(), false).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["turned_off"], json!({ "sent": true, "confirmed": true }));
        assert!(!there(&s).await);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let sent = p.sent.lock().unwrap().clone();
        assert_eq!(
            sent[sent_before..],
            [json!({ "on": false })],
            "the off is all the plug was sent, and its last command"
        );
        let after = runs();
        assert!(
            after.len() > before.len(),
            "the rule ran on the delete's off: {after:?}"
        );
        for o in &after[before.len()..] {
            match o {
                hc_core::executor::ActionOutcome::Error { message } => assert!(
                    message.contains("zigbee.plug is being deleted and takes no more commands"),
                    "{message}"
                ),
                other => panic!("the step should have failed, and was {other:?}"),
            }
        }
        assert!(!s.publish.as_ref().unwrap().leaving(PLUG));
    }

    /// Two deletes of one device at once: the first to finish does not
    /// reopen it under the second.
    #[tokio::test]
    async fn two_deletes_of_one_switch_at_once_keep_it_shut_until_both_are_done() {
        let (_dir, s, wire) = heated(json!(true), Some("on")).await;
        let p = plug_fought(&s, wire, false, false, Fight::Nobody);
        let first = tokio::spawn({
            let s = s.clone();
            async move { delete(&s, admin(), false).await }
        });
        // The second starts half-way through the first, so it ends later.
        tokio::time::sleep(crate::delete_safely::CONFIRM_WITHIN / 2).await;
        let second = tokio::spawn({
            let s = s.clone();
            async move { delete(&s, admin(), false).await }
        });
        assert_eq!(first.await.unwrap().0, StatusCode::CONFLICT);
        // The first is over; the second still holds the plug.
        assert_eq!(fight(&s, &Fight::Api).await, Some(false));
        assert_eq!(second.await.unwrap().0, StatusCode::CONFLICT);
        assert_eq!(fight(&s, &Fight::Api).await, Some(true));
        assert_eq!(
            p.sent_soon(3).await,
            vec![
                json!({ "on": false }),
                json!({ "on": false }),
                json!({ "on": true })
            ]
        );
    }

    /// `DELETE /modes/{id}`: a plugin whose settings name the mode is asked
    /// before it goes and named in the answer; with none, no body as ever.
    #[tokio::test]
    async fn deleting_a_mode_names_the_plugins_whose_settings_name_it() {
        const MODE: &str = "core.mode_guests";
        for named in [true, false] {
            let (dir, mut s) = house().await;
            let modes = dir.path().join("modes.toml");
            std::fs::write(
                &modes,
                format!("[[modes]]\nid = \"{MODE}\"\nname = \"Guests\"\nkind = \"manual\"\n"),
            )
            .unwrap();
            s.modes_path = Some(Arc::new(modes.clone()));
            s.store
                .upsert_device(&device(MODE, "Guests", json!({ "on": true })))
                .await
                .unwrap();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let rpc = ManagementRpc::answered_by({
                let asked = asked.clone();
                move |plugin, cmd| {
                    (plugin == "plugin.thermo" && cmd["action"] == json!(LIST_ACTION)).then(|| {
                        asked.lock().unwrap().push(cmd.clone());
                        let references = if named {
                            json!([{ "id": "hall:away", "device_id": MODE,
                                "where": "Hall thermostat, away mode", "access": "read" }])
                        } else {
                            json!([])
                        };
                        json!({ "status": "ok", "references": references })
                    })
                }
            });
            let s = s.with_management_rpc(rpc);
            add_plugin(&s, "plugin.thermo", "active", &[LIST_ACTION]).await;
            let res = crate::handlers::delete_mode(
                State(s.clone()),
                DevicesWrite(admin()),
                axum::extract::Path(MODE.to_string()),
            )
            .await
            .into_response();
            let (status, r) = answer(res).await;
            assert_eq!(asked.lock().unwrap().len(), 1, "the plugin was asked once");
            if named {
                assert_eq!(status, StatusCode::OK, "{r}");
                assert_eq!(r["plugins"][0]["plugin_id"], json!("plugin.thermo"), "{r}");
                assert_eq!(
                    r["plugins"][0]["references"][0]["where"],
                    json!("Hall thermostat, away mode")
                );
                // The mode is a core device: nothing is turned off for it.
                assert!(r.get("turned_off").is_none());
            } else {
                assert_eq!(status, StatusCode::NO_CONTENT, "{r}");
            }
            assert!(s.store.get_device(MODE).await.unwrap().is_none());
            assert!(!std::fs::read_to_string(&modes).unwrap().contains(MODE));
        }
    }

    /// A plugin that declared the contract is still named after homeCore
    /// restarts, before it has run again; and no longer once uninstalled.
    #[tokio::test]
    async fn a_plugin_that_has_not_run_since_the_restart_is_still_named() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("plugin_device_references.json");
        {
            let (_d, s) = house().await;
            let s = s.with_reference_memory(kept.clone());
            add_plugin(
                &s,
                "plugin.thermo",
                "active",
                &[LIST_ACTION, REPLACE_ACTION],
            )
            .await;
            add_plugin(&s, "plugin.other", "active", &["status"]).await;
            uses(&s, OLD).await;
        }
        // homeCore again: nothing has published a manifest yet.
        let (_d, s) = house().await;
        let s = s.with_reference_memory(kept.clone());
        let u = uses(&s, OLD).await;
        assert_eq!(u["plugins"].as_array().unwrap().len(), 1, "{u}");
        assert_eq!(u["plugins"][0]["plugin_id"], json!("plugin.thermo"));
        assert_eq!(u["plugins"][0]["asked"], json!(false));
        assert_eq!(
            u["plugins"][0]["reason"],
            json!("it has not run since homeCore started")
        );
        s.reference_memory.forget("plugin.thermo");
        let (_d, s) = house().await;
        let s = s.with_reference_memory(kept);
        assert_eq!(uses(&s, OLD).await["plugins"], json!([]));
    }

    /// The replacement's own dry run found the plugin silent: it is not
    /// waited for a second time in the same request.
    #[tokio::test]
    async fn a_plugin_that_did_not_answer_the_dry_run_is_not_asked_again() {
        let (_dir, s) = house().await;
        let asked = Arc::new(Mutex::new(0));
        let n = asked.clone();
        let s = s.with_management_rpc(ManagementRpc::answered_by(move |_, _| {
            *n.lock().unwrap() += 1;
            None
        }));
        add_plugin(
            &s,
            "plugin.thermo",
            "active",
            &[LIST_ACTION, REPLACE_ACTION],
        )
        .await;
        let (status, r) = replace(&s, OLD, body(false, false)).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["plugins"][0]["asked"], json!(false));
        assert_eq!(*asked.lock().unwrap(), 1);
    }
}
