//! HTTP handlers for plugin runtimes.
//!
//! Admin: add a runtime (which makes its login and returns the connection key
//! once), reset its login, remove it, list them, and open the broker to the
//! network. Runtime: say hello, fetch its placements and their artifacts, each
//! authenticated by the runtime's one secret.
//!
//! See `docs/pluginRuntimesPlan.md`.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use hc_api_types::plugin_runtimes::{
    platform_of, series_of, valid_kind, AddRuntimeRequest, ConnectionKey, HelloRequest,
    HelloResponse, IssuedKey, RuntimeSummary, UpdateRuntimeRequest,
};
use hc_state::plugin_runtime_store::{PlacedInterpreter, RuntimeRecord};
use serde_json::{json, Value};

use crate::auth_middleware::PluginsWrite;
use crate::plugin_runtimes as svc;
use crate::AppState;

fn err(code: StatusCode, msg: impl Into<String>) -> axum::response::Response {
    (code, Json(json!({ "error": msg.into() }))).into_response()
}

/// Whether runtimes may connect. Only what a runtime itself calls is refused
/// while it is off; an admin can still list, rename, reset and remove the
/// runtimes already added, to tidy up after turning the feature off.
fn feature_enabled(state: &AppState) -> bool {
    state.plugin_runtimes_config.enabled
}

fn store(state: &AppState) -> std::sync::Arc<hc_state::PluginRuntimeStore> {
    state.store.plugin_runtimes()
}

/// Plugins a runtime runs: everything placed on one, and each runtime's own
/// connection. A runtime runs what is placed on it, so these are on for as long
/// as they are placed; none of them is in homecore.toml, where `enabled` comes
/// from for everything else.
pub fn hosted_plugin_ids(state: &AppState) -> std::collections::HashSet<String> {
    let runtimes = store(state);
    let mut ids: std::collections::HashSet<String> = runtimes
        .all_placements()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.plugin_id)
        .collect();
    ids.extend(
        runtimes
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.plugin_id),
    );
    ids
}

/// The plugin id of the runtime a plugin is placed on (its runtime restarts
/// it), or None when it isn't on one.
pub fn runtime_plugin_of(state: &AppState, plugin_id: &str) -> Option<String> {
    let runtimes = store(state);
    let placement = runtimes.placement_of(plugin_id).ok()??;
    runtimes
        .get(&placement.runtime_id)
        .ok()?
        .map(|r| r.plugin_id)
}

/// `rec` as a client should see it: a hosted plugin reads as turned on.
pub fn as_seen(
    rec: &crate::PluginRecord,
    hosted: &std::collections::HashSet<String>,
) -> crate::PluginRecord {
    let mut rec = rec.clone();
    if hosted.contains(&rec.plugin_id) {
        rec.enabled = true;
    }
    rec
}

/// The hosted plugins set to run contained on their runtime.
pub fn contained_hosted(state: &AppState) -> std::collections::HashSet<String> {
    store(state)
        .all_placements()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.contained)
        .map(|p| p.plugin_id)
        .collect()
}

/// [`as_seen`], and whether its runtime is to contain it: the placement
/// says, not the record made when the plugin registered.
pub fn as_seen_placed(
    rec: &crate::PluginRecord,
    hosted: &std::collections::HashSet<String>,
    contained: &std::collections::HashSet<String>,
) -> crate::PluginRecord {
    let mut rec = as_seen(rec, hosted);
    if !hosted.contains(&rec.plugin_id) {
        return rec;
    }
    rec.contained = contained.contains(&rec.plugin_id);
    // What is in force is what its runtime said, for a run under the rule
    // as it is now: nothing until it has said so.
    let said =
        crate::source_runtime::report_of(&rec.plugin_id).filter(|r| r.contained == rec.contained);
    rec.containment = said
        .as_ref()
        .and_then(|r| r.in_force)
        .filter(|_| rec.contained)
        .map(|f| crate::Containment {
            files: f.files,
            listening: f.listening,
        });
    rec.notices.retain(|n| n.code != crate::CANNOT_CONTAIN);
    if let Some(why) = said.as_ref().and_then(|r| r.refused.as_deref()) {
        rec.notices
            .push(crate::source_runtime::cannot_contain_notice(why));
    }
    rec
}

/// A record for every plugin placed on a runtime that homeCore has never
/// heard from: its runtime is still installing it, is not running, or the
/// plugin exits before it connects. Without one it is in no list and has no
/// page, so it could not be looked at, let out of its folder or removed.
pub fn placed_and_unheard(
    state: &AppState,
    live: &std::collections::HashMap<String, crate::PluginRecord>,
) -> Vec<crate::PluginRecord> {
    let placements = match store(state).all_placements() {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Could not read what is placed on the plugin runtimes ({e}), so a plugin placed \
                 and not yet running is missing from the plugin list this time; it is read \
                 again at the next look"
            );
            return Vec::new();
        }
    };
    placements
        .into_iter()
        .filter(|p| !live.contains_key(&p.plugin_id))
        .map(|p| {
            let mut rec =
                crate::PluginRecord::managed_seed(p.plugin_id.clone(), None, None, true, None);
            // Its runtime runs it, not homeCore.
            rec.managed = false;
            rec.registered_at = p.placed_at;
            rec.version = Some(p.version.clone());
            rec
        })
        .collect()
}

/// The code of the notice a placed plugin carries when its runtime says it
/// keeps exiting. The runtime raises `crash_loop.<plugin id>` on its own
/// record; the plugin's page is where a person looks.
pub const KEEPS_EXITING: &str = "crash_loop";

/// Forget what a runtime said of a plugin that is being taken off it, so the
/// next one placed under that id does not start out as "keeps exiting".
pub async fn forget_runtime_word(state: &AppState, runtime_id: &str, plugin_id: &str) {
    let runtime_plugin = match store(state).get(runtime_id) {
        Ok(Some(r)) => r.plugin_id,
        _ => return,
    };
    let code = format!("{KEEPS_EXITING}.{plugin_id}");
    if let Some(rec) = state.plugins.write().await.get_mut(&runtime_plugin) {
        rec.notices.retain(|n| n.code != code);
    }
}

/// Add what its runtime says of a placed plugin to the plugin's own record:
/// that it keeps exiting, with its last output.
pub fn with_runtime_word(
    state: &AppState,
    live: &std::collections::HashMap<String, crate::PluginRecord>,
    rec: &mut crate::PluginRecord,
) {
    rec.notices.retain(|n| n.code != KEEPS_EXITING);
    let Some(runtime) = runtime_plugin_of(state, &rec.plugin_id) else {
        return;
    };
    let code = format!("{KEEPS_EXITING}.{}", rec.plugin_id);
    // Only what a connected runtime says now: one that is not connected
    // last said it about whatever was placed then.
    if let Some(n) = live
        .get(&runtime)
        .filter(|r| r.status == "active")
        .and_then(|r| r.notices.iter().find(|n| n.code == code))
    {
        let mut mine = n.clone();
        mine.code = KEEPS_EXITING.into();
        rec.notices.push(mine);
    }
}

/// Set whether a plugin placed on a runtime runs contained there, and tell
/// its runtime. `None` when the plugin is on no runtime; otherwise what it
/// was before.
pub fn set_placement_contained(
    state: &AppState,
    plugin_id: &str,
    contained: bool,
    by: &str,
) -> anyhow::Result<Option<bool>> {
    let Some(mut placed) = store(state).placement_of(plugin_id)? else {
        return Ok(None);
    };
    let before = placed.contained;
    if before != contained {
        placed.contained = contained;
        // Who turned it off is kept while it is off, and forgotten when it
        // is back on.
        if contained {
            placed.uncontained_by.clear();
            placed.uncontained_at.clear();
        } else {
            placed.uncontained_by = by.to_string();
            placed.uncontained_at = Utc::now().to_rfc3339();
        }
        store(state).place(&placed)?;
        nudge_runtime(state, &placed.runtime_id);
    }
    Ok(Some(before))
}

/// Whether a plugin placed on a runtime is set to run contained there.
/// `None` when it is on no runtime.
pub fn placement_contained(state: &AppState, plugin_id: &str) -> Option<bool> {
    store(state)
        .placement_of(plugin_id)
        .ok()
        .flatten()
        .map(|p| p.contained)
}

fn summary(rec: &RuntimeRecord) -> RuntimeSummary {
    RuntimeSummary {
        runtime_id: rec.runtime_id.clone(),
        name: rec.name.clone(),
        kind: rec.kind.clone(),
        abi: rec.abi.clone(),
        plugin_id: rec.plugin_id.clone(),
        homecore_url: rec.homecore_url.clone(),
        max_plugins: rec.max_plugins,
        created_at: rec.created_at,
        arch: rec.arch.clone(),
        host_version: rec.host_version.clone(),
        hostname: rec.hostname.clone(),
        network_mode: rec.network_mode.clone(),
        source_ip: rec.source_ip.clone(),
        page_port: rec.page_port,
        page_url: rec.page_url.clone(),
        last_seen_at: rec.last_seen_at,
        outdated: svc::is_outdated(rec.host_version.as_deref()),
        min_host_version: svc::MIN_HOST_VERSION.to_string(),
    }
}

/// Make a new secret for `rec`, store its hash, and build the key around it.
///
/// The one place a secret is made, for adding and for Reset login alike, so the
/// two cannot drift. Storing the new hash is what cuts an old key off.
fn issue_key(state: &AppState, mut rec: RuntimeRecord) -> anyhow::Result<IssuedKey> {
    let install = state
        .plugin_install
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("plugin install is not configured on this server"))?;
    let secret = hc_auth::api_key::generate()?;
    rec.key_hash = secret.hash;
    svc::put_record(&store(state), &rec)?;
    // An external broker learns the secret now: core keeps only its hash.
    if let Some(m) = state.mosquitto_logins.clone() {
        let (user, secret) = (rec.plugin_id.clone(), secret.full_token.clone());
        tokio::spawn(async move {
            m.put_plugin(&user, &secret, crate::mosquitto_logins::Kind::Runtime)
                .await
        });
    }
    let details = ConnectionKey {
        url: rec.homecore_url.clone(),
        broker_host: svc::broker_host_for_key(&install.broker_host, &rec.homecore_url),
        broker_port: install.broker_port,
        runtime_id: rec.runtime_id.clone(),
        username: rec.plugin_id.clone(),
        secret: secret.full_token,
        kind: rec.kind.clone(),
        abi: rec.abi.clone(),
    };
    Ok(IssuedKey {
        runtime: summary(&rec),
        key: details.encode(),
        details,
    })
}

/// Push these clients off the broker now. See `hc_mqtt_client::take_over`.
pub(crate) async fn take_over(state: &AppState, client_ids: &[String]) {
    if let Some(cfg) = state.mqtt_takeover.as_ref() {
        hc_mqtt_client::take_over(cfg, client_ids).await;
    }
}

/// Authenticate a runtime by its secret.
///
/// Returns the record only when the secret belongs to *that* runtime, so an
/// endpoint written with this cannot serve one runtime's placements to another
/// however carelessly it is written afterwards.
pub fn authenticate_runtime(
    state: &AppState,
    runtime_id: &str,
    headers: &axum::http::HeaderMap,
) -> Option<RuntimeRecord> {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))?
        .trim();
    let rec = store(state).get(runtime_id).ok().flatten()?;
    verified(runtime_id, presented, &rec.key_hash).then_some(rec)
}

/// Whether `presented` is the runtime's key. A runtime checks in every few
/// seconds, and each check was a full Argon2 verify, open to anyone who
/// knows a runtime id (it is on the runtime's own page): a way to load the
/// server. A key verified once is known by its SHA-256 for as long as the
/// stored hash is unchanged (a Reset login changes it), and at most two
/// verifies run at once; past that a check is refused, not queued.
pub(crate) fn verified(runtime_id: &str, presented: &str, key_hash: &str) -> bool {
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    static KNOWN: Mutex<Option<HashMap<String, (String, [u8; 32])>>> = Mutex::new(None);
    static CHECKING: AtomicUsize = AtomicUsize::new(0);
    const CHECKS_AT_ONCE: usize = 2;

    let print: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
    let known = |m: &mut Option<HashMap<String, (String, [u8; 32])>>| {
        m.get_or_insert_with(HashMap::new)
            .get(runtime_id)
            .is_some_and(|(h, p)| h == key_hash && *p == print)
    };
    if known(&mut KNOWN.lock().unwrap_or_else(|e| e.into_inner())) {
        return true;
    }
    if CHECKING.fetch_add(1, Ordering::SeqCst) >= CHECKS_AT_ONCE {
        CHECKING.fetch_sub(1, Ordering::SeqCst);
        return false;
    }
    let ok = hc_auth::api_key::verify_token(presented, key_hash);
    CHECKING.fetch_sub(1, Ordering::SeqCst);
    if ok {
        KNOWN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(runtime_id.to_string(), (key_hash.to_string(), print));
    }
    ok
}

// ── Admin ────────────────────────────────────────────────────────────────────

/// `GET /plugin-runtimes`
pub async fn list_runtimes(State(state): State<AppState>, _: PluginsWrite) -> impl IntoResponse {
    match store(&state).list() {
        Ok(list) => {
            let out: Vec<RuntimeSummary> = list.iter().map(summary).collect();
            (StatusCode::OK, Json(json!({ "runtimes": out }))).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    }
}

/// `POST /plugin-runtimes`: add a runtime and make its login.
///
/// The key in the answer is shown once. Losing it costs a Reset login, which is
/// cheaper than keeping a recoverable copy of a password anywhere.
pub async fn add_runtime(
    State(state): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Json(req): Json<AddRuntimeRequest>,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(
            StatusCode::NOT_FOUND,
            "plugin runtimes are turned off in homecore.toml",
        );
    }
    let name = req.name.trim();
    if name.is_empty() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "give the runtime a name");
    }
    let kind = req.kind.trim().to_lowercase();
    if !valid_kind(&kind) {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the kind is the language the runtime hosts, a lowercase name such as python or node",
        );
    }
    let homecore_url = match svc::check_homecore_url(&req.homecore_url) {
        Ok(u) => u,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    };
    let runtime_id = match svc::new_runtime_id() {
        Ok(id) => id,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let plugin_id = match svc::plugin_id_for(&kind, &runtime_id) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    };
    let rec = RuntimeRecord {
        runtime_id: runtime_id.clone(),
        name: name.to_string(),
        kind,
        // The image says its platform when it first connects (`hello`).
        abi: String::new(),
        plugin_id,
        key_hash: String::new(),
        homecore_url,
        max_plugins: req.max_plugins.filter(|n| *n > 0),
        created_at: Utc::now(),
        arch: None,
        host_version: None,
        hostname: None,
        network_mode: None,
        source_ip: None,
        page_port: None,
        page_url: None,
        last_seen_at: None,
    };
    match issue_key(&state, rec) {
        Ok(issued) => {
            let e = crate::audit::entry_from_claims(&claims, "plugin_runtime.added")
                .with_target("plugin_runtime", runtime_id.clone());
            crate::audit::emit(&state, e).await;
            tracing::info!(
                %runtime_id,
                user = %claims.sub,
                "Added plugin runtime {runtime_id}, asked for by {}; its key is shown once to be \
                 pasted on the runtime's page",
                claims.sub
            );
            (StatusCode::CREATED, Json(issued)).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

/// `GET /plugin-runtimes/kinds`: the languages a runtime can be added for.
///
/// homeCore keeps no list. A kind is offered when the signed index publishes
/// plugin builds or interpreters for it, or a runtime of that kind is already
/// added; so a new language needs a runtime image and registry entries, not a
/// homeCore release.
pub async fn list_kinds(State(state): State<AppState>, _: PluginsWrite) -> impl IntoResponse {
    let mut kinds: Vec<String> = store(&state)
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.kind)
        .collect();
    if let Some(reg) = state.registry.clone() {
        match reg.index().await {
            Ok(index) => kinds.extend(index_kinds(&index)),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Could not read the plugin registry's index while listing the kinds of \
                     runtime that can be added ({e}); only kinds of runtimes already added are \
                     offered"
                )
            }
        }
    }
    kinds.sort_unstable();
    kinds.dedup();
    (StatusCode::OK, Json(json!({ "kinds": kinds }))).into_response()
}

/// The runtime kinds a signed index mentions.
pub fn index_kinds(index: &crate::registry::RegistryIndex) -> Vec<String> {
    let mut kinds: Vec<String> = index
        .interpreters
        .iter()
        .map(|i| i.kind.clone())
        .chain(
            index
                .plugins
                .iter()
                .flat_map(|p| &p.versions)
                .flat_map(|v| v.runtime_kinds())
                .map(str::to_string),
        )
        .filter(|k| valid_kind(k))
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    kinds
}

/// `PATCH /plugin-runtimes/{id}`: rename it, or set or clear its plugin limit.
///
/// Lowering the limit below what it already holds removes nothing; it only
/// stops new plugins from going there.
pub async fn update_runtime(
    State(state): State<AppState>,
    _: PluginsWrite,
    Path(id): Path<String>,
    Json(req): Json<UpdateRuntimeRequest>,
) -> impl IntoResponse {
    let name = match req.name.as_deref().map(str::trim) {
        Some("") => return err(StatusCode::UNPROCESSABLE_ENTITY, "give the runtime a name"),
        other => other.map(str::to_string),
    };
    let max_plugins = req.max_plugins;
    let rec = match crate::plugin_runtimes::change_record(&store(&state), &id, |rec| {
        if let Some(name) = name {
            rec.name = name;
        }
        if let Some(max) = max_plugins {
            rec.max_plugins = max.filter(|n| *n > 0);
        }
    }) {
        Ok(Some(rec)) => rec,
        Ok(None) => return err(StatusCode::NOT_FOUND, "unknown runtime"),
        Err(e) => {
            tracing::error!(runtime_id = %id, error = %e, "Could not save the change to plugin runtime {id}: {e}. Nothing was changed; try again");
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}"));
        }
    };
    (StatusCode::OK, Json(summary(&rec))).into_response()
}

/// `POST /plugin-runtimes/{id}/reset`: a new key; the old one stops working now.
///
/// The runtime is pushed off the broker at once and refused until the new key
/// is pasted in. Its plugins keep their own logins and come back when it does.
pub async fn reset_runtime(
    State(state): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Ok(Some(rec)) = store(&state).get(&id) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let username = rec.plugin_id.clone();
    match issue_key(&state, rec) {
        Ok(issued) => {
            // The old login is gone; its connection would last until it dropped.
            // Its plugins keep theirs and stay connected.
            take_over(&state, &[username]).await;
            let e = crate::audit::entry_from_claims(&claims, "plugin_runtime.login_reset")
                .with_target("plugin_runtime", id.clone());
            crate::audit::emit(&state, e).await;
            tracing::info!(
                runtime_id = %id,
                user = %claims.sub,
                "Reset plugin runtime {id}'s key, asked for by {}: the old key stopped working \
                 and the runtime was pushed off the broker until the new key is pasted in",
                claims.sub
            );
            (StatusCode::OK, Json(issued)).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

/// `DELETE /plugin-runtimes/{id}`: remove a runtime and everything placed on it.
///
/// Each plugin goes the way an uninstall takes it (devices, config and its
/// login with it), then the runtime's own record, which ends its key. The
/// container is the operator's to stop.
pub async fn remove_runtime(
    State(state): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let store = store(&state);
    let Ok(Some(rec)) = store.get(&id) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let placed = store.placements_for(&id).unwrap_or_default();
    // The runtime's login goes first, so that when it is pushed off below its
    // reconnect is refused.
    if let Err(e) = svc::delete_record(&store, &id) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}"));
    }
    // And from an external broker, before the push-off below.
    if let Some(m) = state.mosquitto_logins.as_ref() {
        m.remove_plugin(&rec.plugin_id).await;
    }
    let mut removed_plugins = Vec::new();
    for p in &placed {
        let _ = crate::handlers::deregister_plugin(
            State(state.clone()),
            PluginsWrite(claims.clone()),
            Path(p.plugin_id.clone()),
            Query(crate::handlers::UninstallQuery::default()),
        )
        .await;
        removed_plugins.push(p.plugin_id.clone());
    }
    // Whatever an uninstall above failed to take off (or an install that ran
    // meanwhile put on) would stay placed on a runtime that no longer exists:
    // listed as on, with no way to turn it off.
    for p in store.placements_for(&id).unwrap_or_default() {
        if let Err(e) = store.unplace(&id, &p.plugin_id) {
            tracing::warn!(
                runtime_id = %id,
                plugin_id = %p.plugin_id,
                error = %e,
                "Could not take {} off runtime {id}, which is being removed ({e}); it may stay \
                 listed as placed on a runtime that no longer exists",
                p.plugin_id
            );
        }
    }
    sweep_pinned(&state);
    // The runtime registered as a plugin too; forget it the same way, so it does
    // not linger in the plugin list as offline.
    let _ = crate::handlers::deregister_plugin(
        State(state.clone()),
        PluginsWrite(claims.clone()),
        Path(rec.plugin_id.clone()),
        Query(crate::handlers::UninstallQuery::default()),
    )
    .await;
    // Every login is gone now, but connections made before stay up until they
    // drop: push them off, then forget anything a last heartbeat re-registered
    // in between.
    let mut ids = removed_plugins.clone();
    ids.push(rec.plugin_id.clone());
    take_over(&state, &ids).await;
    {
        let mut map = state.plugins.write().await;
        for id in &ids {
            map.remove(id);
        }
    }
    let mut e = crate::audit::entry_from_claims(&claims, "plugin_runtime.removed")
        .with_target("plugin_runtime", id.clone());
    e.detail = json!({ "plugins_removed": removed_plugins });
    crate::audit::emit(&state, e).await;
    tracing::info!(
        runtime_id = %id,
        plugins = removed_plugins.len(),
        user = %claims.sub,
        "Removed plugin runtime {id}, asked for by {}, with its {} plugins: {removed_plugins:?}",
        claims.sub,
        removed_plugins.len()
    );
    (
        StatusCode::OK,
        Json(json!({ "removed": id, "plugins_removed": removed_plugins })),
    )
        .into_response()
}

/// `GET /plugin-runtimes/broker`: can a runtime reach the broker at all?
///
/// A broker that listens only on homeCore's own machine cannot be reached from
/// a container or another computer. The app says so before anyone adds a
/// runtime that would never connect.
pub async fn broker_status(State(state): State<AppState>, _: PluginsWrite) -> impl IntoResponse {
    let Some(install) = state.plugin_install.as_ref() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "plugin install is not configured on this server",
        );
    };
    (
        StatusCode::OK,
        Json(json!({
            "host": install.broker_host,
            "port": install.broker_port,
            "reachable_from_network": !svc::is_loopback(&install.broker_host),
            "can_open": state.homecore_config_path.is_some(),
        })),
    )
        .into_response()
}

/// `POST /plugin-runtimes/broker/open`: let the broker listen on the network.
///
/// Edits `homecore.toml` (keeping its comments) and asks for a restart, which
/// the app offers next. Adds a login for core itself when the file has none,
/// because core will not start a network broker without one.
pub async fn open_broker(
    State(state): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
) -> impl IntoResponse {
    let Some(path) = state.homecore_config_path.as_ref() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "homeCore was started without --config, so it can't change its own settings",
        );
    };
    let edit = crate::config_writer::core_config_lock();
    let text = match std::fs::read_to_string(path.as_path()) {
        Ok(t) => t,
        Err(e) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading homecore.toml: {e}"),
            )
        }
    };
    let updated = match svc::open_broker_in_config(&text) {
        Ok(t) => t,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
    };
    // Atomic, like every other write of this file: a crash halfway left
    // homeCore with a config it couldn't load.
    if let Err(e) = crate::config_writer::write_atomic(path.as_path(), updated.as_bytes()) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("writing homecore.toml: {e}"),
        );
    }
    drop(edit);
    let e = crate::audit::entry_from_claims(&claims, "broker.opened_to_network");
    crate::audit::emit(&state, e).await;
    tracing::info!(
        path = %path.display(),
        user = %claims.sub,
        "Set the broker to listen on the network in {}, asked for by {}; it takes effect when \
         homeCore restarts",
        path.display(),
        claims.sub
    );
    (StatusCode::OK, Json(json!({ "restart_required": true }))).into_response()
}

// ── POST /plugin-runtimes/{id}/hello ─────────────────────────────────────────

/// A runtime checking in: what it runs on, and proof its key works.
///
/// Called when it connects and on every pass after, and by its page to test a
/// key before saving it. A runtime whose image is a different language or ABI
/// from what it was added for is refused with that reason, since every
/// artifact placed on it would arrive unusable.
pub async fn hello(
    State(state): State<AppState>,
    Path(id): Path<String>,
    marker: crate::auth_middleware::MarkerExt,
    addr: crate::auth_middleware::AddrExt,
    headers: axum::http::HeaderMap,
    Json(req): Json<HelloRequest>,
) -> axum::response::Response {
    // Where it says hello from, as the runtime's page shows it.
    let source = match crate::auth_middleware::peer(&state, marker, addr) {
        Err(resp) => return *resp,
        Ok(crate::auth_middleware::Peer::LocalAdmin(_)) => "admin socket".to_string(),
        Ok(crate::auth_middleware::Peer::Remote(ip)) => ip.to_string(),
    };
    if !feature_enabled(&state) {
        return err(
            StatusCode::NOT_FOUND,
            "plugin runtimes are turned off in homecore.toml",
        );
    }
    const UNKNOWN_KEY: &str =
        "homeCore doesn't know this key: it was reset, or the runtime was removed";
    let Some(rec) = authenticate_runtime(&state, &id, &headers) else {
        return err(StatusCode::UNAUTHORIZED, UNKNOWN_KEY);
    };
    // An image that names an interpreter series brings its own interpreter,
    // which is how runtimes worked before interpreters came from the registry.
    // It would ignore the interpreter each plugin is placed with.
    if series_of(&req.capabilities.abi).is_some() {
        return err(
            StatusCode::CONFLICT,
            format!(
                "this runtime's image is older than homeCore {}: it brings its own interpreter ({}). \
                 Pull the latest hc-runtime-{} image and restart the container",
                state.homecore_version, req.capabilities.abi, req.capabilities.kind
            ),
        );
    }
    // A runtime's platform is learned from its first hello; after that, an
    // image on a different platform is a different runtime.
    if req.capabilities.kind != rec.kind
        || (!rec.abi.is_empty() && platform_of(&req.capabilities.abi) != platform_of(&rec.abi))
    {
        return err(
            StatusCode::CONFLICT,
            format!(
                "this runtime was added for {}, and this image hosts {} {}",
                if rec.abi.is_empty() {
                    rec.kind.clone()
                } else {
                    format!("{} {}", rec.kind, platform_of(&rec.abi))
                },
                req.capabilities.kind,
                req.capabilities.abi
            ),
        );
    }
    // A runtime added before interpreters came from the registry is stored
    // with the series it was pinned to (`cp312-manylinux_2_28`). Its image now
    // reports the platform alone, and so does its record from here on.
    //
    // Only what the runtime reports is written, on the record as it is now:
    // the copy read above may be behind a rename, a Reset login or a removal
    // made while this request was in hand, and must not put any of it back.
    let saved = svc::check_in(&store(&state), &rec, |rec| {
        rec.abi = req.capabilities.abi.clone();
        rec.arch = Some(req.capabilities.arch);
        rec.host_version = Some(req.host_version);
        rec.hostname = Some(req.hostname);
        rec.network_mode = Some(req.network_mode);
        rec.source_ip = Some(source);
        rec.page_port = req.page_port;
        rec.page_url = req
            .page_url
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"));
        rec.last_seen_at = Some(Utc::now());
    });
    let rec = match saved {
        Ok(Some(rec)) => rec,
        // Removed, or its key reset, since the key was checked.
        Ok(None) => return err(StatusCode::UNAUTHORIZED, UNKNOWN_KEY),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    (
        StatusCode::OK,
        Json(HelloResponse {
            runtime_id: rec.runtime_id,
            name: rec.name,
            plugin_id: rec.plugin_id,
            min_host_version: Some(svc::MIN_HOST_VERSION.to_string()),
        }),
    )
        .into_response()
}

// ── Placing a plugin on a runtime ────────────────────────────────────────────

/// Record that a plugin belongs on a runtime, and seed its config.
///
/// The artifact is deliberately **not** downloaded here. Placement is a
/// statement of intent that the runtime converges on; fetching tens of megabytes
/// inside the request that made it would only mean the admin waits for a
/// download that has to happen again on the runtime anyway.
///
/// Config is seeded exactly as a binary install seeds it — same store, same
/// `[homecore]` bootstrap, same minted password — so an operator editing a
/// hosted plugin's config is editing the same file in the same place, and only
/// existing configs are preserved on a re-place.
#[allow(clippy::too_many_arguments)]
pub fn place_on_runtime(
    state: &AppState,
    runtime_id: &str,
    plugin_id: &str,
    package: &str,
    version: &str,
    artifact_url: &str,
    sha256: &str,
    interpreter: Option<PlacedInterpreter>,
    engines: Vec<PlacedInterpreter>,
    topics: Vec<String>,
    from: Option<&PlacedFrom>,
) -> anyhow::Result<()> {
    let ctx = state
        .plugin_install
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("plugin install is not configured on this server"))?;

    // An install racing the runtime's removal must not place onto it.
    if store(state).get(runtime_id)?.is_none() {
        anyhow::bail!("no runtime {runtime_id}");
    }

    let config_store = ctx.config_store();
    if !config_store.exists(plugin_id) {
        let bootstrap = format!(
            "[homecore]\nbroker_host = \"{}\"\nbroker_port = {}\nplugin_id = \"{}\"\npassword = \"{}\"\n\n",
            ctx.broker_host,
            ctx.broker_port,
            plugin_id,
            svc::mint_mqtt_password(),
        );
        config_store.write(plugin_id, &bootstrap)?;
    }

    // An update, or a move to another runtime, runs as it did before: an
    // admin's choice to contain it is not undone by either.
    // A first placement from a source runs contained: it is not homeCore's own.
    let (contained, uncontained_by, uncontained_at) = match store(state).placement_of(plugin_id) {
        Ok(Some(before)) => (
            before.contained,
            before.uncontained_by,
            before.uncontained_at,
        ),
        Ok(None) => {
            // Placed afresh: a new program, not the one last heard from
            // under this id.
            if let Some(alerts) = &state.alerts {
                alerts.forget_plugin(plugin_id);
            }
            (from.is_some(), String::new(), String::new())
        }
        Err(e) => anyhow::bail!(
            "could not read whether {plugin_id} runs contained, so it was not placed: {e}"
        ),
    };

    // A plugin lives on one runtime. Installed onto another, it used to stay
    // on the first too: both ran it under one broker login and client id,
    // each pushing the other off the broker, and uninstalling removed one.
    for other in store(state).all_placements()? {
        if other.plugin_id == plugin_id && other.runtime_id != runtime_id {
            store(state).unplace(&other.runtime_id, plugin_id)?;
            sweep_pinned(state);
            nudge_runtime(state, &other.runtime_id);
        }
    }

    store(state).place(&hc_state::plugin_runtime_store::PlacementRecord {
        runtime_id: runtime_id.to_string(),
        plugin_id: plugin_id.to_string(),
        package: if package == plugin_id {
            String::new()
        } else {
            package.to_string()
        },
        version: version.to_string(),
        artifact_url: artifact_url.to_string(),
        sha256: sha256.to_string(),
        config: config_store.read(plugin_id)?,
        placed_at: Utc::now(),
        interpreter,
        engines,
        topics,
        contained,
        source: from.map(|f| f.source.clone()).unwrap_or_default(),
        publisher: from.map(|f| f.publisher.clone()).unwrap_or_default(),
        asks: from.map(|f| f.asks.clone()),
        uncontained_by,
        uncontained_at,
    })?;
    // What its runtime said of the run before no longer holds.
    crate::source_runtime::forget(plugin_id);
    nudge_runtime(state, runtime_id);
    Ok(())
}

/// Where a placement came from, when that is a source and not homeCore's own
/// registry.
#[derive(Debug, Clone)]
pub struct PlacedFrom {
    /// `source:<id>`.
    pub source: String,
    /// `<source>:<publisher>`, as the source's signed index said.
    pub publisher: String,
    /// What that index said it asks for.
    pub asks: hc_state::plugin_runtime_store::PlacedAsks,
}

/// A plugin placed on a runtime: core's own copy of its config
/// (`config/plugins/<id>.toml`, which is what the runtime is served and
/// restarts the plugin on when it changes) and the runtime it is on.
///
/// The plugin's own copy, inside the runtime, is not the config: the next
/// check-in replaces it with this one. So reading and writing a placed
/// plugin's config goes here, never through the plugin's set_config.
pub fn placed_config(state: &AppState, plugin_id: &str) -> Option<(String, String)> {
    let ctx = state.plugin_install.as_ref()?;
    let placement = store(state)
        .all_placements()
        .ok()?
        .into_iter()
        .find(|p| p.plugin_id == plugin_id)?;
    let path = ctx.config_store().path_for(plugin_id);
    Some((path.display().to_string(), placement.runtime_id))
}

/// Ask a runtime to check in now, so a placement it has just been given (or
/// lost) is installed, updated or removed in seconds instead of on its next
/// poll.
///
/// Best effort, and nothing waits on it. A runtime older than host 0.2.2
/// answers "unknown action" and picks the change up on its next poll as
/// before; one that is offline picks it up when it is back.
pub fn nudge_runtime(state: &AppState, runtime_id: &str) {
    let Some(rpc) = state.management_rpc.clone() else {
        return;
    };
    let Ok(Some(runtime)) = store(state).get(runtime_id) else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        if let Err(e) = rpc.request(&runtime.plugin_id, "check_in", None).await {
            tracing::debug!(
                runtime = %runtime.runtime_id, error = %e,
                "the runtime did not take check_in; it will see the change on its next poll"
            );
        }
    });
}

// ── GET /plugin-runtimes/placements (admin) ──────────────────────────────────

/// Every placement, for the admin UI.
///
/// Distinct from the per-runtime endpoint below, which a *runtime* calls with
/// its own key to learn what it should be running. This one answers the two
/// questions an operator asks — what does this runtime host, and where does
/// this plugin run — from a single read, so a page showing both does not make
/// a request per runtime and another per plugin.
///
/// Carries no config: that is the runtime's business and it holds a minted
/// broker credential. The admin already edits the same file through the plugin
/// config surface.
pub async fn list_all_placements(
    State(state): State<AppState>,
    _: crate::auth_middleware::PluginsRead,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let placements = match store(&state).all_placements() {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    let body: Vec<Value> = placements
        .iter()
        .map(|p| {
            json!({
                "runtime_id": p.runtime_id,
                "plugin_id": p.plugin_id,
                "package": p.package(),
                "version": p.version,
                "placed_at": p.placed_at,
                "interpreter": p.interpreter.as_ref().map(|i| format!("{} {}", i.kind, i.version)),
                "engines": p.engines.iter().map(|e| format!("{} {}", e.kind, e.version)).collect::<Vec<_>>(),
                // Where its runtime is with installing it; absent once it runs.
                "progress": crate::install_progress::of(&p.plugin_id),
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({ "placements": body }))).into_response()
}

// ── GET /plugin-runtimes/{id}/placements ─────────────────────────────────────

/// What this runtime should be running.
///
/// The desired state, in core's words. The runtime diffs it against what it
/// actually has and re-provisions the difference, which is why a lost container
/// volume costs nothing but a reinstall.
///
/// Authenticated by the runtime's own key, which identifies exactly one runtime
/// — so this cannot serve another's placements even by mistake.
pub async fn list_placements(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(rec) = authenticate_runtime(&state, &id, &headers) else {
        // Same answer for "no such runtime", "not approved" and "wrong key":
        // this endpoint must not become a way to discover which runtimes exist
        // or which of them are live.
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };

    let store = store(&state);
    let mut placements = match store.placements_for(&rec.runtime_id) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    fill_missing_interpreters(&state, &rec, &mut placements).await;

    // Seeing its own placements is the runtime saying hello, so it counts as
    // being seen — the alternative is a healthy runtime looking stale on the
    // admin screen between heartbeats.
    //
    // Only the time is written, on the record as it is now: writing back the
    // copy read above brought a runtime removed in the meantime back to life,
    // or undid a Reset login.
    match svc::check_in(&store, &rec, |r| r.last_seen_at = Some(Utc::now())) {
        Ok(Some(_)) => {}
        // Removed, or its key reset, since the key was checked: as unknown.
        Ok(None) => return err(StatusCode::NOT_FOUND, "unknown runtime"),
        Err(e) => tracing::warn!(
            runtime_id = %rec.runtime_id,
            error = %e,
            "Could not record that runtime {} ({}) checked in ({e}); it is served its plugins \
             all the same, and may show as not seen until its next check-in is saved",
            rec.name,
            rec.runtime_id
        ),
    }

    // The config served is the one on disk now, not the copy taken when the
    // plugin was placed. Core owns that file and the operator edits it in the
    // UI exactly as they do a binary plugin's; serving it here is what carries
    // the edit to the runtime, which restarts the plugin because the text
    // changed. No second mechanism, and nothing to keep in sync.
    let config_store = state.plugin_install.as_ref().map(|ctx| ctx.config_store());

    let body: Vec<Value> = placements
        .iter()
        .map(|p| {
            let config = config_store
                .as_ref()
                .and_then(|s| s.read(&p.plugin_id).ok())
                .unwrap_or_else(|| p.config.clone());
            json!({
                "plugin_id": p.plugin_id,
                "package": p.package(),
                "version": p.version,
                "sha256": p.sha256,
                "config": config,
                "placed_at": p.placed_at,
                // Whether the runtime keeps it to its own folder. A runtime
                // older than containment ignores the key and runs it as before.
                "contained": p.contained,
                // From a source: the runtime then unpacks it strictly, runs
                // it only on the interpreter named here, and gives it what
                // `asks` lists and no more, whatever its package says. A
                // runtime older than sources ignores both keys; homeCore
                // checks the package itself before it serves it.
                "from_source": !p.source.is_empty(),
                "asks": p.asks,
                // What the runtime makes the plugin's environment from. The
                // runtime fetches it from core, as it does the artifact.
                "interpreter": p.interpreter.as_ref().map(|i| json!({
                    "kind": i.kind,
                    "version": i.version,
                    "sha256": i.sha256,
                })),
                // The engines it starts beside itself, fetched the same way.
                // A runtime older than engines ignores the key and starts the
                // plugin without them, which the plugin reports.
                "engines": p.engines.iter().map(|e| json!({
                    "kind": e.kind,
                    "version": e.version,
                    "sha256": e.sha256,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({ "placements": body }))).into_response()
}

/// Give placements made before interpreters came from the registry the
/// interpreter their build needs, and store it.
///
/// Those placements were made for a runtime whose image carried its own
/// Python, and record none. The same plugin version, matched to the newest
/// interpreter of a series it publishes for, is what that runtime now runs.
/// The index is read only when a placement is missing one, so a runtime's
/// regular poll costs nothing extra once this has happened. A placement that
/// can't be matched is left as it is, and the runtime reports why it can't
/// install it.
async fn fill_missing_interpreters(
    state: &AppState,
    rec: &RuntimeRecord,
    placements: &mut [hc_state::plugin_runtime_store::PlacementRecord],
) {
    if placements.iter().all(|p| p.interpreter.is_some()) {
        return;
    }
    let (Some(reg), Some(arch)) = (state.registry.clone(), rec.arch.as_deref()) else {
        return;
    };
    let index = match reg.index().await {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(
                runtime_id = %rec.runtime_id,
                error = %format!("{e:#}"),
                "Could not read the plugin registry's index ({e:#}) to choose interpreters for \
                 runtime {}'s placements made before interpreters came from the registry; they \
                 are left as they are and tried again at its next poll",
                rec.runtime_id
            );
            return;
        }
    };
    let platform = platform_of(&rec.abi);
    for p in placements.iter_mut().filter(|p| p.interpreter.is_none()) {
        let Some(pv) = index
            .plugin(p.package())
            .and_then(|plugin| plugin.version(&p.version))
        else {
            continue;
        };
        let Some((art, interp)) = index.runtime_build(pv, &rec.kind, platform, arch) else {
            continue;
        };
        p.artifact_url = art.url.clone();
        p.sha256 = art.sha256.clone();
        p.interpreter = Some(PlacedInterpreter {
            kind: interp.kind.clone(),
            version: interp.version.clone(),
            abi: interp.abi.clone(),
            sha256: interp.sha256.clone(),
        });
        match store(state).place(p) {
            Ok(()) => tracing::info!(
                runtime_id = %rec.runtime_id, plugin_id = %p.plugin_id,
                interpreter = %interp.version,
                "Chose {} interpreter {} for {} on runtime {}: it was placed before \
                 interpreters came from the registry",
                interp.kind, interp.version, p.plugin_id, rec.runtime_id
            ),
            Err(e) => tracing::warn!(
                runtime_id = %rec.runtime_id,
                plugin_id = %p.plugin_id,
                error = %e,
                "Could not store interpreter {} chosen for {} on runtime {} ({e}); it is \
                 chosen again at the runtime's next poll",
                interp.version, p.plugin_id, rec.runtime_id
            ),
        }
    }
}

// ── GET /plugin-runtimes/{id}/artifacts/{plugin_id} ──────────────────────────

/// Serve the artifact bytes for one placement.
///
/// **Core verifies; the runtime executes.** The signature over the index and the
/// sha256 of the bytes are checked here, in one implementation, rather than in
/// every runtime — Python, Node and .NET reimplementing ed25519 verification is
/// how you end up with one that skips it. The runtime re-checks only the sha256
/// core hands it, which catches transport corruption and nothing else. That is
/// the boundary: a compromised core is already past the point where a plugin's
/// credentials matter.
///
/// Fetched on demand rather than cached. A placement is installed once and the
/// artifact is tens of megabytes, so a cache would mostly be disk spent on
/// something read a single time.
pub async fn get_placement_artifact(
    State(state): State<AppState>,
    Path((id, plugin_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(rec) = authenticate_runtime(&state, &id, &headers) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let Some(reg) = state.registry.clone() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no plugin registry is configured",
        );
    };

    // Only what this runtime was actually given. Asking for someone else's
    // plugin is the same 404 as asking for one that does not exist.
    let placement = match store(&state).placements_for(&rec.runtime_id) {
        Ok(list) => list.into_iter().find(|p| p.plugin_id == plugin_id),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    let Some(placement) = placement else {
        return err(StatusCode::NOT_FOUND, "no such placement on this runtime");
    };
    if !placement.source.is_empty() {
        return serve_source_package(&state, &rec, &placement).await;
    }

    // Re-resolve rather than trusting the URL recorded at placement time: this
    // re-runs signature verification over the index, so a stored row can never
    // become a way to fetch something the registry no longer vouches for.
    let (pv, index) = match reg
        .version_and_index(
            placement.package(),
            Some(&placement.version),
            state.homecore_version,
        )
        .await
    {
        Ok(v) => v,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("registry lookup failed: {e:#}"),
            )
        }
    };
    let Some(arch) = rec.arch.as_deref() else {
        return err(
            StatusCode::CONFLICT,
            "this runtime has not said what it runs on yet; it does when it connects",
        );
    };
    // The build for the series the placement's interpreter belongs to: the
    // runtime makes the environment from that interpreter, and wheels for
    // another series would not import in it.
    let platform = platform_of(&rec.abi);
    let art = match &placement.interpreter {
        Some(interp) => pv.artifacts.iter().find(|a| {
            a.runtime == rec.kind
                && a.arch == arch
                && platform_of(&a.abi) == platform
                && series_of(&a.abi) == Some(interp.abi.as_str())
        }),
        None => index
            .runtime_build(&pv, &rec.kind, platform, arch)
            .map(|(a, _)| a),
    };
    let Some(art) = art else {
        return err(
            StatusCode::CONFLICT,
            format!(
                "{plugin_id} {} no longer publishes a {} {platform} build for {arch}{}",
                placement.version,
                rec.kind,
                placement
                    .interpreter
                    .as_ref()
                    .map(|i| format!(" on {} {}", i.kind, i.version))
                    .unwrap_or_default()
            ),
        );
    };

    let counted = crate::install_progress::package_key(&plugin_id);
    let file = match reg
        .download_artifact_counted(art, &|done, total| {
            crate::install_progress::downloading(&rec.runtime_id, &counted, done, total)
        })
        .await
    {
        Ok(f) => f,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("artifact download failed: {e:#}"),
            )
        }
    };
    let bytes = match std::fs::read(file.path()) {
        Ok(b) => b,
        Err(e) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading verified artifact: {e}"),
            )
        }
    };

    tracing::info!(
        runtime_id = %rec.runtime_id, %plugin_id, version = %placement.version,
        bytes = bytes.len(),
        "Served {plugin_id} {} ({} bytes, checksum verified) to runtime {} to install",
        placement.version, bytes.len(), rec.runtime_id
    );
    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/octet-stream".to_string(),
            ),
            // The runtime checks this against what it received. Repeated here
            // rather than only in the placement list so a client that fetches
            // directly still has it.
            (
                axum::http::HeaderName::from_static("x-hc-sha256"),
                art.sha256.clone(),
            ),
        ],
        bytes,
    )
        .into_response()
}

/// Serve the package of a plugin placed from a source.
///
/// The same boundary as a package from homeCore's own registry, with the
/// source in the registry's place: homeCore finds the package again in the
/// source's signed index by the sha256 it was placed with, downloads it from
/// a host that index allows, checks the sha256, and reads the package
/// ([`crate::source_runtime::check_package`]) before a byte goes to the
/// runtime. The runtime is given bytes and a sha256, never an address.
async fn serve_source_package(
    state: &AppState,
    rec: &RuntimeRecord,
    placement: &hc_state::plugin_runtime_store::PlacementRecord,
) -> axum::response::Response {
    let plugin_id = &placement.plugin_id;
    let refuse = |code: StatusCode, why: String| {
        tracing::warn!(
            runtime_id = %rec.runtime_id, %plugin_id, version = %placement.version,
            "Did not hand {plugin_id} {} to runtime {}: {why} The runtime asks again at its \
             next check-in",
            placement.version, rec.runtime_id
        );
        err(code, why)
    };
    let Some(sources) = state.sources.clone() else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "plugin sources are not set up on this homeCore.".into(),
        );
    };
    // A runtime put back to an older image since the install gets nothing.
    if let Some(why) = svc::too_old_for_sources(&rec.name, rec.host_version.as_deref()) {
        return refuse(StatusCode::CONFLICT, format!("{why}."));
    }
    let (Some(arch), Some(interp)) = (rec.arch.as_deref(), placement.interpreter.as_ref()) else {
        return refuse(
            StatusCode::CONFLICT,
            "the runtime has not said what it runs on, or the placement names no interpreter."
                .into(),
        );
    };
    let (client, art, asks) = match sources
        .placed_package(
            &placement.source,
            placement.package(),
            &placement.version,
            &placement.sha256,
            arch,
        )
        .await
    {
        Ok(found) => found,
        Err(p) => return refuse(StatusCode::CONFLICT, format!("{} {}.", p.message, p.remedy)),
    };
    // The build placed is one for this runtime, on the interpreter placed.
    if art.runtime != rec.kind
        || art.arch != arch
        || platform_of(&art.abi) != platform_of(&rec.abi)
        || series_of(&art.abi) != Some(interp.abi.as_str())
    {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "the package placed is for {} {} on {}, and this runtime is {} {} on {arch} \
                 with {} {}. Install the plugin again from the Catalog.",
                art.runtime, art.abi, art.arch, rec.kind, rec.abi, interp.kind, interp.version
            ),
        );
    }
    // What the admin's install downloaded and checked, when it is still
    // here; else the same package, downloaded and checked again.
    let file = match sources.checked(&art.sha256) {
        Some(f) => f,
        None => {
            let counted = crate::install_progress::package_key(plugin_id);
            let f = match client
                .download_artifact_counted(&art, &|done, total| {
                    crate::install_progress::downloading(&rec.runtime_id, &counted, done, total)
                })
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    return refuse(
                        StatusCode::BAD_GATEWAY,
                        format!(
                            "its package could not be had from the source, or is not the one \
                             the source's signed list names ({e:#})."
                        ),
                    )
                }
            };
            let want = crate::source_runtime::Expect {
                package: placement.package(),
                version: &placement.version,
                kind: &art.runtime,
                abi: &art.abi,
                arch: &art.arch,
                asks: &asks,
            };
            if let Err(why) = crate::source_runtime::check_package(f.path(), &want) {
                return refuse(
                    StatusCode::CONFLICT,
                    format!("its package is refused: {why}."),
                );
            }
            std::sync::Arc::new(f)
        }
    };
    let bytes = match std::fs::read(file.path()) {
        Ok(b) => b,
        Err(e) => {
            return refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("the checked package could not be read ({e})."),
            )
        }
    };
    // The file was checked when it was written; this is what is sent.
    if !crate::registry::sha256_hex(&bytes).eq_ignore_ascii_case(&placement.sha256) {
        return refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the checked package changed on disk before it was sent.".into(),
        );
    }
    tracing::info!(
        runtime_id = %rec.runtime_id, %plugin_id, version = %placement.version,
        source = %placement.source, bytes = bytes.len(),
        "Served {plugin_id} {} from {} ({} bytes, checksum verified, package checked) to \
         runtime {} to install",
        placement.version, placement.source, bytes.len(), rec.runtime_id
    );
    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/octet-stream".to_string(),
            ),
            (
                axum::http::HeaderName::from_static("x-hc-sha256"),
                placement.sha256.clone(),
            ),
        ],
        bytes,
    )
        .into_response()
}

// ── POST /plugin-runtimes/{id}/containment ───────────────────────────────────

/// A runtime saying how each plugin placed on it runs: contained with what
/// in force, not contained, or not started because it could not be.
///
/// Kept in memory, shown on each plugin (`GET /plugins`), and sent whole by
/// the runtime every time, so a homeCore that restarted is told again.
pub async fn report_containment(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(said): Json<hc_api_types::plugin_runtimes::ContainmentReports>,
) -> axum::response::Response {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(rec) = authenticate_runtime(&state, &id, &headers) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let placed: std::collections::HashSet<String> =
        match store(&state).placements_for(&rec.runtime_id) {
            Ok(list) => list.into_iter().map(|p| p.plugin_id).collect(),
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("source: {e}")),
        };
    for r in &said.plugins {
        if !placed.contains(&r.plugin_id) {
            tracing::warn!(
                runtime_id = %rec.runtime_id, plugin_id = %r.plugin_id,
                "Runtime {} reported on {}, which is not placed on it; that is not kept. It \
                 removes the plugin at its next check-in",
                rec.runtime_id, r.plugin_id
            );
            continue;
        }
        let before = crate::source_runtime::report_of(&r.plugin_id);
        if before.as_ref() == Some(r) {
            continue;
        }
        match (&r.refused, r.in_force) {
            (Some(why), _) => tracing::error!(
                runtime_id = %rec.runtime_id, plugin_id = %r.plugin_id,
                "Runtime {} did not start {}: it is to run contained (kept to its own folder) \
                 and the runtime could not do that ({why}). It stays stopped and the runtime \
                 tries again; an admin can turn its containment off (PATCH /plugins/{} with \
                 contained=false)",
                rec.runtime_id, r.plugin_id, r.plugin_id
            ),
            (None, Some(f)) => tracing::info!(
                runtime_id = %rec.runtime_id, plugin_id = %r.plugin_id,
                files = f.files, listening = f.listening,
                "Runtime {} runs {} contained: files limited {}, listening limited {}",
                rec.runtime_id, r.plugin_id, f.files, f.listening
            ),
            (None, None) => tracing::info!(
                runtime_id = %rec.runtime_id, plugin_id = %r.plugin_id, contained = r.contained,
                "Runtime {} says {} has no containment in force ({})",
                rec.runtime_id, r.plugin_id,
                if r.contained { "it has not started yet" } else { "it is set to run without" }
            ),
        }
    }
    crate::source_runtime::take_reports(&rec.runtime_id, &placed, said.plugins);
    StatusCode::NO_CONTENT.into_response()
}

// ── POST /plugin-runtimes/{id}/progress ──────────────────────────────────────

/// A runtime saying which step of an install it is on, or that one failed.
///
/// Kept in memory and shown on the placements list, so an admin who just
/// installed a plugin sees it download and start instead of a blank wait.
/// Only a plugin placed on this runtime is listened to.
pub async fn report_install_progress(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(report): Json<hc_api_types::plugin_runtimes::InstallReport>,
) -> axum::response::Response {
    use hc_api_types::plugin_runtimes::InstallStep;
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(rec) = authenticate_runtime(&state, &id, &headers) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let placed = match store(&state).placements_for(&rec.runtime_id) {
        Ok(list) => list.iter().any(|p| p.plugin_id == report.plugin_id),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    if !placed {
        return err(StatusCode::NOT_FOUND, "no such placement on this runtime");
    }
    if report.step == InstallStep::Failed {
        tracing::warn!(
            runtime_id = %rec.runtime_id, plugin_id = %report.plugin_id,
            "Runtime {} could not install {}: {}. It tries again at its next check-in",
            rec.runtime_id, report.plugin_id,
            report.error.as_deref().unwrap_or("it gave no reason")
        );
    }
    crate::install_progress::report(&rec.runtime_id, report);
    StatusCode::NO_CONTENT.into_response()
}

// ── GET /plugin-runtimes/{id}/interpreters/{kind}/{version} ─────────────────

/// Serve an interpreter a placement on this runtime runs on.
///
/// The same boundary as artifacts: core re-reads and verifies the signed
/// index, downloads the interpreter and checks its sha256; the runtime checks
/// only the sha256 core hands it. Only an interpreter one of the runtime's own
/// placements names is served, so the endpoint is no way to fetch anything
/// else from the registry.
pub async fn get_placement_interpreter(
    State(state): State<AppState>,
    Path((id, kind, version)): Path<(String, String, String)>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    serve_pinned(state, id, kind, version, headers, Pinned::Interpreter).await
}

/// `GET /plugin-runtimes/{id}/engines/{kind}/{version}`: serve an engine a
/// placement on this runtime pins, checked the way an interpreter is.
pub async fn get_placement_engine(
    State(state): State<AppState>,
    Path((id, kind, version)): Path<(String, String, String)>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    serve_pinned(state, id, kind, version, headers, Pinned::Engine).await
}

/// What a placement pins beside its own artifact.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pinned {
    Interpreter,
    Engine,
}

impl Pinned {
    fn word(self) -> &'static str {
        match self {
            Pinned::Interpreter => "interpreter",
            Pinned::Engine => "engine",
        }
    }

    fn step(self) -> hc_api_types::plugin_runtimes::InstallStep {
        use hc_api_types::plugin_runtimes::InstallStep;
        match self {
            Pinned::Interpreter => InstallStep::Interpreter,
            Pinned::Engine => InstallStep::Engine,
        }
    }
}

/// Delete the kept interpreters and engines no placement has used for a week.
/// Called when a placement goes, and before a kept copy is looked for.
pub(crate) fn sweep_pinned(state: &AppState) {
    let Some(dir) = state
        .plugin_install
        .as_ref()
        .and_then(|ctx| crate::pinned_cache::dir(&ctx.plugins_dir))
    else {
        return;
    };
    let (placements, runtimes) = match (store(state).all_placements(), store(state).list()) {
        (Ok(p), Ok(r)) => (p, r),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(
                error = %e,
                "Could not read what is placed on the runtimes ({e}), so the kept interpreters                  and engines were not tidied. Nothing is lost; it is tried again at the next                  install or uninstall"
            );
            return;
        }
    };
    let mut used = std::collections::HashSet::new();
    for p in &placements {
        let Some(arch) = runtimes
            .iter()
            .find(|r| r.runtime_id == p.runtime_id)
            .and_then(|r| r.arch.as_deref())
        else {
            continue;
        };
        let named = p
            .interpreter
            .iter()
            .map(|i| (Pinned::Interpreter, i))
            .chain(p.engines.iter().map(|e| (Pinned::Engine, e)));
        for (what, it) in named {
            if let Some(stem) = crate::pinned_cache::stem(what.word(), &it.kind, &it.version, arch)
            {
                used.insert(stem);
            }
        }
    }
    crate::pinned_cache::sweep(&dir, &used, crate::pinned_cache::KEPT_UNUSED_FOR);
}

async fn serve_pinned(
    state: AppState,
    id: String,
    kind: String,
    version: String,
    headers: axum::http::HeaderMap,
    what: Pinned,
) -> axum::response::Response {
    let word = what.word();
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(rec) = authenticate_runtime(&state, &id, &headers) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let Some(reg) = state.registry.clone() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no plugin registry is configured",
        );
    };
    let placed = match store(&state).placements_for(&rec.runtime_id) {
        Ok(list) => list.into_iter().any(|p| match what {
            Pinned::Interpreter => p
                .interpreter
                .is_some_and(|i| i.kind == kind && i.version == version),
            Pinned::Engine => p
                .engines
                .iter()
                .any(|e| e.kind == kind && e.version == version),
        }),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    if !placed {
        return err(
            StatusCode::NOT_FOUND,
            format!("no placement on this runtime uses that {word}"),
        );
    }
    let Some(arch) = rec.arch.as_deref() else {
        return err(
            StatusCode::CONFLICT,
            "this runtime has not said what it runs on yet; it does when it connects",
        );
    };
    let index = match reg.index().await {
        Ok(i) => i,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("registry lookup failed: {e:#}"),
            )
        }
    };
    let listed = match what {
        Pinned::Interpreter => index.interpreter(&kind, &version, arch),
        Pinned::Engine => index.engine(&kind, &version, arch),
    };
    let Some(interp) = listed else {
        return err(
            StatusCode::CONFLICT,
            format!("the registry no longer lists {kind} {version} for {arch}"),
        );
    };
    // The copy checked for an earlier install, while it is still what the
    // registry lists; else a download, kept for the next one.
    let kept_in = state
        .plugin_install
        .as_ref()
        .and_then(|ctx| crate::pinned_cache::dir(&ctx.plugins_dir));
    let stem = crate::pinned_cache::stem(word, &kind, &version, arch);
    sweep_pinned(&state);
    let kept = match (&kept_in, &stem) {
        (Some(dir), Some(stem)) => crate::pinned_cache::read(dir, stem, &interp.sha256),
        _ => None,
    };
    let from_copy = kept.is_some();
    let bytes = match kept {
        Some(bytes) => bytes,
        None => {
            let counted = crate::install_progress::fetch_key(what.step(), &kind, &version);
            let file = match reg
                .download_interpreter(interp, &|done, total| {
                    crate::install_progress::downloading(&rec.runtime_id, &counted, done, total)
                })
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    return err(
                        StatusCode::BAD_GATEWAY,
                        format!("{word} download failed: {e:#}"),
                    )
                }
            };
            let bytes = match std::fs::read(file.path()) {
                Ok(b) => b,
                Err(e) => {
                    return err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("reading verified {word}: {e}"),
                    )
                }
            };
            if let (Some(dir), Some(stem)) = (&kept_in, &stem) {
                crate::pinned_cache::keep(dir, stem, &interp.sha256, &bytes);
            }
            bytes
        }
    };
    tracing::info!(
        runtime_id = %rec.runtime_id, %kind, %version,
        bytes = bytes.len(), from_copy,
        "Served {kind} {word} {version} ({} bytes, checksum verified, {}) to runtime {}",
        bytes.len(),
        if from_copy {
            "from the copy kept here"
        } else {
            "downloaded from the registry"
        },
        rec.runtime_id
    );
    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/octet-stream".to_string(),
            ),
            (
                axum::http::HeaderName::from_static("x-hc-sha256"),
                interp.sha256.clone(),
            ),
        ],
        bytes,
    )
        .into_response()
}

// ── Interpreter updates (admin) ──────────────────────────────────────────────

/// One interpreter series in use on one runtime, and whether the index has a
/// newer patch of it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InterpreterUse {
    pub runtime_id: String,
    pub kind: String,
    /// e.g. `cp313`.
    pub series: String,
    /// The versions its plugins run on now; normally one.
    pub versions: Vec<String>,
    /// The newest the index lists, when it is newer than one in use.
    pub update: Option<String>,
    /// True when the series gets no more fixes upstream.
    pub eol: bool,
    /// The plugins on this runtime that run on it, and so restart when it is
    /// updated.
    pub plugins: Vec<String>,
}

/// Group a runtime's placements by interpreter series, against the index.
pub fn interpreter_uses(
    runtime_id: &str,
    arch: Option<&str>,
    placements: &[hc_state::plugin_runtime_store::PlacementRecord],
    index: &crate::registry::RegistryIndex,
) -> Vec<InterpreterUse> {
    let mut out: Vec<InterpreterUse> = Vec::new();
    for p in placements.iter().filter(|p| p.runtime_id == runtime_id) {
        let Some(i) = &p.interpreter else { continue };
        let at = match out
            .iter()
            .position(|u| u.kind == i.kind && u.series == i.abi)
        {
            Some(at) => at,
            None => {
                out.push(InterpreterUse {
                    runtime_id: runtime_id.to_string(),
                    kind: i.kind.clone(),
                    series: i.abi.clone(),
                    versions: Vec::new(),
                    update: None,
                    eol: false,
                    plugins: Vec::new(),
                });
                out.len() - 1
            }
        };
        let u = &mut out[at];
        if !u.versions.contains(&i.version) {
            u.versions.push(i.version.clone());
        }
        u.plugins.push(p.plugin_id.clone());
    }
    for u in &mut out {
        u.versions
            .sort_by(|a, b| crate::registry::compare_versions(a, b));
        u.plugins.sort();
        let newest = arch.and_then(|arch| index.newest_interpreter(&u.kind, &u.series, arch));
        if let Some(newest) = newest {
            u.eol = newest.eol;
            let behind = u.versions.iter().any(|v| {
                crate::registry::compare_versions(&newest.version, v) == std::cmp::Ordering::Greater
            });
            if behind {
                u.update = Some(newest.version.clone());
            }
        }
    }
    out.sort_by(|a, b| (&a.kind, &a.series).cmp(&(&b.kind, &b.series)));
    out
}

/// `GET /plugin-runtimes/interpreters`: the interpreters each runtime's
/// plugins run on, and the updates waiting for them.
///
/// Updates wait here for an admin. An interpreter update restarts every plugin
/// on that series, so nothing applies one on its own.
pub async fn list_interpreters(
    State(state): State<AppState>,
    _: crate::auth_middleware::PluginsRead,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(reg) = state.registry.clone() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no plugin registry is configured",
        );
    };
    let store = store(&state);
    let (runtimes, placements) = match (store.list(), store.all_placements()) {
        (Ok(r), Ok(p)) => (r, p),
        (Err(e), _) | (_, Err(e)) => {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}"))
        }
    };
    let index = match reg.index().await {
        Ok(i) => i,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("registry lookup failed: {e:#}"),
            )
        }
    };
    let uses: Vec<InterpreterUse> = runtimes
        .iter()
        .flat_map(|r| interpreter_uses(&r.runtime_id, r.arch.as_deref(), &placements, &index))
        .collect();
    (StatusCode::OK, Json(json!({ "interpreters": uses }))).into_response()
}

#[derive(Debug, serde::Deserialize)]
pub struct UpdateInterpreterRequest {
    /// e.g. `python`.
    pub kind: String,
    /// e.g. `cp313`.
    pub series: String,
}

/// `POST /plugin-runtimes/{id}/interpreters/update`: move every plugin on this
/// runtime that runs on one series to its newest patch.
///
/// Each placement keeps its plugin version and config and gets the new
/// interpreter. The runtime builds new environments beside the old ones from
/// the wheels it already has, then restarts each plugin on its new one.
pub async fn update_interpreter(
    State(state): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Path(id): Path<String>,
    Json(req): Json<UpdateInterpreterRequest>,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(reg) = state.registry.clone() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no plugin registry is configured",
        );
    };
    let store = store(&state);
    let Ok(Some(rec)) = store.get(&id) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let Some(arch) = rec.arch.as_deref() else {
        return err(
            StatusCode::CONFLICT,
            "this runtime has not said what it runs on yet; it does when it connects",
        );
    };
    let index = match reg.index().await {
        Ok(i) => i,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("registry lookup failed: {e:#}"),
            )
        }
    };
    let Some(newest) = index.newest_interpreter(&req.kind, &req.series, arch) else {
        return err(
            StatusCode::NOT_FOUND,
            format!(
                "the registry lists no {} {} for {arch}",
                req.kind, req.series
            ),
        );
    };
    let placements = match store.placements_for(&id) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    let mut moved = Vec::new();
    for mut p in placements {
        let Some(i) = &p.interpreter else { continue };
        if i.kind != req.kind || i.abi != req.series || i.version == newest.version {
            continue;
        }
        let from = i.version.clone();
        p.interpreter = Some(PlacedInterpreter {
            kind: newest.kind.clone(),
            version: newest.version.clone(),
            abi: newest.abi.clone(),
            sha256: newest.sha256.clone(),
        });
        if let Err(e) = store.place(&p) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}"));
        }
        moved.push(json!({ "plugin_id": p.plugin_id, "from": from }));
    }
    if !moved.is_empty() {
        nudge_runtime(&state, &id);
        let e = crate::audit::entry_from_claims(&claims, "plugin_runtime.interpreter_updated")
            .with_target("plugin_runtime", id.clone());
        crate::audit::emit(&state, e).await;
        tracing::info!(
            runtime_id = %id, kind = %req.kind, version = %newest.version,
            plugins = moved.len(),
            "Moved {} plugins on runtime {id} to {} {}, asked for by {}; the runtime was nudged \
             to pick it up (or does at its next poll)",
            moved.len(), req.kind, newest.version, claims.sub
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "runtime_id": id,
            "kind": newest.kind,
            "version": newest.version,
            "plugins": moved,
        })),
    )
        .into_response()
}

// ── Engines (admin) ──────────────────────────────────────────────────────────

/// One engine a placed plugin runs beside itself, against the index.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EngineUse {
    pub runtime_id: String,
    pub plugin_id: String,
    /// e.g. `zigbee2mqtt`.
    pub kind: String,
    /// e.g. `2`.
    pub series: String,
    /// The version it runs now.
    pub version: String,
    /// The newest the index lists, when it is newer than `version`.
    pub update: Option<String>,
    /// Every version of the series the index lists for this runtime, newest
    /// first: what it can be moved to, back as well as forward.
    pub available: Vec<String>,
}

/// Each placement's engines, against the index.
pub fn engine_uses(
    arch_of: impl Fn(&str) -> Option<String>,
    placements: &[hc_state::plugin_runtime_store::PlacementRecord],
    index: &crate::registry::RegistryIndex,
) -> Vec<EngineUse> {
    let mut out = Vec::new();
    for p in placements {
        let arch = arch_of(&p.runtime_id);
        for e in &p.engines {
            let mut available: Vec<String> = index
                .engines
                .iter()
                .filter(|x| {
                    x.kind == e.kind
                        && x.abi == e.abi
                        && x.os == "linux"
                        && Some(&x.arch) == arch.as_ref()
                })
                .map(|x| x.version.clone())
                .collect();
            available.sort_by(|a, b| crate::registry::compare_versions(b, a));
            available.dedup();
            let update = available
                .first()
                .filter(|newest| {
                    crate::registry::compare_versions(newest, &e.version)
                        == std::cmp::Ordering::Greater
                })
                .cloned();
            out.push(EngineUse {
                runtime_id: p.runtime_id.clone(),
                plugin_id: p.plugin_id.clone(),
                kind: e.kind.clone(),
                series: e.abi.clone(),
                version: e.version.clone(),
                update,
                available,
            });
        }
    }
    out
}

/// `GET /plugin-runtimes/engines`: the engines placed plugins run beside
/// themselves, and the versions waiting for them.
///
/// Nothing moves an engine on its own: a new Zigbee2MQTT restarts the Zigbee
/// network's software, so an admin chooses when.
pub async fn list_engines(
    State(state): State<AppState>,
    _: crate::auth_middleware::PluginsRead,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let store = store(&state);
    let placements = match store.all_placements() {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    if placements.iter().all(|p| p.engines.is_empty()) {
        return (StatusCode::OK, Json(json!({ "engines": [] }))).into_response();
    }
    let Some(reg) = state.registry.clone() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no plugin registry is configured",
        );
    };
    let index = match reg.index().await {
        Ok(i) => i,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("registry lookup failed: {e:#}"),
            )
        }
    };
    let runtimes = store.list().unwrap_or_default();
    let uses = engine_uses(
        |id| {
            runtimes
                .iter()
                .find(|r| r.runtime_id == id)
                .and_then(|r| r.arch.clone())
        },
        &placements,
        &index,
    );
    (StatusCode::OK, Json(json!({ "engines": uses }))).into_response()
}

#[derive(Debug, serde::Deserialize)]
pub struct UpdateEngineRequest {
    pub plugin_id: String,
    /// e.g. `zigbee2mqtt`.
    pub kind: String,
    /// The version to move to; the newest of its series when absent. An older
    /// one the index still lists is a way back.
    #[serde(default)]
    pub version: Option<String>,
}

/// `POST /plugin-runtimes/{id}/engines/update`: move one plugin's engine to
/// another version of its series.
///
/// The runtime fetches it, installs the plugin beside its running install with
/// the new engine and restarts it there; the install before stays, with its
/// engine, as the way back.
pub async fn update_engine(
    State(state): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Path(id): Path<String>,
    Json(req): Json<UpdateEngineRequest>,
) -> impl IntoResponse {
    if !feature_enabled(&state) {
        return err(StatusCode::NOT_FOUND, "plugin runtimes are disabled");
    }
    let Some(reg) = state.registry.clone() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "no plugin registry is configured",
        );
    };
    let store = store(&state);
    let Ok(Some(rec)) = store.get(&id) else {
        return err(StatusCode::NOT_FOUND, "unknown runtime");
    };
    let Some(arch) = rec.arch.as_deref() else {
        return err(
            StatusCode::CONFLICT,
            "this runtime has not said what it runs on yet; it does when it connects",
        );
    };
    let placement = match store.placements_for(&id) {
        Ok(list) => list.into_iter().find(|p| p.plugin_id == req.plugin_id),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")),
    };
    let Some(mut placement) = placement else {
        return err(
            StatusCode::NOT_FOUND,
            format!("{} is not on this runtime", req.plugin_id),
        );
    };
    let Some(at) = placement.engines.iter().position(|e| e.kind == req.kind) else {
        return err(
            StatusCode::NOT_FOUND,
            format!("{} runs no {} engine", req.plugin_id, req.kind),
        );
    };
    let series = placement.engines[at].abi.clone();
    let from = placement.engines[at].version.clone();
    let index = match reg.index().await {
        Ok(i) => i,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("registry lookup failed: {e:#}"),
            )
        }
    };
    let target = match &req.version {
        Some(v) => index.engine(&req.kind, v, arch).filter(|e| e.abi == series),
        None => index.newest_engine(&req.kind, &series, arch),
    };
    let Some(target) = target else {
        return err(
            StatusCode::NOT_FOUND,
            format!(
                "the registry lists no {} {} for {arch} in series {series}",
                req.kind,
                req.version.as_deref().unwrap_or("build")
            ),
        );
    };
    if target.version != from {
        placement.engines[at] = PlacedInterpreter {
            kind: target.kind.clone(),
            version: target.version.clone(),
            abi: target.abi.clone(),
            sha256: target.sha256.clone(),
        };
        if let Err(e) = store.place(&placement) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}"));
        }
        nudge_runtime(&state, &id);
        let e = crate::audit::entry_from_claims(&claims, "plugin_runtime.engine_updated")
            .with_target("plugin", req.plugin_id.clone());
        crate::audit::emit(&state, e).await;
        tracing::info!(
            runtime_id = %id, plugin_id = %req.plugin_id, kind = %req.kind,
            from = %from, to = %target.version,
            "Moved {}'s {} from {from} to {}, asked for by {}; runtime {id} fetches it and \
             restarts the plugin with it at its next check-in",
            req.plugin_id, req.kind, target.version, claims.sub
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "plugin_id": req.plugin_id,
            "kind": req.kind,
            "from": from,
            "version": target.version,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod interpreter_tests {
    /// A runtime's key is verified once and then known, until it changes.
    #[test]
    fn a_runtime_key_is_known_until_it_changes() {
        let key = hc_auth::api_key::generate().unwrap();
        let other = hc_auth::api_key::generate().unwrap();
        let id = format!("rt-test-{}", uuid::Uuid::new_v4());
        assert!(super::verified(&id, &key.full_token, &key.hash));
        assert!(
            super::verified(&id, &key.full_token, &key.hash),
            "known now"
        );
        assert!(!super::verified(&id, &other.full_token, &key.hash));
        // A Reset login: the old key no longer passes, from the cache or not.
        assert!(!super::verified(&id, &key.full_token, &other.hash));
        assert!(super::verified(&id, &other.full_token, &other.hash));
    }

    use super::*;
    use hc_state::plugin_runtime_store::PlacementRecord;

    fn placed(rt: &str, plugin: &str, python: Option<&str>) -> PlacementRecord {
        PlacementRecord {
            runtime_id: rt.into(),
            plugin_id: plugin.into(),
            package: String::new(),
            version: "0.1.0".into(),
            artifact_url: String::new(),
            sha256: String::new(),
            config: String::new(),
            placed_at: Utc::now(),
            interpreter: python.map(|v| PlacedInterpreter {
                kind: "python".into(),
                version: v.into(),
                abi: format!("cp{}", v.split('.').take(2).collect::<String>()),
                sha256: String::new(),
            }),
            engines: Vec::new(),
            topics: Vec::new(),
            contained: false,
            source: String::new(),
            publisher: String::new(),
            asks: None,
            uncontained_by: String::new(),
            uncontained_at: String::new(),
        }
    }

    fn index(newest_313: &str, eol: bool) -> crate::registry::RegistryIndex {
        serde_json::from_value(json!({
            "interpreters": [
                {"kind": "python", "version": "3.12.16", "abi": "cp312", "os": "linux",
                 "arch": "x86_64", "url": "i", "sha256": "1", "eol": eol},
                {"kind": "python", "version": newest_313, "abi": "cp313", "os": "linux",
                 "arch": "x86_64", "url": "i", "sha256": "2"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn an_engine_use_lists_what_it_can_move_to() {
        let mut p = placed("rt-a", "plugin.zigbee", None);
        p.engines = vec![PlacedInterpreter {
            kind: "zigbee2mqtt".into(),
            version: "2.14.4".into(),
            abi: "2".into(),
            sha256: String::new(),
        }];
        let index: crate::registry::RegistryIndex = serde_json::from_value(json!({
            "engines": [
                {"kind": "zigbee2mqtt", "version": "2.9.0", "abi": "2", "os": "linux", "arch": "x86_64", "url": "e", "sha256": "1"},
                {"kind": "zigbee2mqtt", "version": "2.14.4", "abi": "2", "os": "linux", "arch": "x86_64", "url": "e", "sha256": "2"},
                {"kind": "zigbee2mqtt", "version": "2.15.0", "abi": "2", "os": "linux", "arch": "x86_64", "url": "e", "sha256": "3"},
                {"kind": "zigbee2mqtt", "version": "2.16.0", "abi": "2", "os": "linux", "arch": "aarch64", "url": "e", "sha256": "4"},
                {"kind": "zigbee2mqtt", "version": "3.0.0", "abi": "3", "os": "linux", "arch": "x86_64", "url": "e", "sha256": "5"}
            ]
        }))
        .unwrap();
        let uses = engine_uses(|_| Some("x86_64".into()), &[p.clone()], &index);
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].update.as_deref(), Some("2.15.0"));
        assert_eq!(uses[0].available, vec!["2.15.0", "2.14.4", "2.9.0"]);
        // A runtime that has not said its CPU has nothing offered.
        let unknown = engine_uses(|_| None, &[p], &index);
        assert_eq!(unknown[0].update, None);
        assert!(unknown[0].available.is_empty());
    }

    #[test]
    fn uses_are_grouped_by_series_and_say_what_would_restart() {
        let placements = vec![
            placed("rt-a", "plugin.b", Some("3.13.17")),
            placed("rt-a", "plugin.a", Some("3.13.17")),
            placed("rt-a", "plugin.c", Some("3.12.16")),
            placed("rt-a", "plugin.old", None),
            placed("rt-b", "plugin.d", Some("3.13.17")),
        ];
        let uses = interpreter_uses("rt-a", Some("x86_64"), &placements, &index("3.13.18", true));
        assert_eq!(uses.len(), 2);
        assert_eq!(uses[0].series, "cp312");
        assert_eq!(uses[0].update, None);
        assert!(uses[0].eol);
        assert_eq!(uses[1].series, "cp313");
        assert_eq!(uses[1].versions, vec!["3.13.17"]);
        assert_eq!(uses[1].update.as_deref(), Some("3.13.18"));
        assert_eq!(uses[1].plugins, vec!["plugin.a", "plugin.b"]);
    }

    #[test]
    fn a_runtime_on_the_newest_patch_has_no_update() {
        let placements = vec![placed("rt-a", "plugin.a", Some("3.13.18"))];
        let uses = interpreter_uses(
            "rt-a",
            Some("x86_64"),
            &placements,
            &index("3.13.18", false),
        );
        assert_eq!(uses[0].update, None);
        // Before it has said what it runs on, nothing can be offered.
        let placements = vec![placed("rt-a", "plugin.a", Some("3.13.17"))];
        let uses = interpreter_uses("rt-a", None, &placements, &index("3.13.18", false));
        assert_eq!(uses[0].update, None);
    }
}

#[cfg(test)]
mod hosted_tests {
    use super::as_seen;

    fn rec(id: &str) -> crate::PluginRecord {
        serde_json::from_value(serde_json::json!({
            "plugin_id": id,
            "registered_at": "2026-11-16T00:00:00Z",
            "status": "active",
            "enabled": false,
        }))
        .expect("a minimal plugin record")
    }

    #[test]
    fn a_hosted_plugin_reads_as_turned_on_and_others_are_left_alone() {
        let hosted = ["plugin.mcp".to_string()].into_iter().collect();
        assert!(as_seen(&rec("plugin.mcp"), &hosted).enabled);
        assert!(!as_seen(&rec("plugin.hue"), &hosted).enabled);
    }
}
