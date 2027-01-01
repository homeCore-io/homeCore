//! The devices a plugin names in its own settings: asking what they are, and
//! asking it to use another device in one's place.
//!
//! A thermostat reads another plugin's sensor and switches another plugin's
//! plug; a bridge shares devices by their ids. homeCore cannot see or rewrite
//! those, so a plugin that keeps other plugins' device ids says so by
//! declaring two actions with these ids in its manifest, and answers them
//! over the management channel like any other action:
//!
//! * [`LIST_ACTION`] (`device_references`), read-only. Params:
//!   `device_ids` (optional list; absent means every device it names).
//!   Answer: `references`, each `{id, device_id, where, attribute?, access?,
//!   action?}`. `id` is the plugin's own name for the place, stable between
//!   calls; `where` is a phrase for a person ("Office thermostat, sensor").
//! * [`REPLACE_ACTION`] (`replace_device_reference`). Params: `from`, `to`,
//!   `to_device` (the new device as homeCore knows it: name, type,
//!   attributes, schema), `from_exists` (false when the old device is gone
//!   from homeCore), `dry_run`. Answer: `places`, each `{id, where,
//!   result, reason?, note?, attribute?, access?, action?}` with `result` one of
//!   `changed`, `would_change` (a dry run), `unchanged` or `refused`. Sent
//!   again it changes nothing more: a place that no longer names `from` is
//!   simply not among the places.
//!
//! Nothing here knows any plugin: the two ids are the whole contract.
//!
//! Every plugin that declares them is asked at once, each with the same time
//! limit, so one that is slow costs no more than the limit and never holds
//! up or fails the rest. One that is not running, answers with an error or
//! does not answer in time is named with why (`asked: false`), never left
//! out: its settings may still name the device.
//!
//! Replacing changes a plugin's settings, which is otherwise
//! `plugins:write` (and, for an action the plugin declares `admin`, the
//! admin role). A caller who may replace a device but may not run the
//! plugin's replace action gains nothing through this: the places are
//! listed (reading them is open to anyone who can read devices, as any
//! read-only action is) with `result: not_allowed`, and stay as they are.

use std::time::Duration;

use hc_auth::Claims;
use hc_types::device::DeviceState;
use hc_types::schema::DeviceSchema;
use hc_types::RequiresRole;
use serde::Serialize;
use serde_json::{json, Value};

use crate::AppState;

/// The action a plugin declares to say which devices its settings name.
pub const LIST_ACTION: &str = "device_references";
/// The action a plugin declares to use another device in one's place.
pub const REPLACE_ACTION: &str = "replace_device_reference";

/// How long every plugin together has to say what it names.
pub const LIST_LIMIT: Duration = Duration::from_secs(3);
/// How long every plugin together has to say what a replacement would do.
pub const PREVIEW_LIMIT: Duration = Duration::from_secs(5);
/// How long every plugin together has to make a replacement.
pub const REPLACE_LIMIT: Duration = Duration::from_secs(10);

/// Take the two contract actions out of a manifest as clients are given it
/// (`v` is a manifest, or a plugin record holding one under `capabilities`).
/// They are homeCore's to call, with a device it has looked up: a plugin's
/// page, a terminal or an assistant listing a plugin's actions must not
/// offer them to a person as a button or a tool. homeCore's own copy of the
/// manifest keeps them, and they still answer on `command` and `query` for
/// whoever may run them.
pub fn hide_from_clients(v: &mut Value) {
    let manifest = if v.get("capabilities").is_some_and(Value::is_object) {
        &mut v["capabilities"]
    } else {
        v
    };
    if let Some(actions) = manifest.get_mut("actions").and_then(Value::as_array_mut) {
        actions.retain(|a| !matches!(a["id"].as_str(), Some(LIST_ACTION) | Some(REPLACE_ACTION)));
    }
}

/// One place in a plugin's settings that names a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reference {
    /// The plugin's own name for the place.
    pub id: String,
    pub device_id: String,
    /// Where, for a person: "Office thermostat, sensor".
    #[serde(rename = "where")]
    pub place: String,
    /// The attribute it reads or sets, when the plugin says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    /// `read` or `set`, for `attribute`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    /// The device action it calls, when the plugin says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

/// What one plugin said it names, or why it could not be asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginReferences {
    pub plugin_id: String,
    /// False: it could not be asked, and `reason` says why. Its settings may
    /// still name the device.
    pub asked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub references: Vec<Reference>,
}

/// One place after a replacement, or what a replacement would do to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Place {
    pub id: String,
    #[serde(rename = "where")]
    pub place: String,
    /// `changed`, `would_change`, `unchanged`, `refused` (the plugin's own
    /// answer) or `not_allowed` (the caller may not change this plugin).
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Something a person should know about a place that changed: "the old
    /// switch is offline, so it could not be turned off".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

impl Place {
    pub fn is(&self, result: &str) -> bool {
        self.result == result
    }
}

/// What one plugin did, or would do, with a replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginPlaces {
    pub plugin_id: String,
    pub asked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub places: Vec<Place>,
}

/// A plugin that declares the contract, as homeCore last heard it.
struct Declared {
    plugin_id: String,
    status: String,
    /// What its replace action needs of a caller; `None`: it only lists.
    replace_role: Option<RequiresRole>,
}

/// Which installed plugins declare the contract, kept over homeCore's
/// restarts. A plugin's manifest is held in memory only, so without this a
/// plugin that has not started since homeCore did would not be known to name
/// devices, and would be left out in silence instead of named as not asked.
/// One small entry per plugin that declares it (its id and what its replace
/// action needs), written when that changes and dropped when the plugin is
/// uninstalled or stops declaring it.
#[derive(Default)]
pub struct Remembered {
    path: Option<std::path::PathBuf>,
    known: std::sync::Mutex<std::collections::BTreeMap<String, Option<RequiresRole>>>,
}

impl Remembered {
    /// Kept in `path`. A file that cannot be read starts it empty, and says so.
    pub fn at(path: std::path::PathBuf) -> Self {
        let known = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "Could not read which plugins name other plugins' devices from {} ({e}). \
                     Starting without: a plugin that is stopped is not named where a device is \
                     used until it has run once",
                    path.display()
                );
                Default::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "Could not read which plugins name other plugins' devices from {} ({e}). \
                     Starting without: a plugin that is stopped is not named where a device is \
                     used until it has run once",
                    path.display()
                );
                Default::default()
            }
        };
        Self {
            path: Some(path),
            known: std::sync::Mutex::new(known),
        }
    }

    /// What a plugin's manifest says now: it declares the contract (and what
    /// its replace action needs), or it does not.
    pub fn note(&self, plugin_id: &str, declares: Option<Option<RequiresRole>>) {
        let mut known = self.known.lock().unwrap();
        let changed = match declares {
            Some(role) => known.insert(plugin_id.to_string(), role) != Some(role),
            None => known.remove(plugin_id).is_some(),
        };
        if changed {
            self.save(&known);
        }
    }

    /// The plugin was uninstalled.
    pub fn forget(&self, plugin_id: &str) {
        self.note(plugin_id, None);
    }

    fn get(&self) -> std::collections::BTreeMap<String, Option<RequiresRole>> {
        self.known.lock().unwrap().clone()
    }

    fn save(&self, known: &std::collections::BTreeMap<String, Option<RequiresRole>>) {
        let Some(path) = &self.path else { return };
        let written = serde_json::to_vec_pretty(known)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                let tmp = path.with_extension("json.tmp");
                std::fs::write(&tmp, bytes)?;
                std::fs::rename(&tmp, path)
            });
        if let Err(e) = written {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "Could not save which plugins name other plugins' devices to {} ({e}). It is \
                 still known while homeCore runs; after a restart a stopped plugin may not be \
                 named where a device is used. Saved again at the next change",
                path.display()
            );
        }
    }
}

/// What a manifest declares of the contract: `None` when it does not list.
fn declares(caps: &hc_types::Capabilities) -> Option<Option<RequiresRole>> {
    caps.actions.iter().find(|a| a.id == LIST_ACTION)?;
    Some(
        caps.actions
            .iter()
            .find(|a| a.id == REPLACE_ACTION)
            .map(|a| a.requires_role),
    )
}

/// Keep [`Remembered`] in step with the manifests plugins publish.
pub fn spawn_remembering(s: AppState) {
    let mut rx = s.event_bus.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(hc_types::event::Event::PluginCapabilities {
                    plugin_id,
                    capabilities,
                    ..
                }) => s.reference_memory.note(&plugin_id, declares(&capabilities)),
                Ok(_) => {}
                // What was missed is caught up the next time a device's uses
                // are asked for: `declared` notes every manifest it sees.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Every plugin that declares [`LIST_ACTION`], running or not: by the
/// manifest it last published, or, for one that has not published since
/// homeCore started, by what [`Remembered`] kept of its last one.
async fn declared(s: &AppState) -> Vec<Declared> {
    let map = s.plugins.read().await;
    for rec in map.values() {
        if let Some(caps) = &rec.capabilities {
            s.reference_memory.note(&rec.plugin_id, declares(caps));
        }
    }
    s.reference_memory
        .get()
        .into_iter()
        .map(|(plugin_id, replace_role)| Declared {
            // Not heard from at all since homeCore started.
            status: map
                .get(&plugin_id)
                .map_or_else(|| "not_started".to_string(), |r| r.status.clone()),
            plugin_id,
            replace_role,
        })
        .collect()
}

/// Why a plugin in this state is not asked, in words for a person.
fn not_running(status: &str) -> Option<String> {
    match status {
        "active" => None,
        "stopped" => Some("it is stopped".into()),
        "offline" => Some("it is offline".into()),
        "starting" => Some("it is still starting".into()),
        "not_started" => Some("it has not run since homeCore started".into()),
        "not_responding" => Some("it is not responding".into()),
        other => Some(format!("it is {other}")),
    }
}

/// One plugin's answer to one action, or why there is none. Never longer
/// than `limit`.
async fn ask(
    s: &AppState,
    plugin_id: &str,
    action: &str,
    params: Value,
    limit: Duration,
) -> Result<Value, String> {
    let Some(rpc) = s.management_rpc.clone() else {
        return Err("homeCore's link to its plugins is not running".into());
    };
    let request_id = uuid::Uuid::new_v4().to_string();
    // The channel's own wait is a little longer, so running out of time is
    // said here, in the same words for every plugin.
    let ms = limit.as_millis() as u64 + 500;
    let sent = rpc.send_command_raw_with_id(plugin_id, action, &request_id, Some(ms), params);
    let reply = match tokio::time::timeout(limit, sent).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(format!("it did not answer within {} s", limit.as_secs())),
    };
    if reply["status"].as_str() == Some("error") {
        return Err(format!(
            "it answered with an error: {}",
            reply["error"].as_str().unwrap_or("no reason given")
        ));
    }
    Ok(reply)
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn read_references(reply: &Value, wanted: &[String]) -> Result<Vec<Reference>, String> {
    let list = reply
        .get("references")
        .and_then(Value::as_array)
        .ok_or("its answer had no `references` list")?;
    Ok(list
        .iter()
        .filter_map(|r| {
            let device_id = text(r, "device_id")?;
            // Only what was asked about, whatever the plugin sent.
            if !wanted.is_empty() && !wanted.contains(&device_id) {
                return None;
            }
            let place = text(r, "where").unwrap_or_else(|| "its settings".into());
            Some(Reference {
                id: text(r, "id").unwrap_or_else(|| place.clone()),
                device_id,
                place,
                attribute: text(r, "attribute"),
                access: text(r, "access").filter(|a| a == "read" || a == "set"),
                action: text(r, "action"),
            })
        })
        .collect())
}

fn read_places(reply: &Value, dry_run: bool) -> Result<Vec<Place>, String> {
    let list = reply
        .get("places")
        .and_then(Value::as_array)
        .ok_or("its answer had no `places` list")?;
    Ok(list
        .iter()
        .map(|p| {
            let place = text(p, "where").unwrap_or_else(|| "its settings".into());
            let said = text(p, "result").unwrap_or_default();
            // Only the results the contract has. A dry run changes nothing,
            // so `changed` from one is read as what it would do; an answer
            // homeCore cannot read counts as not done, and says so.
            let (result, unreadable) = match (said.as_str(), dry_run) {
                ("changed", true) | ("would_change", true) => ("would_change", None),
                ("changed", false) => ("changed", None),
                ("unchanged", _) => ("unchanged", None),
                ("refused", _) => ("refused", None),
                (other, _) => (
                    "refused",
                    Some(format!(
                        "the plugin answered `{other}`, which homeCore does not understand"
                    )),
                ),
            };
            Place {
                id: text(p, "id").unwrap_or_else(|| place.clone()),
                place,
                result: result.into(),
                reason: unreadable.or_else(|| text(p, "reason")),
                note: text(p, "note"),
                attribute: text(p, "attribute"),
                access: text(p, "access").filter(|a| a == "read" || a == "set"),
                action: text(p, "action"),
            }
        })
        .collect())
}

/// Run one future per plugin at once and give the answers back in order.
/// A task that did not finish (it panicked, or was cancelled) is still
/// answered for, by `lost`: its plugin is named as not asked, never dropped.
async fn together<T: Send + 'static>(
    jobs: Vec<(
        String,
        impl std::future::Future<Output = T> + Send + 'static,
    )>,
    lost: impl Fn(&str, String) -> T,
) -> Vec<T> {
    let handles: Vec<_> = jobs
        .into_iter()
        .map(|(plugin_id, job)| (plugin_id, tokio::spawn(job)))
        .collect();
    let mut out = Vec::with_capacity(handles.len());
    for (plugin_id, h) in handles {
        out.push(match h.await {
            Ok(answer) => answer,
            Err(e) => {
                tracing::error!(
                    plugin_id = %plugin_id,
                    error = %e,
                    "Asking plugin {plugin_id} about the devices its settings name stopped \
                     part way inside homeCore ({e}). It is reported as not asked; this is a \
                     fault in homeCore, not in the plugin"
                );
                lost(&plugin_id, format!("homeCore failed while asking it ({e})"))
            }
        });
    }
    out
}

/// Every place a plugin's settings name one of `device_ids` (every device,
/// when the list is empty). One entry per plugin that names any, and one per
/// plugin that could not be asked.
pub async fn references(s: &AppState, device_ids: &[String]) -> Vec<PluginReferences> {
    references_within(s, device_ids, LIST_LIMIT).await
}

async fn references_within(
    s: &AppState,
    device_ids: &[String],
    limit: Duration,
) -> Vec<PluginReferences> {
    let plugins = declared(s).await;
    let jobs: Vec<_> = plugins
        .into_iter()
        .map(|p| {
            let (s, wanted) = (s.clone(), device_ids.to_vec());
            let plugin_id = p.plugin_id.clone();
            (plugin_id, async move {
                let could_not = |reason: String| PluginReferences {
                    plugin_id: p.plugin_id.clone(),
                    asked: false,
                    reason: Some(reason),
                    references: Vec::new(),
                };
                if let Some(why) = not_running(&p.status) {
                    return could_not(why);
                }
                let params = if wanted.is_empty() {
                    json!({})
                } else {
                    json!({ "device_ids": wanted })
                };
                let answer = ask(&s, &p.plugin_id, LIST_ACTION, params, limit)
                    .await
                    .and_then(|reply| read_references(&reply, &wanted));
                match answer {
                    Ok(references) => PluginReferences {
                        plugin_id: p.plugin_id.clone(),
                        asked: true,
                        reason: None,
                        references,
                    },
                    Err(why) => {
                        tracing::warn!(
                            plugin_id = %p.plugin_id,
                            reason = %why,
                            "Plugin {} could not be asked which devices its settings name: {why}. \
                             It is shown as not asked; what it names is not known until it answers",
                            p.plugin_id
                        );
                        could_not(why)
                    }
                }
            })
        })
        .collect();
    together(jobs, |plugin_id, reason| PluginReferences {
        plugin_id: plugin_id.to_string(),
        asked: false,
        reason: Some(reason),
        references: Vec::new(),
    })
    .await
    .into_iter()
    .filter(|p| !p.asked || !p.references.is_empty())
    .collect()
}

/// The new device as homeCore knows it, for a plugin to judge: the device
/// as `GET /devices/{id}` gives it, with the name a person sees as `name`
/// and its `schema`.
pub fn describe_device(d: &DeviceState, schema: Option<&DeviceSchema>) -> Value {
    let mut v = serde_json::to_value(d).unwrap_or_else(|_| json!({}));
    v["device_id"] = json!(d.device_id);
    v["name"] = json!(d.effective_name());
    v["schema"] = json!(schema);
    v
}

/// Ask every plugin that names `from` to use `to` instead, or with `dry_run`
/// what that would do. One entry per plugin with places, and one per plugin
/// that could not be asked.
pub async fn replace(
    s: &AppState,
    claims: &Claims,
    from: &str,
    from_exists: bool,
    to_device: &Value,
    dry_run: bool,
    not_again: &[PluginPlaces],
) -> Vec<PluginPlaces> {
    // Plugins in `not_again` could not be asked a moment ago in the same
    // request (its dry run): they are not waited for a second time.
    let limit = if dry_run {
        PREVIEW_LIMIT
    } else {
        REPLACE_LIMIT
    };
    let caller = crate::plugin_access::caller_json(&s.store, claims).await;
    let to = to_device["device_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let plugins = declared(s).await;
    let jobs: Vec<_> = plugins
        .into_iter()
        .map(|p| {
            let s = s.clone();
            let (from, to, to_device, caller) = (
                from.to_string(),
                to.clone(),
                to_device.clone(),
                caller.clone(),
            );
            // A plugin that only lists, or one this caller may not change:
            // its places are read and stay as they are.
            let allowed = p
                .replace_role
                .is_some_and(|role| crate::plugin_access::may_run(claims, Some(role)).is_ok());
            let lists_only = p.replace_role.is_none();
            let plugin_id = p.plugin_id.clone();
            let just_failed = not_again
                .iter()
                .find(|x| x.plugin_id == p.plugin_id && !x.asked)
                .map(|x| x.reason.clone().unwrap_or_default());
            (plugin_id, async move {
                let could_not = |reason: String| PluginPlaces {
                    plugin_id: p.plugin_id.clone(),
                    asked: false,
                    reason: Some(reason),
                    places: Vec::new(),
                };
                if let Some(why) = not_running(&p.status) {
                    return could_not(why);
                }
                if let Some(why) = just_failed {
                    return could_not(why);
                }
                if !allowed {
                    let wanted = vec![from.clone()];
                    let listed = ask(
                        &s,
                        &p.plugin_id,
                        LIST_ACTION,
                        json!({ "device_ids": wanted }),
                        limit,
                    )
                    .await
                    .and_then(|reply| read_references(&reply, &wanted));
                    let reason = if lists_only {
                        "the plugin says where it names devices, but cannot change them itself: \
                         change it in the plugin's settings"
                    } else {
                        "changing this plugin's settings is not something you may do: someone \
                         who may (`plugins:write`) has to do this part"
                    };
                    return match listed {
                        Ok(refs) => PluginPlaces {
                            plugin_id: p.plugin_id.clone(),
                            asked: true,
                            reason: None,
                            places: refs
                                .into_iter()
                                .map(|r| Place {
                                    id: r.id,
                                    place: r.place,
                                    result: "not_allowed".into(),
                                    reason: Some(reason.into()),
                                    note: None,
                                    attribute: r.attribute,
                                    access: r.access,
                                    action: r.action,
                                })
                                .collect(),
                        },
                        Err(why) => could_not(why),
                    };
                }
                let mut params = json!({
                    "from": from,
                    "to": to,
                    "to_device": to_device,
                    "from_exists": from_exists,
                    "dry_run": dry_run,
                });
                crate::plugin_access::with_caller(&mut params, caller);
                let answer = ask(&s, &p.plugin_id, REPLACE_ACTION, params, limit)
                    .await
                    .and_then(|reply| read_places(&reply, dry_run));
                match answer {
                    Ok(places) => PluginPlaces {
                        plugin_id: p.plugin_id.clone(),
                        asked: true,
                        reason: None,
                        places,
                    },
                    Err(why) => {
                        if dry_run {
                            tracing::warn!(
                                plugin_id = %p.plugin_id, from = %from, to = %to, reason = %why,
                                "Plugin {} could not be asked what using {to} in place of {from} \
                                 would change in its settings: {why}. The preview says so",
                                p.plugin_id
                            );
                        } else {
                            tracing::warn!(
                                plugin_id = %p.plugin_id, from = %from, to = %to, reason = %why,
                                "Plugin {} could not be asked to use {to} in place of {from}: \
                                 {why}. Its settings may still name {from}; send the same request \
                                 again once the plugin answers, or change it in the plugin",
                                p.plugin_id
                            );
                        }
                        could_not(why)
                    }
                }
            })
        })
        .collect();
    together(jobs, |plugin_id, reason| PluginPlaces {
        plugin_id: plugin_id.to_string(),
        asked: false,
        reason: Some(reason),
        places: Vec::new(),
    })
    .await
    .into_iter()
    .filter(|p| !p.asked || !p.places.is_empty())
    .collect()
}

/// How many places plugins name (or changed, or would change).
pub fn count_references(plugins: &[PluginReferences]) -> usize {
    plugins.iter().map(|p| p.references.len()).sum()
}

/// How many plugins could not be asked.
pub fn not_asked<T>(plugins: &[T], asked: impl Fn(&T) -> bool) -> usize {
    plugins.iter().filter(|p| !asked(p)).count()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::management_rpc::ManagementRpc;
    use crate::PluginRecord;
    use hc_types::plugin_capabilities::{Action, Capabilities, Concurrency};

    fn action(id: &str, role: RequiresRole) -> Action {
        Action {
            id: id.into(),
            label: id.into(),
            description: None,
            params: None,
            result: None,
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: role,
            timeout_ms: None,
            danger: false,
        }
    }

    /// A plugin homeCore knows, declaring these actions.
    pub(crate) async fn add_plugin(s: &AppState, id: &str, status: &str, actions: &[&str]) {
        let mut rec: PluginRecord = serde_json::from_value(json!({
            "plugin_id": id,
            "registered_at": chrono::Utc::now(),
            "status": status,
        }))
        .unwrap();
        rec.capabilities = Some(Capabilities {
            spec: "1".into(),
            plugin_id: id.into(),
            actions: actions
                .iter()
                .map(|a| {
                    action(
                        a,
                        if *a == LIST_ACTION {
                            RequiresRole::ReadOnly
                        } else {
                            RequiresRole::Admin
                        },
                    )
                })
                .collect(),
            api_scopes: Vec::new(),
        });
        s.plugins.write().await.insert(id.into(), rec);
    }

    fn claims(role: hc_auth::Role) -> Claims {
        Claims {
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

    async fn state(rpc: ManagementRpc) -> (tempfile::TempDir, AppState) {
        let (dir, s) = crate::device_replace::tests::empty_state().await;
        (dir, s.with_management_rpc(rpc))
    }

    const BOTH: &[&str] = &[LIST_ACTION, REPLACE_ACTION];

    #[tokio::test]
    async fn every_plugin_is_asked_and_one_that_cannot_be_is_named() {
        let rpc = ManagementRpc::answered_by(|plugin, cmd| match plugin {
            "plugin.thermo" => {
                assert_eq!(cmd["action"], json!(LIST_ACTION));
                assert_eq!(cmd["device_ids"], json!(["yolink.door"]));
                Some(json!({ "status": "ok", "references": [
                    { "id": "office:sensor", "device_id": "yolink.door",
                      "where": "Office thermostat, sensor",
                      "attribute": "temperature", "access": "read" },
                    // Not asked about: left out whatever the plugin sent.
                    { "id": "den:sensor", "device_id": "yolink.other", "where": "Den" },
                ]}))
            }
            "plugin.broken" => Some(json!({ "status": "error", "error": "no store" })),
            "plugin.none" => Some(json!({ "status": "ok", "references": [] })),
            // plugin.slow never answers.
            _ => None,
        });
        let (_dir, s) = state(rpc).await;
        add_plugin(&s, "plugin.thermo", "active", BOTH).await;
        add_plugin(&s, "plugin.broken", "active", BOTH).await;
        add_plugin(&s, "plugin.none", "active", BOTH).await;
        add_plugin(&s, "plugin.slow", "active", BOTH).await;
        add_plugin(&s, "plugin.asleep", "stopped", BOTH).await;
        // Declares nothing: never asked, never named.
        add_plugin(&s, "plugin.plain", "active", &["status"]).await;

        let started = std::time::Instant::now();
        let got =
            references_within(&s, &["yolink.door".to_string()], Duration::from_millis(300)).await;
        // One slow plugin costs the limit once, not once per plugin.
        assert!(started.elapsed() < Duration::from_millis(1500));

        let by: std::collections::HashMap<_, _> =
            got.iter().map(|p| (p.plugin_id.as_str(), p)).collect();
        assert_eq!(by.len(), 4, "{got:?}");
        let thermo = by["plugin.thermo"];
        assert!(thermo.asked);
        assert_eq!(thermo.references.len(), 1);
        assert_eq!(thermo.references[0].place, "Office thermostat, sensor");
        assert_eq!(
            thermo.references[0].attribute.as_deref(),
            Some("temperature")
        );
        assert_eq!(by["plugin.asleep"].reason.as_deref(), Some("it is stopped"));
        assert!(by["plugin.broken"]
            .reason
            .as_deref()
            .unwrap()
            .contains("no store"));
        assert!(by["plugin.slow"]
            .reason
            .as_deref()
            .unwrap()
            .contains("did not"));
        assert!(!by["plugin.slow"].asked);
        assert_eq!(count_references(&got), 1);
        assert_eq!(not_asked(&got, |p| p.asked), 3);
    }

    #[tokio::test]
    async fn replacing_asks_each_plugin_and_reads_what_each_place_became() {
        let rpc = ManagementRpc::answered_by(|plugin, cmd| {
            assert_eq!(plugin, "plugin.thermo");
            assert_eq!(cmd["action"], json!(REPLACE_ACTION));
            assert_eq!(cmd["from"], json!("yolink.door"));
            assert_eq!(cmd["to"], json!("zigbee.door"));
            assert_eq!(cmd["to_device"]["attributes"]["temperature"], json!(20.5));
            // Who asked goes with it, as core verified them.
            assert_eq!(cmd["caller"]["username"], json!("kim"));
            // A dry run that says `changed` is read as what it would do.
            let done = "changed";
            Some(json!({ "status": "ok", "places": [
                { "id": "office:sensor", "where": "Office thermostat, sensor", "result": done,
                  "attribute": "temperature", "access": "read" },
                { "id": "office:switch", "where": "Office thermostat, switch",
                  "result": "refused", "reason": "it does not take on and off" },
                { "id": "odd", "where": "Odd", "result": "done!" },
            ]}))
        });
        let (_dir, s) = state(rpc).await;
        add_plugin(&s, "plugin.thermo", "active", BOTH).await;
        let to = json!({ "device_id": "zigbee.door", "attributes": { "temperature": 20.5 } });

        let admin = claims(hc_auth::Role::Admin);
        let dry = replace(&s, &admin, "yolink.door", true, &to, true, &[]).await;
        assert_eq!(dry[0].places[0].result, "would_change");
        let done = replace(&s, &admin, "yolink.door", true, &to, false, &[]).await;
        assert_eq!(done[0].places[0].result, "changed");
        assert_eq!(done[0].places[1].result, "refused");
        assert_eq!(
            done[0].places[1].reason.as_deref(),
            Some("it does not take on and off")
        );
        // An answer homeCore cannot read is not counted as done.
        assert_eq!(done[0].places[2].result, "refused");
        assert!(done[0].places[2]
            .reason
            .as_deref()
            .unwrap()
            .contains("done!"));
    }

    #[tokio::test]
    async fn a_caller_who_may_not_change_the_plugin_only_sees_its_places() {
        let rpc = ManagementRpc::answered_by(|_, cmd| {
            // The replace action is never sent for this caller.
            assert_eq!(cmd["action"], json!(LIST_ACTION));
            Some(json!({ "status": "ok", "references": [
                { "id": "office:sensor", "device_id": "yolink.door",
                  "where": "Office thermostat, sensor" },
            ]}))
        });
        let (_dir, s) = state(rpc).await;
        add_plugin(&s, "plugin.thermo", "active", BOTH).await;
        // Lists only: nobody can replace through it.
        add_plugin(&s, "plugin.lister", "active", &[LIST_ACTION]).await;
        let to = json!({ "device_id": "zigbee.door" });

        let mut member = claims(hc_auth::Role::Admin);
        member.role = hc_auth::Role::User;
        member.scopes = vec!["devices:write".into()];
        assert!(!member.has_scope("plugins:write"));
        let got = replace(&s, &member, "yolink.door", true, &to, false, &[]).await;
        assert_eq!(got.len(), 2);
        for p in &got {
            assert_eq!(p.places[0].result, "not_allowed", "{p:?}");
        }
        assert!(got[1].places[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("plugins:write"));
        assert!(got[0].places[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("cannot change"));

        // An admin still cannot replace through a plugin that only lists.
        let admin = claims(hc_auth::Role::Admin);
        let got = replace(&s, &admin, "yolink.door", true, &to, false, &[]).await;
        let lister = got.iter().find(|p| p.plugin_id == "plugin.lister").unwrap();
        assert_eq!(lister.places[0].result, "not_allowed");
    }

    /// A task that dies inside homeCore must not make its plugin vanish
    /// from the answer.
    #[tokio::test]
    async fn a_plugin_whose_asking_failed_inside_homecore_is_still_named() {
        let jobs = vec![
            ("plugin.fine".to_string(), tokio::spawn(async { 1 })),
            (
                "plugin.lost".to_string(),
                tokio::spawn(async { panic!("made up") }),
            ),
        ];
        let jobs: Vec<_> = jobs
            .into_iter()
            .map(|(id, h)| (id, async move { h.await.unwrap() }))
            .collect();
        let got = together(jobs, |plugin_id, reason| {
            assert_eq!(plugin_id, "plugin.lost");
            assert!(reason.contains("homeCore failed"), "{reason}");
            -1
        })
        .await;
        assert_eq!(got, vec![1, -1]);
    }

    #[tokio::test]
    async fn clients_are_not_shown_the_contract_actions() {
        let (_dir, s) = crate::device_replace::tests::empty_state().await;
        add_plugin(
            &s,
            "plugin.thermo",
            "active",
            &["status", LIST_ACTION, REPLACE_ACTION],
        )
        .await;
        let rec = s.plugins.read().await["plugin.thermo"].clone();
        let ids = |v: &Value| -> Vec<String> {
            v["actions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["id"].as_str().unwrap().to_string())
                .collect()
        };
        // A manifest by itself, and a plugin record holding one.
        let mut manifest = json!(rec.capabilities);
        hide_from_clients(&mut manifest);
        assert_eq!(ids(&manifest), ["status"]);
        let mut record = json!(rec);
        hide_from_clients(&mut record);
        assert_eq!(ids(&record["capabilities"]), ["status"]);
        // homeCore's own copy keeps them: it is what it asks by.
        assert_eq!(declared(&s).await.len(), 1);
    }

    #[tokio::test]
    async fn without_a_link_to_plugins_each_is_named_as_not_asked() {
        let (_dir, s) = crate::device_replace::tests::empty_state().await;
        add_plugin(&s, "plugin.thermo", "active", BOTH).await;
        let got = references(&s, &[]).await;
        assert_eq!(got.len(), 1);
        assert!(!got[0].asked);
        assert!(got[0].reason.as_deref().unwrap().contains("link"));
    }
}
