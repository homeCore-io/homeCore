//! axum route handlers for all REST endpoints.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use hc_core::{device_naming, rooms, rule_resolver};
use hc_state::StateStore;
use hc_topic_map::canonical_device_type_name;
use hc_types::device::{with_command_change_metadata, DeviceChange, DeviceState};
use hc_types::rule::{Action, Condition, Rule, Scene, Trigger};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::audit;
use crate::auth_middleware::{
    AreasRead, AreasWrite, AuthUser, AutomationsRead, AutomationsWrite, DevicesCommand,
    DevicesRead, DevicesWrite, PluginsRead, PluginsWrite, ScenesRead, ScenesWrite,
};
use crate::group_store::RuleGroup;
use crate::managed_modes::{
    build_managed_rules, install_managed_rules, managed_rule_owner, remove_managed_rules,
    validate_definition,
};
use crate::mode_definition_store::{
    mode_definitions_path, CriteriaModeConfig, CriteriaOffBehavior, ModeDefinition,
    ModeDefinitionStore,
};
use crate::AppState;

fn mode_definition_store_for(state: &AppState) -> Option<ModeDefinitionStore> {
    state
        .modes_path
        .as_ref()
        .map(|path| ModeDefinitionStore::new(mode_definitions_path(path.as_ref())))
}

fn load_mode_definitions(state: &AppState) -> anyhow::Result<Vec<ModeDefinition>> {
    match mode_definition_store_for(state) {
        Some(store) => store.load(),
        None => Ok(Vec::new()),
    }
}

fn save_mode_definitions(state: &AppState, definitions: &[ModeDefinition]) -> anyhow::Result<()> {
    if let Some(store) = mode_definition_store_for(state) {
        store.save(definitions)?;
    }
    Ok(())
}

fn managed_rule_response(mode_id: &str, rule_id: Uuid) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": format!(
                "rule '{rule_id}' is managed by criteria-driven mode '{mode_id}' and cannot be edited directly"
            )
        })),
    )
        .into_response()
}

fn load_mode_definitions_response(
    state: &AppState,
) -> Result<Vec<ModeDefinition>, Box<axum::response::Response>> {
    load_mode_definitions(state).map_err(|e| {
        Box::new(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        )
    })
}

pub(crate) fn normalize_native_device_type(mut device: DeviceState) -> DeviceState {
    if let Some(device_type) = device.device_type.as_deref() {
        device.device_type = Some(canonical_device_type_name(device_type));
    }
    device
}

// ---------- Health ----------

pub async fn health(State(s): State<AppState>) -> impl IntoResponse {
    Json(hc_api_types::health::HealthResponse {
        status: "ok".into(),
        // Read from AppState rather than `env!()` so this reports the
        // binary crate's version (homecore), not the hosting handler
        // crate's version (hc-api). Production `main.rs` injects via
        // `with_homecore_version`. See HEALTH-VERSION-SOURCE-1.
        version: s.homecore_version.into(),
    })
}

// ---------- System versions ----------

/// `GET /system/versions` — bill-of-materials for the running install.
///
/// **Appliance install:** reads `/opt/homecore/versions.json` written by the
/// appliance build pipeline. The file records the exact `vX.Y.Z` of every
/// bundled component (core, SDK, 10 plugins, hc-web-leptos, hc-tui) plus
/// the appliance image's own version and build timestamp. See
/// `claude-notes/plans/component_versioning.md` Phase A for the writer.
/// Path follows the existing `/opt/homecore/` convention used by
/// `Dockerfile.core` for build-time-baked files (config defaults, UI bundle,
/// profile examples). Operator-mutable state lives separately under
/// `$HOMECORE_HOME` (`/homecore`).
///
/// **Non-appliance install:** falls back to `{"core": "<CARGO_PKG_VERSION>"}`
/// — the binary's own compile-time version, same source as `/health`.
///
/// Public (no auth required). Version info is not sensitive — it's the same
/// shape `/health` already exposes, just expanded for multi-component
/// reporting. Public access also lets the login screen and pre-auth client
/// version-check (CLIENT-VER-1, planned 0.1.3) consume it.
pub async fn system_versions(State(s): State<AppState>) -> impl IntoResponse {
    const VERSIONS_PATH: &str = "/opt/homecore/versions.json";

    // Try the appliance-written file. If it exists and parses as JSON,
    // return it verbatim — the appliance build pipeline owns the schema.
    if let Ok(bytes) = std::fs::read(VERSIONS_PATH) {
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            return Json(json);
        }
        // File exists but isn't valid JSON — fall through to the binary's
        // own version rather than 500-ing. Operator can fix the file.
        tracing::warn!(
            path = VERSIONS_PATH,
            "{VERSIONS_PATH} is there but is not valid JSON, so GET /system/versions reports \
             only homeCore's own version; fix or remove the file"
        );
    }

    // Fallback: report the binary crate's version (injected via
    // `with_homecore_version`) rather than `env!(CARGO_PKG_VERSION)`
    // which would resolve to hc-api's version. See
    // HEALTH-VERSION-SOURCE-1.
    Json(serde_json::json!({
        "core": s.homecore_version,
    }))
}

// ---------- System status ----------

// ---------- Log Level ----------

pub async fn get_log_level(State(s): State<AppState>) -> impl IntoResponse {
    match &s.log_level_handle {
        Some(handle) => {
            let level = handle.current_level();
            (StatusCode::OK, Json(json!({ "level": level }))).into_response()
        }
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "dynamic log level not available" })),
        )
            .into_response(),
    }
}

pub async fn set_log_level(
    State(s): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(ref handle) = s.log_level_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "dynamic log level not available" })),
        )
            .into_response();
    };
    let Some(level) = body["level"].as_str() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing 'level' field" })),
        )
            .into_response();
    };
    match handle.set_level(level) {
        Ok(()) => {
            tracing::info!(
                level,
                user = %claims.sub,
                "homeCore's log level is now {level}, set by {} through the API; it lasts until \
                 homeCore restarts",
                claims.sub
            );
            (StatusCode::OK, Json(json!({ "ok": true, "level": level }))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

pub async fn battery_settings(State(s): State<AppState>) -> impl IntoResponse {
    let cfg = s
        .battery_config
        .as_ref()
        .map(|tx| tx.borrow().clone())
        .unwrap_or_default();
    Json(json!({
        "threshold_pct": cfg.threshold_pct,
        "recover_band_pct": cfg.recover_band_pct,
        "notify_channel": cfg.notify_channel,
        "notify_on_recovered": cfg.notify_on_recovered,
    }))
}

/// `GET /system/vocabulary-check` — automations, scenes and devices checked
/// against what the devices take and the shared vocabulary. Report only:
/// it changes nothing. See `hc_core::vocabulary_check`.
pub async fn vocabulary_check(
    State(s): State<AppState>,
    _: DevicesRead,
    _: AutomationsRead,
) -> impl IntoResponse {
    let fail = |e: anyhow::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response()
    };
    let devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    let schemas: HashMap<String, hc_types::DeviceSchema> = match s.store.list_device_schemas().await
    {
        Ok(list) => list.into_iter().collect(),
        Err(e) => return fail(e),
    };
    let scenes = match s.store.list_scenes().await {
        Ok(sc) => sc,
        Err(e) => return fail(e),
    };
    let rules = match &s.source_rules_handle {
        Some(rh) => rh.read().await.clone(),
        None => Vec::new(),
    };
    let conversions = s.unit_conversions.list();
    let findings = hc_core::vocabulary_check::check(&hc_core::vocabulary_check::Inputs {
        devices: &devices,
        schemas: &schemas,
        rules: &rules,
        scenes: &scenes,
        conversions: &conversions,
    });
    let count = |sev| findings.iter().filter(|f| f.severity == sev).count();
    use hc_core::vocabulary_check::Severity;
    Json(json!({
        "summary": {
            "broken": count(Severity::Broken),
            "undeclared": count(Severity::Undeclared),
            "rename": count(Severity::Rename),
            "unit": count(Severity::Unit),
        },
        "findings": findings,
        // What core converted to °C as it arrived: the diagnostic behind
        // the "arrives in °F" findings.
        "conversions": conversions,
    }))
    .into_response()
}

pub async fn system_status(State(s): State<AppState>) -> impl IntoResponse {
    let uptime_secs = (chrono::Utc::now() - s.started_at).num_seconds().max(0);

    let (rules_total, rules_enabled) = if let Some(rh) = &s.rules_handle {
        let rules = rh.read().await;
        let total = rules.len();
        let enabled = rules.iter().filter(|r| r.enabled).count();
        (total, enabled)
    } else {
        (0, 0)
    };

    let devices_total = s.store.device_count();

    let plugins_active = {
        let map = s.plugins.read().await;
        map.values().filter(|p| p.status == "active").count()
    };

    let (state_db_bytes, history_db_bytes) = if let Some(bp) = &s.backup_paths {
        let state_sz = std::fs::metadata(&bp.state_db_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let hist_sz = std::fs::metadata(&bp.history_db_path)
            .map(|m| m.len())
            .unwrap_or(0);
        (state_sz, hist_sz)
    } else {
        (0, 0)
    };

    // When this house was last backed up.
    //
    // Read back out of the audit log rather than kept as a second copy: the
    // backup handler already records `system.backup_created`, and a dedicated
    // counter beside it would be one more thing that can disagree with the
    // trail. `event_type` is indexed and the query is ordered `ts DESC`, so
    // this is a single indexed lookup on a status endpoint that is polled.
    //
    // `null` therefore means "no backup recorded", not "never backed up" —
    // the audit log is pruned to `[auth] audit_retention_days` (365 by
    // default), so a backup older than that window is gone from it. Clients
    // must not word this as "never".
    let last_backup_at = match s
        .store
        .query_audit(&hc_state::AuditQuery {
            event_type: Some("system.backup_created".to_string()),
            limit: 1,
            ..Default::default()
        })
        .await
    {
        Ok(rows) => rows.first().map(|e| e.ts),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Could not read when the last backup was made from the audit log ({e}); the \
                 system status reports none"
            );
            None
        }
    };

    // The machine's side of it: memory homeCore holds, room on the disk its
    // data is on, how much of that the kept backups take, and the address to
    // reach it at. Each is null where the system won't say.
    let (disk, backups_bytes) = match &s.backup_paths {
        Some(bp) => {
            let path = bp.state_db_path.clone();
            let kept_dir = bp.kept.as_ref().map(|k| k.dir.clone());
            tokio::task::spawn_blocking(move || {
                (
                    crate::host_stats::disk(&path),
                    kept_dir.map(|d| crate::host_stats::dir_bytes(&d)),
                )
            })
            .await
            .unwrap_or((None, None))
        }
        None => (None, None),
    };

    Json(json!({
        // Read from AppState rather than `env!()` so this reports the
        // binary crate's version (homecore), not hc-api's. See
        // HEALTH-VERSION-SOURCE-1.
        "version":           s.homecore_version,
        "uptime_seconds":    uptime_secs,
        "started_at":        s.started_at,
        "rules_total":       rules_total,
        "rules_enabled":     rules_enabled,
        "devices_total":     devices_total,
        "plugins_active":    plugins_active,
        "state_db_bytes":    state_db_bytes,
        "history_db_bytes":  history_db_bytes,
        // Days of device history kept; 0 keeps all of it.
        "history_retention_days": s.history_retention_days,
        "timezone":          hc_time::configured_tz().to_string(),
        "temperature_unit":  hc_core::household::temperature_unit(),
        "last_backup_at":    last_backup_at,
        // Resident memory now, and a note of it every five minutes for a day.
        "memory_bytes":      crate::host_stats::memory_bytes(),
        "memory_history":    crate::host_stats::memory_history(),
        // The disk the data lives on: {total_bytes, free_bytes}.
        "disk":              disk,
        // What the backups homeCore keeps by itself take on that disk.
        "backups_bytes":     backups_bytes,
        // The address another device on the network reaches this machine at.
        "lan_address":       crate::host_stats::lan_address(),
    }))
}

#[derive(Deserialize)]
pub struct PortCheckQuery {
    pub port: u16,
}

/// `GET /api/v1/system/port-check?port=N`
///
/// Whether a port can be listened on, asked before a port setting is saved:
/// a port that is taken would only be found out at the next start, which then
/// fails. A port homeCore itself is listening on reads as taken; the app only
/// asks about a value that differs from the one in use. Admin-only.
pub async fn port_check(
    AuthUser(claims): AuthUser,
    Query(q): Query<PortCheckQuery>,
) -> impl IntoResponse {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }
    if q.port == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "port must be between 1 and 65535" })),
        )
            .into_response();
    }
    let host = std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
    let port = q.port;
    let result = tokio::task::spawn_blocking(move || crate::host_stats::port_free(host, port))
        .await
        .unwrap_or_else(|e| Err(format!("the check did not finish: {e}")));
    Json(json!({
        "port": q.port,
        "free": result.is_ok(),
        "reason": result.err(),
    }))
    .into_response()
}

// ---------- WebSocket connections (OPS-1 piece 3) ----------

/// `GET /api/v1/ws/connections` — list every live WebSocket connection
/// (events_stream + logs_stream). Admin-only. Surfaces during reconnect-
/// storm investigations to distinguish "one looping client" from "many
/// churning clients" — exactly the question that took ~30 min to answer
/// manually during the 0.1.2 deploy debugging.
///
/// Sorted newest-connection-first so an operator scrolling sees the
/// freshly-spawned ones at the top.
pub async fn list_ws_connections(
    State(s): State<AppState>,
    Extension(claims): Extension<hc_auth::Claims>,
) -> impl IntoResponse {
    // `is_admin`, never `claims.role`: an API key's role is a decorative
    // Admin, so a role check let any key (a display's included) list every
    // open connection with its address and user.
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "admin role required"})),
        )
            .into_response();
    }
    let list = crate::ws::snapshot_connections(&s.ws_connections);
    Json(json!({
        "count": list.len(),
        "connections": list,
    }))
    .into_response()
}

// ---------- Devices ----------

#[derive(Deserialize, Default)]
pub struct DeviceListQuery {
    #[serde(default)]
    pub include_schema: bool,
    /// Optional device type filter (e.g. `media_player`).
    pub device_type: Option<String>,
    /// Maximum number of devices to return (default: all).
    pub limit: Option<usize>,
    /// Number of devices to skip before returning results (default: 0).
    pub offset: Option<usize>,
}

pub async fn list_devices(
    State(s): State<AppState>,
    _: DevicesRead,
    Query(params): Query<DeviceListQuery>,
) -> impl IntoResponse {
    let wanted_type = params
        .device_type
        .as_deref()
        .map(canonical_device_type_name);
    let all_devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                HeaderMap::new(),
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let filtered: Vec<_> = all_devices
        .into_iter()
        .map(normalize_native_device_type)
        .filter(|device| {
            wanted_type
                .as_deref()
                .map(|wanted| device.device_type.as_deref() == Some(wanted))
                .unwrap_or(true)
        })
        .collect();

    let total = filtered.len();
    let offset = params.offset.unwrap_or(0);
    let page: Vec<_> = filtered
        .into_iter()
        .skip(offset)
        .take(params.limit.unwrap_or(usize::MAX))
        .collect();

    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&total.to_string()) {
        headers.insert("X-Total-Count", v);
    }

    // Serialized straight from the structs: a `json!` Value in between was a
    // second copy of the whole list, about half the time of this request.
    if !params.include_schema {
        return (StatusCode::OK, headers, Json(page)).into_response();
    }

    let schemas = match s.store.list_device_schemas().await {
        Ok(list) => list.into_iter().collect::<HashMap<_, _>>(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                HeaderMap::new(),
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let out = with_schemas(page, &schemas);
    (StatusCode::OK, headers, Json(out)).into_response()
}

/// A device as `GET /devices?include_schema=true` and the event stream's
/// snapshot show it: the device's own fields plus `schema` (or `null`).
#[derive(serde::Serialize)]
pub(crate) struct DeviceWithSchema {
    #[serde(flatten)]
    device: DeviceState,
    schema: Option<hc_types::DeviceSchema>,
}

/// Each device with its schema, from one read of all schemas.
pub(crate) fn with_schemas(
    devices: Vec<DeviceState>,
    schemas: &HashMap<String, hc_types::DeviceSchema>,
) -> Vec<DeviceWithSchema> {
    devices
        .into_iter()
        .map(|device| {
            let schema = schemas.get(&device.device_id).cloned().map(|mut schema| {
                schema.fill_primary(device.device_type.as_deref());
                schema
            });
            DeviceWithSchema { device, schema }
        })
        .collect()
}

/// The 400 for an id that can't be a device: device ids are
/// `<instance>.<local id>`. Every route that takes one in its path says so
/// the same way ([`DeviceIdPath`]); a valid id no device has stays 404.
pub(crate) fn not_a_device_id(id: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": format!("{id:?} is not a device id: device ids are <instance>.<local id>")
        })),
    )
        .into_response()
}

/// A device id from the path (`/devices/{id}`…), refused with
/// [`not_a_device_id`] when it isn't `<instance>.<local id>`. Put it after
/// the scope guard, so an unauthenticated caller gets 401, not 400.
pub struct DeviceIdPath(pub String);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for DeviceIdPath {
    type Rejection = axum::response::Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(id) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        if hc_types::device_id::split(&id).is_none() {
            return Err(not_a_device_id(&id));
        }
        Ok(DeviceIdPath(id))
    }
}

pub async fn get_device(
    State(s): State<AppState>,
    _: DevicesRead,
    DeviceIdPath(id): DeviceIdPath,
) -> impl IntoResponse {
    match s.store.get_device(&id).await {
        Ok(Some(device)) => (
            StatusCode::OK,
            Json(json!(normalize_native_device_type(device))),
        ),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "device not found" })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// Attribute keys a plugin may publish artwork under, in preference order.
///
/// `art_url` is the canonical media-contract name; `media_image_url` is what
/// hc-sonos has published all along. Both are accepted so the plugin needs no
/// change and new plugins get a name that reads right.
const ART_URL_KEYS: [&str; 2] = ["art_url", "media_image_url"];

/// Artwork is fetched from devices on the LAN, which is fast; a stuck speaker
/// must not tie up a connection.
const ART_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// Album art is a few hundred KB at most. The cap stops a misbehaving or
/// impersonated device from streaming us something enormous.
const ART_MAX_BYTES: usize = 8 * 1024 * 1024;

/// `GET /devices/:id/media/art` — proxies a media player's artwork.
///
/// Plugins publish artwork as an absolute URL pointing at the device itself
/// (hc-sonos gives `http://192.168.1.28:1400/getaa?...`, the speaker's own LAN
/// address). A browser usually cannot load that: it is unreachable from outside
/// the LAN, and on an HTTPS page it is blocked outright as mixed content. So the
/// art is published but unusable by the very frontends it exists for.
///
/// Core fetches it server-side and streams it back same-origin, which settles
/// mixed content, remote access and CORS in one move.
///
/// **Why this is not an SSRF gadget:** the URL is read from *the device's own
/// state*, never from the caller. A client can only ask us to fetch a URL that a
/// plugin already published for that device. The scheme check below is a
/// belt-and-braces guard against a compromised plugin publishing `file://` or
/// similar.
pub async fn device_media_art(
    State(s): State<AppState>,
    _: DevicesRead,
    DeviceIdPath(id): DeviceIdPath,
) -> axum::response::Response {
    let err = |code: StatusCode, msg: &str| -> axum::response::Response {
        (code, Json(json!({ "error": msg }))).into_response()
    };

    let device = match s.store.get_device(&id).await {
        Ok(Some(d)) => d,
        Ok(None) => return err(StatusCode::NOT_FOUND, "device not found"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let Some(url) = ART_URL_KEYS
        .iter()
        .find_map(|k| device.attributes.get(*k).and_then(Value::as_str))
        .filter(|u| !u.is_empty())
    else {
        // Nothing playing, or a track with no artwork. Not an error — the UI
        // simply falls back to a placeholder.
        return err(StatusCode::NOT_FOUND, "no artwork for this device");
    };

    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(_) => {
            return err(
                StatusCode::BAD_GATEWAY,
                "device published an unusable art url",
            )
        }
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return err(StatusCode::BAD_GATEWAY, "art url scheme not allowed");
    }

    let client = match reqwest::Client::builder().timeout(ART_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let upstream = match client.get(parsed).send().await {
        Ok(r) => r,
        Err(_) => {
            return err(
                StatusCode::BAD_GATEWAY,
                "could not reach the device for artwork",
            )
        }
    };
    if !upstream.status().is_success() {
        return err(StatusCode::BAD_GATEWAY, "device returned no artwork");
    }

    // Trust the upstream's type only if it actually claims to be an image;
    // otherwise a compromised device could have us serve HTML or a script under
    // our own origin.
    let content_type = upstream
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|t| t.starts_with("image/"))
        .unwrap_or("image/jpeg")
        .to_string();

    let bytes = match upstream.bytes().await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::BAD_GATEWAY, "artwork download failed"),
    };
    if bytes.len() > ART_MAX_BYTES {
        return err(StatusCode::BAD_GATEWAY, "artwork too large");
    }

    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        headers.insert(axum::http::header::CONTENT_TYPE, v);
    }
    // Art changes with the track, so this must not be cached for long — but a
    // wall panel re-rendering the now-playing card should not refetch every
    // frame either.
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=60"),
    );
    // Never let a proxied blob be sniffed into something executable.
    headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    (StatusCode::OK, headers, bytes).into_response()
}

pub async fn get_device_schema(
    State(s): State<AppState>,
    _: DevicesRead,
    DeviceIdPath(id): DeviceIdPath,
) -> impl IntoResponse {
    match s.store.get_device_schema(&id).await {
        Ok(Some(mut schema)) => {
            // Which readings the device is *for*, ranked. Derived here rather
            // than in each plugin: the device's own type already says what it
            // is, so a temperature sensor leads with temperature without any
            // plugin declaring it, and every client gets the same answer
            // instead of keeping its own table.
            let device_type = s
                .store
                .get_device(&id)
                .await
                .ok()
                .flatten()
                .and_then(|d| d.device_type);
            schema.fill_primary(device_type.as_deref());
            (StatusCode::OK, Json(json!(schema)))
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "schema not found" })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

pub async fn command_device(
    State(s): State<AppState>,
    DevicesCommand(claims): DevicesCommand,
    DeviceIdPath(id): DeviceIdPath,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    // A command is a JSON object: an attribute write or `{"action": …}`.
    // Anything else (`"on"`, `42`, a list) used to be answered "accepted"
    // and published as it was, with no command id to answer it by; no plugin
    // can act on it, so moments later it was reported as a command the
    // plugin never confirmed.
    if !body.is_object() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "a command is a JSON object, such as {\"on\": true} or {\"action\": \"start\"}"
            })),
        );
    }
    // A command to a device homeCore doesn't know went out on MQTT anyway and
    // answered "accepted", so a mistyped id looked like it worked. The spec
    // has always said 404. An id that can't be a device at all is 400
    // (`DeviceIdPath`).
    let device = match s.store.get_device(&id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("no device {id}") })),
            )
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
        }
    };
    // A device action its plugin keeps for admins (installing firmware).
    if let Err(no) = crate::device_action_roles::may_command(&s, &claims, &id, &body).await {
        return no;
    }
    // The id the command, the state change it causes and anything that
    // follows from it carry in the event log, so a caller can follow it.
    let correlation_id = Uuid::new_v4().to_string();
    let change = DeviceChange::homecore("api")
        .with_actor(Some(claims.uid), Some(claims.sub))
        .with_correlation_id(Some(correlation_id.clone()));
    if let Err(e) = publish_device_command(&s, &id, body, change).await {
        return (command_status(&e), Json(json!({ "error": e.to_string() })));
    }

    let mut out = json!({ "status": "accepted", "correlation_id": correlation_id });
    if let Some(warning) = command_warning(&s, &device) {
        out["warning"] = json!(warning);
    }
    (StatusCode::ACCEPTED, Json(out))
}

/// Why a command to `device` may not work, said at once to whoever sent it:
/// its plugin isn't well (see `hc_core::plugin_health`). `None` when it is,
/// or when the device isn't a plugin's.
fn command_warning(s: &AppState, device: &hc_types::device::DeviceState) -> Option<String> {
    let alerts = s.alerts.as_ref()?;
    let health = alerts.plugin_health(&device.plugin_id);
    let problem = health.failing().or(health.problems.first())?;
    let how = match health.state {
        hc_core::plugin_health::HealthState::Failing => "can't act on it",
        _ => "may not act on it",
    };
    Some(format!(
        "sent, but {} {how}: {}",
        hc_core::alerts::plugin_name(&device.plugin_id),
        problem.message
    ))
}

/// Hold a command for confirmation before it goes (see
/// `hc_core::command_confirm`): one nothing acts on is announced as
/// `device_command_unconfirmed` and counts against its plugin's health.
/// Every path that commands a device calls this: the API, scenes, room
/// lights, alert actions, rotations. `CommandConfirm` decides whether it is
/// one it can expect to see answered (not the Matter controller's, not one
/// that changes nothing core can see on a plugin that never answers).
/// `stamped` is the payload as it goes out (with its `_hc.command_id`).
pub(crate) async fn track_command(
    s: &AppState,
    device_id: &str,
    body: &Value,
    change: &DeviceChange,
    stamped: &Value,
) {
    let Some(alerts) = &s.alerts else { return };
    let Ok(Some(device)) = s.store.get_device(device_id).await else {
        return;
    };
    let sent = hc_core::command_confirm::Sent {
        device_id: device_id.to_string(),
        device_name: Some(device.effective_name().to_string()),
        plugin_id: device.plugin_id.clone(),
        command: body.clone(),
        source: change.source.clone().unwrap_or_else(|| "api".into()),
        source_id: change.actor_id.clone(),
        correlation_id: change.correlation_id.clone(),
        command_id: hc_types::device::command_id(stamped).map(str::to_string),
    };
    // Nobody waits on the answer here; the event and health carry it.
    let _ = alerts.commands().track(sent, Some(&device.attributes));
}

/// The status for a device command that wasn't sent: 503 while homeCore
/// isn't connected to its broker (try again shortly), 500 otherwise.
pub(crate) fn command_status(e: &anyhow::Error) -> StatusCode {
    if e.downcast_ref::<hc_mqtt_client::BrokerUnavailable>()
        .is_some()
    {
        StatusCode::SERVICE_UNAVAILABLE
    } else if e.downcast_ref::<hc_mqtt_client::DeviceLeaving>().is_some() {
        StatusCode::CONFLICT
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

pub(crate) async fn publish_device_command(
    s: &AppState,
    device_id: &str,
    body: Value,
    change: DeviceChange,
) -> anyhow::Result<()> {
    // A device on its way out takes homeCore's own off and nothing else, so
    // whatever controls it cannot turn it back on before it is gone. The
    // publish refuses it too; asked here first so it is not held for a
    // confirmation that cannot come.
    if s.publish.as_ref().is_some_and(|ph| ph.leaving(device_id)) {
        tracing::info!(
            device_id,
            "A command to {device_id} was not sent: the device is being deleted and was just \
             turned off for that. Whoever sent it is told (409)"
        );
        return Err(hc_mqtt_client::DeviceLeaving(device_id.to_string()).into());
    }
    send_device_command(s, device_id, body, change, false).await
}

/// [`publish_device_command`] without the check for a device being deleted:
/// for the off that the delete itself sends.
pub(crate) async fn publish_device_command_held(
    s: &AppState,
    device_id: &str,
    body: Value,
    change: DeviceChange,
) -> anyhow::Result<()> {
    send_device_command(s, device_id, body, change, true).await
}

async fn send_device_command(
    s: &AppState,
    device_id: &str,
    body: Value,
    change: DeviceChange,
    held: bool,
) -> anyhow::Result<()> {
    let topic = hc_types::device_id::device_topic(device_id, "cmd").ok_or_else(|| {
        anyhow::anyhow!("{device_id:?} is not a device id: device ids are <instance>.<local id>")
    })?;
    // Before it is tracked: one that can't be sent fails now, and isn't
    // held against the plugin as a command it never answered.
    if let Some(ph) = &s.publish {
        ph.wait_connected().await?;
    }
    let stamped = with_command_change_metadata(body.clone(), &change);
    track_command(s, device_id, &body, &change, &stamped).await;
    let body = stamped;
    let payload = serde_json::to_vec(&body)?;

    if let Some(ph) = &s.publish {
        if held {
            ph.publish_command_held(device_id, payload.clone()).await?;
        } else {
            ph.publish_command(device_id, payload.clone()).await?;
        }
    }

    let ev = hc_types::event::Event::MqttMessage {
        timestamp: chrono::Utc::now(),
        topic,
        payload,
        retain: false,
    };
    let _ = s.event_bus.publish(ev);

    Ok(())
}

pub async fn update_device(
    State(s): State<AppState>,
    _: DevicesWrite,
    DeviceIdPath(id): DeviceIdPath,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    match s.store.get_device(&id).await {
        Ok(Some(mut device)) => {
            let all_devices = match s.store.list_devices().await {
                Ok(devices) => devices,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                        .into_response();
                }
            };

            // Whether the device counts toward security: `true`/`false` pin
            // the choice, null hands it back to the device's type. Anything
            // else is a mistake worth saying so about, not quietly ignoring.
            // Checked first, so a bad value changes nothing — not even a room
            // an `area` in the same body would have made.
            if let Some(security) = body.get("security") {
                device.security = match security {
                    Value::Null => None,
                    Value::Bool(b) => Some(*b),
                    _ => {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(json!({ "error": "security must be true, false or null" })),
                        )
                            .into_response();
                    }
                };
            }
            // `name`/`area` name the *user's* intent, so they set the override —
            // never the plugin-delivered value, which registration overwrites on
            // every restart (a rename written to `device.name` silently reverted).
            // Null, or an empty string, clears the override and hands the device
            // back to whatever the bridge calls it.
            if let Some(name) = body.get("name") {
                if name.is_null() {
                    device.name_override = None;
                } else if let Some(value) = name.as_str() {
                    let trimmed = value.trim();
                    device.name_override = if trimmed.is_empty() || trimmed == device.name {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                } else {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({ "error": "name must be a string or null" })),
                    )
                        .into_response();
                }
            }
            if let Some(status_icon) = body.get("status_icon") {
                if status_icon.is_null() {
                    device.status_icon = None;
                } else if let Some(value) = status_icon.as_str() {
                    let trimmed = value.trim();
                    device.status_icon = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                } else {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({ "error": "status_icon must be a string or null" })),
                    )
                        .into_response();
                }
            }
            if let Some(area) = body.get("area") {
                // A room typed that the house does not have is made, with the
                // person's spelling — "TV Room", not `tv_room`.
                let requested = match area.as_str() {
                    Some(typed) => {
                        match rooms::place_typed(&s.store, Some(&s.event_bus), typed).await {
                            Ok(slug) => slug,
                            Err(e) => {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({ "error": e.to_string() })),
                                )
                                    .into_response();
                            }
                        }
                    }
                    None => None,
                };
                // Same contract as `name`: setting the area the plugin already
                // reports is not an override, it is agreement — so don't pin it.
                device.area_override = match requested {
                    Some(a) if Some(a.as_str()) == device.area.as_deref() => None,
                    other => other,
                };
            }
            if let Some(ui_hint) = body.get("ui_hint") {
                if ui_hint.is_null() {
                    device.ui_hint = None;
                } else if let Some(value) = ui_hint.as_str() {
                    let trimmed = value.trim();
                    device.ui_hint = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
            }
            // **The engravings, when the wall is wrong about them.**
            //
            // A keypad's button names arrive from the bridge and arrive again
            // on every re-registration, so a rename written where the plugin
            // publishes would be wiped the next time it reconnected. This is
            // the field registration never touches — the same contract
            // `name_override` has, for the same reason.
            //
            // Null clears the lot; an empty or blank name for one button
            // removes just that entry, which is how a single button goes back
            // to whatever the bridge calls it.
            if let Some(names) = body.get("button_names") {
                if names.is_null() {
                    device.button_names = None;
                } else if let Some(map) = names.as_object() {
                    let mut kept: std::collections::HashMap<String, String> =
                        device.button_names.clone().unwrap_or_default();
                    for (button, value) in map {
                        match value.as_str().map(str::trim) {
                            Some(name) if !name.is_empty() => {
                                kept.insert(button.clone(), name.to_string());
                            }
                            _ => {
                                kept.remove(button);
                            }
                        }
                    }
                    device.button_names = if kept.is_empty() { None } else { Some(kept) };
                }
            }
            if let Some(canonical_name) = body.get("canonical_name") {
                if canonical_name.is_null() {
                    device.canonical_name = None;
                } else if let Some(value) = canonical_name.as_str() {
                    match device_naming::validate_or_generate_canonical_name(
                        &device,
                        &all_devices,
                        Some(value),
                    ) {
                        Ok(name) => device.canonical_name = Some(name),
                        Err(e) => {
                            return (
                                StatusCode::UNPROCESSABLE_ENTITY,
                                Json(json!({ "error": e.to_string() })),
                            )
                                .into_response();
                        }
                    }
                } else {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({ "error": "canonical_name must be a string or null" })),
                    )
                        .into_response();
                }
            }

            if device.canonical_name.is_none() {
                match device_naming::validate_or_generate_canonical_name(
                    &device,
                    &all_devices,
                    None,
                ) {
                    Ok(name) => device.canonical_name = Some(name),
                    Err(e) => {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(json!({ "error": e.to_string() })),
                        )
                            .into_response();
                    }
                }
            }
            // Only the fields this request named are written, onto the
            // device as it stands in the store now. `device` was read before
            // the awaits above (making a room, listing every device); written
            // back whole, it undid a state report that arrived in between, so
            // a lamp renamed just as it went off showed on until its next
            // report.
            let named = |key: &str| body.get(key).is_some();
            let (security, name, status_icon, area, ui_hint, button_names, canonical_name) = (
                named("security"),
                named("name"),
                named("status_icon"),
                named("area"),
                named("ui_hint"),
                named("button_names"),
                named("canonical_name"),
            );
            let edited = device;
            let change = move |current: &mut DeviceState| {
                if security {
                    current.security = edited.security;
                }
                if name {
                    current.name_override = edited.name_override.clone();
                }
                if status_icon {
                    current.status_icon = edited.status_icon.clone();
                }
                if area {
                    current.area_override = edited.area_override.clone();
                }
                if ui_hint {
                    current.ui_hint = edited.ui_hint.clone();
                }
                if button_names {
                    current.button_names = edited.button_names.clone();
                }
                if canonical_name || current.canonical_name.is_none() {
                    current.canonical_name = edited.canonical_name.clone();
                }
            };
            match s.store.update_device(&id, change).await {
                Ok(Some(device)) => (StatusCode::OK, Json(json!(device))),
                Ok(None) => (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "device not found" })),
                ),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                ),
            }
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "device not found" })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
    .into_response()
}

/// A plugin's device someone removes would be back the next time its plugin
/// reported it, history and all: remember it, so it stays gone until brought
/// back (`DELETE /devices/removed/{id}`). homeCore's own devices — helpers,
/// modes — aren't reported by anything, so need no remembering.
async fn remember_removed(s: &AppState, before: &[DeviceState], id: &str) {
    let Some(d) = before.iter().find(|d| d.device_id == id) else {
        return;
    };
    if d.plugin_id.starts_with("core.") {
        return;
    }
    let f = hc_state::device_store::ForgottenDevice {
        device_id: d.device_id.clone(),
        plugin_id: d.plugin_id.clone(),
        name: d.effective_name().to_string(),
        removed_at: chrono::Utc::now(),
        uninstalled: false,
    };
    if let Err(e) = s.store.forget_device(f).await {
        tracing::warn!(
            device_id = %id,
            plugin_id = %d.plugin_id,
            error = %e,
            "Could not remember that device {id} was removed ({e}); the next time {} reports \
             it, it comes back",
            d.plugin_id
        );
    }
}

/// `GET /api/v1/devices/removed` — plugin devices kept out, newest first.
pub async fn list_removed_devices(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    match s.store.list_forgotten().await {
        Ok(list) => Json(json!(list)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `DELETE /api/v1/devices/removed/{id}` — stop keeping a removed device
/// out: it comes back the next time its plugin reports it, history and all.
pub async fn bring_back_device(
    State(s): State<AppState>,
    _: DevicesWrite,
    DeviceIdPath(id): DeviceIdPath,
) -> impl IntoResponse {
    match s.store.unforget_device(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no removed device by that id" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// The modes homeCore defines itself (day and night): they can't be deleted,
/// here or under `/modes`.
fn is_built_in_mode(id: &str) -> bool {
    matches!(
        id,
        hc_core::mode_manager::MODE_NIGHT_ID | hc_core::mode_manager::MODE_DAY_ID
    )
}

/// The answer to deleting a built-in mode as a device.
///
/// `DELETE /modes/{id}` has always refused these, but `DELETE /devices/{id}`
/// took them: the mode's device went, every automation naming it was turned
/// off, and the mode itself stayed in the modes file with nothing to show it.
fn built_in_mode_refusal(id: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": format!("{id} is a built-in mode and cannot be deleted")
        })),
    )
        .into_response()
}

/// A mode a person made, deleted as a device: its entry in the modes file
/// and its definition go too, as they do under `DELETE /modes/{id}`.
///
/// Only the device went before, so the mode came back at the next start (or
/// the next change to the modes file) with nothing having asked for it.
async fn forget_mode_deleted_as_device(s: &AppState, id: &str) {
    if !hc_core::core_ids::is_core_kind(id, hc_core::mode_manager::MODE_PREFIX) {
        return;
    }
    if let Some(path) = s.modes_path.as_ref() {
        if let Err(e) = hc_core::mode_manager::remove_mode_if_listed(path, id) {
            tracing::warn!(mode_id = %id, error = %e, "Deleted mode {id} as a device, but could not take it out of {} ({e}); if it is listed there it comes back at the next start. Delete it again from Modes", path.display());
        }
    }
    let mut definitions = match load_mode_definitions(s) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(mode_id = %id, error = %e, "Deleted mode {id} as a device, but the mode definitions could not be read ({e}); a schedule made for it may be left behind");
            return;
        }
    };
    let Some(pos) = definitions.iter().position(|d| d.mode_id == id) else {
        return;
    };
    let definition = definitions.remove(pos);
    if let Err(e) = remove_managed_rules(s, &definition.generated_rule_ids).await {
        tracing::warn!(mode_id = %id, error = %e, "Deleted mode {id} as a device, but the automations made for its schedule could not be removed ({e}); remove them from Automations");
    }
    if let Err(e) = save_mode_definitions(s, &definitions) {
        tracing::warn!(mode_id = %id, error = %e, "Deleted mode {id} as a device, but its definition could not be removed ({e}); delete it again from Modes");
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteDeviceQuery {
    /// Delete it even when a switch a plugin controls could not be turned
    /// off first (see `delete_safely`).
    #[serde(default)]
    pub may_stay_on: bool,
}

pub async fn delete_device(
    State(s): State<AppState>,
    DevicesWrite(claims): DevicesWrite,
    DeviceIdPath(id): DeviceIdPath,
    Query(ack): Query<DeleteDeviceQuery>,
) -> impl IntoResponse {
    if is_built_in_mode(&id) {
        return built_in_mode_refusal(&id);
    }
    let devices_before_delete = match s.store.list_devices().await {
        Ok(devices) => devices,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    // The plugins whose own settings name it, asked while it still exists.
    let named_by = if devices_before_delete.iter().any(|d| d.device_id == id) {
        crate::device_replace::plugins_naming(&s, std::slice::from_ref(&id)).await
    } else {
        Vec::new()
    };
    // A switch a plugin controls is turned off first, and takes no other
    // command from here until it is gone.
    let leaving = devices_before_delete.iter().find(|d| d.device_id == id);
    let controls = crate::delete_safely::controls(&named_by, &id);
    let mut turned_off = crate::delete_safely::Off::NotNeeded;
    let mut _held = None;
    if let Some(d) = leaving.filter(|d| crate::delete_safely::needed(d, &controls)) {
        _held = crate::delete_safely::hold(&s, &id);
        turned_off = crate::delete_safely::turn_off(&s, &claims, d, &controls).await;
        let unconfirmed = matches!(turned_off, crate::delete_safely::Off::Unconfirmed { .. });
        if unconfirmed && !ack.may_stay_on {
            _held = None;
            crate::delete_safely::record(&s, &claims, d, &turned_off, false).await;
            let mut body = crate::delete_safely::refusal(d, &controls, &turned_off);
            body["plugins"] = json!(named_by);
            return (StatusCode::CONFLICT, Json(body)).into_response();
        }
        crate::delete_safely::record(&s, &claims, d, &turned_off, true).await;
    }
    remember_removed(&s, &devices_before_delete, &id).await;
    match s.store.delete_device(&id).await {
        Ok(false) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "device not found" })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        Ok(true) => {}
    }
    forget_mode_deleted_as_device(&s, &id).await;

    // Nullify references to this device in all rule files, then return a summary.
    let canonical = devices_before_delete
        .iter()
        .find(|d| d.device_id == id)
        .and_then(|d| d.canonical_name.clone());
    let affected_rules = match &s.rule_file_store {
        Some(rfs) => rfs.device_removed(&id, devices_before_delete).await,
        None => vec![],
    };
    // And the other places that named it: scenes, alert rules and ignores,
    // helper groups and thresholds. They used to keep the dead id.
    let cleaned = crate::device_replace::clean_up_removed(&s, &id, canonical.as_deref()).await;

    let mut out = json!({
        "deleted": true,
        "affected_rules": affected_rules,
        "cleaned": cleaned,
        // Not cleaned: the plugins whose own settings still name it, and
        // those that could not be asked.
        "plugins": named_by,
    });
    // Whether it was turned off first, when a plugin switches it.
    if let Some(off) = turned_off.json() {
        out["turned_off"] = off;
    }
    (StatusCode::OK, Json(out)).into_response()
}

/// `PATCH /api/v1/devices`
///
/// Bulk update device metadata.  Currently supports bulk area assignment.
///
/// Body: `{ "ids": ["device_id_1", ...], "area": "living_room" }`
///
/// - `ids` — required, list of device IDs to update.
/// - `area` — set the area for all listed devices. Pass `null` to clear.
///
/// Returns `{ "updated": N, "not_found": ["id", ...] }`.
pub async fn bulk_patch_devices(
    State(s): State<AppState>,
    _: DevicesWrite,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let ids: Vec<String> = match body.get("ids").and_then(|v| v.as_array()) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        None => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": "ids array required" })),
            )
                .into_response();
        }
    };

    // Same contract as `PATCH /devices/{id}`: a person's choice is an
    // override, made in a room the house has (or makes, as typed). This used
    // to write the raw string into the plugin's own `area`, un-normalized,
    // where the next registration overwrote it.
    let new_area: Option<Option<String>> = if body.get("area").is_some() {
        Some(match body["area"].as_str() {
            Some(typed) => match rooms::place_typed(&s.store, Some(&s.event_bus), typed).await {
                Ok(slug) => slug,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": e.to_string() })),
                    )
                        .into_response();
                }
            },
            None if body["area"].is_null() => None,
            _ => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": "area must be a string or null" })),
                )
                    .into_response();
            }
        })
    } else {
        None // no area key — nothing to do yet (future: other bulk fields)
    };

    let mut updated = 0usize;
    let mut not_found: Vec<String> = Vec::new();

    for id in &ids {
        // Changed as the device stands in the store, not read and written
        // back whole: that undid a state report made in between.
        let area = new_area.clone();
        let change = move |device: &mut DeviceState| {
            if let Some(ref area) = area {
                device.area_override = match area {
                    Some(a) if Some(a.as_str()) == device.area.as_deref() => None,
                    other => other.clone(),
                };
            }
        };
        match s.store.update_device(id, change).await {
            Ok(Some(_)) => updated += 1,
            Ok(None) => not_found.push(id.clone()),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        }
    }

    (
        StatusCode::OK,
        Json(json!({ "updated": updated, "not_found": not_found })),
    )
        .into_response()
}

/// `DELETE /api/v1/devices`
///
/// Bulk delete devices.
///
/// Body: `{ "ids": ["device_id_1", ...] }`
///
/// Each device is deleted and rule file references are nullified (same as single DELETE).
/// Returns `{ "deleted": N, "not_found": ["id", ...], "affected_rules": ["rule name", ...] }`.
pub async fn bulk_delete_devices(
    State(s): State<AppState>,
    DevicesWrite(claims): DevicesWrite,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let ids: Vec<String> = match body.get("ids").and_then(|v| v.as_array()) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        None => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": "ids array required" })),
            )
                .into_response();
        }
    };

    // Refused before anything is deleted, so the answer is all or nothing.
    if let Some(id) = ids.iter().find(|id| is_built_in_mode(id)) {
        return built_in_mode_refusal(id);
    }

    let mut deleted = 0usize;
    let mut not_found: Vec<String> = Vec::new();
    let mut affected_rules: Vec<String> = Vec::new();
    // What each removed device's other uses became, by device id.
    let mut cleaned = serde_json::Map::new();
    let devices_before_delete = match s.store.list_devices().await {
        Ok(devices) => devices,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    // The plugins whose own settings name any of them, asked once and while
    // the devices still exist.
    let known: Vec<String> = ids
        .iter()
        .filter(|id| devices_before_delete.iter().any(|d| d.device_id == **id))
        .cloned()
        .collect();
    let named_by = if known.is_empty() {
        Vec::new()
    } else {
        crate::device_replace::plugins_naming(&s, &known).await
    };

    let may_stay_on = body.get("may_stay_on").and_then(Value::as_bool) == Some(true);
    // Left in homeCore: switches a plugin controls that could not be turned
    // off. And those that were, or went although they could not be.
    let mut may_still_be_on: Vec<Value> = Vec::new();
    let mut turned_off = serde_json::Map::new();
    for id in &ids {
        let controls = crate::delete_safely::controls(&named_by, id);
        let mut _held = None;
        if let Some(d) = devices_before_delete
            .iter()
            .find(|d| d.device_id == *id)
            .filter(|d| crate::delete_safely::needed(d, &controls))
        {
            _held = crate::delete_safely::hold(&s, id);
            let off = crate::delete_safely::turn_off(&s, &claims, d, &controls).await;
            let unconfirmed = matches!(off, crate::delete_safely::Off::Unconfirmed { .. });
            if unconfirmed && !may_stay_on {
                crate::delete_safely::record(&s, &claims, d, &off, false).await;
                may_still_be_on.push(crate::delete_safely::refusal(d, &controls, &off));
                continue;
            }
            crate::delete_safely::record(&s, &claims, d, &off, true).await;
            if let Some(v) = off.json() {
                turned_off.insert(id.clone(), v);
            }
        }
        remember_removed(&s, &devices_before_delete, id).await;
        match s.store.delete_device(id).await {
            Ok(false) => not_found.push(id.clone()),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
            Ok(true) => {
                deleted += 1;
                forget_mode_deleted_as_device(&s, id).await;
                if let Some(rfs) = &s.rule_file_store {
                    for name in rfs.device_removed(id, devices_before_delete.clone()).await {
                        if !affected_rules.contains(&name) {
                            affected_rules.push(name);
                        }
                    }
                }
                let canonical = devices_before_delete
                    .iter()
                    .find(|d| d.device_id == *id)
                    .and_then(|d| d.canonical_name.as_deref());
                let c = crate::device_replace::clean_up_removed(&s, id, canonical).await;
                if c.as_object().is_some_and(|o| {
                    o.values()
                        .any(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                }) {
                    cleaned.insert(id.clone(), c);
                }
            }
        }
    }

    if deleted > 0 {
        let mut audit_e = audit::entry_from_claims(&claims, "device.bulk_deleted")
            .with_target("device", format!("{deleted} device(s)"));
        audit_e.detail = json!({
            "requested":      ids.len(),
            "deleted":        deleted,
            "not_found":      not_found.len(),
            "ids":            ids,
            "affected_rules": affected_rules,
        });
        audit::emit(&s, audit_e).await;
    }

    (
        StatusCode::OK,
        Json(json!({
            "deleted": deleted,
            "not_found": not_found,
            "affected_rules": affected_rules,
            "cleaned": cleaned,
            "plugins": named_by,
            // Not deleted: each with why, as the single delete's 409 has it.
            "may_still_be_on": may_still_be_on,
            "turned_off": turned_off,
        })),
    )
        .into_response()
}

#[derive(Deserialize, Default)]
pub struct HistoryQuery {
    /// Start of time window (RFC-3339 / ISO-8601 UTC). Defaults to 24 hours ago.
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    /// End of time window (RFC-3339 / ISO-8601 UTC). Defaults to now.
    pub to: Option<chrono::DateTime<chrono::Utc>>,
    /// Filter to a single attribute name (e.g. `?attribute=on`).
    pub attribute: Option<String>,
    /// Maximum number of rows read (default 500, max 5 000).
    pub limit: Option<u32>,
    /// Reduce each attribute's series to at most this many points, keeping
    /// its shape. See [`device_history`].
    pub max_points: Option<usize>,
}

/// Historical values for one device.
///
/// **`limit` counts rows read; `max_points` counts points returned.** Without
/// `max_points` a longer window does not give a sparser series, it gives a
/// *shorter* one — the rows stop wherever the limit fell, and a seven-day
/// chart of a chatty device draws a day and looks fine. With it, each
/// attribute's series is reduced to at most `max_points` by
/// largest-triangle-three-buckets, which keeps the spikes a chart exists to
/// show; a series that is not numeric has no shape to reduce and comes back
/// whole.
///
/// `X-Total-Count` is the number of rows read before downsampling, and
/// `X-Truncated` says whether the read hit its limit — so a client can tell
/// "this device was quiet" from "you asked for more than you got".
pub async fn device_history(
    State(s): State<AppState>,
    _: DevicesRead,
    DeviceIdPath(id): DeviceIdPath,
    Query(params): Query<HistoryQuery>,
) -> impl IntoResponse {
    let now = chrono::Utc::now();
    let from = params
        .from
        .unwrap_or_else(|| now - chrono::Duration::hours(24));
    let to = params.to.unwrap_or(now);
    // Downsampling reads the window and then reduces it, so an unstated limit
    // means "as much as the cap allows" rather than the row default — asking
    // for 400 points out of a 500-row default would otherwise thin a series
    // that had already been cut short.
    let limit = match (params.limit, params.max_points) {
        (Some(l), _) => l.min(5_000),
        (None, Some(_)) => 5_000,
        (None, None) => 500,
    };

    match s
        .store
        .query_history(&id, from, to, params.attribute.as_deref(), limit)
        .await
    {
        Ok(entries) => {
            let rows_read = entries.len();
            let truncated = rows_read as u32 >= limit;

            let entries = match params.max_points {
                Some(target) => downsample_per_attribute(entries, target),
                None => entries,
            };

            let mut headers = HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(&rows_read.to_string()) {
                headers.insert("X-Total-Count", v);
            }
            if let Ok(v) = HeaderValue::from_str(if truncated { "true" } else { "false" }) {
                headers.insert("X-Truncated", v);
            }

            (
                StatusCode::OK,
                headers,
                Json(json!(entries
                    .iter()
                    .map(|e| json!({
                        "attribute":   e.attribute,
                        "value":       e.value,
                        "recorded_at": e.recorded_at,
                    }))
                    .collect::<Vec<_>>())),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Reduce each attribute's series independently, newest-first order preserved.
///
/// Per attribute, because a device's series are unrelated: interleaving a
/// thermometer's temperature with its battery and reducing the mixture would
/// produce a shape neither of them has. A chart asking for one attribute gets
/// exactly `target` points; one asking for all of them gets at most `target`
/// of each.
fn downsample_per_attribute(
    entries: Vec<hc_state::history::HistoryEntry>,
    target: usize,
) -> Vec<hc_state::history::HistoryEntry> {
    let mut by_attr: std::collections::BTreeMap<String, Vec<_>> = std::collections::BTreeMap::new();
    for e in entries {
        by_attr.entry(e.attribute.clone()).or_default().push(e);
    }

    let mut out = Vec::new();
    for (_, mut series) in by_attr {
        // The store answers newest-first; LTTB reads a series forwards.
        series.reverse();
        let mut kept = hc_state::history::downsample(series, target);
        kept.reverse();
        out.append(&mut kept);
    }
    // One series or many, the caller gets what it has always got: newest
    // first, across everything returned.
    out.sort_by_key(|e| std::cmp::Reverse(e.recorded_at));
    out
}

// ---------- Timers ----------

/// For a running timer, recompute `remaining_secs` from `started_at` + `duration_secs`
/// so callers always see an accurate countdown without requiring periodic store writes.
fn compute_timer_remaining(
    mut dev: hc_types::device::DeviceState,
) -> hc_types::device::DeviceState {
    let is_running = dev.attributes.get("state").and_then(Value::as_str) == Some("running");
    if !is_running {
        return dev;
    }
    let duration_secs = dev
        .attributes
        .get("duration_secs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let started_at = dev
        .attributes
        .get("started_at")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    if let Some(started) = started_at {
        let elapsed = (chrono::Utc::now() - started).num_seconds().max(0) as u64;
        let remaining = duration_secs.saturating_sub(elapsed);
        dev.attributes
            .insert("remaining_secs".into(), json!(remaining));
    }
    dev
}

// ---------- Glue Devices ----------

/// Glue device type prefixes and their default attributes.
const GLUE_TYPES: &[(&str, &str, &str)] = &[
    ("switch", "switch_", "switch"),
    ("timer", "timer_", "timer"),
    ("counter", "counter_", "counter"),
    ("number", "number_", "number"),
    ("select", "select_", "select"),
    ("text", "text_", "text"),
    ("button", "button_", "button"),
    ("datetime", "datetime_", "datetime"),
    ("group", "group_", "group"),
    ("threshold", "threshold_", "threshold"),
    ("schedule", "schedule_", "schedule"),
];

#[derive(Debug, Deserialize)]
pub struct CreateGlueBody {
    /// Device type: "switch", "timer", "counter", "number", "select", "text", "button",
    /// "datetime", "group", "threshold", "schedule".
    #[serde(rename = "type")]
    pub glue_type: String,
    /// The device id, in full: `core.<type>_<name>` (`core.timer_garage_close`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Type-specific initial attributes (step, min, max, options, members, etc.).
    #[serde(default)]
    pub config: serde_json::Map<String, serde_json::Value>,
}

/// `POST /api/v1/glue` — create a new glue device.
pub async fn create_glue(
    State(s): State<AppState>,
    _: DevicesWrite,
    Json(body): Json<CreateGlueBody>,
) -> impl IntoResponse {
    let type_info = match GLUE_TYPES.iter().find(|(t, _, _)| *t == body.glue_type) {
        Some(info) => info,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("unknown glue type: {}", body.glue_type) })),
            )
                .into_response()
        }
    };
    let (_, prefix, device_type) = type_info;

    if !hc_core::core_ids::is_core_kind(&body.id, prefix) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!(
                "a {} id is {}, not {:?}",
                body.glue_type,
                hc_core::core_ids::expected(prefix),
                body.id
            ) })),
        )
            .into_response();
    }
    let device_id = body.id.clone();

    if let Ok(Some(_)) = s.store.get_device(&device_id).await {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "device already exists" })),
        )
            .into_response();
    }

    let mut dev = hc_types::device::DeviceState::new(&device_id, &body.name, "core.glue");
    dev.device_type = Some(device_type.to_string());
    dev.available = true;

    // Set type-specific default attributes.
    match body.glue_type.as_str() {
        "switch" => {
            dev.attributes.insert("on".into(), json!(false));
        }
        "timer" => {
            // Its own length and repeat, when given, as an update sets them:
            // `default_secs` is the length a start without one runs for.
            // Left out here, they were dropped and the timer had no length.
            let secs = body
                .config
                .get("duration_secs")
                .cloned()
                .unwrap_or(json!(0_u64));
            if !secs.is_u64() {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": "a timer's duration_secs is whole seconds" })),
                )
                    .into_response();
            }
            let repeat = body.config.get("repeat").cloned().unwrap_or(json!(false));
            if !repeat.is_boolean() {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": "a timer's repeat is true or false" })),
                )
                    .into_response();
            }
            dev.attributes.insert("state".into(), json!("idle"));
            if secs.as_u64().is_some_and(|s| s > 0) {
                dev.attributes.insert("default_secs".into(), secs.clone());
            }
            dev.attributes.insert("duration_secs".into(), secs);
            dev.attributes.insert("remaining_secs".into(), json!(0_u64));
            dev.attributes.insert("repeat".into(), repeat);
        }
        "counter" => {
            dev.attributes.insert("count".into(), json!(0));
            dev.attributes.insert(
                "step".into(),
                body.config.get("step").cloned().unwrap_or(json!(1)),
            );
            if let Some(v) = body.config.get("min") {
                dev.attributes.insert("min".into(), v.clone());
            }
            if let Some(v) = body.config.get("max") {
                dev.attributes.insert("max".into(), v.clone());
            }
        }
        "number" => {
            dev.attributes.insert(
                "value".into(),
                body.config.get("value").cloned().unwrap_or(json!(0.0)),
            );
            dev.attributes.insert(
                "min".into(),
                body.config.get("min").cloned().unwrap_or(json!(0.0)),
            );
            dev.attributes.insert(
                "max".into(),
                body.config.get("max").cloned().unwrap_or(json!(100.0)),
            );
            dev.attributes.insert(
                "step".into(),
                body.config.get("step").cloned().unwrap_or(json!(1.0)),
            );
            if let Some(v) = body.config.get("unit") {
                dev.attributes.insert("unit".into(), v.clone());
            }
        }
        "select" => {
            let options = body.config.get("options").cloned().unwrap_or(json!([]));
            let first = options
                .as_array()
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or(json!(""));
            dev.attributes.insert("selected".into(), first);
            dev.attributes.insert("options".into(), options);
        }
        "text" => {
            dev.attributes.insert("value".into(), json!(""));
            if let Some(v) = body.config.get("max_length") {
                dev.attributes.insert("max_length".into(), v.clone());
            }
        }
        "button" => {
            dev.attributes.insert("last_pressed".into(), json!(null));
        }
        "datetime" => {
            dev.attributes.insert("value".into(), json!(""));
            dev.attributes.insert(
                "has_date".into(),
                body.config.get("has_date").cloned().unwrap_or(json!(true)),
            );
            dev.attributes.insert(
                "has_time".into(),
                body.config.get("has_time").cloned().unwrap_or(json!(true)),
            );
        }
        "group" => {
            dev.attributes.insert("on".into(), json!(false));
            dev.attributes.insert(
                "member_ids".into(),
                body.config.get("members").cloned().unwrap_or(json!([])),
            );
            dev.attributes.insert(
                "attribute".into(),
                body.config.get("attribute").cloned().unwrap_or(json!("on")),
            );
            dev.attributes.insert(
                "mode".into(),
                body.config.get("mode").cloned().unwrap_or(json!("any")),
            );
            // Which state counts. Defaults to true — "any of these are ON" —
            // so a group written without it behaves as it always did.
            dev.attributes.insert(
                "expect".into(),
                body.config.get("expect").cloned().unwrap_or(json!(true)),
            );
            dev.attributes.insert("active_count".into(), json!(0));
            dev.attributes.insert("member_count".into(), json!(0));
        }
        "threshold" => {
            dev.attributes.insert("above".into(), json!(false));
            dev.attributes.insert(
                "source_device_id".into(),
                body.config
                    .get("source_device_id")
                    .cloned()
                    .unwrap_or(json!("")),
            );
            dev.attributes.insert(
                "source_attribute".into(),
                body.config
                    .get("source_attribute")
                    .cloned()
                    .unwrap_or(json!("value")),
            );
            dev.attributes.insert(
                "threshold".into(),
                body.config.get("threshold").cloned().unwrap_or(json!(0.0)),
            );
            dev.attributes.insert(
                "hysteresis".into(),
                body.config.get("hysteresis").cloned().unwrap_or(json!(0.0)),
            );
        }
        "schedule" => {
            dev.attributes.insert("active".into(), json!(false));
            dev.attributes.insert(
                "blocks".into(),
                body.config.get("blocks").cloned().unwrap_or(json!([])),
            );
        }
        _ => {}
    }

    if let Err(e) = hc_core::glue::upsert_device_with_schema(&s.store, &dev).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    // A group is recalculated when a member changes, so a fresh one sat at its
    // create-time `active_count: 0, member_count: 0` until something moved —
    // reading as "nothing matches" when it may already be satisfied. Evaluate
    // it once now so it is correct the moment it exists.
    if dev.device_type.as_deref() == Some("group") {
        if let Err(e) = hc_core::glue::group::recalculate(&s.store, &s.event_bus, &device_id).await
        {
            tracing::warn!(
                %device_id,
                error = %e,
                "Created group {device_id} but could not work out its members' state ({e}); it \
                 shows no members active until one of them changes"
            );
        }
    }
    // The same for a threshold, which is worked out when its source reports.
    // A new one said `above: false` whatever its source read, until the
    // source next changed: one made over a reading already past the line
    // (a freezer already warm) stayed "below" and started nothing.
    if dev.device_type.as_deref() == Some("threshold") {
        hc_core::glue::threshold::recalculate(&s.store, &s.event_bus, &device_id).await;
    }
    // And a schedule: one made inside one of its own blocks said
    // `active: false` until the next minute's tick.
    if dev.device_type.as_deref() == Some("schedule") {
        hc_core::glue::schedule::recalculate(&s.store, &s.event_bus, &device_id).await;
    }

    // Re-read, so the response carries the evaluated counts rather than the
    // zeros that were written a moment ago.
    let created = s
        .store
        .get_device(&device_id)
        .await
        .ok()
        .flatten()
        .unwrap_or(dev);

    (StatusCode::CREATED, Json(json!(created))).into_response()
}

/// `GET /api/v1/glue` — list all glue devices.
pub async fn list_glue(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    match s.store.list_devices().await {
        Ok(devices) => {
            let glue: Vec<_> = devices
                .into_iter()
                .filter(|d| d.plugin_id == "core.glue")
                .map(compute_timer_remaining)
                .collect();
            (StatusCode::OK, Json(json!(glue)))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// `DELETE /api/v1/glue/:id` — delete a glue device.
/// The keys `PATCH /glue/:id` will merge, per device type.
///
/// Deliberately a whitelist. A helper's attributes are a mix of configuration
/// (a number's range) and live readings (its current value), and letting a
/// PATCH write anything would make "edit this helper" a way to fake its state.
fn glue_config_keys(device_type: &str) -> &'static [&'static str] {
    match device_type {
        "counter" => &["step", "min", "max"],
        "number" => &["min", "max", "step", "unit"],
        "select" => &["options"],
        "text" => &["max_length"],
        "datetime" => &["has_date", "has_time"],
        "group" => &["member_ids", "attribute", "mode", "expect"],
        "threshold" => &[
            "source_device_id",
            "source_attribute",
            "threshold",
            // The flap guard. Without it a reading sitting on the line
            // toggles the helper — and every rule watching it — repeatedly.
            "hysteresis",
        ],
        "timer" => &["duration_secs", "repeat"],
        "schedule" => &["blocks"],
        _ => &[],
    }
}

/// What's wrong with a schedule's blocks, or None: each names days and a
/// start and an end, `HH:MM` (an end earlier than its start runs overnight).
fn schedule_blocks_problem(blocks: &Value) -> Option<String> {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let time = |v: &Value| {
        v.as_str()
            .and_then(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").ok())
            .is_some()
    };
    let Some(list) = blocks.as_array() else {
        return Some("`blocks` is a list".into());
    };
    for (i, b) in list.iter().enumerate() {
        let n = i + 1;
        let days = b.get("days").and_then(Value::as_array);
        match days {
            Some(d)
                if !d.is_empty()
                    && d.iter()
                        .all(|x| x.as_str().is_some_and(|x| DAYS.contains(&x))) => {}
            _ => return Some(format!("block {n}: `days` lists Mon, Tue, … Sun")),
        }
        if !b.get("start").is_some_and(time) || !b.get("end").is_some_and(time) {
            return Some(format!("block {n}: `start` and `end` are times like 08:00"));
        }
        if b.get("start") == b.get("end") {
            return Some(format!("block {n}: it starts and ends at the same time"));
        }
    }
    None
}

/// `PATCH /api/v1/glue/:id` — reconfigure an existing helper.
///
/// The command surface (`{"command": "set"}`) *operates* a helper: it sets a
/// number's value or picks a select's option. It cannot change what the helper
/// IS — a select's option list, a group's members, a number's range — so the
/// only way to fix one of those was to delete and recreate, which breaks every
/// rule referring to it.
///
/// Merges only the keys [`glue_config_keys`] allows for the type, so a PATCH
/// cannot write a live reading and pass it off as configuration.
pub async fn update_glue(
    State(s): State<AppState>,
    _: DevicesWrite,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let mut dev = match s.store.get_device(&id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "device not found" })),
            )
                .into_response()
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    };

    if dev.plugin_id != "core.glue" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "not a helper device" })),
        )
            .into_response();
    }

    let device_type = dev.device_type.clone().unwrap_or_default();
    let allowed = glue_config_keys(&device_type);
    if allowed.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("{device_type} has nothing to configure") })),
        )
            .into_response();
    }

    let config = body.get("config").and_then(|c| c.as_object());
    let Some(config) = config else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing config" })),
        )
            .into_response();
    };

    // `members` is the word the create body uses; the attribute is member_ids.
    let mut incoming = config.clone();
    if let Some(members) = incoming.remove("members") {
        incoming.insert("member_ids".into(), members);
    }

    if let Some(problem) = incoming.get("blocks").and_then(schedule_blocks_problem) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": problem })),
        )
            .into_response();
    }

    let previous = dev.attributes.clone();
    for key in allowed {
        if let Some(v) = incoming.get(*key) {
            dev.attributes.insert((*key).to_string(), v.clone());
        }
    }
    // A timer's own length is `default_secs`; `duration_secs` is the current
    // run's, which a rule's longer start changes. Setting the helper sets both.
    if device_type == "timer" {
        if let Some(v) = incoming.get("duration_secs") {
            dev.attributes.insert("default_secs".into(), v.clone());
        }
    }

    // A select whose selected value just fell out of its options would keep
    // reporting a value it can no longer be set to.
    if device_type == "select" {
        let options = dev
            .attributes
            .get("options")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let selected = dev.attributes.get("selected").cloned();
        let still_valid = selected
            .as_ref()
            .map(|sel| options.contains(sel))
            .unwrap_or(false);
        if !still_valid {
            dev.attributes.insert(
                "selected".into(),
                options.first().cloned().unwrap_or(json!("")),
            );
        }
    }

    if let Err(e) = s.store.upsert_device(&dev).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    // Its settings are attributes, which the store keeps without announcing:
    // say what changed, as any change to a device is said, so every open
    // screen shows the helper as it now is.
    let changed: Vec<String> = dev
        .attributes
        .iter()
        .filter(|(k, v)| previous.get(*k) != Some(*v))
        .map(|(k, _)| k.clone())
        .collect();
    if !changed.is_empty() {
        let _ = s
            .event_bus
            .publish(hc_types::event::Event::DeviceStateChanged {
                timestamp: chrono::Utc::now(),
                device_id: dev.device_id.clone(),
                device_name: Some(dev.effective_name().to_string()),
                previous,
                current: dev.attributes.clone(),
                changed,
                change: DeviceChange::homecore("helper_settings"),
            });
    }
    // What it is follows from its settings: work it out again now rather
    // than at the next minute's tick or member's change.
    match device_type.as_str() {
        "schedule" => {
            hc_core::glue::schedule::recalculate(&s.store, &s.event_bus, &dev.device_id).await
        }
        "group" => {
            if let Err(e) =
                hc_core::glue::group::recalculate(&s.store, &s.event_bus, &dev.device_id).await
            {
                tracing::warn!(
                    device_id = %dev.device_id,
                    error = %e,
                    "Group {}'s settings changed but its state could not be worked out again \
                     ({e}); it is next time one of its members changes",
                    dev.device_id
                );
            }
        }
        // A moved line or flap guard: above or below it now, not at the next reading.
        "threshold" => {
            hc_core::glue::threshold::recalculate(&s.store, &s.event_bus, &dev.device_id).await
        }
        _ => {}
    }
    let now = s
        .store
        .get_device(&dev.device_id)
        .await
        .ok()
        .flatten()
        .unwrap_or(dev);
    (StatusCode::OK, Json(json!(now))).into_response()
}

/// `DELETE /api/v1/glue/:id` — a helper goes as any device does: rules that
/// name it are turned off and say why, and the answer names them.
pub async fn delete_glue(
    State(s): State<AppState>,
    w: DevicesWrite,
    Path(id): Path<String>,
    Query(ack): Query<DeleteDeviceQuery>,
) -> axum::response::Response {
    match s.store.get_device(&id).await {
        Ok(Some(d)) if d.plugin_id == "core.glue" => {}
        Ok(Some(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "not a helper device — delete it under /devices" })),
            )
                .into_response()
        }
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "device not found" })),
            )
                .into_response()
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    }
    delete_device(State(s), w, DeviceIdPath(id), Query(ack))
        .await
        .into_response()
}

#[cfg(test)]
mod schedule_block_tests {
    use super::schedule_blocks_problem;
    use serde_json::json;

    #[test]
    fn blocks_are_days_and_two_times() {
        assert!(schedule_blocks_problem(&json!([])).is_none());
        assert!(schedule_blocks_problem(&json!([
            { "days": ["Mon", "Fri"], "start": "08:00", "end": "17:00" },
            { "days": ["Sat"], "start": "22:00", "end": "06:00" }
        ]))
        .is_none());
        assert!(schedule_blocks_problem(&json!({})).is_some());
        assert!(schedule_blocks_problem(
            &json!([{ "days": [], "start": "08:00", "end": "09:00" }])
        )
        .is_some());
        assert!(schedule_blocks_problem(
            &json!([{ "days": ["Monday"], "start": "08:00", "end": "09:00" }])
        )
        .is_some());
        assert!(schedule_blocks_problem(
            &json!([{ "days": ["Mon"], "start": "8am", "end": "09:00" }])
        )
        .is_some());
        assert!(schedule_blocks_problem(
            &json!([{ "days": ["Mon"], "start": "09:00", "end": "09:00" }])
        )
        .is_some());
    }
}

#[cfg(test)]
mod history_downsample_tests {
    use super::downsample_per_attribute;
    use hc_state::history::HistoryEntry;
    use serde_json::json;

    fn entry(attr: &str, minute: i64, value: f64) -> HistoryEntry {
        let base = chrono::DateTime::parse_from_rfc3339("2026-09-09T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        HistoryEntry {
            device_id: "ecowitt_temp_1".into(),
            attribute: attr.into(),
            value: json!(value),
            recorded_at: base + chrono::Duration::minutes(minute),
        }
    }

    /// **A device's series are unrelated.** Interleaving a thermometer's
    /// temperature with its battery and reducing the mixture would produce a
    /// shape neither of them has, so each is reduced on its own.
    #[test]
    fn each_attribute_is_reduced_against_itself() {
        let mut rows = Vec::new();
        for i in 0..120 {
            rows.push(entry("temperature", i, 70.0 + (i % 5) as f64));
        }
        for i in 0..40 {
            rows.push(entry("battery", i * 3, 90.0));
        }
        // The store answers newest-first.
        rows.sort_by_key(|e| std::cmp::Reverse(e.recorded_at));

        let out = downsample_per_attribute(rows, 10);
        let temps = out.iter().filter(|e| e.attribute == "temperature").count();
        let batts = out.iter().filter(|e| e.attribute == "battery").count();
        assert_eq!(temps, 10);
        assert_eq!(batts, 10);
    }

    /// Whatever comes back is newest-first, as it has always been — the
    /// per-series reduction must not reorder what a client reads.
    #[test]
    fn the_order_a_client_expects_survives() {
        let mut rows: Vec<_> = (0..50).map(|i| entry("temperature", i, i as f64)).collect();
        rows.extend((0..50).map(|i| entry("humidity", i, i as f64)));
        rows.sort_by_key(|e| std::cmp::Reverse(e.recorded_at));

        let out = downsample_per_attribute(rows, 5);
        assert!(
            out.windows(2).all(|w| w[0].recorded_at >= w[1].recorded_at),
            "results are not newest-first"
        );
    }
}

#[cfg(test)]
mod glue_config_tests {
    use super::glue_config_keys;

    /// A helper's attributes mix configuration with live readings, and a PATCH
    /// that could write either would make "edit this helper" a way to fake its
    /// state — a timer reporting `finished` because someone said so.
    #[test]
    fn live_readings_are_never_configurable() {
        const READINGS: &[(&str, &str)] = &[
            ("counter", "count"),
            ("number", "value"),
            ("select", "selected"),
            ("text", "value"),
            ("group", "on"),
            ("group", "active_count"),
            ("group", "member_count"),
            ("threshold", "above"),
            ("threshold", "source_value"),
            ("timer", "state"),
            ("timer", "remaining_secs"),
        ];
        for (device_type, reading) in READINGS {
            assert!(
                !glue_config_keys(device_type).contains(reading),
                "{device_type} would let a PATCH write `{reading}`"
            );
        }
    }

    /// A group has to be able to ask about the FALSE state.
    ///
    /// Counting truthy members only lets a group say "are any of these ON".
    /// "All deck doors closed" is an ordinary thing to want and could not be
    /// expressed at all, so `expect` has to be reconfigurable like the rest.
    #[test]
    fn a_group_can_be_reconfigured_to_test_the_other_state() {
        assert!(glue_config_keys("group").contains(&"expect"));
    }

    #[test]
    fn the_configurable_types_expose_their_config() {
        assert!(glue_config_keys("number").contains(&"min"));
        assert!(glue_config_keys("select").contains(&"options"));
        assert!(glue_config_keys("group").contains(&"member_ids"));
    }

    /// A switch is a flag: there is nothing about it to configure, and the
    /// handler refuses rather than silently accepting a no-op PATCH.
    #[test]
    fn a_type_with_nothing_to_configure_offers_nothing() {
        assert!(glue_config_keys("switch").is_empty());
        assert!(glue_config_keys("button").is_empty());
        assert!(glue_config_keys("not_a_type").is_empty());
    }
}

// ---------- Modes ----------

/// `GET /api/v1/modes` — list all mode configs + live device state.
pub async fn list_modes(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    let path = match s.modes_path.as_ref() {
        Some(p) => p.as_ref().clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "modes not configured" })),
            );
        }
    };
    let configs = match hc_core::mode_manager::load_modes(&path) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };
    let devices = s.store.list_devices_shared();
    let definitions = match load_mode_definitions(&s) {
        Ok(definitions) => definitions,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };
    let result: Vec<Value> = configs
        .into_iter()
        .map(|cfg| {
            let state = devices.iter().find(|d| d.device_id == cfg.id).map(|d| &**d);
            let definition = definitions.iter().find(|def| def.mode_id == cfg.id);
            json!({ "config": cfg, "state": state, "definition": definition })
        })
        .collect();
    (StatusCode::OK, Json(json!(result)))
}

/// `GET /api/v1/modes/:id` — single mode config + live state.
pub async fn get_mode(
    State(s): State<AppState>,
    _: DevicesRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let path = match s.modes_path.as_ref() {
        Some(p) => p.as_ref().clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "modes not configured" })),
            )
                .into_response();
        }
    };
    let configs = match hc_core::mode_manager::load_modes(&path) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let definitions = match load_mode_definitions(&s) {
        Ok(definitions) => definitions,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    match configs.into_iter().find(|c| c.id == id) {
        Some(cfg) => {
            let state = s.store.get_device(&id).await.ok().flatten();
            let definition = definitions.iter().find(|def| def.mode_id == id);
            (
                StatusCode::OK,
                Json(json!({ "config": cfg, "state": state, "definition": definition })),
            )
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "mode not found" })),
        )
            .into_response(),
    }
}

fn default_criteria_reevaluate_minutes() -> u32 {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct PutModeDefinitionBody {
    pub on_condition: Condition,
    #[serde(default)]
    pub off_behavior: CriteriaOffBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_condition: Option<Condition>,
    #[serde(default = "default_criteria_reevaluate_minutes")]
    pub reevaluate_every_n_minutes: u32,
}

#[derive(Deserialize)]
pub struct CreateModeBody {
    pub id: String,
    pub name: String,
    pub kind: hc_core::mode_manager::ModeKind,
    #[serde(default)]
    pub criteria_definition: Option<PutModeDefinitionBody>,
}

/// `POST /api/v1/modes` — create a new mode (appends to modes.toml).
pub async fn create_mode(
    State(s): State<AppState>,
    DevicesWrite(claims): DevicesWrite,
    Json(body): Json<CreateModeBody>,
) -> impl IntoResponse {
    let path = match s.modes_path.as_ref() {
        Some(p) => p.as_ref().clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "modes not configured" })),
            )
                .into_response();
        }
    };
    if !hc_core::core_ids::is_core_kind(&body.id, hc_core::mode_manager::MODE_PREFIX) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!(
                "a mode id is {}, not {:?}",
                hc_core::core_ids::expected(hc_core::mode_manager::MODE_PREFIX),
                body.id
            ) })),
        )
            .into_response();
    }
    if body.criteria_definition.is_some() && !claims.has_scope("automations:write") {
        return (
            StatusCode::FORBIDDEN,
            Json(
                json!({ "error": "scope 'automations:write' required for criteria-driven modes" }),
            ),
        )
            .into_response();
    }
    let cfg = hc_core::mode_manager::ModeConfig {
        id: body.id,
        name: body.name,
        kind: body.kind,
        on_event: None,
        off_event: None,
        on_offset_minutes: 0,
        off_offset_minutes: 0,
    };
    match hc_core::mode_manager::append_mode(&path, cfg.clone()) {
        Ok(_) => {}
        Err(e) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    }

    if let Some(criteria) = body.criteria_definition {
        let mut definitions = match load_mode_definitions(&s) {
            Ok(definitions) => definitions,
            Err(e) => {
                let _ = hc_core::mode_manager::remove_mode(&path, &cfg.id);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        };
        let mut definition = ModeDefinition {
            mode_id: cfg.id.clone(),
            criteria: CriteriaModeConfig {
                on_condition: criteria.on_condition,
                off_behavior: criteria.off_behavior,
                off_condition: criteria.off_condition,
                reevaluate_every_n_minutes: criteria.reevaluate_every_n_minutes,
            },
            generated_rule_ids: Vec::new(),
        };
        let mode_ids = match hc_core::mode_manager::load_modes(&path) {
            Ok(modes) => modes
                .into_iter()
                .map(|mode| mode.id)
                .collect::<HashSet<_>>(),
            Err(e) => {
                let _ = hc_core::mode_manager::remove_mode(&path, &cfg.id);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        };
        if let Err(e) = validate_definition(&cfg, &mode_ids, &definitions, &definition) {
            let _ = hc_core::mode_manager::remove_mode(&path, &cfg.id);
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        let rules = match build_managed_rules(&cfg, &definition) {
            Ok(rules) => rules,
            Err(e) => {
                let _ = hc_core::mode_manager::remove_mode(&path, &cfg.id);
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        };
        let generated_rule_ids = match install_managed_rules(&s, &[], &rules).await {
            Ok(ids) => ids,
            Err(e) => {
                let _ = hc_core::mode_manager::remove_mode(&path, &cfg.id);
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        };
        definition.generated_rule_ids = generated_rule_ids.clone();
        definitions.retain(|def| def.mode_id != definition.mode_id);
        definitions.push(definition);
        if let Err(e) = save_mode_definitions(&s, &definitions) {
            let _ = remove_managed_rules(&s, &generated_rule_ids).await;
            let _ = hc_core::mode_manager::remove_mode(&path, &cfg.id);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    (StatusCode::CREATED, Json(json!(cfg))).into_response()
}

/// `GET /api/v1/modes/:id/definition` — criteria definition for a managed mode.
pub async fn get_mode_definition(
    State(s): State<AppState>,
    _: AutomationsRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let definitions = match load_mode_definitions_response(&s) {
        Ok(definitions) => definitions,
        Err(resp) => return *resp,
    };
    match definitions
        .into_iter()
        .find(|definition| definition.mode_id == id)
    {
        Some(definition) => (StatusCode::OK, Json(json!(definition))).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "mode definition not found" })),
        )
            .into_response(),
    }
}

/// `PUT /api/v1/modes/:id/definition` — create or replace a criteria-driven mode definition.
pub async fn put_mode_definition(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path(id): Path<String>,
    Json(body): Json<PutModeDefinitionBody>,
) -> impl IntoResponse {
    let path = match s.modes_path.as_ref() {
        Some(p) => p.as_ref().clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "modes not configured" })),
            )
                .into_response();
        }
    };

    let modes = match hc_core::mode_manager::load_modes(&path) {
        Ok(modes) => modes,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let Some(mode) = modes.iter().find(|mode| mode.id == id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "mode not found" })),
        )
            .into_response();
    };

    let mut definitions = match load_mode_definitions_response(&s) {
        Ok(definitions) => definitions,
        Err(resp) => return *resp,
    };
    let previous_rule_ids = definitions
        .iter()
        .find(|definition| definition.mode_id == id)
        .map(|definition| definition.generated_rule_ids.clone())
        .unwrap_or_default();

    let mut definition = ModeDefinition {
        mode_id: id.clone(),
        criteria: CriteriaModeConfig {
            on_condition: body.on_condition,
            off_behavior: body.off_behavior,
            off_condition: body.off_condition,
            reevaluate_every_n_minutes: body.reevaluate_every_n_minutes,
        },
        generated_rule_ids: previous_rule_ids.clone(),
    };
    let mode_ids = modes
        .into_iter()
        .map(|mode| mode.id)
        .collect::<HashSet<_>>();
    if let Err(e) = validate_definition(&mode, &mode_ids, &definitions, &definition) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    let rules = match build_managed_rules(&mode, &definition) {
        Ok(rules) => rules,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let generated_rule_ids = match install_managed_rules(&s, &previous_rule_ids, &rules).await {
        Ok(ids) => ids,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    definition.generated_rule_ids = generated_rule_ids;

    let created = !definitions.iter().any(|existing| existing.mode_id == id);
    definitions.retain(|existing| existing.mode_id != id);
    definitions.push(definition.clone());
    if let Err(e) = save_mode_definitions(&s, &definitions) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    (
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(json!(definition)),
    )
        .into_response()
}

/// `DELETE /api/v1/modes/:id/definition` — remove criteria definition and generated rules.
pub async fn delete_mode_definition(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let mut definitions = match load_mode_definitions_response(&s) {
        Ok(definitions) => definitions,
        Err(resp) => return *resp,
    };
    let Some(pos) = definitions
        .iter()
        .position(|definition| definition.mode_id == id)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "mode definition not found" })),
        )
            .into_response();
    };
    let definition = definitions.remove(pos);
    if let Err(e) = remove_managed_rules(&s, &definition.generated_rule_ids).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    if let Err(e) = save_mode_definitions(&s, &definitions) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /api/v1/modes/:id` — remove a mode.
/// Rejects built-in solar modes with 400.
#[derive(Debug, Deserialize)]
pub struct PatchModeBody {
    pub name: Option<String>,
    /// A sun-following mode's events and offsets.
    pub on_event: Option<hc_types::rule::SunEventType>,
    pub off_event: Option<hc_types::rule::SunEventType>,
    pub on_offset_minutes: Option<i32>,
    pub off_offset_minutes: Option<i32>,
}

/// `PATCH /api/v1/modes/{id}` — change a mode: its name (its entry in
/// `modes.toml` and its device both, so every screen and the next start
/// agree), and for one that follows the sun, which events and how far from
/// them. Its id, and so every rule naming it, stays. The mode manager reads
/// the file again and works out the mode's state and today's times.
pub async fn patch_mode(
    State(s): State<AppState>,
    _: DevicesWrite,
    Path(id): Path<String>,
    Json(body): Json<PatchModeBody>,
) -> impl IntoResponse {
    let bad = |msg: &str| (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    let name = match body.name.as_deref().map(str::trim) {
        Some("") => return bad("give the mode a name"),
        other => other.map(str::to_string),
    };
    let sun = body.on_event.is_some()
        || body.off_event.is_some()
        || body.on_offset_minutes.is_some()
        || body.off_offset_minutes.is_some();
    if name.is_none() && !sun {
        return bad("nothing to change: send `name`, or a solar mode's events or offsets");
    }
    for m in [body.on_offset_minutes, body.off_offset_minutes]
        .into_iter()
        .flatten()
    {
        if m.abs() > 12 * 60 {
            return bad("an offset is at most 12 hours (720 minutes) either way");
        }
    }
    let Some(path) = s.modes_path.as_ref().map(|p| p.as_ref().clone()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "modes not configured" })),
        )
            .into_response();
    };
    let mut modes = match hc_core::mode_manager::load_modes(&path) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    };
    let Some(mode) = modes.iter_mut().find(|m| m.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "mode not found" })),
        )
            .into_response();
    };
    if sun && mode.kind != hc_core::mode_manager::ModeKind::Solar {
        return bad("only a mode that follows the sun has events and offsets");
    }
    if let Some(n) = &name {
        mode.name = n.clone();
    }
    if let Some(e) = body.on_event {
        mode.on_event = Some(e);
    }
    if let Some(e) = body.off_event {
        mode.off_event = Some(e);
    }
    if let Some(m) = body.on_offset_minutes {
        mode.on_offset_minutes = m;
    }
    if let Some(m) = body.off_offset_minutes {
        mode.off_offset_minutes = m;
    }
    let cfg = mode.clone();
    // Only this mode's entry: `modes` leaves out entries that aren't valid
    // modes, and writing it whole would drop them from the file.
    if let Err(e) = hc_core::mode_manager::replace_mode(&path, &cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    // The device keeps the name it was made with, so it is renamed too —
    // and a name given it as a device is dropped, this one being the mode's.
    if let Some(name) = name {
        if let Ok(Some(device)) = s.store.get_device(&id).await {
            let previous = device.effective_name().to_string();
            // Renamed as it stands in the store: the copy read above, written
            // back whole, could turn the mode back to what it was a moment ago.
            let renamed = name.clone();
            let rename = move |device: &mut DeviceState| {
                device.name = renamed.clone();
                device.name_override = None;
            };
            if let Err(e) = s.store.update_device(&id, rename).await {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
            if previous != name {
                let _ = s
                    .event_bus
                    .publish(hc_types::event::Event::DeviceNameChanged {
                        timestamp: chrono::Utc::now(),
                        device_id: id.clone(),
                        previous_name: previous,
                        current_name: name,
                    });
            }
        }
    }
    (StatusCode::OK, Json(json!(cfg))).into_response()
}

pub async fn delete_mode(
    State(s): State<AppState>,
    _: DevicesWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if is_built_in_mode(&id) {
        return built_in_mode_refusal(&id);
    }
    let mut definitions = match load_mode_definitions_response(&s) {
        Ok(definitions) => definitions,
        Err(resp) => return *resp,
    };
    if let Some(pos) = definitions
        .iter()
        .position(|definition| definition.mode_id == id)
    {
        let definition = definitions.remove(pos);
        if let Err(e) = remove_managed_rules(&s, &definition.generated_rule_ids).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        if let Err(e) = save_mode_definitions(&s, &definitions) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    let path = match s.modes_path.as_ref() {
        Some(p) => p.as_ref().clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "modes not configured" })),
            )
                .into_response();
        }
    };
    // The plugins whose own settings follow it keep its id: asked while
    // they can still answer for it, and said in the answer.
    let named_by = crate::device_replace::plugins_naming(&s, std::slice::from_ref(&id)).await;
    if let Err(e) = hc_core::mode_manager::remove_mode(&path, &id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    let devices_before = s.store.list_devices().await.unwrap_or_else(|e| {
        tracing::warn!(
            mode_id = %id,
            error = %e,
            "Deleting mode {id}: the device list can't be read ({e}), so automations naming it \
             by name (not id) may be missed and stay on"
        );
        Vec::new()
    });
    if let Err(e) = s.store.delete_device(&id).await {
        tracing::warn!(
            mode_id = %id,
            error = %e,
            "Deleted mode {id} from the modes file, but could not remove its device from the \
             device store ({e}); its device may still be listed"
        );
    }
    // Rules naming the mode are turned off and say why, as for a removed
    // device: here too, not only from the removal event, in case its device
    // was never stored.
    if let Some(rfs) = &s.rule_file_store {
        let off = rfs.device_removed(&id, devices_before).await;
        if !off.is_empty() {
            tracing::warn!(
                mode_id = %id,
                rules = ?off,
                "Turned off automations {off:?}: they used mode {id}, which was deleted. Point \
                 them at another mode to turn them on"
            );
        }
    }
    // No body, as ever, unless a plugin's settings still name the mode (or
    // one could not be asked): then who, as a device's delete says it.
    if named_by.is_empty() {
        return (StatusCode::NO_CONTENT, Json(json!({}))).into_response();
    }
    (StatusCode::OK, Json(json!({ "plugins": named_by }))).into_response()
}

// ---------- Areas ----------
//
// Rooms. Every rule about them — stable ids, names as typed, the slugs
// devices carry and the aliases a rename leaves behind — is in
// `hc_core::rooms`; these handlers only translate.

fn room_error(e: rooms::RoomError) -> axum::response::Response {
    use rooms::RoomError;
    let (status, body) = match e {
        RoomError::NotFound => (StatusCode::NOT_FOUND, json!({ "error": "area not found" })),
        RoomError::EmptyName => (
            StatusCode::BAD_REQUEST,
            json!({ "error": "area name cannot be empty" }),
        ),
        RoomError::Taken(other) => (
            StatusCode::CONFLICT,
            json!({
                "error": "area name already exists",
                "existing": *other,
            }),
        ),
        RoomError::SameRoom => (
            StatusCode::BAD_REQUEST,
            json!({ "error": "an area cannot be merged into itself" }),
        ),
        RoomError::Store(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
    };
    (status, Json(body)).into_response()
}

pub async fn list_areas(State(s): State<AppState>, _: AreasRead) -> impl IntoResponse {
    match rooms::list(&s.store).await {
        Ok(areas) => (StatusCode::OK, Json(json!(areas))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

#[derive(Deserialize)]
pub struct CreateAreaBody {
    pub name: String,
}

/// `POST /areas` — 201 with the new room, or 200 with the room the house
/// already has by that name.
pub async fn create_area(
    State(s): State<AppState>,
    _: AreasWrite,
    Json(body): Json<CreateAreaBody>,
) -> impl IntoResponse {
    match rooms::create(&s.store, Some(&s.event_bus), &body.name).await {
        Ok((area, true)) => (StatusCode::CREATED, Json(json!(area))).into_response(),
        Ok((area, false)) => (StatusCode::OK, Json(json!(area))).into_response(),
        Err(e) => room_error(e),
    }
}

#[derive(Deserialize)]
pub struct PatchAreaBody {
    pub name: String,
}

/// `PATCH /areas/{id}` — rename. The id stays the same and the devices stay
/// in the room; 409 if another room already has the name (merge instead).
pub async fn patch_area(
    State(s): State<AppState>,
    _: AreasWrite,
    Path(id): Path<Uuid>,
    Json(body): Json<PatchAreaBody>,
) -> impl IntoResponse {
    match rooms::rename(&s.store, Some(&s.event_bus), id, &body.name).await {
        Ok(area) => (StatusCode::OK, Json(json!(area))).into_response(),
        Err(e) => room_error(e),
    }
}

pub async fn delete_area(
    State(s): State<AppState>,
    _: AreasWrite,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    match rooms::delete(&s.store, Some(&s.event_bus), id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => room_error(e),
    }
}

#[derive(Deserialize)]
pub struct MergeAreaBody {
    pub into: Uuid,
}

/// `POST /areas/{id}/merge` — fold this room into `into`. Its devices move,
/// and every name it answered to answers to `into` from then on, so the bridge
/// that reported it does not make it again. Returns the room merged into.
pub async fn merge_area(
    State(s): State<AppState>,
    _: AreasWrite,
    Path(id): Path<Uuid>,
    Json(body): Json<MergeAreaBody>,
) -> impl IntoResponse {
    match rooms::merge(&s.store, Some(&s.event_bus), id, body.into).await {
        Ok(area) => (StatusCode::OK, Json(json!(area))).into_response(),
        Err(e) => room_error(e),
    }
}

// ---------- Automations (Rules) ----------
//
// homeCore keeps two in-memory rule views:
// - `source_rules_handle`: the authored rule form from disk/API payloads
// - `rules_handle`: compiled rules with device references resolved to device IDs
// API reads should prefer the source handle so canonical names round-trip
// cleanly; the engine executes the compiled handle.

#[derive(Deserialize, Default)]
pub struct AutomationListQuery {
    /// Filter by tag — only rules that have this tag.
    pub tag: Option<String>,
    /// Filter by trigger type (snake_case variant name, e.g. `device_state_changed`).
    pub trigger: Option<String>,
    /// Filter to rules that reference this device_id in their trigger, conditions, or actions.
    pub device_id: Option<String>,
    /// When `true`, return only rules that have an `error` field set (broken / stale rules).
    pub stale: Option<bool>,
    /// Sort order.  Currently only `"priority"` (descending) is supported and is also
    /// the default — this field is accepted for API forward-compatibility but is a no-op.
    #[serde(default)]
    pub sort: Option<String>,
    /// Maximum number of automations to return (default: all).
    pub limit: Option<usize>,
    /// Number of automations to skip before returning results (default: 0).
    pub offset: Option<usize>,
}

/// The rules the engine could not prepare to run, and why, by id.
///
/// A rule that names a device the house does not have (or a mode that is
/// gone) is turned off when it is compiled, with the reason in `error` — but
/// on the engine's copy only. The copy the API reads kept `enabled: true` and
/// no error, so the list showed a rule as on and healthy that never ran.
async fn rules_not_running(s: &AppState) -> HashMap<Uuid, String> {
    match &s.rules_handle {
        Some(rh) => rh
            .read()
            .await
            .iter()
            .filter(|r| !r.enabled)
            .filter_map(|r| Some((r.id, r.error.clone()?)))
            .collect(),
        None => HashMap::new(),
    }
}

/// Show `rule` with the engine's reason when it is saved as on but could not
/// be prepared to run. A rule saved as off is left as saved. See
/// [`rules_not_running`].
///
/// `enabled` stays as saved: it is the person's choice, and a client that
/// reads a rule and saves it back whole would otherwise turn it off for
/// good, so it stayed off after its device came back. The `error` is what
/// says it is not running.
fn as_the_engine_runs_it(mut rule: Rule, not_running: &HashMap<Uuid, String>) -> Rule {
    if rule.enabled {
        if let Some(why) = not_running.get(&rule.id) {
            rule.error = Some(why.clone());
        }
    }
    rule
}

pub async fn list_automations(
    State(s): State<AppState>,
    _: AutomationsRead,
    Query(params): Query<AutomationListQuery>,
) -> impl IntoResponse {
    // Only the `device_id` filter needs the devices.
    let devices = if params.device_id.is_some() {
        match s.store.list_devices().await {
            Ok(devices) => devices,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    HeaderMap::new(),
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        }
    } else {
        Vec::new()
    };

    // Read before the saved rules are, so the two locks are never held at once.
    let not_running = rules_not_running(&s).await;
    match &s.source_rules_handle {
        Some(rh) => {
            let rules: Vec<Rule> = rh
                .read()
                .await
                .iter()
                .cloned()
                .map(|r| as_the_engine_runs_it(r, &not_running))
                .collect();
            let filtered: Vec<_> = rules
                .iter()
                .filter(|r| {
                    if let Some(ref tag) = params.tag {
                        if !r.tags.contains(tag) {
                            return false;
                        }
                    }
                    if let Some(ref trig) = params.trigger {
                        if !r
                            .all_triggers()
                            .any(|t| trigger_type_name(t) == trig.as_str())
                        {
                            return false;
                        }
                    }
                    if let Some(ref did) = params.device_id {
                        if !rule_references_device(r, did, &devices) {
                            return false;
                        }
                    }
                    // `stale=true` keeps only the rules that failed to load.
                    params.stale != Some(true) || r.error.is_some()
                })
                .cloned()
                .collect();

            let total = filtered.len();
            let offset = params.offset.unwrap_or(0);
            let page: Vec<_> = filtered
                .into_iter()
                .skip(offset)
                .take(params.limit.unwrap_or(usize::MAX))
                .collect();

            let mut headers = HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(&total.to_string()) {
                headers.insert("X-Total-Count", v);
            }
            (StatusCode::OK, headers, Json(json!(page))).into_response()
        }
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            HeaderMap::new(),
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response(),
    }
}

/// Snake-case name of a `Trigger` variant — matches the serde `type` field value.
fn trigger_type_name(trigger: &Trigger) -> &'static str {
    match trigger {
        Trigger::DeviceStateChanged { .. } => "device_state_changed",
        Trigger::MqttMessage { .. } => "mqtt_message",
        Trigger::TimeOfDay { .. } => "time_of_day",
        Trigger::SunEvent { .. } => "sun_event",
        Trigger::WebhookReceived { .. } => "webhook_received",
        Trigger::ManualTrigger => "manual_trigger",
        Trigger::CustomEvent { .. } => "custom_event",
        Trigger::SystemStarted => "system_started",
        Trigger::Cron { .. } => "cron",
        Trigger::DeviceAvailabilityChanged { .. } => "device_availability_changed",
        Trigger::ButtonEvent { .. } => "button_event",
        Trigger::NumericThreshold { .. } => "numeric_threshold",
        Trigger::Periodic { .. } => "periodic",
        Trigger::HubVariableChanged { .. } => "hub_variable_changed",
        Trigger::CalendarEvent { .. } => "calendar_event",
        Trigger::ModeChanged { .. } => "mode_changed",
        Trigger::DeviceBatteryLow { .. } => "device_battery_low",
        Trigger::DeviceBatteryRecovered { .. } => "device_battery_recovered",
        Trigger::AlertRaised { .. } => "alert_raised",
        Trigger::AlertCleared { .. } => "alert_cleared",
        Trigger::AlertAcknowledged { .. } => "alert_acknowledged",
        Trigger::AlertActiveFor { .. } => "alert_active_for",
    }
}

/// Returns `true` if `device_id` appears anywhere in the rule's trigger,
/// conditions, or actions (including nested action groups).
fn rule_references_device(rule: &Rule, device_id: &str, devices: &[DeviceState]) -> bool {
    let in_trigger = rule.all_triggers().any(|trigger| match trigger {
        Trigger::DeviceStateChanged {
            device_id: d,
            device_ids,
            ..
        } => {
            rule_resolver::reference_points_to_device(d, device_id, devices)
                || device_ids
                    .iter()
                    .any(|d| rule_resolver::reference_points_to_device(d, device_id, devices))
        }
        Trigger::DeviceAvailabilityChanged { device_id: d, .. }
        | Trigger::ButtonEvent { device_id: d, .. }
        | Trigger::NumericThreshold { device_id: d, .. } => {
            rule_resolver::reference_points_to_device(d, device_id, devices)
        }
        _ => false,
    });
    if in_trigger {
        return true;
    }

    for cond in &rule.conditions {
        if condition_references_device(cond, device_id, devices) {
            return true;
        }
    }

    rule.actions
        .iter()
        .any(|ra| actions_reference_device(std::slice::from_ref(&ra.action), device_id, devices))
}

fn condition_references_device(cond: &Condition, device_id: &str, devices: &[DeviceState]) -> bool {
    match cond {
        Condition::DeviceState { device_id: d, .. }
        | Condition::TimeElapsed { device_id: d, .. }
        | Condition::DeviceLastChange { device_id: d, .. } => {
            rule_resolver::reference_points_to_device(d, device_id, devices)
        }
        Condition::Not { condition } => condition_references_device(condition, device_id, devices),
        _ => false,
    }
}

fn actions_reference_device(actions: &[Action], device_id: &str, devices: &[DeviceState]) -> bool {
    for action in actions {
        let found = match action {
            Action::SetDeviceState { device_id: d, .. }
            | Action::SetDeviceStatePerMode { device_id: d, .. }
            | Action::FadeDevice { device_id: d, .. } => {
                rule_resolver::reference_points_to_device(d, device_id, devices)
            }
            Action::CaptureDeviceState { device_ids, .. } => device_ids
                .iter()
                .any(|d| rule_resolver::reference_points_to_device(d, device_id, devices)),
            Action::WaitForEvent {
                device_id: Some(d), ..
            }
            | Action::PlayFromRotation {
                device_id: Some(d), ..
            } => rule_resolver::reference_points_to_device(d, device_id, devices),
            Action::Parallel { actions: inner } => {
                actions_reference_device(inner, device_id, devices)
            }
            Action::RepeatUntil { actions: inner, .. } => {
                actions_reference_device(inner, device_id, devices)
            }
            Action::RepeatWhile { actions: inner, .. } => {
                actions_reference_device(inner, device_id, devices)
            }
            Action::RepeatCount { actions: inner, .. } => {
                actions_reference_device(inner, device_id, devices)
            }
            Action::Conditional {
                condition,
                then_actions,
                else_if,
                else_actions,
            } => {
                [condition]
                    .into_iter()
                    .chain(else_if.iter().map(|b| &b.condition))
                    .any(|c| {
                        matches!(c, hc_types::rule::IfCheck::Check(check)
                            if condition_references_device(check, device_id, devices))
                    })
                    || actions_reference_device(then_actions, device_id, devices)
                    || else_if
                        .iter()
                        .any(|branch| actions_reference_device(&branch.actions, device_id, devices))
                    || actions_reference_device(else_actions, device_id, devices)
            }
            Action::PingHost {
                then_actions,
                else_actions,
                ..
            } => {
                actions_reference_device(then_actions, device_id, devices)
                    || actions_reference_device(else_actions, device_id, devices)
            }
            _ => false,
        };
        if found {
            return true;
        }
    }
    false
}

/// Tell every client which rules changed (H2's rule): each as written —
/// what `GET /automations/{id}` returns — or that it's gone. Two admins, or
/// an admin and a file edit, then never overwrite each other unseen.
pub(crate) async fn announce_rules(s: &AppState, ids: &[Uuid]) {
    let written: Vec<Rule> = match (&s.source_rules_handle, &s.rules_handle) {
        (Some(h), _) | (None, Some(h)) => h.read().await.clone(),
        (None, None) => return,
    };
    for id in ids {
        let event = match written.iter().find(|r| r.id == *id) {
            Some(rule) => hc_types::event::Event::RuleChanged {
                timestamp: chrono::Utc::now(),
                rule: Box::new(rule.clone()),
            },
            None => hc_types::event::Event::RuleRemoved {
                timestamp: chrono::Utc::now(),
                rule_id: *id,
            },
        };
        let _ = s.event_bus.publish(event);
    }
}

pub async fn create_automation(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    Json(mut body): Json<serde_json::Value>,
) -> impl IntoResponse {
    // Server is always authoritative on ID for new rules.  Inject a fresh
    // UUID unconditionally — clients may omit `id` or send any value.
    let new_id = Uuid::new_v4();
    body["id"] = serde_json::Value::String(new_id.to_string());

    let rule: Rule = match serde_json::from_value(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": format!("invalid rule body: {e}")
                })),
            )
                .into_response();
        }
    };

    // Validate priority is within practical range.
    if rule.priority < -1000 || rule.priority > 1000 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "priority must be between -1000 and 1000"
            })),
        )
            .into_response();
    }

    // id already set above; assert it round-tripped correctly.
    debug_assert_eq!(rule.id, new_id);

    let compiled_rule = match rule_resolver::compile_rule_for_store(&s.store, &rule).await {
        Ok(rule) => rule,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    if let Err(no) = crate::device_action_roles::may_save_rule(&s, &claims, &compiled_rule).await {
        return no.into_response();
    }

    // Write file first — if this fails the in-memory state is unchanged.
    if let Some(fs) = &s.rule_file_store {
        if let Err(e) = fs.write_rule(&rule) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    // Update live engine handle immediately (don't wait for watcher).
    hold_rules(&s, std::slice::from_ref(&rule), vec![compiled_rule]).await;

    announce_rules(&s, &[rule.id]).await;
    (StatusCode::CREATED, Json(json!(rule))).into_response()
}

/// Give the engine rules whose files the API has just written: `rules` as
/// written, `compiled` as they run. Each goes in place of the rule with its
/// id, else at the end.
///
/// In place, never appended: the file lands whole in one rename, and the
/// watcher reloads it 200 ms later. When the write's last sync to disk took
/// longer than that, the watcher had already added the rule, the API added it
/// again, and the rule ran twice on every trigger until homeCore restarted.
async fn hold_rules(s: &AppState, rules: &[Rule], compiled: Vec<Rule>) {
    if let Some(rh) = &s.source_rules_handle {
        hc_core::rule_loader::upsert_rules(&mut *rh.write().await, rules.iter().cloned());
    }
    if let Some(rh) = &s.rules_handle {
        hc_core::rule_loader::upsert_rules(&mut *rh.write().await, compiled);
    }
}

/// A rule's id, from the path.
///
/// A well-formed id that names no rule is the handler's 404. One that isn't
/// a UUID at all is a 400 — the request is wrong, not the house — answered in
/// JSON like every other refusal here, where axum's own rejection is plain
/// text a client can't read an `error` from.
pub struct RuleId(pub Uuid);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for RuleId {
    type Rejection = axum::response::Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        match Path::<Uuid>::from_request_parts(parts, state).await {
            Ok(Path(id)) => Ok(Self(id)),
            Err(e) => Err((
                e.status(),
                Json(json!({ "error": format!("not an automation id: {}", e.body_text()) })),
            )
                .into_response()),
        }
    }
}

/// Whether the rule engine knows a rule by this id. `true` when there is no
/// rule engine to ask, so a handler that has its own answer for that gives it.
async fn rule_exists(s: &AppState, id: Uuid) -> bool {
    match &s.source_rules_handle {
        Some(rh) => rh.read().await.iter().any(|r| r.id == id),
        None => true,
    }
}

fn rule_not_found() -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "rule not found" })),
    )
        .into_response()
}

pub async fn get_automation(
    State(s): State<AppState>,
    _: AutomationsRead,
    RuleId(id): RuleId,
) -> impl IntoResponse {
    let Some(rh) = &s.source_rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };
    let not_running = rules_not_running(&s).await;
    let rules = rh.read().await;
    match rules.iter().find(|r| r.id == id).cloned() {
        Some(rule) => (
            StatusCode::OK,
            Json(json!(as_the_engine_runs_it(rule, &not_running))),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "rule not found" })),
        )
            .into_response(),
    }
}

/// `GET /automations/:id/ron` — return the rule's on-disk RON file
/// content as `text/plain`. Surfaces the literal authoring artifact
/// (preserving field order and any embedded comments) to read-only
/// clients like `hc-tui` that want to display rules without
/// re-serializing through JSON. Auto-generated rules backed only by
/// the in-memory store (no `.ron` file) return 404.
/// The rule vocabulary — every variant, every field — derived from the types.
///
/// A rule editor needs to know what a rule can contain, and every client so far
/// has kept that table BY HAND. A hand-written mirror of a Rust enum always
/// cracks: core grew `HouseStatusHero`, shipped it on its own default dashboard,
/// and the Dart client's mirror had never heard of it — so it coerced the card
/// to `markdown` and would have saved it back as one.
///
/// The tripwire meant to catch that was hand-written too: the client asserted
/// its OWN table had 18 triggers in it. That measures the mirror, not the thing
/// being mirrored, and it passes happily while core grows a 19th.
///
/// So core now says what it knows, mechanically, and a client can check itself
/// against the real thing. No auth beyond read: it is a description of the
/// software, not of the house.
pub async fn get_rule_vocabulary(_: State<AppState>, _: AutomationsRead) -> impl IntoResponse {
    Json(hc_types::vocabulary::Vocabulary::derive())
}

pub async fn get_automation_ron(
    State(s): State<AppState>,
    _: AutomationsRead,
    RuleId(id): RuleId,
) -> impl IntoResponse {
    if !rule_exists(&s, id).await {
        return rule_not_found();
    }
    let Some(ref store) = s.rule_file_store else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            json!({ "error": "rule file store not available" }).to_string(),
        )
            .into_response();
    };

    let path = match store.find_file(id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                json!({ "error": "rule has no .ron file backing" }).to_string(),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                json!({ "error": e.to_string() }).to_string(),
            )
                .into_response();
        }
    };

    match std::fs::read_to_string(&path) {
        Ok(text) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            text,
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            json!({ "error": format!("read {}: {e}", path.display()) }).to_string(),
        )
            .into_response(),
    }
}

pub async fn update_automation(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    RuleId(id): RuleId,
    Json(mut body): Json<serde_json::Value>,
) -> impl IntoResponse {
    match load_mode_definitions(&s) {
        Ok(definitions) => {
            if let Some(mode_id) = managed_rule_owner(&definitions, id) {
                return managed_rule_response(mode_id, id);
            }
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    // A rule that isn't there is 404 whatever the body says: checked before
    // the body is judged, so a missing rule isn't reported as a bad one.
    if !rule_exists(&s, id).await {
        return rule_not_found();
    }

    // Path id is authoritative — inject it so clients don't need to send it.
    body["id"] = serde_json::Value::String(id.to_string());

    let mut rule: Rule = match serde_json::from_value(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": format!("invalid rule body: {e}")
                })),
            )
                .into_response();
        }
    };

    // Validate priority is within practical range.
    if rule.priority < -1000 || rule.priority > 1000 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "priority must be between -1000 and 1000"
            })),
        )
            .into_response();
    }

    rule.id = id;

    // A rule that can't run is refused — unless it is being saved turned off,
    // as one kept after its alert was deleted is while someone changes its
    // steps: then it is kept, saying why. One that can run carries no error.
    let compiled_rule = match rule_resolver::compile_rule_for_store(&s.store, &rule).await {
        Ok(compiled) => {
            rule.error = None;
            compiled
        }
        Err(e) if !rule.enabled => {
            rule.error = Some(e.to_string());
            rule.clone()
        }
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    if let Err(no) = crate::device_action_roles::may_save_rule(&s, &claims, &compiled_rule).await {
        return no.into_response();
    }

    let Some(source_rh) = &s.source_rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };

    // Check existence and get old name for potential rename.
    let old_name = {
        let rules = source_rh.read().await;
        match rules.iter().find(|r| r.id == id) {
            Some(r) => r.name.clone(),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "rule not found" })),
                )
                    .into_response();
            }
        }
    };

    // Write file — handles rename (deletes old slug file if name changed).
    if let Some(fs) = &s.rule_file_store {
        if let Err(e) = fs.write_rule_renamed(&rule, &old_name) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    // Update live handle.
    {
        let mut rules = source_rh.write().await;
        if let Some(pos) = rules.iter().position(|r| r.id == id) {
            rules[pos] = rule.clone();
        } else {
            rules.push(rule.clone());
        }
    }
    if let Some(rh) = &s.rules_handle {
        let mut rules = rh.write().await;
        if let Some(pos) = rules.iter().position(|r| r.id == id) {
            rules[pos] = compiled_rule;
        } else {
            rules.push(compiled_rule);
        }
    }

    announce_rules(&s, &[id]).await;
    (StatusCode::OK, Json(json!(rule))).into_response()
}

pub async fn delete_automation(
    State(s): State<AppState>,
    _: AutomationsWrite,
    RuleId(id): RuleId,
) -> impl IntoResponse {
    match load_mode_definitions(&s) {
        Ok(definitions) => {
            if let Some(mode_id) = managed_rule_owner(&definitions, id) {
                return managed_rule_response(mode_id, id);
            }
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    let Some(rh) = &s.source_rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };

    // Verify existence before touching the filesystem.
    {
        let rules = rh.read().await;
        if !rules.iter().any(|r| r.id == id) {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "rule not found" })),
            )
                .into_response();
        }
    }

    // Delete the file.
    if let Some(fs) = &s.rule_file_store {
        match fs.delete_rule(id) {
            Ok(false) => {
                // File not found on disk — could have been manually deleted.
                // Still remove from live handle below.
                tracing::warn!(
                    %id,
                    "Deleting rule {id}: its file was not in the rules directory (removed by \
                     hand?), so it was only removed from the running rules"
                );
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
            Ok(true) => {}
        }
    }

    // Remove from live handle.
    rh.write().await.retain(|r| r.id != id);
    if let Some(compiled_rh) = &s.rules_handle {
        compiled_rh.write().await.retain(|r| r.id != id);
    }

    announce_rules(&s, &[id]).await;
    StatusCode::NO_CONTENT.into_response()
}

// ---------- Scenes ----------

/// The ids in `ids` that are not device ids (`<instance>.<local id>`), as a
/// 400 naming them; `None` when every one is.
pub(crate) fn not_device_ids<'a>(
    ids: impl IntoIterator<Item = &'a String>,
) -> Option<(StatusCode, Json<Value>)> {
    let mut bad: Vec<&str> = ids
        .into_iter()
        .map(String::as_str)
        .filter(|id| hc_types::device_id::split(id).is_none())
        .collect();
    if bad.is_empty() {
        return None;
    }
    bad.sort_unstable();
    Some((
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": format!(
                "not device ids (device ids are <instance>.<local id>): {}",
                bad.join(", ")
            ),
            "invalid_device_ids": bad,
        })),
    ))
}

#[derive(Deserialize)]
pub struct SceneUpsertBody {
    pub name: String,
    pub states: HashMap<String, Value>,
}

pub async fn list_scenes(State(s): State<AppState>, _: ScenesRead) -> impl IntoResponse {
    match s.store.list_scenes().await {
        Ok(scenes) => (StatusCode::OK, Json(json!(scenes))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

pub async fn create_scene(
    State(s): State<AppState>,
    ScenesWrite(claims): ScenesWrite,
    Json(body): Json<SceneUpsertBody>,
) -> impl IntoResponse {
    if let Some(bad) = not_device_ids(body.states.keys()) {
        return bad;
    }
    let scene = Scene {
        id: Uuid::new_v4(),
        name: body.name,
        states: body.states,
    };
    if let Err(no) = crate::device_action_roles::may_save_scene(&s, &claims, &scene).await {
        return no;
    }
    match s.store.upsert_scene(&scene).await {
        Ok(_) => (StatusCode::CREATED, Json(json!(scene))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

pub async fn get_scene(
    State(s): State<AppState>,
    _: ScenesRead,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    match s.store.get_scene(id).await {
        Ok(Some(scene)) => (StatusCode::OK, Json(json!(scene))).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "scene not found" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn update_scene(
    State(s): State<AppState>,
    ScenesWrite(claims): ScenesWrite,
    Path(id): Path<Uuid>,
    Json(body): Json<SceneUpsertBody>,
) -> impl IntoResponse {
    if let Some(bad) = not_device_ids(body.states.keys()) {
        return bad.into_response();
    }
    let scene = Scene {
        id,
        name: body.name,
        states: body.states,
    };
    if let Err(no) = crate::device_action_roles::may_save_scene(&s, &claims, &scene).await {
        return no.into_response();
    }

    match s.store.upsert_scene(&scene).await {
        Ok(_) => (StatusCode::OK, Json(json!(scene))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn delete_scene(
    State(s): State<AppState>,
    _: ScenesWrite,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    match s.store.delete_scene(id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "scene not found" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

pub async fn activate_scene(
    State(s): State<AppState>,
    crate::auth_middleware::ScenesRun(claims): crate::auth_middleware::ScenesRun,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let scene = match s.store.get_scene(id).await {
        Ok(Some(sc)) => sc,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "scene not found" })),
            );
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };
    // A scene saved before its device's action was kept for admins.
    if let Err(no) = crate::device_action_roles::may_activate_scene(&s, &claims, &scene).await {
        return no;
    }

    if let Some(ph) = &s.publish {
        if let Err(e) = ph.wait_connected().await {
            return (command_status(&e), Json(json!({ "error": e.to_string() })));
        }
    }
    let mut not_sent: Vec<Value> = Vec::new();
    if let Some(ph) = &s.publish {
        let change = DeviceChange::homecore("scene")
            .with_actor(Some(id.to_string()), Some(scene.name.clone()))
            .with_correlation_id(Some(Uuid::new_v4().to_string()));
        for (device_id, desired) in &scene.states {
            // A device being deleted takes no command: the rest of the scene
            // still plays, and the answer names the one left out.
            if ph.leaving(device_id) {
                let why = hc_mqtt_client::DeviceLeaving(device_id.clone()).to_string();
                tracing::warn!(
                    scene_id = %id,
                    device_id = %device_id,
                    "Scene {} did not command {device_id}: {why}. The rest of the scene was sent",
                    scene.name
                );
                not_sent.push(json!({ "device_id": device_id, "reason": why }));
                continue;
            }
            // If payload is {"actions":[...]}, publish each item in sequence.
            for item in hc_core::executor::scene_commands(desired) {
                let stamped = with_command_change_metadata(item.clone(), &change);
                track_command(&s, device_id, item, &change, &stamped).await;
                let payload =
                    serde_json::to_vec(&stamped).unwrap_or_else(|_| item.to_string().into_bytes());
                if let Err(e) = ph.publish_command(device_id, payload).await {
                    return (command_status(&e), Json(json!({ "error": e.to_string() })));
                }
            }
        }
        // Emit scene activated event.
        let ev = hc_types::event::Event::SceneActivated {
            timestamp: chrono::Utc::now(),
            scene_id: id.to_string(),
            scene_name: scene.name.clone(),
        };
        let _ = s.event_bus.publish(ev);
    }

    let mut answer = json!({ "activated": scene.name });
    if !not_sent.is_empty() {
        answer["not_sent"] = json!(not_sent);
    }
    (StatusCode::OK, Json(answer))
}

// ---------- Scene export / import ----------

/// `GET /api/v1/scenes/export`
/// Returns all scenes as a JSON array (ready to re-import).
pub async fn export_scenes(State(s): State<AppState>, _: ScenesRead) -> impl IntoResponse {
    match s.store.list_scenes().await {
        Ok(scenes) => (StatusCode::OK, Json(json!(scenes))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `POST /api/v1/scenes/import`
/// Accepts a JSON array of scenes; assigns fresh UUIDs and saves each one.
/// Returns `{ imported: N }`.
pub async fn import_scenes(
    State(s): State<AppState>,
    ScenesWrite(claims): ScenesWrite,
    Json(scenes): Json<Vec<hc_types::rule::Scene>>,
) -> impl IntoResponse {
    // The same check as creating or changing one scene. An import used to
    // skip it, so a scene naming something that is no device id (`lamp`, from
    // an export made before ids had an instance) was stored, and every time
    // it ran it failed at that entry with some of its devices commanded and
    // the rest not.
    if let Some(bad) = not_device_ids(scenes.iter().flat_map(|scene| scene.states.keys())) {
        return bad.into_response();
    }
    // All or none: judged before any is stored.
    for scene in &scenes {
        if let Err(no) = crate::device_action_roles::may_save_scene(&s, &claims, scene).await {
            return no.into_response();
        }
    }
    let mut count = 0usize;
    for mut scene in scenes {
        scene.id = Uuid::new_v4();
        if let Err(e) = s.store.upsert_scene(&scene).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        count += 1;
    }
    (StatusCode::CREATED, Json(json!({ "imported": count }))).into_response()
}

// ---------- Automation dry-run ----------

/// `POST /api/v1/automations/{id}/test`
///
/// Evaluates all conditions for the rule and returns whether they pass and
/// which actions *would* fire — without executing them.
pub async fn test_automation(
    State(s): State<AppState>,
    _: AutomationsRead,
    RuleId(id): RuleId,
    Query(q): Query<TestAt>,
) -> impl IntoResponse {
    let clock = match q.clock() {
        Ok(c) => c,
        Err(msg) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": msg })),
            )
        }
    };
    let Some(rh) = &s.rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        );
    };
    let rule = match rh.read().await.iter().find(|r| r.id == id).cloned() {
        Some(r) => r,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "rule not found" })),
            );
        }
    };

    (StatusCode::OK, Json(dry_run(&s, &rule, &clock).await))
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize)]
pub struct RunBody {
    /// Whether its only-ifs still apply (default) or are skipped.
    #[serde(default = "default_true")]
    pub checks: bool,
}

/// `POST /api/v1/automations/{id}/run` — run a rule now, as if its moment
/// came: on or off, paused or resting. With `checks` (the default) its
/// only-ifs decide, as they would; without, it just does its steps. The
/// answer comes before the run does: the run is in its history, and
/// `rule_fired` says when it ran.
pub async fn run_automation(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    RuleId(id): RuleId,
    body: Option<Json<RunBody>>,
) -> impl IntoResponse {
    let checks = body.map(|Json(b)| b.checks).unwrap_or(true);
    let Some(rh) = &s.rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        );
    };
    if !rh.read().await.iter().any(|r| r.id == id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "rule not found" })),
        );
    }
    let actor = claims.actor();
    let (actor_id, actor_name) = match &actor {
        hc_auth::Actor::User { uid, username, .. } => {
            (Some(uid.to_string()), Some(username.clone()))
        }
        hc_auth::Actor::ApiKey { id, label, .. } => (Some(id.to_string()), Some(label.clone())),
        hc_auth::Actor::LocalAdmin { .. } => (None, Some("local admin".to_string())),
    };
    let _ = s.event_bus.publish(hc_types::event::Event::Custom {
        timestamp: chrono::Utc::now(),
        event_type: hc_core::engine::MANUAL_RUN_EVENT.into(),
        payload: json!({
            "rule_id": id,
            "checks": checks,
            "actor_id": actor_id,
            "actor_name": actor_name,
        }),
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({ "rule_id": id, "checks": checks })),
    )
}

/// `GET /api/v1/automations/variables` — the hub variables rules have set,
/// by name, as they are now. Kept in memory: a restart empties them until a
/// rule sets one again.
pub async fn list_hub_variables(
    State(s): State<AppState>,
    _: AutomationsRead,
) -> impl IntoResponse {
    let mut hub: Vec<(String, Value)> = s
        .hub_vars
        .as_ref()
        .map(|h| {
            h.iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect()
        })
        .unwrap_or_default();
    hub.sort_by(|a, b| a.0.cmp(&b.0));
    let hub: serde_json::Map<String, Value> = hub.into_iter().collect();
    Json(json!({ "hub": hub }))
}

/// `GET /api/v1/automations/paused` — the rules another rule has paused
/// (`PauseRule`), until a `ResumeRule` or a person resumes them. Kept in
/// memory: a restart resumes them all.
pub async fn list_paused_rules(State(s): State<AppState>, _: AutomationsRead) -> impl IntoResponse {
    let ids: Vec<Uuid> = s
        .pauses
        .as_ref()
        .map(|p| p.iter().filter(|e| *e.value()).map(|e| *e.key()).collect())
        .unwrap_or_default();
    Json(json!({ "paused": ids }))
}

/// `DELETE /api/v1/automations/{id}/pause` — resume a rule another rule
/// paused, by hand. Announced as `rule_changed`, so screens look again.
pub async fn resume_rule(
    State(s): State<AppState>,
    _: AutomationsWrite,
    RuleId(id): RuleId,
) -> impl IntoResponse {
    let was = s.pauses.as_ref().and_then(|p| p.remove(&id)).is_some();
    // A pause is let go of even for a rule since deleted; one that was never
    // paused and names no rule is 404.
    if !was && !rule_exists(&s, id).await {
        return rule_not_found();
    }
    if was {
        announce_rules(&s, &[id]).await;
    }
    Json(json!({ "rule_id": id, "was_paused": was })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct RepointBody {
    pub from: String,
    pub to: String,
}

/// `POST /api/v1/automations/repoint` — every rule that names one device,
/// now naming another: a sensor replaced, or one deleted. A rule turned off
/// only because the old device was deleted is turned on again.
pub async fn repoint_automations(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Json(body): Json<RepointBody>,
) -> impl IntoResponse {
    let (from, to) = (body.from.trim(), body.to.trim());
    let from = from.strip_prefix("DELETED:").unwrap_or(from);
    if from.is_empty() || to.is_empty() || from == to {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name two different devices: `from` and `to`" })),
        );
    }
    let devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
        }
    };
    if !devices.iter().any(|d| d.device_id == to) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": format!("there is no device `{to}`") })),
        );
    }
    let Some(rfs) = &s.rule_file_store else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rules aren't kept in files here" })),
        );
    };
    match crate::rule_file_store::repoint_device_refs(&rfs.dir, from, to, &devices) {
        Ok(changed) => {
            // Rotations for the old device play on the new one too: left
            // alone, every rule playing them found its device gone.
            let mut rotations_moved = Vec::new();
            match s.store.list_rotations().await {
                Ok(list) => {
                    for mut r in list.into_iter().filter(|r| r.device_id == from) {
                        r.device_id = to.to_string();
                        match hc_core::rotations::save(&s.store, &r, true).await {
                            Ok(true) => rotations_moved.push(r.name),
                            Ok(false) => {}
                            Err(e) => {
                                tracing::warn!(
                                    rotation = %r.name,
                                    "Moving rules from device {from} to {to}: rotation {:?} could \
                                     not be moved with them ({e}); it still plays on {from}",
                                    r.name
                                )
                            }
                        }
                    }
                }
                Err(e) => tracing::warn!(
                    "Moving rules from device {from} to {to}: the rotations could not be read \
                     ({e}), so any playing on {from} were not moved"
                ),
            }
            (
                StatusCode::OK,
                Json(json!({ "changed": changed, "rotations": rotations_moved })),
            )
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// `?at=` on a dry run: the time to judge the rule's checks at.
#[derive(Debug, Default, Deserialize)]
pub struct TestAt {
    pub at: Option<String>,
}

/// The time a dry run judges by: now, or the one asked for.
#[derive(Debug, Clone, Copy)]
pub struct DryClock {
    pub now: chrono::DateTime<chrono::Utc>,
    pub local: chrono::NaiveTime,
    /// Asked for, rather than now.
    pub chosen: bool,
}

impl TestAt {
    /// `at` as a time: an RFC 3339 instant, a house-local `2026-10-18T22:30`
    /// (seconds optional), or a time of day today (`22:30`).
    pub fn clock(&self) -> Result<DryClock, String> {
        let Some(raw) = self.at.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            let now = hc_time::now_local();
            return Ok(DryClock {
                now: now.with_timezone(&chrono::Utc),
                local: now.time(),
                chosen: false,
            });
        };
        let tz = hc_time::configured_tz();
        let local = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
            dt.with_timezone(&tz)
        } else {
            let naive = ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"]
                .iter()
                .find_map(|f| chrono::NaiveDateTime::parse_from_str(raw, f).ok())
                .or_else(|| {
                    ["%H:%M:%S", "%H:%M"].iter().find_map(|f| {
                        chrono::NaiveTime::parse_from_str(raw, f)
                            .ok()
                            .map(|t| hc_time::now_local().date_naive().and_time(t))
                    })
                })
                .ok_or_else(|| {
                    format!("`at` must be a date and time like 2026-10-18T22:30, or a time like 22:30 — not `{raw}`")
                })?;
            use chrono::TimeZone;
            tz.from_local_datetime(&naive)
                .earliest()
                .ok_or_else(|| format!("`{raw}` doesn't happen in this house's time zone"))?
        };
        Ok(DryClock {
            now: local.with_timezone(&chrono::Utc),
            local: local.time(),
            chosen: true,
        })
    }
}

/// `POST /api/v1/automations/test` — the same dry run, for a rule that isn't
/// saved: an editor's draft (E6). Its device names are resolved as saving it
/// would; one that resolves to nothing is the answer, not an error.
pub async fn test_draft_automation(
    State(s): State<AppState>,
    _: AutomationsRead,
    Query(q): Query<TestAt>,
    Json(mut body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let clock = match q.clock() {
        Ok(c) => c,
        Err(msg) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": msg })),
            )
        }
    };
    if body.get("id").is_none() {
        body["id"] = json!(Uuid::nil());
    }
    let draft: Rule = match serde_json::from_value(body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": format!("invalid rule body: {e}") })),
            );
        }
    };
    match hc_core::rule_resolver::compile_rule_for_store(&s.store, &draft).await {
        Ok(rule) => (StatusCode::OK, Json(dry_run(&s, &rule, &clock).await)),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// Each condition evaluated against the house now — or at a time asked for,
/// as far as a time can be: the clock moves, the devices stay as they are.
async fn dry_run(s: &AppState, rule: &Rule, clock: &DryClock) -> serde_json::Value {
    let mut condition_results = Vec::new();
    let mut all_pass = true;

    for condition in &rule.conditions {
        let detail = eval_condition_dry_detail(condition, &s.store, clock, s).await;
        if !detail.passed {
            all_pass = false;
        }
        condition_results.push(serde_json::to_value(&detail).unwrap_or(serde_json::Value::Null));
    }

    let mut out = json!({
        "rule_id": rule.id,
        "rule_name": rule.name,
        "conditions_pass": all_pass,
        "conditions": condition_results,
        "would_fire": all_pass,
        "actions": serde_json::to_value(&rule.actions).unwrap_or(serde_json::Value::Null),
    });
    if clock.chosen {
        out["at"] = json!(clock.now);
    }
    out
}

#[derive(serde::Serialize)]
struct ConditionDetail {
    condition: serde_json::Value,
    passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

async fn eval_condition_dry_detail(
    condition: &hc_types::rule::Condition,
    store: &StateStore,
    clock: &DryClock,
    world: &AppState,
) -> ConditionDetail {
    use hc_types::rule::Condition;
    let cond_json = serde_json::to_value(condition).unwrap_or(serde_json::Value::Null);

    match condition {
        Condition::DeviceState {
            device_id,
            attribute,
            op,
            value,
        } => {
            let device = match store.get_device(device_id).await {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return ConditionDetail {
                        condition: cond_json,
                        passed: false,
                        actual: None,
                        expected: Some(value.clone()),
                        elapsed_ms: None,
                        reason: Some(format!("device '{device_id}' not found")),
                    };
                }
                Err(e) => {
                    return ConditionDetail {
                        condition: cond_json,
                        passed: false,
                        actual: None,
                        expected: Some(value.clone()),
                        elapsed_ms: None,
                        reason: Some(format!("store error: {e}")),
                    };
                }
            };
            match device.attributes.get(attribute) {
                None => ConditionDetail {
                    condition: cond_json,
                    passed: false,
                    actual: None,
                    expected: Some(value.clone()),
                    elapsed_ms: None,
                    reason: Some(format!("attribute '{attribute}' not present")),
                },
                Some(actual) => {
                    let passed = compare_values(actual, op, value);
                    ConditionDetail {
                        condition: cond_json,
                        passed,
                        actual: Some(actual.clone()),
                        expected: Some(value.clone()),
                        elapsed_ms: None,
                        reason: None,
                    }
                }
            }
        }
        Condition::TimeWindow { start, end } => {
            let now = clock.local;
            let passed = if start <= end {
                now >= *start && now <= *end
            } else {
                now >= *start || now <= *end
            };
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: Some(json!(now.to_string())),
                expected: Some(json!(format!("{start}–{end}"))),
                elapsed_ms: None,
                reason: None,
            }
        }
        Condition::ScriptExpression { script } => {
            let script = script.clone();
            let result = tokio::task::spawn_blocking(move || {
                hc_scripting::ScriptRuntime::new()
                    .eval_condition(&script)
                    .ok()
            })
            .await
            .ok()
            .flatten();
            ConditionDetail {
                condition: cond_json,
                passed: result.unwrap_or(false),
                actual: None,
                expected: None,
                elapsed_ms: None,
                reason: if result.is_none() {
                    Some("script error".into())
                } else if clock.chosen {
                    // Scripts read the real clock, whatever time was asked.
                    Some("a script is judged now, not at the time asked".into())
                } else {
                    None
                },
            }
        }
        Condition::TimeElapsed {
            device_id,
            attribute: _,
            duration_secs,
        } => {
            let device = match store.get_device(device_id).await {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return ConditionDetail {
                        condition: cond_json,
                        passed: false,
                        actual: None,
                        expected: None,
                        elapsed_ms: None,
                        reason: Some(format!("device '{device_id}' not found")),
                    };
                }
                Err(e) => {
                    return ConditionDetail {
                        condition: cond_json,
                        passed: false,
                        actual: None,
                        expected: None,
                        elapsed_ms: None,
                        reason: Some(format!("store error: {e}")),
                    };
                }
            };
            // Dry-run uses last_seen as the conservative elapsed baseline.
            let elapsed_secs = (clock.now - device.last_seen).num_seconds().max(0);
            let passed = elapsed_secs as u64 >= *duration_secs;
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: None,
                expected: None,
                elapsed_ms: Some(elapsed_secs * 1000),
                reason: if !passed {
                    Some(format!(
                        "only {elapsed_secs}s elapsed, need {duration_secs}s"
                    ))
                } else {
                    None
                },
            }
        }
        Condition::DeviceLastChange {
            device_id,
            kind,
            source,
            actor_id,
            actor_name,
        } => {
            let device = match store.get_device(device_id).await {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return ConditionDetail {
                        condition: cond_json,
                        passed: false,
                        actual: None,
                        expected: None,
                        elapsed_ms: None,
                        reason: Some(format!("device '{device_id}' not found")),
                    };
                }
                Err(e) => {
                    return ConditionDetail {
                        condition: cond_json,
                        passed: false,
                        actual: None,
                        expected: None,
                        elapsed_ms: None,
                        reason: Some(format!("store error: {e}")),
                    };
                }
            };

            let Some(change) = device.last_change else {
                return ConditionDetail {
                    condition: cond_json,
                    passed: false,
                    actual: None,
                    expected: None,
                    elapsed_ms: None,
                    reason: Some(format!("device '{device_id}' has no last_change metadata")),
                };
            };

            let passed = kind.as_ref().map(|v| *v == change.kind).unwrap_or(true)
                && source
                    .as_deref()
                    .map(|v| change.source.as_deref() == Some(v))
                    .unwrap_or(true)
                && actor_id
                    .as_deref()
                    .map(|v| change.actor_id.as_deref() == Some(v))
                    .unwrap_or(true)
                && actor_name
                    .as_deref()
                    .map(|v| change.actor_name.as_deref() == Some(v))
                    .unwrap_or(true);

            ConditionDetail {
                condition: cond_json,
                passed,
                actual: Some(json!({
                    "kind": change.kind,
                    "source": change.source,
                    "actor_id": change.actor_id,
                    "actor_name": change.actor_name,
                    "correlation_id": change.correlation_id,
                    "changed_at": change.changed_at,
                })),
                expected: Some(json!({
                    "kind": kind,
                    "source": source,
                    "actor_id": actor_id,
                    "actor_name": actor_name,
                })),
                elapsed_ms: None,
                reason: if passed {
                    None
                } else {
                    Some("last_change metadata did not match requested filters".into())
                },
            }
        }
        Condition::Not { condition: inner } => {
            let mut inner_detail =
                Box::pin(eval_condition_dry_detail(inner, store, clock, world)).await;
            inner_detail.passed = !inner_detail.passed;
            inner_detail.condition = cond_json;
            if inner_detail.reason.is_none() && !inner_detail.passed {
                inner_detail.reason = Some("negated condition passed (outer Not fails)".into());
            }
            inner_detail
        }
        Condition::And { conditions } => {
            let mut passed = true;
            let mut reason = None;
            for c in conditions {
                let detail = Box::pin(eval_condition_dry_detail(c, store, clock, world)).await;
                if !detail.passed {
                    passed = false;
                    reason = Some(
                        detail
                            .reason
                            .unwrap_or_else(|| "sub-condition failed".into()),
                    );
                    break;
                }
            }
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: None,
                expected: None,
                elapsed_ms: None,
                reason,
            }
        }
        Condition::Or { conditions } => {
            let mut passed = false;
            for c in conditions {
                let detail = Box::pin(eval_condition_dry_detail(c, store, clock, world)).await;
                if detail.passed {
                    passed = true;
                    break;
                }
            }
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: None,
                expected: None,
                elapsed_ms: None,
                reason: if !passed {
                    Some("no sub-condition passed".into())
                } else {
                    None
                },
            }
        }
        Condition::Xor { conditions } => {
            let mut count = 0usize;
            for c in conditions {
                let detail = Box::pin(eval_condition_dry_detail(c, store, clock, world)).await;
                if detail.passed {
                    count += 1;
                }
            }
            let passed = count == 1;
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: Some(json!(count)),
                expected: Some(json!(1)),
                elapsed_ms: None,
                reason: if !passed {
                    Some(format!("{count} sub-conditions passed, need exactly 1"))
                } else {
                    None
                },
            }
        }
        Condition::PrivateBooleanIs { name, value } => {
            // A rule's private booleans live in the engine, per rule; a test
            // can't read them. Said so — "can't tell", not "no".
            ConditionDetail {
                condition: cond_json,
                passed: false,
                actual: None,
                expected: Some(json!(value)),
                elapsed_ms: None,
                reason: Some(format!(
                    "can't tell in a test: private boolean '{name}' is kept by the running rule"
                )),
            }
        }
        Condition::HubVariable { name, op, value } => {
            // The hub variables as they are now — a test at another time
            // still sees today's values.
            let actual = world
                .hub_vars
                .as_ref()
                .and_then(|v| v.get(name).map(|e| e.value().clone()));
            let passed = actual
                .as_ref()
                .is_some_and(|a| compare_values(a, op, value));
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: actual.clone(),
                expected: Some(value.clone()),
                elapsed_ms: None,
                reason: match (&actual, passed) {
                    (None, _) => Some(format!("hub variable '{name}' isn't set")),
                    (Some(a), false) => Some(format!("hub variable '{name}' is {a}")),
                    _ => None,
                },
            }
        }
        Condition::ModeIs { mode_id, on } => {
            // Dry-run checks the persisted device state.
            let actual_on = match store.get_device(mode_id).await {
                Ok(Some(d)) => d
                    .attributes
                    .get("on")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                _ => false,
            };
            let passed = actual_on == *on;
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: Some(json!(actual_on)),
                expected: Some(json!(on)),
                elapsed_ms: None,
                reason: if !passed {
                    Some(format!(
                        "mode '{mode_id}' is {} (expected {})",
                        actual_on, on
                    ))
                } else {
                    None
                },
            }
        }
        // The alerts as they are now: a test at another time can't know
        // which would be active then.
        Condition::AlertActive { .. } | Condition::NoAlertActive { .. } => {
            let active = world.alerts.as_ref().map(|a| a.list()).unwrap_or_default();
            let (passed, trace) = hc_core::engine::alert_check(condition, &active, None);
            ConditionDetail {
                condition: cond_json,
                passed,
                actual: trace.actual,
                expected: None,
                elapsed_ms: None,
                reason: Some(trace.reason),
            }
        }
        Condition::TriggerAlertActive => ConditionDetail {
            condition: cond_json,
            passed: true,
            actual: None,
            expected: None,
            elapsed_ms: None,
            reason: Some("a test has no alert that started it — taken as still active".into()),
        },
        Condition::CalendarActive {
            calendar_id,
            title_contains,
        } => {
            // As the engine checks it, at the moment being tested.
            let Some(cal) = world.calendar.as_ref() else {
                return ConditionDetail {
                    condition: cond_json,
                    passed: false,
                    actual: None,
                    expected: None,
                    elapsed_ms: None,
                    reason: Some("no calendars are set up".into()),
                };
            };
            let at = clock.now;
            let entries = cal.read().await;
            let found = entries
                .iter()
                .filter(|e| calendar_id.as_ref().is_none_or(|c| e.id == *c))
                .flat_map(|e| e.events.iter())
                .find(|ev| {
                    ev.start <= at
                        && at < ev.end
                        && title_contains
                            .as_ref()
                            .is_none_or(|t| ev.summary.to_lowercase().contains(&t.to_lowercase()))
                })
                .map(|ev| ev.summary.clone());
            ConditionDetail {
                condition: cond_json,
                passed: found.is_some(),
                actual: found.as_ref().map(|t| json!(t)),
                expected: None,
                elapsed_ms: None,
                reason: found
                    .is_none()
                    .then(|| "no matching calendar event at that time".into()),
            }
        }
    }
}

fn compare_values(
    actual: &serde_json::Value,
    op: &hc_types::rule::CompareOp,
    expected: &serde_json::Value,
) -> bool {
    use hc_types::rule::CompareOp;
    match op {
        CompareOp::Eq => actual == expected,
        CompareOp::Ne => actual != expected,
        CompareOp::Gt => actual
            .as_f64()
            .zip(expected.as_f64())
            .map(|(a, b)| a > b)
            .unwrap_or(false),
        CompareOp::Gte => actual
            .as_f64()
            .zip(expected.as_f64())
            .map(|(a, b)| a >= b)
            .unwrap_or(false),
        CompareOp::Lt => actual
            .as_f64()
            .zip(expected.as_f64())
            .map(|(a, b)| a < b)
            .unwrap_or(false),
        CompareOp::Lte => actual
            .as_f64()
            .zip(expected.as_f64())
            .map(|(a, b)| a <= b)
            .unwrap_or(false),
    }
}

// ---------- Rule import / export ----------

/// `GET /api/v1/automations/export`
/// Returns all rules as a JSON array (ready to re-import).
pub async fn export_automations(
    State(s): State<AppState>,
    _: AutomationsRead,
) -> impl IntoResponse {
    let not_running = rules_not_running(&s).await;
    match &s.source_rules_handle {
        Some(rh) => {
            let rules: Vec<Rule> = rh
                .read()
                .await
                .iter()
                .cloned()
                .map(|r| as_the_engine_runs_it(r, &not_running))
                .collect();
            (StatusCode::OK, Json(json!(rules)))
        }
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        ),
    }
}

/// `POST /api/v1/automations/import`
/// Accepts a JSON array of rules; assigns fresh UUIDs and writes each as a RON file.
pub async fn import_automations(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    Json(rules): Json<Vec<Rule>>,
) -> impl IntoResponse {
    if s.source_rules_handle.is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        );
    }

    // ── Phase 1: validate everything, write nothing ──────────────────────
    //
    // An import is one operation, not N. Compiling and committing rule-by-rule
    // meant the first bad reference aborted mid-file, leaving the rules before
    // it already on disk and live, with no record of which had landed — a
    // half-imported ruleset is worse than a rejected one, because the half
    // that ran is automation the operator did not knowingly enable.
    //
    // One device snapshot for the whole batch, rather than re-reading the
    // registry per rule: 42 rules previously meant 42 full device listings,
    // and rules validated against subtly different views of the world.
    let devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };

    let mut prepared: Vec<(Rule, Rule)> = Vec::with_capacity(rules.len());
    let mut failures: Vec<serde_json::Value> = Vec::new();
    for (index, mut rule) in rules.into_iter().enumerate() {
        // Import always creates; the ids in the file are not honoured.
        rule.id = Uuid::new_v4();
        match rule_resolver::compile_rule(&rule, &devices) {
            Ok(compiled) => prepared.push((rule, compiled)),
            // Collect every failure rather than the first. An export that
            // predates a device rename can have dozens, and fixing them one
            // round-trip at a time is its own kind of broken.
            Err(e) => failures.push(json!({
                "index": index,
                "name": rule.name,
                "error": e.to_string(),
            })),
        }
    }

    if !failures.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": format!(
                    "{} of {} rules could not be resolved; nothing was imported",
                    failures.len(),
                    failures.len() + prepared.len()
                ),
                "failures": failures,
                "imported": 0,
            })),
        );
    }

    // Nothing imported that its importer may not save.
    for (_, compiled) in &prepared {
        if let Err(no) = crate::device_action_roles::may_save_rule(&s, &claims, compiled).await {
            return no;
        }
    }

    // ── Phase 2: commit to disk, rolling back on failure ─────────────────
    if let Some(fs) = &s.rule_file_store {
        let mut written: Vec<Uuid> = Vec::with_capacity(prepared.len());
        for (rule, _) in &prepared {
            match fs.write_rule(rule) {
                Ok(_) => written.push(rule.id),
                Err(e) => {
                    // Undo the files already written so a disk error leaves the
                    // rules directory as it was found.
                    let mut rollback_failed = Vec::new();
                    for id in &written {
                        if let Err(re) = fs.delete_rule(*id) {
                            rollback_failed.push(format!("{id}: {re}"));
                        }
                    }
                    if !rollback_failed.is_empty() {
                        tracing::error!(
                            failures = ?rollback_failed,
                            "Importing automations failed writing rule {} ({e}), and undoing the \
                             import could not remove every rule file it had written: \
                             {rollback_failed:?}. Remove those from the rules directory by hand",
                            rule.id
                        );
                    }
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "error": e.to_string(),
                            "imported": 0,
                            "rollback_incomplete": rollback_failed,
                        })),
                    );
                }
            }
        }
    }

    // ── Phase 3: publish ─────────────────────────────────────────────────
    //
    // One lock acquisition each, so a concurrent reader sees the batch whole
    // or not at all rather than catching it partway through.
    let saved: Vec<Rule> = prepared.iter().map(|(rule, _)| rule.clone()).collect();
    hold_rules(
        &s,
        &saved,
        prepared.into_iter().map(|(_, compiled)| compiled).collect(),
    )
    .await;

    announce_rules(&s, &saved.iter().map(|r| r.id).collect::<Vec<_>>()).await;
    (
        StatusCode::CREATED,
        Json(json!({ "imported": saved.len(), "rules": saved })),
    )
}

// ---------- Plugins ----------

/// Who published a plugin, as a person reads it: a source's plugin by its
/// repo and the source's name, the rest as [`describe_publisher`] says.
///
/// [`describe_publisher`]: crate::plugin_install::describe_publisher
fn publisher_words(s: &AppState, publisher: &str) -> String {
    match &s.sources {
        Some(sources) => sources.describe_publisher(publisher),
        None => crate::plugin_install::describe_publisher(publisher),
    }
}

pub async fn list_plugins(State(s): State<AppState>, _: PluginsRead) -> impl IntoResponse {
    let hosted = crate::plugin_runtime_handlers::hosted_plugin_ids(&s);
    let hosted_contained = crate::plugin_runtime_handlers::contained_hosted(&s);
    // Who published each: the registry key, an upload, a runtime placement
    // or homecore.toml. Empty for one installed before publishers were kept.
    let publishers = match &s.managed_plugins {
        Some(mp) => Some((InstalledPublishers::take(&s, mp).await, mp.clone())),
        None => None,
    };
    let map = s.plugins.read().await;
    // Placed on a runtime and never heard from: listed all the same, so it
    // can be looked at, let out of its folder or removed.
    let waiting = crate::plugin_runtime_handlers::placed_and_unheard(&s, &map);
    let list: Vec<_> = map
        .values()
        .chain(waiting.iter())
        .map(|r| {
            let mut placed =
                crate::plugin_runtime_handlers::as_seen_placed(r, &hosted, &hosted_contained);
            crate::plugin_runtime_handlers::with_runtime_word(&s, &map, &mut placed);
            let mut seen = json!(placed);
            crate::plugin_references::hide_from_clients(&mut seen);
            if let Some((p, mp)) = &publishers {
                let publisher = p.publisher_of(&r.plugin_id);
                seen["publisher_label"] = json!(if publisher.is_empty() {
                    String::new()
                } else {
                    publisher_words(&s, &publisher)
                });
                seen["publisher"] = json!(publisher);
                with_identity(&mut seen, &r.plugin_id, p, mp);
            }
            with_health(&s, &r.plugin_id, seen)
        })
        .collect();
    (StatusCode::OK, Json(json!(list)))
}

/// What a plugin placed on a plugin runtime says beside the rest: the
/// runtime it runs on and, for one from a source, the source, who published it
/// and what it may have there beyond its own folder.
fn with_placement(
    seen: &mut Value,
    p: &hc_state::plugin_runtime_store::PlacementRecord,
    runtime_names: &HashMap<String, (String, String)>,
    plugins_dir: Option<&std::path::Path>,
) {
    // Its icons were kept here when it was installed.
    if let Some(dir) = plugins_dir {
        let kept = |dark| crate::plugin_icon::placed_icon_path(dir, &p.plugin_id, dark);
        let usual = kept(false);
        seen["has_icon"] = json!(usual.is_some());
        seen["has_icon_dark"] = json!(usual.is_some() && kept(true) != usual);
    }
    let (name, kind) = runtime_names
        .get(&p.runtime_id)
        .cloned()
        .unwrap_or_default();
    seen["runtime"] = json!({ "id": p.runtime_id, "name": name, "kind": kind });
    if let Some(source) = crate::sources::source_id_of(&p.source) {
        seen["source"] = json!(source);
        seen["publisher"] = json!(p.publisher);
        seen["asks"] = json!(p.asks);
    }
    // Who turned its containment off and when, while it is off.
    if !p.uncontained_by.is_empty() {
        seen["uncontained_by"] = json!(p.uncontained_by);
        seen["uncontained_at"] = json!(p.uncontained_at);
    }
}

/// Which package a plugin runs (`plugin.zwave` for `plugin.zwave-2`, its own
/// id otherwise) and the name the operator gave it, if any.
fn with_identity(
    seen: &mut Value,
    id: &str,
    publishers: &InstalledPublishers,
    mp: &crate::managed_plugins::ManagedPluginStore,
) {
    seen["package"] = json!(publishers.package_of(id).unwrap_or_else(|| id.to_string()));
    seen["display_name"] = json!(mp.name_of(id));
    // Whether `GET /plugins/{id}/icon` has a picture to give.
    let record = mp.record(id);
    // The source it was installed from, when it is not homeCore's own.
    seen["source"] = json!(record
        .as_ref()
        .and_then(|r| crate::sources::source_id_of(&r.source).map(str::to_string)));
    // The name its package had when installed, for when no Catalog lists it.
    seen["package_name"] = json!(record.as_ref().map(|r| r.name.clone()));
    seen["has_icon"] = json!(record.as_ref().is_some_and(|r| !r.icon.is_empty()));
    seen["has_icon_dark"] = json!(record.as_ref().is_some_and(|r| !r.icon_dark.is_empty()));
    // Who turned its containment off and when, while it is off.
    if let Some(r) = record.as_ref().filter(|r| !r.uncontained_by.is_empty()) {
        seen["uncontained_by"] = json!(r.uncontained_by);
        seen["uncontained_at"] = json!(r.uncontained_at);
    }
    if let Some(p) = publishers.placements.get(id) {
        with_placement(
            seen,
            p,
            &publishers.runtime_names,
            publishers.plugins_dir.as_deref(),
        );
    }
}

/// A registry plugin as the Catalog is given it: the index's entry, with
/// whether `GET /plugins/catalog/{id}/icon` has a picture to give.
fn catalog_entry(p: &crate::registry::RegistryPlugin) -> Value {
    let mut entry = json!(p);
    entry["source"] = json!({
        "id": crate::sources::OFFICIAL_ID,
        "name": "homeCore",
        "kind": "official",
    });
    entry["reviewed"] = json!(true);
    entry["has_icon"] = json!(p.icon.is_some());
    entry["has_icon_dark"] = json!(p.icon.is_some() && p.icon_dark.is_some());
    entry
}

/// `GET /plugins/ui` — which plugins carry their own screens, and where they
/// go: for anyone who can see devices, since a plugin's device panel is shown
/// to everyone who opens one of its devices. Only active plugins: a UI is
/// offered only while the plugin it talks to is running.
pub async fn list_plugin_uis(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    let map = s.plugins.read().await;
    let mut out: Vec<_> = map
        .values()
        .filter(|r| r.status == "active")
        .filter_map(|r| {
            r.ui.as_ref()
                .map(|ui| json!({ "plugin_id": r.plugin_id, "ui": ui }))
        })
        .collect();
    out.sort_by(|a, b| a["plugin_id"].as_str().cmp(&b["plugin_id"].as_str()));
    Json(out)
}

/// The largest UI file passed through, and the size of each piece asked for:
/// a piece goes over MQTT as base64 in JSON, under the broker's 256 KiB.
const UI_FILE_MAX: usize = 20 * 1024 * 1024;
const UI_CHUNK: usize = 128 * 1024;

/// `GET /plugins/{id}/ui/{build}/{file}` — one file of a plugin's own UI,
/// asked of the running plugin (which carries it) and passed through. Nothing
/// is kept here. `build` must be the one the plugin declares now, which is
/// what lets a file be cached for good: a rebuilt UI has a new address.
pub async fn get_plugin_ui_file(
    State(s): State<AppState>,
    _: DevicesRead,
    Path((id, build, file)): Path<(String, String, String)>,
) -> axum::response::Response {
    use axum::http::header;
    let not_found =
        |why: &str| (StatusCode::NOT_FOUND, Json(json!({ "error": why }))).into_response();
    let ui = {
        let map = s.plugins.read().await;
        match map.get(&id) {
            Some(r) if r.status == "active" => r.ui.clone(),
            _ => None,
        }
    };
    let Some(ui) = ui else {
        return not_found("that plugin isn't running, or has no UI");
    };
    if ui.build != build {
        return (
            StatusCode::GONE,
            Json(json!({ "error": "the plugin carries another build now", "build": ui.build })),
        )
            .into_response();
    }
    if !hc_types::plugin_ui::relative_path(&file) {
        return not_found("no such file");
    }
    // Decided before the plugin is asked: a file that would be refused was
    // fetched whole first, up to 20 MB in pieces over MQTT.
    let Some(content_type) = ui_content_type(&file) else {
        return not_found("not a kind of file a UI serves");
    };
    let bytes = match fetch_plugin_file(&s, &id, "ui_file", &file).await {
        Ok(b) => b,
        Err((code, body)) => return (code, Json(body)).into_response(),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

/// The content type a plugin's UI file is served with, by its extension;
/// `None` for a kind of file a UI doesn't serve.
///
/// Rive drawings (`.riv`, which the plugin guide tells authors to ship), JPEG
/// and GIF pictures, `.woff` fonts and WebAssembly used to be refused, so a
/// screen that carried one showed a broken picture or never started.
fn ui_content_type(file: &str) -> Option<&'static str> {
    let ext = file.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    Some(match ext.as_str() {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        "riv" => "application/octet-stream",
        _ => return None,
    })
}

/// `ui_file` (its UI) or `plugin_file` (files it keeps while it runs) — in
/// pieces, and put them together. The error is the status and body to send.
async fn fetch_plugin_file(
    s: &AppState,
    id: &str,
    request: &str,
    file: &str,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    let Some(ref rpc) = s.management_rpc else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "plugins can't be asked" }),
        ));
    };
    fetch_plugin_file_with(rpc, id, request, file).await
}

/// The same, given the management channel: also what a rule's Notify step
/// fetches a picture with (`PluginFilesRpc`).
pub(crate) async fn fetch_plugin_file_with(
    rpc: &crate::management_rpc::ManagementRpc,
    id: &str,
    request: &str,
    file: &str,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    use base64::Engine;
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let reply = match rpc
            .request(
                id,
                request,
                Some(json!({ "file": file, "offset": bytes.len(), "max": UI_CHUNK })),
            )
            .await
        {
            Ok(r) => r,
            Err(e) if e.contains("not found") || e.contains("no such") => {
                return Err((StatusCode::NOT_FOUND, json!({ "error": e })))
            }
            Err(e) => return Err((StatusCode::BAD_GATEWAY, json!({ "error": e }))),
        };
        let piece = reply["data"].as_str().unwrap_or("");
        match base64::engine::general_purpose::STANDARD.decode(piece) {
            Ok(b) => bytes.extend_from_slice(&b),
            Err(_) => {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": "the plugin sent a bad piece" }),
                ))
            }
        }
        if bytes.len() > UI_FILE_MAX {
            return Err((
                StatusCode::BAD_GATEWAY,
                json!({ "error": "the file is too large" }),
            ));
        }
        match plugin_file_ended(reply["done"].as_bool(), piece.is_empty()) {
            Ok(true) => return Ok(bytes),
            Ok(false) => {}
            Err(why) => {
                tracing::warn!(
                    plugin_id = %id,
                    file,
                    bytes = bytes.len(),
                    "Plugin {id} stopped sending {file} after {} bytes: {why}. The request gets \
                     502 rather than part of the file; asking again starts over",
                    bytes.len()
                );
                return Err((
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": format!("the plugin stopped sending the file: {why}") }),
                ));
            }
        }
    }
}

/// Whether a piece is a file's last: the plugin says `done`, or says nothing
/// of it (a plugin that sends a file whole).
///
/// An empty piece that said more was to come also ended the file, as if it
/// were whole: the part fetched so far was served with a 200 and cached for a
/// year under an address that never changes.
fn plugin_file_ended(done: Option<bool>, piece_is_empty: bool) -> Result<bool, &'static str> {
    match (done, piece_is_empty) {
        (Some(false), true) => Err("it sent an empty piece and said there was more"),
        (Some(false), false) => Ok(false),
        _ => Ok(true),
    }
}

#[cfg(test)]
mod plugin_file_tests {
    use super::plugin_file_ended;

    /// An empty piece with more promised used to end the file as if it were
    /// complete, so a cut-off file was served and cached for good.
    #[test]
    fn an_empty_piece_with_more_promised_is_an_error_not_the_end() {
        assert_eq!(plugin_file_ended(Some(false), false), Ok(false));
        assert_eq!(plugin_file_ended(Some(true), false), Ok(true));
        assert_eq!(
            plugin_file_ended(Some(true), true),
            Ok(true),
            "an empty file"
        );
        assert_eq!(plugin_file_ended(None, false), Ok(true), "sent whole");
        assert!(plugin_file_ended(Some(false), true).is_err());
    }
}

/// The largest file a plugin keeps that is passed through: pictures, not media.
const PLUGIN_FILE_MAX: usize = 4 * 1024 * 1024;

/// `GET /plugins/{id}/files/{file}` — a file a running plugin keeps while it
/// runs (a channel's icon, a cached picture), asked of the plugin and passed
/// through; nothing is kept here. Pictures only. **A file's name is its
/// identity**: a plugin writes a new name when the contents change (hc-roku
/// names an icon by channel and version), so the answer is cached for good.
pub async fn get_plugin_file(
    State(s): State<AppState>,
    _: DevicesRead,
    Path((id, file)): Path<(String, String)>,
) -> axum::response::Response {
    use axum::http::header;
    let not_found =
        |why: &str| (StatusCode::NOT_FOUND, Json(json!({ "error": why }))).into_response();
    let running = {
        let map = s.plugins.read().await;
        matches!(map.get(&id), Some(r) if r.status == "active")
    };
    if !running {
        return not_found("that plugin isn't running");
    }
    if !hc_types::plugin_ui::relative_path(&file) {
        return not_found("no such file");
    }
    let ext = file.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let content_type = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return not_found("not a kind of file a plugin passes on"),
    };
    let bytes = match fetch_plugin_file(&s, &id, "plugin_file", &file).await {
        Ok(b) => b,
        Err((code, body)) => return (code, Json(body)).into_response(),
    };
    if bytes.len() > PLUGIN_FILE_MAX {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "the file is too large" })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
        ],
        bytes,
    )
        .into_response()
}

/// `GET /plugins/status` — the same list, minus the parts that never change.
///
/// For clients that poll to keep a view current. See [`crate::PluginStatus`]
/// for why this exists rather than everyone re-reading `GET /plugins`.
pub async fn list_plugin_status(State(s): State<AppState>, _: PluginsRead) -> impl IntoResponse {
    let hosted = crate::plugin_runtime_handlers::hosted_plugin_ids(&s);
    let hosted_contained = crate::plugin_runtime_handlers::contained_hosted(&s);
    // The source each was installed from, when not homeCore's own: a list
    // needs it to offer an update only from that source.
    let sources: HashMap<String, String> = s
        .managed_plugins
        .as_ref()
        .map(|mp| {
            mp.records()
                .into_iter()
                .filter_map(|r| {
                    crate::sources::source_id_of(&r.source)
                        .map(str::to_string)
                        .map(|st| (r.id, st))
                })
                .collect()
        })
        .unwrap_or_default();
    // Its name and whether it has an icon, from what was installed: a list
    // shows both for a plugin no Catalog lists (an uploaded one, one whose
    // source was removed) as its own page does.
    let installed: HashMap<String, (Option<String>, String, bool, bool)> = s
        .managed_plugins
        .as_ref()
        .map(|mp| {
            mp.records()
                .into_iter()
                .map(|r| {
                    let named = mp.name_of(&r.id);
                    (
                        r.id,
                        (named, r.name, !r.icon.is_empty(), !r.icon_dark.is_empty()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    // Where each placed plugin runs, and what a source's one may have there.
    let runtimes = s.store.plugin_runtimes();
    let runtime_names: HashMap<String, (String, String)> = runtimes
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|r| (r.runtime_id, (r.name, r.kind)))
        .collect();
    let placed: HashMap<String, hc_state::plugin_runtime_store::PlacementRecord> = runtimes
        .all_placements()
        .unwrap_or_default()
        .into_iter()
        .map(|p| (p.plugin_id.clone(), p))
        .collect();
    let map = s.plugins.read().await;
    // Placed on a runtime and never heard from: listed all the same.
    let waiting = crate::plugin_runtime_handlers::placed_and_unheard(&s, &map);
    let list: Vec<serde_json::Value> = map
        .values()
        .chain(waiting.iter())
        .map(|r| {
            let mut as_placed =
                crate::plugin_runtime_handlers::as_seen_placed(r, &hosted, &hosted_contained);
            crate::plugin_runtime_handlers::with_runtime_word(&s, &map, &mut as_placed);
            let mut seen = json!(crate::PluginStatus::from(&as_placed));
            if let Some(source) = sources.get(&r.plugin_id) {
                seen["source"] = json!(source);
            }
            if let Some((name, package_name, icon, icon_dark)) = installed.get(&r.plugin_id) {
                seen["display_name"] = json!(name);
                seen["package_name"] = json!(package_name);
                seen["has_icon"] = json!(icon);
                seen["has_icon_dark"] = json!(icon_dark);
            }
            if let Some(p) = placed.get(&r.plugin_id) {
                with_placement(
                    &mut seen,
                    p,
                    &runtime_names,
                    s.plugin_install.as_ref().map(|c| c.plugins_dir.as_path()),
                );
            }
            with_health(&s, &r.plugin_id, seen)
        })
        .collect();
    (StatusCode::OK, Json(json!(list)))
}

/// Whether `d` is `plugin_id`'s: registered by it, or in its instance's
/// branch and filed under the instance itself, as a device is whose state or
/// availability arrived before its registration (`hue.x` under `hue`).
fn is_plugins_device(d: &DeviceState, plugin_id: &str) -> bool {
    if d.plugin_id == plugin_id {
        return true;
    }
    let instance = hc_types::device_id::instance_of(plugin_id);
    instance != plugin_id
        && instance != "core"
        && d.plugin_id == instance
        && hc_types::device_id::owning_instance(&d.device_id) == Some(instance)
}

/// Delete every device belonging to `plugin_id` as it is uninstalled,
/// emitting a `device_deleted` event for each so live clients drop the tile
/// without a manual refresh (the same event shape the plugin-unregister path
/// in state_bridge emits), and nullifying any rule references. Each is
/// remembered as removed ([`ForgottenDevice::uninstalled`]), so a plugin
/// still running briefly after its Stop can't report it back; installing the
/// plugin again brings them back ([`bring_back_uninstalled`]). Returns
/// `(deleted, device_ids, affected_rules)`.
///
/// [`ForgottenDevice::uninstalled`]: hc_state::device_store::ForgottenDevice::uninstalled
async fn remove_plugin_devices(s: &AppState, plugin_id: &str) -> (usize, Vec<String>, Vec<String>) {
    let devices_before = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(
                plugin_id,
                error = %e,
                "Uninstalling {plugin_id}: the device list can't be read ({e}), so its devices \
                 were not removed; remove them by hand under Devices"
            );
            return (0, Vec::new(), Vec::new());
        }
    };
    let target_ids: Vec<String> = devices_before
        .iter()
        .filter(|d| is_plugins_device(d, plugin_id))
        .map(|d| d.device_id.clone())
        .collect();

    // What the broker keeps for them goes too. Otherwise, with a broker
    // that outlives core (Mosquitto), it hands their last state and
    // availability over at the next start and each comes back as a device
    // with no plugin. The plugin can't clear them: it has been stopped.
    if let Some(ph) = &s.publish {
        for id in &target_ids {
            for kind in ["state", "availability", "schema", "alerts"] {
                let Some(topic) = hc_types::device_id::device_topic(id, kind) else {
                    continue;
                };
                if let Err(e) = ph.publish_retained(&topic, Vec::new()).await {
                    tracing::warn!(
                        device_id = %id,
                        topic,
                        error = %e,
                        "Uninstalling {plugin_id}: could not clear {topic} for its device {id} \
                         ({e}); the device may come back with no plugin when homeCore next starts"
                    );
                }
            }
        }
    }

    let mut deleted = 0usize;
    let mut affected_rules: Vec<String> = Vec::new();
    for id in &target_ids {
        // Before the delete, so there is no moment a late report recreates it.
        if let Some(d) = devices_before.iter().find(|d| &d.device_id == id) {
            let f = hc_state::device_store::ForgottenDevice {
                device_id: id.clone(),
                plugin_id: plugin_id.to_string(),
                name: d.effective_name().to_string(),
                removed_at: chrono::Utc::now(),
                uninstalled: true,
            };
            if let Err(e) = s.store.forget_device(f).await {
                tracing::warn!(
                    device_id = %id,
                    plugin_id,
                    error = %e,
                    "Uninstalling {plugin_id}: could not remember its device {id} as removed \
                     ({e}); a last report from the plugin may bring it back"
                );
            }
        }
        match s.store.delete_device(id).await {
            Ok(true) => {
                deleted += 1;
                let _ = s.event_bus.publish(hc_types::event::Event::Custom {
                    timestamp: chrono::Utc::now(),
                    event_type: "device_deleted".to_string(),
                    payload: json!({
                        "device_id": id,
                        "plugin_id": plugin_id,
                        "source": "plugin_uninstall",
                    }),
                });
                if let Some(rfs) = &s.rule_file_store {
                    for name in rfs.device_removed(id, devices_before.clone()).await {
                        if !affected_rules.contains(&name) {
                            affected_rules.push(name);
                        }
                    }
                }
            }
            Ok(false) => {} // race: gone between list and delete — not an error
            Err(e) => {
                tracing::warn!(
                    device_id = %id,
                    plugin_id,
                    error = %e,
                    "Uninstalling {plugin_id}: could not delete its device {id} ({e}); remove it \
                     by hand under Devices"
                );
            }
        }
    }
    (deleted, target_ids, affected_rules)
}

/// Installing `plugin_id` again brings back the devices its uninstall kept
/// out ([`remove_plugin_devices`]): they come back the next time it reports
/// them. Ones a person removed one by one stay removed. A failure is logged
/// and leaves them in `GET /devices/removed`, to bring back by hand.
pub(crate) async fn bring_back_uninstalled(s: &AppState, plugin_id: &str) {
    let forgotten = match s.store.list_forgotten().await {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(
                plugin_id,
                error = %e,
                "Installing {plugin_id} again: the removed devices list can't be read ({e}), so \
                 its devices from before its uninstall stay removed; bring them back under \
                 Removed devices"
            );
            return;
        }
    };
    for f in forgotten
        .iter()
        .filter(|f| f.uninstalled && f.plugin_id == plugin_id)
    {
        if let Err(e) = s.store.unforget_device(&f.device_id).await {
            tracing::warn!(
                plugin_id,
                device_id = %f.device_id,
                error = %e,
                "Installing {plugin_id} again: could not bring back its device {} that the \
                 uninstall removed ({e}); bring it back under Removed devices",
                f.device_id
            );
        }
    }
}

/// `GET /api/v1/plugins/{id}/removal` — what uninstalling the plugin would
/// do, before anyone confirms it: the devices it deletes and the automations
/// that use them, which are turned off and left with a placeholder to point
/// at another device. Changes nothing.
pub async fn plugin_removal_preview(
    State(s): State<AppState>,
    _: PluginsRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let its: Vec<&DeviceState> = devices
        .iter()
        .filter(|d| is_plugins_device(d, &id))
        .collect();
    let known = s.plugins.read().await.contains_key(&id);
    if !known && its.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "plugin not found" })),
        )
            .into_response();
    }
    let ids: Vec<String> = its.iter().map(|d| d.device_id.clone()).collect();
    let automations = match &s.rule_file_store {
        Some(rfs) => {
            let (dir, ids, all) = (rfs.dir.clone(), ids.clone(), devices.clone());
            match tokio::task::spawn_blocking(move || {
                crate::rule_file_store::rules_naming(&dir, &ids, &all)
            })
            .await
            {
                Ok(Ok(found)) => found,
                Ok(Err(e)) => {
                    tracing::warn!(
                        plugin_id = %id,
                        error = %format!("{e:#}"),
                        "Previewing the uninstall of {id}: the rules can't be read ({e:#}), so \
                         the preview lists no automations that would be turned off"
                    );
                    Vec::new()
                }
                Err(e) => {
                    tracing::warn!(
                        plugin_id = %id,
                        error = %e,
                        "Previewing the uninstall of {id}: the task reading the rules failed \
                         ({e}), so the preview lists no automations that would be turned off"
                    );
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };
    (
        StatusCode::OK,
        Json(json!({
            "plugin_id": id,
            "devices": its
                .iter()
                .map(|d| json!({ "device_id": d.device_id, "name": d.effective_name() }))
                .collect::<Vec<_>>(),
            "automations": automations
                .into_iter()
                .map(|(rule_id, name, enabled)| json!({ "id": rule_id, "name": name, "enabled": enabled }))
                .collect::<Vec<_>>(),
        })),
    )
        .into_response()
}

/// `DELETE /api/v1/plugins/:id` — **full uninstall** (Phase A).
///
/// Was a soft "deregister" that only forgot the in-memory record, leaving the
/// process running and its devices behind as ghosts. Now it: (1) stops the
/// managed child, (2) unregisters all of the plugin's devices (emitting
/// `device_deleted` so clients update live), (3) drops it from the registry and
/// clears its learned state + retained topic.
///
/// NOTE (Phase A limit): a plugin still declared in `[[plugins]]` respawns on the
/// next core restart — removing the *declaration* needs the managed-plugin store
/// (Phase A slice 2). Returns a summary of what was torn down.
/// `?keep_config=true` leaves the operator's config file in place.
///
/// Default is to purge. Uninstall used to remove a plugin from the registry and
/// nothing else, so its config file and installed binaries stayed on disk — a
/// removed plugin still had its bridge host, credentials and every device row,
/// and reinstalling silently adopted them, which reads as a fresh install
/// arriving pre-broken.
///
/// Binaries always go: they are a verified download from the registry and cost
/// nothing to fetch again. Config is the operator's own work — a bridge
/// address, a password, nine hand-classified device rows — so removing it is
/// the default but never the only option.
#[derive(serde::Deserialize, Default)]
pub struct UninstallQuery {
    #[serde(default)]
    pub keep_config: bool,
}

pub async fn deregister_plugin(
    State(s): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Path(id): Path<String>,
    Query(q): Query<UninstallQuery>,
) -> impl IntoResponse {
    // Not while an install or update runs. An uninstall in the middle of an
    // update of the same plugin (its download can take minutes) removed the
    // plugin, its settings and its files, and the update then finished:
    // the plugin was back, running, with fresh settings. The other way
    // round, this removed the files of a plugin just recorded as installed.
    let _installing = crate::config_writer::plugin_install_lock().lock().await;

    // 1. Stop the managed child if we supervise it (best-effort). Stopping first
    //    prevents the plugin re-registering devices we're about to delete.
    //    Its channel goes too: after the Stop its supervisor sees the channel
    //    close and ends, and nothing (core's own knocked-off restart, a start
    //    from the API) can reach it afterwards. A reinstall makes a new one.
    let removed_tx = s.plugin_commands.write().await.remove(&id);
    let stopped = match removed_tx {
        Some(tx) => tx.send(crate::PluginCommand::Stop).await.is_ok(),
        None => false,
    };

    // 2. Unregister its devices (no ghosts; emits device_deleted per device).
    let (devices_removed, device_ids, affected_rules) = remove_plugin_devices(&s, &id).await;

    // 3. Drop from the registry + clear learned state + retained topic.
    let removed_record = s.plugins.write().await.remove(&id);
    let removed = removed_record.is_some();
    // What was heard from its process goes with it: installed again, it is
    // a new program.
    if let Some(alerts) = &s.alerts {
        alerts.forget_plugin(&id);
    }
    // Its supervisor says "stopped" only while the record exists, and it
    // is gone now; said here instead, or a plugin removed while down kept
    // its "isn't running" alert until core restarted.
    if let Some(r) = removed_record.filter(|r| r.status != "stopped") {
        let _ = s
            .event_bus
            .publish(hc_types::event::Event::PluginStatusChanged {
                timestamp: chrono::Utc::now(),
                plugin_id: id.clone(),
                status: "stopped".into(),
                previous_status: r.status,
            });
    }
    if removed {
        s.reference_memory.forget(&id);
        if let Err(e) = s.store.plugin_state_delete(&id).await {
            tracing::warn!(
                plugin_id = %id,
                error = %e,
                "Uninstalling {id}: could not delete its learned state ({e}); installing it \
                 again may start from that state"
            );
        }
        if let Some(ref publish) = s.publish {
            let topic = format!("homecore/plugins/{id}/state");
            if let Err(e) = publish.publish_retained(&topic, Vec::new()).await {
                tracing::warn!(
                    plugin_id = %id,
                    topic,
                    error = %e,
                    "Uninstalling {id}: could not clear its learned state from {topic} ({e}); \
                     installing it again may start from that state"
                );
            }
        }
    }

    // 3a. Its own REST key goes with it, and its retained manifest, which
    //     would otherwise mint it a new one on the next core start.
    let keys_removed = crate::plugin_access::remove_plugin_keys(&s.store, &id).await;
    if let Some(ref publish) = s.publish {
        let topic = format!("homecore/plugins/{id}/capabilities");
        if let Err(e) = publish.publish_retained(&topic, Vec::new()).await {
            tracing::warn!(
                plugin_id = %id,
                topic,
                error = %e,
                "Uninstalling {id}: could not clear its manifest from {topic} ({e}); it may be \
                 given a new API key when homeCore next starts"
            );
        }
    }

    // 3b. If it lives on a runtime, withdrawing the placement *is* the uninstall
    //     instruction: the runtime stops it and deletes its environment on the
    //     next reconcile. Nothing below this applies to it — core has no child to
    //     stop and no binary to delete — so it also has to count as having found
    //     something, or a hosted plugin that registered no devices would 404.
    let unplaced = match s.store.plugin_runtimes().placement_of(&id) {
        Ok(Some(p)) => match s.store.plugin_runtimes().unplace(&p.runtime_id, &id) {
            Ok(gone) => {
                crate::source_runtime::forget(&id);
                crate::plugin_runtime_handlers::sweep_pinned(&s);
                crate::plugin_runtime_handlers::forget_runtime_word(&s, &p.runtime_id, &id).await;
                if let Some(ctx) = &s.plugin_install {
                    crate::plugin_icon::forget_placed_icons(&ctx.plugins_dir, &id);
                }
                if gone {
                    tracing::info!(
                        plugin_id = %id,
                        runtime_id = %p.runtime_id,
                        "Uninstalling {id}: took it off runtime {}, which stops it and deletes \
                         its files",
                        p.runtime_id
                    );
                    crate::plugin_runtime_handlers::nudge_runtime(&s, &p.runtime_id);
                }
                gone
            }
            Err(e) => {
                tracing::warn!(
                    plugin_id = %id,
                    runtime_id = %p.runtime_id,
                    error = %e,
                    "Uninstalling {id}: could not take it off runtime {} ({e}); it keeps running \
                     there. Try the uninstall again",
                    p.runtime_id
                );
                false
            }
        },
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(
                plugin_id = %id,
                error = %e,
                "Uninstalling {id}: could not tell whether it runs on a runtime ({e}); if it \
                 does, it keeps running there. Try the uninstall again"
            );
            false
        }
    };

    if !removed && !stopped && !unplaced && devices_removed == 0 && keys_removed == 0 {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "plugin not found" })),
        )
            .into_response();
    }

    // 4. Persist the uninstall: drop any managed record + tombstone the id so a
    //    plugin still declared statically in homecore.toml doesn't respawn on the
    //    next core restart.
    if let Some(mp) = &s.managed_plugins {
        if let Err(e) = mp.uninstall(&id) {
            tracing::warn!(
                plugin_id = %id,
                error = %e,
                "Uninstalling {id}: could not record the uninstall in the installed plugins list \
                 ({e}); it may start again when homeCore restarts"
            );
        }
    }

    // 5. Remove what is left on disk. Last, deliberately: everything above is
    //    recoverable state, and this is the part that is not.
    let mut config_removed = false;
    let mut binaries_removed = false;
    if let Some(ctx) = &s.plugin_install {
        if !q.keep_config {
            let store = ctx.config_store();
            match store.remove(&id) {
                Ok(gone) => config_removed = gone,
                Err(e) => {
                    tracing::warn!(
                        plugin_id = %id,
                        error = %e,
                        "Uninstalling {id}: could not delete its config file in {} ({e}); remove \
                         it by hand",
                        ctx.config_plugins_dir.display()
                    )
                }
            }
        }
        // The plugin's one folder: its program, and everything it kept. With
        // `keep_config` only its settings file stays, where a reinstall
        // finds it. The id is slugged there, so one from the URL cannot walk
        // out of the install root and take a directory with it.
        match crate::plugin_install::remove_plugin_folder(&ctx.plugins_dir, &id, q.keep_config) {
            Ok(gone) => binaries_removed = gone,
            Err(e) => {
                let dir = ctx.plugins_dir.join(crate::plugin_config_store::slug(&id));
                tracing::warn!(
                    plugin_id = %id,
                    path = %dir.display(),
                    error = %e,
                    "Uninstalling {id}: could not delete its files in {} ({e:#}); remove the \
                     folder by hand",
                    dir.display()
                )
            }
        }
    }

    let mut e =
        audit::entry_from_claims(&claims, "plugin.uninstalled").with_target("plugin", id.clone());
    e.detail = json!({
        "devices_removed": devices_removed,
        "config_removed": config_removed,
        "binaries_removed": binaries_removed,
        "kept_config": q.keep_config,
        "api_keys_removed": keys_removed,
    });
    audit::emit(&s, e).await;

    (
        StatusCode::OK,
        Json(json!({
            "uninstalled": id,
            "stopped": stopped,
            "devices_removed": devices_removed,
            "device_ids": device_ids,
            "affected_rules": affected_rules,
            "config_removed": config_removed,
            "binaries_removed": binaries_removed,
            "unplaced": unplaced,
        })),
    )
        .into_response()
}

/// The sources as the Catalog names them: enough to badge a card and to say
/// what is wrong with one, for anyone who may see plugins.
fn catalog_sources(s: &AppState, official_problem: Option<&str>) -> Vec<Value> {
    let mut out = vec![json!({
        "id": crate::sources::OFFICIAL_ID,
        "name": "homeCore",
        "kind": "official",
        "enabled": s.registry.is_some(),
        "status": match (s.registry.is_some(), official_problem) {
            (false, _) => "off",
            (true, Some(_)) => "problem",
            (true, None) => "ok",
        },
        "problem": official_problem.map(|why| json!({
            "code": "unreachable",
            "message": format!("homeCore's own source could not be read: {why}."),
            "remedy": "Its plugins are not listed until it can be; homeCore tries again when \
                       the Catalog is next opened",
        })),
    })];
    if let Some(sources) = &s.sources {
        out.extend(sources.list().into_iter().map(|v| {
            json!({
                "id": v["id"], "name": v["name"], "kind": v["kind"],
                "enabled": v["enabled"], "status": v["status"], "problem": v["problem"],
            })
        }));
    }
    out
}

/// Every plugin on offer: homeCore's own registry first, then each source in
/// the order it was added. A source that can't be read is named in `sources`
/// with what is wrong; the others are listed all the same.
async fn merged_catalog(s: &AppState) -> Result<Value, Box<axum::response::Response>> {
    let sources = s.sources.clone().filter(|st| !st.is_empty());
    if s.registry.is_none() && sources.is_none() {
        return Err(Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "no plugin registry is configured" })),
            )
                .into_response(),
        ));
    }
    let mut plugins: Vec<Value> = Vec::new();
    let mut official_problem = None;
    if let Some(reg) = &s.registry {
        match reg.index().await {
            Ok(idx) => {
                if let Some(sources) = &sources {
                    sources.note_official(&idx);
                }
                plugins.extend(idx.plugins.iter().map(catalog_entry));
            }
            // With no other source this is the whole Catalog failing, as before.
            Err(e) if sources.is_none() => {
                return Err(Box::new(
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": format!("registry unavailable: {e:#}") })),
                    )
                        .into_response(),
                ))
            }
            Err(e) => {
                tracing::warn!(
                    "homeCore's own plugin registry could not be read for the Catalog ({e:#}); \
                     the other sources are listed without it, and it is read again when the \
                     Catalog is next opened"
                );
                official_problem = Some(format!("{e:#}"));
            }
        }
    }
    let mut hidden = Vec::new();
    if let Some(sources) = &sources {
        crate::sources::refresh_for_catalog(sources).await;
        crate::sources::apply_notices(s).await;
        let (entries, left_out) = sources.catalog(s.homecore_version);
        plugins.extend(entries);
        hidden = left_out;
    }
    Ok(json!({
        "plugins": plugins,
        "hidden": hidden,
        "sources": catalog_sources(s, official_problem.as_deref()),
        // What this homeCore runs on: which of a version's packages it would
        // install, so the app shows that one's size.
        "platform": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH },
    }))
}

/// `GET /api/v1/registry/plugins`: the Catalog. homeCore's own registry and
/// every source an admin added, each entry saying which it is from.
pub async fn browse_registry(State(s): State<AppState>, _: PluginsRead) -> impl IntoResponse {
    match merged_catalog(&s).await {
        Ok(catalog) => (StatusCode::OK, Json(catalog)).into_response(),
        Err(refused) => *refused,
    }
}

#[derive(Deserialize, Default)]
pub struct FromSource {
    /// The source to look in. Absent: wherever the Catalog shows the plugin.
    #[serde(default)]
    pub source: Option<String>,
}

/// `GET /api/v1/registry/plugins/:id`: one plugin of the Catalog.
pub async fn get_registry_plugin(
    State(s): State<AppState>,
    _: PluginsRead,
    Path(id): Path<String>,
    Query(q): Query<FromSource>,
) -> impl IntoResponse {
    let catalog = match merged_catalog(&s).await {
        Ok(c) => c,
        Err(refused) => return *refused,
    };
    let found = catalog["plugins"].as_array().and_then(|list| {
        list.iter().find(|p| {
            p["id"] == id.as_str() && q.source.as_deref().is_none_or(|st| p["source"]["id"] == st)
        })
    });
    match found {
        Some(p) => (StatusCode::OK, Json(p.clone())).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "plugin not in registry" })),
        )
            .into_response(),
    }
}

/// `POST /api/v1/plugins/install` — install a plugin, then activate it.
///
/// Two sources: `{ "id": "...", "version": "..."? }` resolves + downloads +
/// verifies (sha256, over a signature-verified index) from the remote registry
/// (Phase C); `{ "path": "/abs/x.tar.zst" }` installs a local artifact (Phase B).
/// Either way it unpacks the `.tar.zst`, installs the binary under
/// `HOMECORE_HOME/plugins/`, mints an MQTT credential + seeds operator config,
/// records a managed entry (clearing any uninstall tombstone), and dynamically
/// spawns it (no restart).
/// Who published what runs under each plugin id, taken once per install so
/// the publisher check can run where the package's id is first known.
struct InstalledPublishers {
    /// Core's install records: id → publisher (empty before publishers were kept).
    records: HashMap<String, String>,
    placed: HashSet<String>,
    /// The publisher of each plugin placed from a source.
    placed_pins: HashMap<String, String>,
    /// Every placement, by plugin id, and each runtime's name and kind.
    placements: HashMap<String, hc_state::plugin_runtime_store::PlacementRecord>,
    runtime_names: HashMap<String, (String, String)>,
    /// `plugins/`, where a placed plugin's icons are kept.
    plugins_dir: Option<std::path::PathBuf>,
    /// Runtime hosts: plugin ids that are runtimes, not plugins.
    runtimes: HashSet<String>,
    /// Every plugin core knows of: declared, installed, placed or connected.
    known: HashSet<String>,
    /// The package each installed or placed instance runs.
    packages: HashMap<String, String>,
    /// Ids uninstalled before: a copy never takes one again.
    removed: HashSet<String>,
}

impl InstalledPublishers {
    async fn take(s: &AppState, mp: &crate::managed_plugins::ManagedPluginStore) -> Self {
        let records = mp.records();
        let placements = s
            .store
            .plugin_runtimes()
            .all_placements()
            .unwrap_or_default();
        let mut packages: HashMap<String, String> = placements
            .iter()
            .map(|p| (p.plugin_id.clone(), p.package().to_string()))
            .collect();
        packages.extend(
            records
                .iter()
                .map(|r| (r.id.clone(), r.package().to_string())),
        );
        Self {
            plugins_dir: s.plugin_install.as_ref().map(|c| c.plugins_dir.clone()),
            records: records.into_iter().map(|r| (r.id, r.publisher)).collect(),
            placements: placements
                .iter()
                .map(|p| (p.plugin_id.clone(), p.clone()))
                .collect(),
            runtime_names: s
                .store
                .plugin_runtimes()
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|r| (r.runtime_id, (r.name, r.kind)))
                .collect(),
            placed_pins: placements
                .iter()
                .filter(|p| !p.publisher.is_empty())
                .map(|p| (p.plugin_id.clone(), p.publisher.clone()))
                .collect(),
            placed: placements.into_iter().map(|p| p.plugin_id).collect(),
            packages,
            removed: mp.removed_ids().into_iter().collect(),
            runtimes: s
                .store
                .plugin_runtimes()
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.plugin_id)
                .collect(),
            known: s.plugins.read().await.keys().cloned().collect(),
        }
    }

    /// Who published what runs under `id`, as `GET /plugins` shows it: the
    /// registry key (`prod-1`), `local`, `runtime`, `declared`, or
    /// `runtime-host` for a plugin runtime itself; empty for
    /// one installed before publishers were kept.
    fn publisher_of(&self, id: &str) -> String {
        use crate::plugin_install::Installed;
        if self.runtimes.contains(id) {
            return "runtime-host".into();
        }
        match self.of(id) {
            Installed::Pinned(p) => p,
            Installed::Placed => "runtime".into(),
            Installed::Declared => "declared".into(),
            Installed::Unpinned | Installed::Nothing => String::new(),
        }
    }

    /// The package an installed id runs; a declared or connected plugin runs
    /// its own.
    fn package_of(&self, id: &str) -> Option<String> {
        self.packages
            .get(id)
            .cloned()
            .or_else(|| self.known.contains(id).then(|| id.to_string()))
    }

    /// The installed or placed copies of `package` under other ids.
    fn copies_of(&self, package: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .packages
            .iter()
            .filter(|(id, p)| *p == package && *id != package)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Whether `id` is, or was, in use.
    fn taken(&self, id: &str) -> bool {
        self.records.contains_key(id)
            || self.placed.contains(id)
            || self.runtimes.contains(id)
            || self.known.contains(id)
            || self.removed.contains(id)
    }

    fn of(&self, id: &str) -> crate::plugin_install::Installed {
        use crate::plugin_install::Installed;
        match self.records.get(id) {
            Some(p) if p.is_empty() => Installed::Unpinned,
            Some(p) => Installed::Pinned(p.clone()),
            // Placed from a source: pinned to that source and publisher, as
            // one installed here is.
            None if self.placed_pins.contains_key(id) => {
                Installed::Pinned(self.placed_pins[id].clone())
            }
            None if self.placed.contains(id) => Installed::Placed,
            None if self.known.contains(id) => Installed::Declared,
            None => Installed::Nothing,
        }
    }
}

fn publisher_conflict_response(
    c: &crate::plugin_install::PublisherConflict,
) -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": c.to_string(),
            "plugin_id": c.id,
            "installed_publisher": c.installed,
            "offered_publisher": c.offered,
            "hint": "repeat the request with replace_publisher: true to replace it on purpose",
        })),
    )
        .into_response()
}

/// A failed install as the response says it: another publisher's plugin under
/// the id, a copy that can't be made, or the install itself.
fn instance_refused(e: &anyhow::Error) -> axum::response::Response {
    if let Some(c) = e.downcast_ref::<crate::plugin_install::PublisherConflict>() {
        return publisher_conflict_response(c);
    }
    if let Some(r) = e.downcast_ref::<crate::plugin_install::InstanceRefused>() {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": r.to_string() })),
        )
            .into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": format!("install failed: {e:#}") })),
    )
        .into_response()
}

pub async fn install_plugin(
    State(s): State<AppState>,
    _: PluginsWrite,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (Some(mp), Some(ctx)) = (s.managed_plugins.clone(), s.plugin_install.clone()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "plugin install is not configured on this server" })),
        )
            .into_response();
    };

    // One install at a time: each chooses its id from what is there when it
    // starts, so two "Add another" at once both took `plugin.zwave-2`, and
    // two installs of one id staged the same files. An uninstall waits for
    // it too (see `plugin_install_lock`).
    let _installing = crate::config_writer::plugin_install_lock().lock().await;

    // A package must come from the publisher of what it installs over, unless
    // the operator replaces the publisher on purpose.
    // A plugin from another source (not homeCore's own registry).
    let from_source: Option<String> = body
        .get("source")
        .and_then(Value::as_str)
        .filter(|st| !st.is_empty() && *st != crate::sources::OFFICIAL_ID)
        .map(str::to_string);
    // Never for a source's plugin: its updates come from the same source and
    // publisher, or not at all.
    let replace_publisher = from_source.is_none()
        && body
            .get("replace_publisher")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let installed = std::sync::Arc::new(InstalledPublishers::take(&s, &mp).await);
    // Which copy: `instance` updates one already there (`plugin.zwave-2`),
    // `new_instance` adds another, neither is the package under its own id.
    use crate::plugin_install::{choose_instance, InstallAs};
    let install_as = match (
        body.get("instance").and_then(Value::as_str),
        body.get("new_instance").and_then(Value::as_bool),
    ) {
        (Some(id), _) => InstallAs::Instance(id.to_string()),
        (None, Some(true)) => InstallAs::NewInstance,
        _ => InstallAs::Default,
    };
    let configs = ctx.config_store();
    let choose = {
        let installed = std::sync::Arc::clone(&installed);
        let install_as = install_as.clone();
        move |package: &str,
              single: bool,
              offered: &crate::plugin_install::InstallOrigin|
              -> anyhow::Result<String> {
            let installed_of = |id: &str| installed.of(id);
            let package_of = |id: &str| installed.package_of(id);
            let taken = |id: &str| installed.taken(id) || configs.exists(id);
            let copies = |p: &str| installed.copies_of(p);
            let known = crate::plugin_install::Instances {
                installed: &installed_of,
                package_of: &package_of,
                taken: &taken,
                copies: &copies,
            };
            choose_instance(
                package,
                &install_as,
                single,
                &known,
                offered,
                replace_publisher,
            )
        }
    };
    // Whether the registry says the package runs only once.
    let mut listed_single = false;

    // Resolve the artifact path: registry `{id, version?}` or local `{path}`.
    // A downloaded temp file must outlive the blocking install that reads it.
    let mut _download_guard: Option<tempfile::NamedTempFile> = None;
    let origin;
    // Where the package came from, for the answer and so for the audit: the
    // source's id and name, and the address it was downloaded from.
    let came_from: (Option<String>, String, Option<String>);
    let archive_path = if let (Some(id), Some(source_id)) = (
        body.get("id").and_then(Value::as_str),
        from_source.as_deref(),
    ) {
        let Some(sources) = s.sources.clone() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "plugin sources are not set up on this server" })),
            )
                .into_response();
        };
        // homeCore's own ids are homeCore's: they are read before a source's
        // plugin is taken, and without them nothing is.
        if let Some(reg) = &s.registry {
            match reg.index().await {
                Ok(idx) => sources.note_official(&idx),
                Err(e) => {
                    tracing::warn!(
                        plugin_id = %id,
                        source = %source_id,
                        "Did not install {id} from the source {source_id}: homeCore's own                          registry could not be read ({e:#}), so it could not be checked that                          the id is not one of homeCore's own. Try again"
                    );
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({
                            "error": format!(
                                "homeCore's own source could not be read ({e:#}), so it could                                  not be checked that {id} is not one of its plugins; nothing                                  was installed. Try again"
                            ),
                            "code": "official_unreadable",
                        })),
                    )
                        .into_response();
                }
            }
        }
        let accept_risk = body
            .get("accept_risk")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let found = match sources
            .resolve(
                source_id,
                id,
                body.get("version").and_then(Value::as_str),
                s.homecore_version,
            )
            .await
        {
            Ok(f) => f,
            Err(p) => {
                tracing::warn!(
                    plugin_id = %id,
                    source = %source_id,
                    code = %p.code,
                    "Did not install {id} from the source {source_id}: {p}"
                );
                return (p.status(), Json(p.body())).into_response();
            }
        };
        listed_single = found.single;
        // What it would install over must have come from the same source and
        // publisher. Another copy beside it is a new plugin, and may.
        if install_as != InstallAs::NewInstance {
            let over = match &install_as {
                InstallAs::Instance(i) => i.clone(),
                _ => id.to_string(),
            };
            if let Err(c) = crate::plugin_install::check_publisher(
                &over,
                &installed.of(&over),
                &found.origin,
                false,
            ) {
                tracing::warn!(
                    plugin_id = %over,
                    source = %source_id,
                    "Did not install {id} from {}: {over} is installed from {}, and an update                      must come from the same source and publisher. Remove {over} first to                      install this one",
                    found.source_name,
                    publisher_words(&s, &c.installed)
                );
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": format!(
                            "{over} is installed from {}; this one is from {}. An update must                              come from the same source and publisher, so it was not installed.                              Remove {over} first to install this one",
                            publisher_words(&s, &c.installed),
                            publisher_words(&s, &c.offered)
                        ),
                        "code": "other_publisher",
                        "plugin_id": c.id,
                        "installed_publisher": c.installed,
                        "offered_publisher": c.offered,
                    })),
                )
                    .into_response();
            }
        }
        let instance = match choose(id, listed_single, &found.origin) {
            Ok(i) => i,
            Err(e) => return instance_refused(&e),
        };
        // Where it runs: here, or on a plugin runtime when it is written in
        // another language. Decided before the person is asked to agree, so
        // what they agree to says where.
        let on_core = match crate::source_runtime::install(
            &s,
            &mp,
            &ctx,
            &sources,
            &found,
            id,
            &instance,
            body.get("runtime_id").and_then(Value::as_str),
            accept_risk,
        )
        .await
        {
            crate::source_runtime::Outcome::OnCore(artifact) => artifact,
            crate::source_runtime::Outcome::Answered(response) => return *response,
        };
        let f = match found.client.download_artifact(&on_core).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(
                    plugin_id = %id,
                    source = %source_id,
                    url = %on_core.url,
                    "Did not install {id} {} from {}: its package could not be had or is not                      the one the source's signed list names ({e:#}). Nothing was changed; try                      again",
                    found.version.version,
                    found.source_name
                );
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({
                        "error": format!("the package could not be downloaded: {e:#}"),
                        "code": "download_failed",
                    })),
                )
                    .into_response();
            }
        };
        // Where a package from another source came from is worth a line of
        // its own: it is the one install homeCore did not build or review.
        tracing::info!(
            plugin_id = %id,
            source = %source_id,
            url = %on_core.url,
            sha256 = %on_core.sha256,
            bytes = on_core.size,
            "Downloaded {id} {}, listed by {}, from {} ({} bytes): its sha256 matches the list \
             the source signed. Unpacking it next",
            found.version.version,
            found.source_name,
            on_core.url,
            on_core.size
        );
        let p = f.path().to_string_lossy().into_owned();
        _download_guard = Some(f);
        origin = found.origin.clone();
        came_from = (
            Some(source_id.to_string()),
            found.source_name.clone(),
            Some(on_core.url.clone()),
        );
        p
    } else if let Some(id) = body.get("id").and_then(Value::as_str) {
        let Some(reg) = s.registry.clone() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "no plugin registry is configured" })),
            )
                .into_response();
        };
        let version = body.get("version").and_then(Value::as_str);

        // Where does this run? A plugin whose artifact targets a runtime is
        // dispatched there rather than unpacked here, and the admin who clicked
        // Install does not need to know which case they hit.
        let (pv, index) = match reg.version_and_index(id, version, s.homecore_version).await {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("registry resolve failed: {e:#}") })),
                )
                    .into_response();
            }
        };
        // A version that needs a newer homeCore would start and fail, or not
        // start at all; say so before downloading it.
        if !pv.runs_on(s.homecore_version) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": format!(
                        "{id} {} needs homeCore {} or later; this is {}",
                        pv.version, pv.min_core, s.homecore_version
                    ),
                    "min_core": pv.min_core,
                })),
            )
                .into_response();
        }
        // The copy it goes to, from the version's signing key: the same key
        // signs each build of a version, and the build chosen below is
        // checked against it again.
        listed_single = index.plugin(id).is_some_and(|p| p.single_instance);
        let key = pv
            .artifacts
            .first()
            .map(|a| a.key_id.clone())
            .unwrap_or_default();
        let instance = match choose(
            id,
            listed_single,
            &crate::plugin_install::InstallOrigin::registry(id, &key),
        ) {
            Ok(i) => i,
            Err(e) => return instance_refused(&e),
        };
        let runtime_records = s.store.plugin_runtimes().list().unwrap_or_default();
        let placements = s
            .store
            .plugin_runtimes()
            .all_placements()
            .unwrap_or_default();
        let candidates = crate::placement::candidates(&runtime_records, &placements, &instance);
        // A runtime brings only a platform; the interpreter comes from the
        // index. So a build is on offer to a runtime when its platform matches
        // and the index has an interpreter for its series.
        let runtime_artifacts: Vec<(&str, &str, &str)> = pv
            .artifacts
            .iter()
            .filter(|a| !a.is_native())
            .filter(|a| {
                hc_api_types::plugin_runtimes::series_of(&a.abi).is_some_and(|series| {
                    index
                        .newest_interpreter(&a.runtime, series, &a.arch)
                        .is_some()
                })
            })
            .map(|a| {
                (
                    a.runtime.as_str(),
                    hc_api_types::plugin_runtimes::platform_of(&a.abi),
                    a.arch.as_str(),
                )
            })
            .collect();
        let offered = crate::placement::Offered {
            native_for_this_host: pv
                .artifact_for(std::env::consts::OS, std::env::consts::ARCH)
                .is_some(),
            runtime_artifacts,
            kinds: pv.runtime_kinds(),
        };
        // An update goes where the plugin already runs, unless asked otherwise:
        // moving it would be a surprise, and with several runtimes the answer
        // would otherwise be "choose one" for a plugin that has a home.
        let current = placements
            .iter()
            .find(|p| p.plugin_id == instance)
            .map(|p| p.runtime_id.clone());
        let requested = body
            .get("runtime_id")
            .and_then(Value::as_str)
            .or(current.as_deref());

        match crate::placement::decide(&offered, &candidates, requested) {
            crate::placement::Placement::Core => {}
            crate::placement::Placement::Runtime(runtime_id) => {
                // Placement is a statement of intent the runtime converges on.
                // The admin does not wait for a download here: it has to happen
                // on the runtime regardless, and it is the runtime that reports
                // how it went.
                let Some(rec) = runtime_records.iter().find(|r| r.runtime_id == runtime_id) else {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": format!("runtime {runtime_id} disappeared mid-request") })),
                    )
                        .into_response();
                };
                // Candidates are only runtimes that reported their arch.
                let arch = rec.arch.as_deref().unwrap_or_default();
                let Some((art, interp)) = index.runtime_build(
                    &pv,
                    &rec.kind,
                    hc_api_types::plugin_runtimes::platform_of(&rec.abi),
                    arch,
                ) else {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "error": format!(
                                "{id} {} publishes nothing for {} {} on {}",
                                pv.version, rec.kind, rec.abi, arch
                            )
                        })),
                    )
                        .into_response();
                };
                let offered = crate::plugin_install::InstallOrigin::registry(id, &art.key_id);
                if let Err(c) = crate::plugin_install::check_publisher(
                    &instance,
                    &installed.of(&instance),
                    &offered,
                    replace_publisher,
                ) {
                    return publisher_conflict_response(&c);
                }

                // The MQTT topic branches it owns outside homecore/, from the
                // signed index: one plugin per branch, as for a native one.
                let topics = index
                    .plugin(id)
                    .map(|p| p.topics.clone())
                    .unwrap_or_default();
                // A copy has its own: zigbee2mqtt-2 for plugin.zigbee-2.
                let topics = match crate::topic_access::copy_branches(id, &instance, &topics) {
                    Ok(t) => t,
                    Err(e) => {
                        return (
                            StatusCode::CONFLICT,
                            Json(
                                json!({ "error": format!("the registry's entry for {id}: {e:#}") }),
                            ),
                        )
                            .into_response();
                    }
                };
                let owners = {
                    let records = mp.records();
                    crate::topic_access::branch_owners(
                        ctx.listed_topics
                            .iter()
                            .map(|(id, t)| (id.as_str(), t.as_slice()))
                            .chain(records.iter().map(|r| (r.id.as_str(), r.topics.as_slice())))
                            .chain(
                                placements
                                    .iter()
                                    .map(|p| (p.plugin_id.as_str(), p.topics.as_slice())),
                            ),
                    )
                };
                if let Some((b, other)) = topics
                    .iter()
                    .find_map(|b| owners.get(b).filter(|o| **o != instance).map(|o| (b, o)))
                {
                    return (
                        StatusCode::CONFLICT,
                        Json(json!({ "error": format!(
                            "this plugin uses the MQTT topics {b}/, which {other} already has; \
                             remove that plugin first"
                        ) })),
                    )
                        .into_response();
                }

                // Its engines: the ones it already runs with, where the index
                // still lists them, so a plugin update changes no engine.
                let kept: Vec<(String, String)> = placements
                    .iter()
                    .filter(|p| p.plugin_id == instance)
                    .flat_map(|p| p.engines.iter())
                    .map(|e| (e.kind.clone(), e.version.clone()))
                    .collect();
                let engines = match index.engines_for(art, arch, &kept) {
                    Ok(list) => list,
                    Err(why) => {
                        return (StatusCode::CONFLICT, Json(json!({ "error": why })))
                            .into_response()
                    }
                };

                if let Err(e) = crate::plugin_runtime_handlers::place_on_runtime(
                    &s,
                    &runtime_id,
                    &instance,
                    id,
                    &pv.version,
                    &art.url,
                    &art.sha256,
                    Some(hc_state::plugin_runtime_store::PlacedInterpreter {
                        kind: interp.kind.clone(),
                        version: interp.version.clone(),
                        abi: interp.abi.clone(),
                        sha256: interp.sha256.clone(),
                    }),
                    engines
                        .iter()
                        .map(|e| hc_state::plugin_runtime_store::PlacedInterpreter {
                            kind: e.kind.clone(),
                            version: e.version.clone(),
                            abi: e.abi.clone(),
                            sha256: e.sha256.clone(),
                        })
                        .collect(),
                    topics,
                    None,
                ) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": format!("recording the placement failed: {e:#}") })),
                    )
                        .into_response();
                }
                bring_back_uninstalled(&s, &instance).await;
                // Not refused (the instance is the plugin's), but said.
                let profile_warning = crate::profile_handlers::profile_in_the_way(&s, &instance);

                if instance != id && mp.name_of(&instance).is_none() {
                    let package_name = index
                        .plugin(id)
                        .map(|p| p.name.clone())
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| id.to_string());
                    let name = crate::plugin_install::copy_name(&package_name, &instance);
                    if let Err(e) = mp.set_name(&instance, &name) {
                        tracing::warn!(
                            plugin_id = %instance,
                            error = %e,
                            "Placed {instance}, a copy of {id}, but could not record its name \
                             {name:?} ({e}); it is shown by its id until someone names it"
                        );
                    }
                }
                tracing::info!(
                    plugin_id = %instance,
                    package = %id,
                    version = %pv.version,
                    %runtime_id,
                    "Placed {instance} ({id} {}) on runtime {runtime_id}; the runtime installs \
                     and starts it",
                    pv.version
                );
                return (
                    StatusCode::ACCEPTED,
                    Json(json!({
                        "placed_on": runtime_id,
                        "plugin_id": instance,
                        "version": pv.version,
                        "source_name": crate::sources::OFFICIAL_REGISTRY,
                        "from": art.url,
                        "interpreter": format!("{} {}", interp.kind, interp.version),
                        "engines": engines
                            .iter()
                            .map(|e| format!("{} {}", e.kind, e.version))
                            .collect::<Vec<_>>(),
                        "note": "The runtime installs and starts it on its next reconcile.",
                        "warning": profile_warning,
                    })),
                )
                    .into_response();
            }
            crate::placement::Placement::Ambiguous(ids) => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "more than one runtime can host this plugin — choose one",
                        "runtimes": ids,
                        "hint": "repeat the request with runtime_id set",
                    })),
                )
                    .into_response();
            }
            crate::placement::Placement::Impossible(why) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": why })),
                )
                    .into_response();
            }
        }

        // The artifact of the version chosen and checked above (`pv`).
        // Choosing again here, with no version named, took the newest of all
        // rather than the newest this homeCore can run, so the check passed
        // on one version and another was downloaded.
        let art = match crate::registry::host_artifact(&pv, id) {
            Ok(x) => x,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("registry resolve failed: {e:#}") })),
                )
                    .into_response();
            }
        };
        let f = match reg.download_artifact(&art).await {
            Ok(f) => f,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("artifact download failed: {e:#}") })),
                )
                    .into_response();
            }
        };
        let p = f.path().to_string_lossy().into_owned();
        _download_guard = Some(f);
        origin = crate::plugin_install::InstallOrigin::registry(id, &art.key_id)
            .with_listed_asks(pv.asks.clone());
        came_from = (
            Some(crate::sources::OFFICIAL_ID.to_string()),
            crate::sources::OFFICIAL_REGISTRY.to_string(),
            Some(art.url.clone()),
        );
        p
    } else if let Some(p) = body
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
    {
        origin = crate::plugin_install::InstallOrigin::local();
        came_from = (None, "an uploaded package".to_string(), None);
        p.to_string()
    } else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "provide `id` (registry) or `path` (local artifact)" })),
        )
            .into_response();
    };

    // Which plugin owns each MQTT topic branch outside homecore/ now, as the
    // broker sees it: homecore.toml's plugins first, then the installed ones.
    let branch_owners = {
        let records = mp.records();
        let placed = s
            .store
            .plugin_runtimes()
            .all_placements()
            .unwrap_or_default();
        crate::topic_access::branch_owners(
            ctx.listed_topics
                .iter()
                .map(|(id, t)| (id.as_str(), t.as_slice()))
                .chain(records.iter().map(|r| (r.id.as_str(), r.topics.as_slice())))
                .chain(
                    placed
                        .iter()
                        .map(|p| (p.plugin_id.as_str(), p.topics.as_slice())),
                ),
        )
    };

    // What each plugin runs now, to say which version an update replaced.
    let ran_before: std::collections::HashMap<String, String> = mp
        .records()
        .into_iter()
        .map(|r| (r.id, r.version))
        .collect();

    // Unpack + copy + write config off the async runtime.
    let ctx_inner = (*ctx).clone();
    let origin_inner = origin.clone();
    let result = tokio::task::spawn_blocking(move || {
        let admit = |m: &crate::plugin_install::PluginManifest| -> anyhow::Result<String> {
            // A copy has its own topic branches (espresense-2), so a package
            // with branches installs again like any other.
            let single = m.single_instance || listed_single;
            let id = choose(&m.id, single, &origin_inner)?;
            let own = crate::topic_access::copy_branches(&m.id, &id, &m.topics)?;
            if let Some((b, other)) = own
                .iter()
                .find_map(|b| branch_owners.get(b).filter(|o| **o != id).map(|o| (b, o)))
            {
                anyhow::bail!(
                    "this plugin uses the MQTT topics {b}/, which {other} already has; \
                     remove that plugin first"
                );
            }
            Ok(id)
        };
        crate::plugin_install::install_from_archive(
            std::path::Path::new(&archive_path),
            &ctx_inner,
            &origin_inner,
            &admit,
        )
    })
    .await;

    let outcome = match result {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return instance_refused(&e),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("install task panicked: {e}") })),
            )
                .into_response();
        }
    };

    let mut record = outcome.record;
    record.installed_at = chrono::Utc::now().to_rfc3339();
    if let Some(before) = mp
        .record(&record.id)
        .filter(|r| !r.publisher.is_empty() && r.publisher != record.publisher)
    {
        tracing::warn!(
            plugin_id = %record.id,
            from = %before.publisher,
            to = %record.publisher,
            "{} now comes from publisher {} in place of {}, as asked; it keeps its login and \
             devices",
            record.id,
            record.publisher,
            before.publisher
        );
    }
    // Reinstalling or updating a plugin someone turned off leaves it off.
    if let Some(was) = mp.enabled_of(&record.id) {
        record.enabled = was;
    }
    // An update from the same publisher runs as the one before it did: an
    // admin who turned containment off (or a plugin installed before there
    // was any) is not put back under it by an update. A new publisher starts
    // from its own default.
    if let Some(before) = mp
        .record(&record.id)
        .filter(|r| r.publisher == record.publisher)
    {
        record.contained = before.contained;
        record.uncontained_by = before.uncontained_by;
        record.uncontained_at = before.uncontained_at;
    }
    if let Err(e) = mp.install(record.clone()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("installed but failed to record: {e}") })),
        )
            .into_response();
    }
    // Settings adopted from the shared folder (kept by an older homeCore's
    // uninstall): move them and the plugin's other files into its own folder
    // now, unless something is running on them. A plugin homeCore already
    // supervises is moved when homeCore next starts, before it runs.
    let mut not_moved: Option<String> = None;
    if !ctx.config_store().in_own_folder(&record.id)
        && !s.plugin_commands.read().await.contains_key(&record.id)
    {
        let layout = crate::plugin_layout::Layout {
            shared_config: ctx.config_plugins_dir.clone(),
            shared_logs: ctx
                .config_plugins_dir
                .parent()
                .unwrap_or(&ctx.config_plugins_dir)
                .join("logs"),
            plugins_dir: ctx.plugins_dir.clone(),
        };
        match crate::plugin_layout::migrate_plugin(&layout, &mp, &[], &record.id) {
            crate::plugin_layout::Outcome::Failed(why) => {
                tracing::error!(
                    plugin_id = %record.id,
                    "Installed {}, but could not move its kept settings and files into its \
                     own folder: {why}. It runs on its old files in {} meanwhile; homeCore \
                     tries again at its next start",
                    record.id,
                    ctx.config_plugins_dir.display()
                );
                not_moved = Some(why);
            }
            _ => {
                if let Some(now) = mp.record(&record.id) {
                    record.config = now.config;
                }
            }
        }
    }
    bring_back_uninstalled(&s, &record.id).await;
    // An ecosystem profile that is on in this plugin's instance is now in its
    // way. Not refused (the instance is the plugin's), but said.
    let profile_warning = crate::profile_handlers::profile_in_the_way(&s, &record.id);
    // And what the install went on without (an icon that was refused).
    if let Some(why) = &outcome.warning {
        tracing::warn!(
            plugin_id = %record.id,
            version = %record.version,
            "Installed {} {}: {why}",
            record.id,
            record.version
        );
    }
    let warning = match (profile_warning, outcome.warning.clone()) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (a, b) => a.or(b),
    };
    // A copy is shown as "Z-Wave 2" until someone names it.
    if !record.package.is_empty() && mp.name_of(&record.id).is_none() {
        if let Err(e) = mp.set_name(&record.id, &record.name) {
            tracing::warn!(
                plugin_id = %record.id,
                error = %e,
                "Installed {} but could not record its name {:?} ({e}); it is shown by its id \
                 until someone names it",
                record.id,
                record.name
            );
        }
    }

    // Seed or refresh the registry record — keeping binary/config/version current
    // so a reinstall/upgrade points the (record-driven) supervisor at the new
    // binary — then activate.
    {
        let mut map = s.plugins.write().await;
        let entry = map.entry(record.id.clone()).or_insert_with(|| {
            crate::PluginRecord::managed_seed(
                record.id.clone(),
                Some(record.config.clone()),
                Some(record.binary.clone()),
                record.enabled,
                Some(record.version.clone()),
            )
        });
        entry.binary_path = Some(record.binary.clone());
        entry.config_path = Some(record.config.clone());
        if entry.log_level.is_none() {
            entry.log_level = crate::configured_log_level(&record.config);
        }
        entry.installed_version = Some(record.version.clone());
        // Installed again: "its program is missing" no longer holds. A
        // plugin that is on clears this itself when it starts; one
        // turned off would keep saying it.
        entry.notices.retain(|n| n.code != "needs_reinstall");
        if ctx.config_store().in_own_folder(&record.id) {
            entry
                .notices
                .retain(|n| n.code != crate::plugin_layout::NOT_MOVED);
        }
        if let Some(why) = &not_moved {
            entry
                .notices
                .push(crate::plugin_layout::Summary::notice(why));
        }
        entry.enabled = record.enabled;
        entry.contain_as(&record);
    }
    // Already supervised (reinstall / upgrade) → Restart relaunches the new
    // binary (the supervisor reads binary/config from the record). Fresh install
    // → dynamic spawn into the supervisor.
    let already_supervised = s.plugin_commands.read().await.contains_key(&record.id);
    let activated = if !record.enabled {
        false
    } else if already_supervised {
        let cmds = s.plugin_commands.read().await;
        match cmds.get(&record.id) {
            Some(tx) => tx.send(crate::PluginCommand::Restart).await.is_ok(),
            None => false,
        }
    } else {
        match &s.plugin_spawn {
            Some(tx) => tx
                .send(crate::InstalledPlugin {
                    id: record.id.clone(),
                    binary: record.binary.clone(),
                    config: record.config.clone(),
                    enabled: record.enabled,
                })
                .await
                .is_ok(),
            None => false,
        }
    };

    // The folders of the versions this replaces, now that the record points
    // at the new one and the restart is on its way. Each folder it can't
    // remove is logged there and tried again at the next install.
    {
        let ctx = (*ctx).clone();
        let installed = record.clone();
        match tokio::task::spawn_blocking(move || {
            crate::plugin_install::remove_old_versions(&ctx, &installed)
        })
        .await
        {
            Ok(removed) if !removed.is_empty() => tracing::info!(
                plugin_id = %record.id,
                version = %record.version,
                removed = ?removed,
                "Removed the older versions {removed:?} of {} from disk; it runs {} now",
                record.id,
                record.version
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(
                plugin_id = %record.id,
                error = %e,
                "Installed {} {}, but removing its older versions from disk did not finish \
                 ({e}); they stay on disk until its next install",
                record.id,
                record.version
            ),
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "installed": record.id,
            "name": record.name,
            "version": record.version,
            "binary": record.binary,
            "config": record.config,
            "reinstall": outcome.reinstall,
            "contained": record.contained,
            "asks": { "listen": record.listen, "devices": record.devices },
            "source": crate::sources::source_id_of(&record.source),
            "source_name": came_from.1,
            "from": came_from.2,
            "replaced": ran_before.get(&record.id).filter(|v| **v != record.version),
            "publisher": record.publisher,
            "activated": activated,
            "note": if activated {
                "installed and activated"
            } else {
                "installed; activate on next core start"
            },
            "warning": warning,
        })),
    )
        .into_response()
}

/// `DELETE /api/v1/plugins/:id/devices`
///
/// Bulk-wipe every device whose `plugin_id` matches `:id`. The plugin
/// itself stays registered — only the devices it had registered are
/// removed. On the plugin's next sync cycle, devices it still cares
/// about will be re-registered automatically.
///
/// Use this to clean up zombies left over from development churn,
/// from a plugin's pre-cleanup behavior, or after rearranging device
/// IDs in a plugin's config.
///
/// Reuses the same `delete_device` path as the single + bulk device
/// endpoints, including rule-reference nullification, so any rule
/// that referenced one of the wiped devices is patched (and disabled
/// if its trigger device was the deleted one) on the way out.
///
/// Returns `{ "deleted": N, "device_ids": ["id1", ...], "affected_rules": ["rule name", ...] }`.
pub async fn delete_plugin_devices(
    State(s): State<AppState>,
    _: DevicesWrite,
    Path(plugin_id): Path<String>,
) -> impl IntoResponse {
    let devices_before_delete = match s.store.list_devices().await {
        Ok(devices) => devices,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let target_ids: Vec<String> = devices_before_delete
        .iter()
        .filter(|d| d.plugin_id == plugin_id)
        .map(|d| d.device_id.clone())
        .collect();

    if target_ids.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({
                "deleted": 0,
                "device_ids": [],
                "affected_rules": [],
                "note": format!("no devices found with plugin_id = '{plugin_id}'"),
            })),
        )
            .into_response();
    }

    let mut deleted = 0usize;
    let mut affected_rules: Vec<String> = Vec::new();
    for id in &target_ids {
        match s.store.delete_device(id).await {
            Ok(true) => {
                deleted += 1;
                forget_mode_deleted_as_device(&s, id).await;
                if let Some(rfs) = &s.rule_file_store {
                    for name in rfs.device_removed(id, devices_before_delete.clone()).await {
                        if !affected_rules.contains(&name) {
                            affected_rules.push(name);
                        }
                    }
                }
            }
            Ok(false) => {
                // Race: device disappeared between list and delete. Not an error.
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "error": e.to_string(),
                        "deleted_so_far": deleted,
                    })),
                )
                    .into_response();
            }
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "deleted": deleted,
            "device_ids": target_ids,
            "affected_rules": affected_rules,
        })),
    )
        .into_response()
}

pub async fn get_plugin(
    State(s): State<AppState>,
    _: PluginsRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let hosted = crate::plugin_runtime_handlers::hosted_plugin_ids(&s);
    let hosted_contained = crate::plugin_runtime_handlers::contained_hosted(&s);
    let publishers = match &s.managed_plugins {
        Some(mp) => Some((InstalledPublishers::take(&s, mp).await, mp.clone())),
        None => None,
    };
    let map = s.plugins.read().await;
    // One placed on a runtime that has never connected has a page too.
    let waiting = match map.get(&id) {
        Some(_) => None,
        None => crate::plugin_runtime_handlers::placed_and_unheard(&s, &map)
            .into_iter()
            .find(|r| r.plugin_id == id),
    };
    match map.get(&id).or(waiting.as_ref()) {
        Some(rec) => {
            let mut placed =
                crate::plugin_runtime_handlers::as_seen_placed(rec, &hosted, &hosted_contained);
            crate::plugin_runtime_handlers::with_runtime_word(&s, &map, &mut placed);
            let mut seen = json!(placed);
            crate::plugin_references::hide_from_clients(&mut seen);
            if let Some((p, mp)) = &publishers {
                with_identity(&mut seen, &id, p, mp);
            }
            (StatusCode::OK, Json(with_health(&s, &id, seen))).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "plugin not found" })),
        )
            .into_response(),
    }
}

pub async fn get_plugin_capabilities(
    State(s): State<AppState>,
    _: PluginsRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let map = s.plugins.read().await;
    match map.get(&id).and_then(|r| r.capabilities.as_ref()) {
        Some(caps) => {
            let mut caps = json!(caps);
            crate::plugin_references::hide_from_clients(&mut caps);
            (StatusCode::OK, Json(caps)).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "capabilities not published" })),
        )
            .into_response(),
    }
}

/// The plugin's operator-config JSON Schema, published on its capability
/// manifest. The config editor renders a typed form from this; a 404 means the
/// plugin published no schema and the editor should fall back to raw TOML. This
/// is non-secret shape information (no config values), so `plugins:read` is
/// sufficient — same as capabilities.
pub async fn get_plugin_config_schema(
    State(s): State<AppState>,
    _: PluginsRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let map = s.plugins.read().await;
    match map.get(&id).and_then(|r| r.config_schema.as_ref()) {
        Some(schema) => (
            StatusCode::OK,
            Json(json!({ "plugin_id": id, "schema": schema })),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no config schema published for this plugin" })),
        )
            .into_response(),
    }
}

/// Every `plugin_id` in `v` that is `package` becomes `instance`.
fn as_instance(v: &mut Value, package: &str, instance: &str) {
    match v {
        Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                if k == "plugin_id" && child.as_str() == Some(package) {
                    *child = json!(instance);
                } else {
                    as_instance(child, package, instance);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|i| as_instance(i, package, instance)),
        _ => {}
    }
}

/// `GET /plugins/:id/config/descriptor` — the plugin's own config descriptor
/// (sections, field kinds, conditionals, data sources), as published on its
/// capability manifest. 404 when the plugin ships none; the client then
/// auto-derives a baseline descriptor from `config/schema`.
pub async fn get_plugin_config_descriptor(
    State(s): State<AppState>,
    _: PluginsRead,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let map = s.plugins.read().await;
    match map.get(&id).and_then(|r| r.config_descriptor.as_ref()) {
        Some(descriptor) => {
            // A plugin names itself in its descriptor by its package's id
            // (`Descriptor::new("plugin.zwave")`), and its devices tables and
            // import buttons go by that. A copy (`plugin.zwave-2`) is itself.
            let mut descriptor = descriptor.clone();
            if let Some(own) = descriptor
                .get("plugin_id")
                .and_then(Value::as_str)
                .filter(|own| *own != id)
                .map(str::to_string)
            {
                as_instance(&mut descriptor, &own, &id);
            }
            (
                StatusCode::OK,
                Json(json!({ "plugin_id": id, "descriptor": descriptor })),
            )
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no config descriptor published for this plugin" })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
pub struct PluginStreamQuery {
    /// JWT token — browsers can't set `Authorization` on `EventSource`, so
    /// the stream endpoint lives on the public router and validates the
    /// token from the query string (same pattern as `/events/stream`).
    pub token: Option<String>,
}

/// SSE bridge for streaming-action events. Subscribes to the core event
/// bus and forwards every `MqttMessage` on
/// `homecore/plugins/{id}/commands/{request_id}/events` as a Server-Sent
/// Event. Closes on the first terminal stage
/// (`complete`/`error`/`canceled`/`timeout`).
///
/// Public route: auth is enforced here rather than via the Bearer
/// middleware, because `EventSource` can't send custom headers. Accepts
/// `?token=<jwt>` (query) or `Authorization: Bearer <jwt>` (header) or
/// falls back to the IP whitelist. Requires `plugins:read` scope, except
/// for the stream of an action the manifest opens to everyone
/// (`requires_role: signed_in`): that one only its starter and
/// callers with `plugins:write` may read, whatever else they hold.
pub async fn get_plugin_stream_sse(
    State(s): State<AppState>,
    Path((plugin_id, request_id)): Path<(String, String)>,
    Query(query): Query<PluginStreamQuery>,
    marker: crate::auth_middleware::MarkerExt,
    addr: crate::auth_middleware::AddrExt,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::sse::{Event as SseEvent, KeepAlive};
    use axum::response::IntoResponse;
    use std::convert::Infallible;

    // Inline auth: whitelist → Admin; otherwise require a valid JWT with
    // `plugins:read` (from ?token= or Authorization: Bearer). Mirrors
    // `ws::authenticate_ws` so the streaming endpoints behave similarly,
    // plus header fallback so programmatic clients can reuse their Bearer
    // token without URL-encoding it.
    // The scheme in any case (`bearer_of`), as everywhere else. Matched
    // exactly here, `bearer <key>` was no token at all, and from a
    // whitelisted address the caller read any stream as a local admin,
    // whatever the key was narrowed to.
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::auth_middleware::bearer_of)
        .map(str::to_string);
    let claims = match crate::auth_middleware::peer(&s, marker, addr) {
        Err(resp) => return *resp,
        // The admin socket: an admin, as everywhere else on it.
        Ok(crate::auth_middleware::Peer::LocalAdmin(c)) => c,
        Ok(crate::auth_middleware::Peer::Remote(remote_ip)) => {
            let whitelisted =
                !s.whitelist.is_empty() && s.whitelist.iter().any(|net| net.contains(&remote_ip));
            // A token, when one is sent, is judged as itself (as in REST and on
            // /events/stream), not replaced by the whitelist's admin.
            let token = bearer.as_deref().or(query.token.as_deref()).unwrap_or("");
            if token.is_empty() && whitelisted {
                crate::auth_middleware::whitelist_claims()
            } else {
                // The same dispatch as everywhere else: an API key against the
                // api_keys store, anything else as a JWT. This route accepted a
                // key in its header fallback and not in its query parameter, which
                // is the kind of difference nobody documents and everybody trips
                // over.
                match crate::auth_middleware::validate_query_token(&s, token, remote_ip).await {
                    Ok(c) => c,
                    Err(resp) => return *resp,
                }
            }
        }
    };
    // A stream of an action open to everyone may be someone's conversation:
    // its starter's and admins' alone. Any other stream reads with
    // plugins:read, as it always has.
    let private = match s.streaming_registry.owner(&request_id).await {
        Some(o) if o.plugin_id == plugin_id && o.open => Some(o.starter),
        // Another plugin's request: there is no such stream here.
        Some(o) if o.plugin_id != plugin_id => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "no such stream for this plugin" })),
            )
                .into_response();
        }
        _ => None,
    };
    match private {
        Some(starter) => {
            if starter != crate::plugin_access::starter_key(&claims) && !claims.is_admin() {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "only whoever started this may read it" })),
                )
                    .into_response();
            }
        }
        None if !claims.has_scope("plugins:read") => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "scope 'plugins:read' required" })),
            )
                .into_response();
        }
        None => {}
    }

    let target_topic = format!("homecore/plugins/{plugin_id}/commands/{request_id}/events");
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<SseEvent, Infallible>>(64);
    // Subscribe BEFORE reading the cache so any event that lands between
    // the snapshot and the first recv() is still captured on the live bus.
    let bus_rx = s.raw_bus.subscribe();
    let cache_snapshot = s.stream_cache.snapshot(&plugin_id, &request_id).await;

    tokio::spawn(forward_stream_events(
        tx,
        bus_rx,
        cache_snapshot,
        target_topic,
    ));

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    axum::response::Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// What a progress stream sends its reader: the events kept so far, then
/// each new one on `target_topic`, until a terminal stage or the reader
/// leaves.
async fn forward_stream_events(
    tx: tokio::sync::mpsc::Sender<Result<axum::response::sse::Event, std::convert::Infallible>>,
    mut bus_rx: tokio::sync::broadcast::Receiver<hc_types::event::Event>,
    cache_snapshot: Vec<Value>,
    target_topic: String,
) {
    use axum::response::sse::Event as SseEvent;
    // Step 1: replay cached events. The plan's "retained last event
    // is the resilience floor" is implemented by this cache (rather
    // than by MQTT retained) so late subscribers see the full history
    // up to the cache limit.
    let mut last_terminal = false;
    for val in &cache_snapshot {
        let stage = val.get("stage").and_then(|s| s.as_str()).unwrap_or("");
        let data = serde_json::to_string(val).unwrap_or_default();
        let sse_event = SseEvent::default().event("stream").data(data);
        // Bounded: a client that stops reading would hold this task
        // and its bus receiver for good.
        if tx
            .send_timeout(Ok(sse_event), crate::ws::SEND_TIMEOUT)
            .await
            .is_err()
        {
            return;
        }
        if matches!(stage, "complete" | "error" | "canceled" | "timeout") {
            last_terminal = true;
        }
    }
    if last_terminal {
        return;
    }

    // Step 2: forward live events, skipping the ones the replay already
    // sent. bus_rx was subscribed before the snapshot, so the live
    // channel can open with the snapshot's tail, in order; nothing else
    // is skipped, so events that share a `ts` (fast text deltas) all
    // arrive.
    let mut replayed = crate::streaming::ReplayOverlap::new(cache_snapshot);
    loop {
        // Whichever comes first: the next event, or the reader gone.
        // This loop used to notice a reader had left only when it next
        // had an event for it. For a request id nothing more is said
        // about (a mistyped one, or a plugin that died mid-action) that
        // is never: the task and its bus receiver stayed until homeCore
        // restarted, woken by every MQTT message.
        let next = tokio::select! {
            () = tx.closed() => return,
            next = bus_rx.recv() => next,
        };
        match next {
            Ok(hc_types::event::Event::MqttMessage { topic, payload, .. })
                if topic == target_topic =>
            {
                if payload.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_slice::<Value>(&payload) else {
                    continue;
                };
                if replayed.already_sent(&val) {
                    continue;
                }
                let stage = val
                    .get("stage")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let text = serde_json::to_string(&val).unwrap_or_default();
                let sse_event = SseEvent::default().event("stream").data(text);
                if tx
                    .send_timeout(Ok(sse_event), crate::ws::SEND_TIMEOUT)
                    .await
                    .is_err()
                {
                    return;
                }
                if matches!(
                    stage.as_str(),
                    "complete" | "error" | "canceled" | "timeout"
                ) {
                    return;
                }
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!(
                    missed = n,
                    "Progress stream: fell behind the event bus and missed {n} events; some \
                         progress updates were not sent to the client"
                );
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

pub async fn start_plugin(
    State(s): State<AppState>,
    _: PluginsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cmds = s.plugin_commands.read().await;
    let Some(tx) = cmds.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "plugin not found or not managed locally" })),
        )
            .into_response();
    };
    match tx.send(crate::PluginCommand::Start).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "action": "start" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "plugin supervisor not responding" })),
        )
            .into_response(),
    }
}

pub async fn stop_plugin(
    State(s): State<AppState>,
    _: PluginsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cmds = s.plugin_commands.read().await;
    let Some(tx) = cmds.get(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "plugin not found or not managed locally" })),
        )
            .into_response();
    };
    match tx.send(crate::PluginCommand::Stop).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "action": "stop" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "plugin supervisor not responding" })),
        )
            .into_response(),
    }
}

pub async fn restart_plugin(
    State(s): State<AppState>,
    _: PluginsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cmds = s.plugin_commands.read().await;
    let Some(tx) = cmds.get(&id) else {
        drop(cmds);
        // A plugin on a plugin runtime: its runtime stops and starts it.
        if let Some(runtime) = crate::plugin_runtime_handlers::runtime_plugin_of(&s, &id) {
            return restart_on_runtime(&s, &runtime, &id).await;
        }
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "plugin not found or not managed locally" })),
        )
            .into_response();
    };
    match tx.send(crate::PluginCommand::Restart).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "action": "restart" })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "plugin supervisor not responding" })),
        )
            .into_response(),
    }
}

/// Ask the runtime a plugin is placed on to restart it (its
/// `restart_plugin` action). The runtime answers at once and restarts it on
/// its next pass, moments later.
async fn restart_on_runtime(
    s: &AppState,
    runtime: &str,
    plugin_id: &str,
) -> axum::response::Response {
    let Some(ref rpc) = s.management_rpc else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "management is not available" })),
        )
            .into_response();
    };
    match rpc
        .send_command(runtime, "restart_plugin", json!({ "plugin_id": plugin_id }))
        .await
    {
        Ok(reply) if reply["status"].as_str() != Some("error") => (
            StatusCode::OK,
            Json(json!({ "ok": true, "action": "restart", "runtime": runtime })),
        )
            .into_response(),
        Ok(reply) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": format!(
                    "its plugin runtime could not restart it: {}",
                    reply["error"].as_str().unwrap_or("no reason given")
                )
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({ "error": format!("its plugin runtime did not answer: {e}") })),
        )
            .into_response(),
    }
}

/// Turn containment on or off for one installed plugin (`PATCH /plugins/{id}`
/// `{"contained": bool}`), save it, and restart the plugin if it is running
/// so the change holds from now.
/// Log and audit a change of a plugin's containment, and show it on the
/// plugin's record.
/// The answer to a change of containment alone. `containment` is what is in
/// force for the run that last started, so right after turning it on it is
/// still null: `containment_pending` says that this is "not started again
/// yet", not "not contained".
fn contained_answer(
    id: &str,
    contained: bool,
    containment: Option<crate::Containment>,
) -> serde_json::Value {
    json!({
        "plugin_id": id,
        "contained": contained,
        "containment": containment,
        "containment_pending": contained && containment.is_none(),
    })
}

async fn note_contained_change(
    s: &AppState,
    claims: &hc_auth::Claims,
    id: &str,
    contained: bool,
    wher: &str,
) {
    let by = audit::entry_from_claims(claims, "").actor_label;
    if contained {
        tracing::warn!(
            plugin_id = %id,
            by = %by,
            "{by} turned containment on for {id} {wher}: from its next start it is kept to \
             its own folder. It is restarted now if it is running"
        );
    } else {
        tracing::warn!(
            plugin_id = %id,
            by = %by,
            "{by} turned containment off for {id} {wher}: it now runs with everything the \
             program that starts it can reach. It is restarted now if it is running"
        );
    }
    {
        let mut map = s.plugins.write().await;
        if let Some(rec) = map.get_mut(id) {
            rec.contained = contained;
            if !contained {
                rec.containment = None;
            }
        }
    }
    let mut audit_e = audit::entry_from_claims(
        claims,
        if contained {
            "plugin.contained"
        } else {
            "plugin.uncontained"
        },
    )
    .with_target("plugin", id.to_string());
    audit_e.detail = json!({ "contained": contained, "where": wher });
    audit::emit(s, audit_e).await;
}

async fn set_plugin_contained(
    s: &AppState,
    claims: &hc_auth::Claims,
    id: &str,
    value: &Value,
) -> Result<(), Box<axum::response::Response>> {
    let refuse = |code: StatusCode, why: String| {
        Box::new((code, Json(json!({ "error": why }))).into_response())
    };
    let Some(contained) = value.as_bool() else {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "`contained` is true or false".into(),
        ));
    };
    if !claims.is_admin() {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "only an admin can turn a plugin's containment on or off".into(),
        ));
    }
    let Some(mp) = s.managed_plugins.clone() else {
        return Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "installed plugins are not kept on this server".into(),
        ));
    };
    // One placed on a plugin runtime may not have started yet, and so not be
    // known as a plugin: its containment is the placement's all the same.
    let placed = crate::plugin_runtime_handlers::placement_contained(s, id).is_some();
    if !placed && !s.plugins.read().await.contains_key(id) {
        return Err(refuse(StatusCode::NOT_FOUND, "plugin not found".into()));
    }
    let Some(before) = mp.record(id) else {
        // One placed on a plugin runtime: its runtime contains it.
        let by = audit::entry_from_claims(claims, "").actor_label;
        return match crate::plugin_runtime_handlers::set_placement_contained(s, id, contained, &by)
        {
            Ok(Some(was)) => {
                if was != contained {
                    note_contained_change(s, claims, id, contained, "on its plugin runtime").await;
                }
                Ok(())
            }
            Ok(None) => Err(refuse(
                StatusCode::CONFLICT,
                "containment is for plugins homeCore installed or placed on a plugin runtime; \
                 this one is set up in homecore.toml by hand"
                    .into(),
            )),
            Err(e) => Err(refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not save the change, so nothing was changed: {e}"),
            )),
        };
    };
    if before.contained == contained {
        return Ok(());
    }
    let by = audit::entry_from_claims(claims, "").actor_label;
    match mp.set_contained(id, contained, &by) {
        Ok(true) => {}
        Ok(false) => return Err(refuse(StatusCode::NOT_FOUND, "plugin not found".into())),
        Err(e) => {
            return Err(refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not save the change, so nothing was changed: {e}"),
            ))
        }
    }
    let by = audit::entry_from_claims(claims, "").actor_label;
    if contained {
        tracing::warn!(
            plugin_id = %id,
            by = %by,
            "{by} turned containment on for {id}: from its next start it is kept to its own \
             folder. It is restarted now if it is running"
        );
    } else {
        tracing::warn!(
            plugin_id = %id,
            by = %by,
            publisher = %before.publisher,
            "{by} turned containment off for {id}: it now runs with everything homeCore's own \
             user can reach, including homeCore's settings and other plugins' files. It is \
             restarted now if it is running"
        );
    }
    {
        let mut map = s.plugins.write().await;
        if let Some(rec) = map.get_mut(id) {
            rec.contained = contained;
            if !contained {
                rec.containment = None;
                rec.notices.retain(|n| n.code != crate::CANNOT_CONTAIN);
            }
        }
    }
    let mut audit_e = audit::entry_from_claims(
        claims,
        if contained {
            "plugin.contained"
        } else {
            "plugin.uncontained"
        },
    )
    .with_target("plugin", id.to_string());
    audit_e.detail = json!({ "contained": contained });
    audit::emit(s, audit_e).await;
    // A running one restarts under the new rule, and one waiting because it
    // could not be contained gets its start. A stopped one stays stopped.
    let cmds = s.plugin_commands.read().await;
    if let Some(tx) = cmds.get(id) {
        if tx
            .send(crate::PluginCommand::RestartIfRunning)
            .await
            .is_err()
        {
            tracing::warn!(
                plugin_id = %id,
                "Containment for {id} was changed and saved, but its supervisor is gone, so it \
                 was not restarted; the change holds from its next start"
            );
        }
    }
    Ok(())
}

pub async fn patch_plugin(
    State(s): State<AppState>,
    PluginsWrite(claims): PluginsWrite,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    // A runtime runs what is placed on it; there is no off switch to flip.
    if body.get("enabled").is_some()
        && crate::plugin_runtime_handlers::hosted_plugin_ids(&s).contains(&id)
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "it runs in a plugin runtime, which runs it for as long as it is installed there; uninstall it to stop it",
            })),
        )
            .into_response();
    }
    // The name people see ("Z-Wave upstairs"); empty goes back to its own.
    if let Some(name) = body.get("name").and_then(Value::as_str) {
        let Some(mp) = s.managed_plugins.clone() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "plugin names are not kept on this server" })),
            )
                .into_response();
        };
        if !s.plugins.read().await.contains_key(&id) {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "plugin not found" })),
            )
                .into_response();
        }
        if name.trim().chars().count() > 64 || name.chars().any(char::is_control) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": "a name is at most 64 characters, on one line" })),
            )
                .into_response();
        }
        if let Err(e) = mp.set_name(&id, name) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("could not keep the name: {e}") })),
            )
                .into_response();
        }
        let mut audit_e =
            audit::entry_from_claims(&claims, "plugin.renamed").with_target("plugin", id.clone());
        audit_e.detail = json!({ "name": name.trim() });
        audit::emit(&s, audit_e).await;
        if body.as_object().is_some_and(|o| o.len() == 1) {
            return (
                StatusCode::OK,
                Json(json!({ "plugin_id": id, "display_name": mp.name_of(&id) })),
            )
                .into_response();
        }
    }
    // Containment: kept to its own folder, or not. An admin's choice alone:
    // turning it off lets the plugin read everything homeCore can.
    if let Some(value) = body.get("contained") {
        match set_plugin_contained(&s, &claims, &id, value).await {
            Ok(()) => {}
            Err(refused) => return *refused,
        }
        if body.as_object().is_some_and(|o| o.len() == 1) {
            // On a plugin runtime: the placement says, and its runtime has
            // not yet said what is in force under the new rule.
            if let Some(contained) = crate::plugin_runtime_handlers::placement_contained(&s, &id) {
                let in_force = crate::source_runtime::report_of(&id)
                    .filter(|r| r.contained == contained)
                    .and_then(|r| r.in_force)
                    .map(|f| crate::Containment {
                        files: f.files,
                        listening: f.listening,
                    });
                return (
                    StatusCode::OK,
                    Json(contained_answer(&id, contained, in_force)),
                )
                    .into_response();
            }
            let map = s.plugins.read().await;
            let rec = map.get(&id);
            return (
                StatusCode::OK,
                Json(contained_answer(
                    &id,
                    rec.is_some_and(|r| r.contained),
                    rec.and_then(|r| r.containment),
                )),
            )
                .into_response();
        }
    }
    // Snapshot the previous enabled state + apply updates.
    // We hold the write lock only briefly so we can release it before
    // doing potentially-blocking I/O (config write) and channel sends.
    let prev_log_level = {
        let map = s.plugins.read().await;
        map.get(&id).and_then(|r| r.log_level.clone())
    };
    let (prev_enabled, new_rec) = {
        let mut map = s.plugins.write().await;
        let Some(rec) = map.get_mut(&id) else {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "plugin not found" })),
            )
                .into_response();
        };
        let prev = rec.enabled;
        if let Some(enabled) = body["enabled"].as_bool() {
            rec.enabled = enabled;
        }
        if let Some(level) = body["log_level"].as_str() {
            rec.log_level = Some(level.to_string());
            // Send MQTT management command so the plugin changes level
            // immediately (if it supports the management protocol).
            if let Some(ref rpc) = s.management_rpc {
                let id = id.clone();
                let level = level.to_string();
                let rpc = rpc.clone();
                tokio::spawn(async move {
                    let _ = rpc.set_log_level(&id, &level).await;
                });
            }
        }
        (prev, rec.clone())
    };

    // ── Persist + react to enabled transitions ──────────────────────────
    if let Some(new_enabled) = body["enabled"].as_bool() {
        // 1. Persist the change to homecore.toml. Best-effort: if the
        //    config path isn't known (rare; means hc-core was started
        //    in some unusual way), or the plugin isn't declared in
        //    [[plugins]] (e.g. it registered via MQTT only), we log
        //    and continue. The runtime change in `s.plugins` already
        //    landed above; we just don't survive a restart.
        // An installed plugin's on/off lives in its managed record; a static
        // one's in homecore.toml.
        let managed = match &s.managed_plugins {
            Some(mp) => match mp.set_enabled(&id, new_enabled) {
                Ok(found) => found,
                Err(e) => {
                    tracing::warn!(
                        plugin = %id,
                        error = %e,
                        "Turned {id} {} but could not save that in the installed plugins list \
                         ({e}); it goes back to how it was when homeCore restarts",
                        if new_enabled { "on" } else { "off" }
                    );
                    true
                }
            },
            None => false,
        };
        if let (false, Some(path)) = (managed, &s.homecore_config_path) {
            match crate::config_writer::persist_plugin_enabled(path.as_path(), &id, new_enabled) {
                Ok(()) => {
                    tracing::info!(
                        plugin = %id,
                        enabled = new_enabled,
                        "Saved {id} as turned {} in {}",
                        if new_enabled { "on" } else { "off" },
                        path.display()
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = %id,
                        error = %e,
                        "Turned {id} {} but could not save that in {} ({e}); it goes back to \
                         how it was when homeCore restarts",
                        if new_enabled { "on" } else { "off" },
                        path.display()
                    );
                }
            }
        }

        // 2. Auto-start / auto-stop on transition. The seeded config
        //    expects this — flipping the toggle is the user-visible
        //    action; spinning the supervisor is a side effect.
        // Turning on a plugin that's on but not running — it crashed, or its
        // supervisor gave up — starts it, as turning it on would be expected
        // to; it used to do nothing, leaving only Restart.
        let not_running = matches!(new_rec.status.as_str(), "offline" | "stopped");
        if new_enabled != prev_enabled || (new_enabled && not_running) {
            let cmds = s.plugin_commands.read().await;
            if let Some(tx) = cmds.get(&id) {
                let action = if new_enabled {
                    crate::PluginCommand::Start
                } else {
                    crate::PluginCommand::Stop
                };
                let _ = tx.send(action).await;
            } else {
                tracing::debug!(
                    plugin = %id,
                    enabled = new_enabled,
                    "Plugin enabled flipped but plugin is not locally managed — \
                     no start/stop side effect"
                );
            }
        }
    }

    // ── Keep the log level for the next start ───────────────────────────
    // A plugin reads `[logging] level` from its own config when it starts;
    // the change above reached the running plugin, and this one outlives it.
    // A plugin running elsewhere (on a runtime) keeps its file there.
    // The config watcher leaves a change to `[logging] level` alone, so this
    // write does not restart the plugin.
    if let Some(level) = body["log_level"].as_str() {
        if let Some(path) = new_rec.config_path.as_ref() {
            let patch = json!({ "logging": { "level": level } });
            // Read, changed and written under the plugin config lock: a save
            // of the plugin's settings at the same moment used to lose one
            // of the two changes.
            let written =
                crate::config_writer::patch_plugin_config_file(std::path::Path::new(path), &patch);
            if let Err(e) = written {
                tracing::warn!(
                    plugin = %id,
                    error = %e,
                    "Set {id}'s log level to {level} but could not save it in {path} ({e:#}); \
                     it applies now and goes back to the file's when {id} restarts"
                );
            }
        }
    }

    // Audit: emit on enabled transition or log_level change.
    if let Some(new_enabled) = body["enabled"].as_bool() {
        if new_enabled != prev_enabled {
            let event = if new_enabled {
                "plugin.enabled"
            } else {
                "plugin.disabled"
            };
            let audit_e =
                audit::entry_from_claims(&claims, event).with_target("plugin", id.clone());
            audit::emit(&s, audit_e).await;
        }
    }
    if let Some(level) = body["log_level"].as_str() {
        if prev_log_level.as_deref() != Some(level) {
            let mut audit_e = audit::entry_from_claims(&claims, "plugin.log_level_changed")
                .with_target("plugin", id.clone());
            audit_e.detail = json!({
                "previous": prev_log_level,
                "current":  level,
            });
            audit::emit(&s, audit_e).await;
        }
    }

    (StatusCode::OK, Json(json!(new_rec))).into_response()
}

/// Written in place of every secret by `GET /plugins/{id}/config`.
///
/// `PUT` restores the stored value wherever it sees this, so a config editor can
/// fetch a document, edit an unrelated field, and save it back without wiping
/// out credentials it was never shown.  The admin UI does exactly that: it loads
/// `raw` into a text area and PUTs the text straight back.
pub(crate) const REDACTED_SECRET: &str = "__redacted__";

/// Whether a TOML/JSON key holds a credential, as opposed to merely pointing at
/// one.  `password` and `app_key` are secrets; `key_path`, `token_url`, and
/// `refresh_token_expiry_days` are not, and redacting those would corrupt the
/// config to no benefit — so the exclusions are checked first.
pub(crate) fn is_secret_key(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    if k.ends_with("path") || k.ends_with("_url") || k.ends_with("_type") || k.contains("expiry") {
        return false;
    }
    const SECRET_PARTS: &[&str] = &[
        "password",
        "passwd",
        "secret",
        "token",
        "credential",
        "hash",
        "api_key",
        "apikey",
        "app_key",
        "appkey",
        "access_key",
        "private_key",
        "user_key",
        "auth_key",
    ];
    SECRET_PARTS.iter().any(|p| k.contains(p))
        || matches!(k.as_str(), "key" | "pat" | "pin" | "passphrase")
}

/// Section label for each line of a TOML document.  `[[array]]` tables carry an
/// occurrence suffix so repeated tables (e.g. several `[[notify.channels]]`,
/// each with its own `token`) stay distinct instead of collapsing together.
fn toml_line_sections(src: &str) -> Vec<String> {
    let mut sections = Vec::new();
    let mut current = String::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for line in src.lines() {
        let t = line.trim();
        if t.starts_with("[[") && t.ends_with("]]") {
            let name = t.trim_matches(|c| c == '[' || c == ']').to_string();
            let n = seen.entry(name.clone()).or_insert(0);
            current = format!("{name}#{n}");
            *n += 1;
        } else if t.starts_with('[') && t.ends_with(']') {
            current = t.trim_matches(|c| c == '[' || c == ']').to_string();
        }
        sections.push(current.clone());
    }
    sections
}

/// Split a TOML line into `(indent, key, value)` if it is a plain `key = value`
/// assignment.  Comment lines and table headers yield `None`.
fn toml_assignment(line: &str) -> Option<(&str, &str, &str)> {
    let body = line.trim_start();
    if body.starts_with('#') || body.starts_with('[') {
        return None;
    }
    let eq = line.find('=')?;
    let indent = &line[..line.len() - body.len()];
    Some((indent, line[..eq].trim(), line[eq + 1..].trim()))
}

/// Redact secrets in raw TOML text, preserving comments and layout — the admin
/// UI shows this verbatim in an editor, so re-serializing the parsed document
/// (and losing every comment) would not do. On the parsed document
/// ([`crate::config_secrets`]), so inline tables, multi-line strings and
/// arrays are covered; line by line only for text that isn't TOML.
fn redact_toml_text(src: &str) -> String {
    crate::config_secrets::redact(src).unwrap_or_else(|| redact_toml_lines(src))
}

fn redact_toml_lines(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        match toml_assignment(line) {
            Some((indent, key, _)) if is_secret_key(key) => {
                out.push_str(&format!("{indent}{key} = \"{REDACTED_SECRET}\"\n"));
            }
            _ => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// Put the stored secret back wherever the client echoed the placeholder.
/// Without this, saving a config fetched from the API would overwrite every
/// credential in it with `__redacted__`.
fn restore_toml_secrets(incoming: &str, current: &str) -> String {
    crate::config_secrets::restore(incoming, current)
        .unwrap_or_else(|| restore_toml_lines(incoming, current))
}

fn restore_toml_lines(incoming: &str, current: &str) -> String {
    let cur_sections = toml_line_sections(current);
    let mut stored: HashMap<(String, String), String> = HashMap::new();
    for (i, line) in current.lines().enumerate() {
        if let Some((_, key, value)) = toml_assignment(line) {
            if is_secret_key(key) {
                stored.insert(
                    (cur_sections[i].clone(), key.to_string()),
                    value.to_string(),
                );
            }
        }
    }

    let in_sections = toml_line_sections(incoming);
    let mut out = String::with_capacity(incoming.len());
    for (i, line) in incoming.lines().enumerate() {
        if let Some((indent, key, value)) = toml_assignment(line) {
            if is_secret_key(key) && value.trim_matches('"') == REDACTED_SECRET {
                if let Some(original) = stored.get(&(in_sections[i].clone(), key.to_string())) {
                    out.push_str(&format!("{indent}{key} = {original}\n"));
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Redact secret leaves anywhere in a parsed config tree.
/// The `config` half of `GET /plugins/:id/config`: TOML text in, redacted JSON
/// out, or the parse error as a string.
///
/// Split out so it can be tested without an `AppState`. It had no test, and the
/// only signal that it was not producing anything was a client quietly
/// behaving as though the plugin had no configuration at all.
fn parse_config_json(content: &str) -> Result<Value, String> {
    // `toml::from_str`, not `str::parse::<toml::Value>()`.
    //
    // Under toml 1.x `FromStr for Value` parses a single *value expression*,
    // not a document, so it fails on the first table header of every real
    // config file: "unexpected content, expected nothing" pointing just past
    // `[homecore]`. It compiles, it is plausible, and it is wrong for every
    // input this codebase gives it.
    let parsed: toml::Value = toml::from_str(content).map_err(|e| e.to_string())?;
    let mut cfg = serde_json::to_value(parsed).map_err(|e| e.to_string())?;
    redact_json_secrets(&mut cfg);
    Ok(cfg)
}

fn redact_json_secrets(value: &mut Value) {
    redact_json_under(false, value);
}

/// An object is walked key by key whatever its own key is called; anything
/// else under a secret key is masked, an array's elements included
/// (`api_tokens = ["a", "b"]` went out in clear).
fn redact_json_under(secret: bool, value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                redact_json_under(is_secret_key(k), v);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| redact_json_under(secret, v)),
        _ if secret => *value = Value::String(REDACTED_SECRET.to_string()),
        _ => {}
    }
}

/// Structural counterpart to [`restore_toml_secrets`], for the `config` (JSON)
/// form of the body.  Arrays are matched positionally.
fn restore_json_secrets(incoming: &mut Value, current: &Value) {
    match (incoming, current) {
        (Value::Object(inc), Value::Object(cur)) => {
            for (k, v) in inc.iter_mut() {
                if v.as_str() == Some(REDACTED_SECRET) {
                    if let Some(original) = cur.get(k) {
                        *v = original.clone();
                    }
                } else if let Some(c) = cur.get(k) {
                    restore_json_secrets(v, c);
                }
            }
        }
        (Value::Array(inc), Value::Array(cur)) => {
            // Match elements by a stable identity field when present, falling
            // back to positional. Pure positional matching corrupts secrets the
            // moment an array element is removed or reordered: dropping
            // `bridges[0]` would shift every following bridge up one slot, so
            // core would restore each remaining bridge's redacted `app_key` from
            // the WRONG stored element. Identity matching keeps `bridges[i]`
            // pinned to its own stored entry regardless of position.
            for (i, v) in inc.iter_mut().enumerate() {
                let matched = array_identity_match(v, cur).or_else(|| cur.get(i));
                if let Some(c) = matched {
                    if v.as_str() == Some(REDACTED_SECRET) {
                        // A masked element of a secret array: its own value.
                        *v = c.clone();
                    } else {
                        restore_json_secrets(v, c);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Find the element of `current` that refers to the same logical entity as
/// `incoming`, by the first identity field they share a value on. Returns
/// `None` for non-objects or when no identity field matches (caller then falls
/// back to positional). Weak keys come last so a strong id wins. A weak key
/// (`host`, `name`) counts only when one stored row has that value (bridges
/// often share a default name, "Hue Bridge"), and when host and name point
/// to different rows (two bridges that swapped addresses) neither is taken:
/// the caller's positional match keeps each row's own secret.
fn array_identity_match<'a>(incoming: &Value, current: &'a [Value]) -> Option<&'a Value> {
    const STRONG: [&str; 4] = ["id", "bridge_id", "uuid", "serial"];
    let inc = incoming.as_object()?;
    let rows_with = |key: &str| -> Vec<&'a Value> {
        let Some(want) = inc.get(key).and_then(Value::as_str) else {
            return Vec::new();
        };
        current
            .iter()
            .filter(|c| {
                c.as_object()
                    .and_then(|co| co.get(key))
                    .and_then(Value::as_str)
                    == Some(want)
            })
            .collect()
    };
    for key in STRONG {
        if let Some(found) = rows_with(key).first() {
            return Some(found);
        }
    }
    let only = |rows: Vec<&'a Value>| (rows.len() == 1).then(|| rows[0]);
    match (only(rows_with("host")), only(rows_with("name"))) {
        (Some(h), Some(n)) if !std::ptr::eq(h, n) => None,
        (Some(h), _) => Some(h),
        (None, n) => n,
    }
}

/// Does this tree still carry a redaction placeholder anywhere?
/// Take out every value a client echoed back masked — in a patch, a value
/// not being changed.
fn drop_redacted(value: &mut Value) {
    if let Value::Object(map) = value {
        for v in map.values_mut() {
            drop_redacted(v);
        }
        // A section left with nothing to change isn't written at all.
        map.retain(|_, v| {
            v.as_str() != Some(REDACTED_SECRET) && !v.as_object().is_some_and(|o| o.is_empty())
        });
    }
}

fn has_redaction(value: &Value) -> bool {
    match value {
        Value::String(s) => s == REDACTED_SECRET,
        Value::Object(map) => map.values().any(has_redaction),
        Value::Array(items) => items.iter().any(has_redaction),
        _ => false,
    }
}

pub async fn get_plugin_config(
    State(s): State<AppState>,
    _: PluginsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // A plugin placed on a plugin runtime has no config_path of its own, but
    // core holds its config (see placed_config) — before it has ever
    // registered, too.
    let placed = crate::plugin_runtime_handlers::placed_config(&s, &id);
    let (config_path, managed) = {
        let map = s.plugins.read().await;
        match (map.get(&id), &placed) {
            (Some(rec), _) => (rec.config_path.clone(), rec.managed),
            (None, Some(_)) => (None, false),
            (None, None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "plugin not found" })),
                )
                    .into_response();
            }
        }
    };
    // Read core's copy, redacted like any other, rather than ask the plugin
    // (whose answer is whatever text its SDK sends back).
    let config_path = config_path.or_else(|| placed.as_ref().map(|(p, _)| p.clone()));

    // Local plugin: read config file directly.
    //
    // Secrets are replaced with REDACTED_SECRET — this response used to hand
    // back every plugin credential (Hue app_key, YoLink client_secret, MQTT
    // passwords) in clear text to anyone with plugins:write. PUT restores them,
    // so an editor can still round-trip the document safely.
    if let Some(ref path) = config_path {
        if let Ok(content) = std::fs::read_to_string(path) {
            let mut resp = json!({
                "plugin_id": id,
                "format":    "toml",
                "raw":       redact_toml_text(&content),
                "redacted":  true,
            });
            // Also include parsed JSON for clients that want structured access.
            //
            // Say so when it is missing. A client cannot tell "this plugin has
            // no settings" from "I could not parse them" by absence alone, and
            // hc-web's config form could not either: it read `config ?? {}`,
            // showed every field's default, and on save diffed against that
            // empty map — so a save replaced the document with the form and
            // dropped every key the form did not cover. That deleted
            // `[homecore]` from a live plugin's config and left it exiting 1 on
            // a 60-second loop. Absence needs a reason attached to it.
            match parse_config_json(&content) {
                Ok(cfg) => resp["config"] = cfg,
                Err(e) => {
                    tracing::warn!(
                        plugin_id = %id,
                        path = %path,
                        error = %e,
                        "{id}'s config file {path} is not valid TOML ({e}); the config editor \
                         gets the raw text and the error, not the parsed settings. Fix the file"
                    );
                    resp["config_error"] = json!(e);
                }
            }
            return (StatusCode::OK, Json(resp)).into_response();
        }
    }

    // Remote plugin: use MQTT management RPC.
    if let Some(ref rpc) = s.management_rpc {
        match rpc.get_config(&id).await {
            Ok(resp) => {
                let mut cfg = resp.get("data").cloned().unwrap_or(resp);
                // The JS and Python SDKs answer with the file as one string,
                // which redact_json_secrets has no keys to find in.
                if let Value::String(text) = &cfg {
                    cfg = Value::String(redact_toml_text(text));
                }
                redact_json_secrets(&mut cfg);
                (
                    StatusCode::OK,
                    Json(json!({
                        "plugin_id": id,
                        "format":    "remote",
                        "config":    cfg,
                        "redacted":  true,
                    })),
                )
                    .into_response()
            }
            Err(e) => (StatusCode::GATEWAY_TIMEOUT, Json(json!({ "error": e }))).into_response(),
        }
    } else if !managed {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "remote config not available — management RPC not configured" })),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no config path for this plugin" })),
        )
            .into_response()
    }
}

/// The answer to a configuration that still carries a `__redacted__`
/// placeholder after the stored values were put back.
fn hidden_value_refusal() -> axum::response::Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "error": "a hidden value (__redacted__) has no stored value to keep; type the real value in"
        })),
    )
        .into_response()
}

pub async fn put_plugin_config(
    State(s): State<AppState>,
    _: PluginsWrite,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    // A plugin placed on a plugin runtime has no config_path of its own, but
    // core holds its config (see placed_config) — before it has ever
    // registered, too.
    let placed = crate::plugin_runtime_handlers::placed_config(&s, &id);
    let (config_path, managed) = {
        let map = s.plugins.read().await;
        match (map.get(&id), &placed) {
            (Some(rec), _) => (rec.config_path.clone(), rec.managed),
            (None, Some(_)) => (None, false),
            (None, None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "plugin not found" })),
                )
                    .into_response();
            }
        }
    };
    // A plugin on a plugin runtime: write core's copy, which the runtime is
    // served. Its set_config would only change the runtime's copy, which the
    // next check-in replaces, and restart nothing.
    let placed = if config_path.is_none() { placed } else { None };
    let config_path = config_path.or_else(|| placed.as_ref().map(|(p, _)| p.clone()));

    // Local plugin: write config file directly.
    if let Some(ref path) = config_path {
        // GET redacts secrets, so a client that fetched this config never saw
        // them. Restore the stored value wherever it echoed the placeholder back
        // — otherwise round-tripping a config through the editor would silently
        // overwrite every credential in it with "__redacted__".
        //
        // A config that isn't there yet is an empty one. One that is there
        // and can't be read is an error: read as empty, a patch replaced the
        // whole file with just the patch, and a masked secret had nothing to
        // be restored from.
        //
        // Held from this read to the write below, which nothing waits
        // between: two saves at once (or a save and a log level change) each
        // read the file and wrote it whole, and the first one's change was
        // lost.
        let _edit = crate::config_writer::plugin_config_lock();
        // And against the plugin itself, which may be saving to this file.
        let _file = crate::config_writer::lock_plugin_config_file(std::path::Path::new(path));
        let current = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                tracing::error!(
                    plugin_id = %id,
                    path = %path,
                    error = %e,
                    "Did not save the configuration of plugin {id}: its current file {path} \
                     can't be read ({e}), so the change can't be laid over it. Nothing was \
                     written; fix the file's permissions or the disk, then save again"
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "error": format!("the plugin's current configuration can't be read: {e}")
                    })),
                )
                    .into_response();
            }
        };

        // Accept { "patch": {...} } or { "array_of_tables": {...} } — the
        // shapes `PUT /system/config` takes, written in place so comments and
        // everything else stay — or { "config": {...} } (JSON→TOML, whole
        // file) or { "raw": "..." } (raw TOML string).
        let toml_str = if let Some(patch) = body.get("patch") {
            // A secret echoed back masked is a secret not being changed. Put
            // back what it stands for first, so a masked element of an array
            // (which a patch writes whole) keeps its value; whatever is left
            // with nothing to stand for is left out.
            let mut patch = patch.clone();
            if has_redaction(&patch) {
                if let Ok(parsed) = toml::from_str::<toml::Value>(&current) {
                    let current_json = serde_json::to_value(parsed).unwrap_or_default();
                    restore_json_secrets(&mut patch, &current_json);
                }
            }
            drop_redacted(&mut patch);
            match crate::config_writer::apply_plugin_patch(&current, &patch) {
                Ok(s) => s,
                Err(e) => {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({ "error": format!("patch failed: {e}") })),
                    )
                        .into_response()
                }
            }
        } else if let Some(aot) = body.get("array_of_tables") {
            let section = aot.get("section").and_then(|v| v.as_str());
            let items = aot.get("items").and_then(|v| v.as_array());
            let (Some(section), Some(items)) = (section, items) else {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({
                        "error": "`array_of_tables` requires `section` (string) and `items` (array)"
                    })),
                )
                    .into_response();
            };
            let mut items = Value::Array(items.clone());
            if has_redaction(&items) {
                if let Ok(parsed) = toml::from_str::<toml::Value>(&current) {
                    let current_json = serde_json::to_value(parsed).unwrap_or_default();
                    let mut at = &current_json;
                    for part in section.split('.') {
                        at = at.get(part).unwrap_or(&Value::Null);
                    }
                    restore_json_secrets(&mut items, at);
                }
            }
            let items = items.as_array().cloned().unwrap_or_default();
            match crate::config_writer::replace_array_of_tables(&current, section, &items) {
                Ok(s) => s,
                Err(e) => {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({ "error": format!("array_of_tables write failed: {e}") })),
                    )
                        .into_response()
                }
            }
        } else if let Some(raw) = body["raw"].as_str() {
            restore_toml_secrets(raw, &current)
        } else if let Some(config) = body.get("config") {
            let mut config = config.clone();
            if has_redaction(&config) {
                // See parse_config_json: `str::parse::<toml::Value>()` is a
                // value parser under toml 1.x and fails on every document. It
                // failing here is worse than a missing field — the restore
                // never runs, so the literal "__redacted__" is written over the
                // real credential.
                if let Ok(parsed) = toml::from_str::<toml::Value>(&current) {
                    let current_json = serde_json::to_value(parsed).unwrap_or_default();
                    restore_json_secrets(&mut config, &current_json);
                }
            }
            let toml_val: toml::Value = match serde_json::from_value(config) {
                Ok(v) => v,
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": format!("invalid config: {e}") })),
                    )
                        .into_response()
                }
            };
            toml::to_string_pretty(&toml_val).unwrap_or_default()
        } else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "provide 'config' (JSON object) or 'raw' (TOML string)" })),
            )
                .into_response();
        };

        // A typo in the raw editor used to be written with a 200, and a placed
        // plugin's runtime restarted it on the broken file.
        let parsed = match toml::from_str::<toml::Value>(&toml_str) {
            Ok(parsed) => parsed,
            Err(e) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": format!("not valid TOML: {e}") })),
                )
                    .into_response();
            }
        };
        // A placeholder still there has no stored value to stand for: a row
        // added by copying another, or a current file that doesn't parse.
        // It used to be written as the secret itself, and the plugin then
        // signed in with "__redacted__".
        if serde_json::to_value(&parsed).is_ok_and(|v| has_redaction(&v)) {
            return hidden_value_refusal();
        }

        // Atomic: a runtime may be reading this file for its check-in.
        return match crate::config_writer::write_atomic(
            std::path::Path::new(path),
            toml_str.as_bytes(),
        ) {
            Ok(()) => {
                // The runtime restarts the plugin when the text it is served
                // changes; ask it to look now rather than at its next poll.
                if let Some((_, runtime_id)) = &placed {
                    crate::plugin_runtime_handlers::nudge_runtime(&s, runtime_id);
                }
                (StatusCode::OK, Json(json!({ "ok": true, "plugin_id": id }))).into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("failed to write config: {e}") })),
            )
                .into_response(),
        };
    }

    // Remote plugin: use MQTT management RPC.
    if let Some(ref rpc) = s.management_rpc {
        let mut config = body.get("config").cloned().unwrap_or(body.clone());
        // Same restore as the local path — fetch what the plugin currently holds
        // and put the real secrets back before pushing the document to it.
        let masked = match &config {
            Value::String(text) => text.contains(REDACTED_SECRET),
            other => has_redaction(other),
        };
        if masked {
            // What the plugin holds can't be asked for: refused, where the
            // document used to be sent on with the placeholders in it and
            // the plugin kept "__redacted__" as its credentials.
            let current = match rpc.get_config(&id).await {
                Ok(current) => current,
                Err(e) => {
                    tracing::warn!(
                        plugin_id = %id,
                        error = %e,
                        "Did not save the configuration of plugin {id}: it has hidden values \
                         to keep, and the plugin did not answer with what it holds now ({e}). \
                         Nothing was sent; save again when the plugin is running"
                    );
                    return (
                        StatusCode::GATEWAY_TIMEOUT,
                        Json(json!({
                            "error": format!(
                                "the plugin did not answer with its current configuration, so \
                                 its hidden values can't be kept: {e}"
                            )
                        })),
                    )
                        .into_response();
                }
            };
            let current = current.get("data").cloned().unwrap_or(current);
            match (&config, &current) {
                // The file as text, as GET hands it out for these plugins.
                (Value::String(text), Value::String(held)) => {
                    config = Value::String(restore_toml_secrets(text, held));
                }
                _ => restore_json_secrets(&mut config, &current),
            }
            let still_masked = match &config {
                // As text, only a secret's own value counts: a comment may
                // say the word.
                Value::String(text) => toml::from_str::<toml::Value>(text)
                    .ok()
                    .and_then(|v| serde_json::to_value(v).ok())
                    .is_some_and(|v| has_redaction(&v)),
                other => has_redaction(other),
            };
            if still_masked {
                return hidden_value_refusal();
            }
        }
        match rpc.set_config(&id, config).await {
            Ok(_) => (StatusCode::OK, Json(json!({ "ok": true, "plugin_id": id }))).into_response(),
            Err(e) => (StatusCode::GATEWAY_TIMEOUT, Json(json!({ "error": e }))).into_response(),
        }
    } else if !managed {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "remote config not available" })),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no config path for this plugin" })),
        )
            .into_response()
    }
}

/// `POST /plugins/{id}/query` — run a plugin action that only reads: one
/// its manifest declares `requires_role: read_only` (a catalogue, a status).
/// For anyone who can read devices — a household member's screen needs a
/// WLED's effect names as much as an admin's does. Anything the manifest
/// doesn't declare read-only is refused, so this path fails closed: an
/// unknown action is never run from it.
pub async fn post_plugin_query(
    State(s): State<AppState>,
    crate::auth_middleware::DevicesRead(claims): crate::auth_middleware::DevicesRead,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let action = body["action"].as_str().unwrap_or("").to_string();
    let read_only = {
        let map = s.plugins.read().await;
        map.get(&id)
            .and_then(|rec| rec.capabilities.as_ref())
            .and_then(|c| c.actions.iter().find(|a| a.id == action))
            .is_some_and(|a| {
                matches!(a.requires_role, hc_types::RequiresRole::ReadOnly) && !a.stream
            })
    };
    if !read_only {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "not a read-only action of this plugin — use /plugins/{id}/command" })),
        )
            .into_response();
    }
    run_plugin_action(s, claims, id, action, body).await
}

/// `POST /plugins/{id}/command` — send a plugin-specific management command.
///
/// Body: `{ "action": "...", ...extra fields }`.  Forwarded (plus a generated
/// `request_id` and the verified `caller`) to the plugin via the management
/// RPC.  Used for plugin-defined actions beyond the built-in `get_config`/
/// `set_config`/`set_log_level` set (e.g. yolink's `rescan_devices`).
///
/// Who may call it comes from the manifest ([`crate::plugin_access::may_run`]):
/// an action declared `requires_role: signed_in` is open to every signed-in
/// caller; everything else, declared or not, needs `plugins:write`, and one
/// declared `admin` the admin role too, failing closed when core does not
/// know what an action does. `respond` and `cancel` aimed at a stream of a
/// `signed_in` action are allowed to whoever started that stream (and
/// admins); anyone else's are refused.
pub async fn post_plugin_command(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(action) = body["action"].as_str().map(str::to_string) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing 'action' field" })),
        )
            .into_response();
    };

    // Resolve the manifest action (if any) to pick up requires_role,
    // concurrency, stream, and timeout_ms. Unknown actions keep the
    // pre-capabilities default (multi / non-streaming / no timeout) and need
    // plugins:write.
    let action_meta = {
        let map = s.plugins.read().await;
        match map.get(&id) {
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "plugin not found" })),
                )
                    .into_response();
            }
            Some(rec) => rec
                .capabilities
                .as_ref()
                .and_then(|c| c.actions.iter().find(|a| a.id == action))
                .cloned(),
        }
    };

    // An answer to, or a stop of, a stream someone started from an open
    // action is theirs to give.
    if action_meta.is_none() && matches!(action.as_str(), "respond" | "cancel") {
        if let Some(target) = body["target_request_id"].as_str() {
            if let Some(owner) = s.streaming_registry.owner(target).await {
                if owner.plugin_id == id && owner.open {
                    if owner.starter == crate::plugin_access::starter_key(&claims)
                        || claims.has_scope("plugins:write")
                    {
                        return run_plugin_action(s, claims, id, action, body).await;
                    }
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": "only whoever started this may answer or stop it" })),
                    )
                        .into_response();
                }
            }
        }
    }

    if let Err(no) =
        crate::plugin_access::may_run(&claims, action_meta.as_ref().map(|a| a.requires_role))
    {
        return no;
    }
    run_plugin_action(s, claims, id, action, body).await
}

/// The largest file a plugin action can be sent (`POST .../upload/...`).
pub const PLUGIN_UPLOAD_MAX: usize = 32 * 1024 * 1024;

/// `POST /plugins/{id}/upload/{action}?name=…&<param>=…` — run one of the
/// plugin's actions with a file: the body, sent to the plugin in pieces over
/// the management channel (`upload_chunk`), then the action as
/// `POST /plugins/{id}/command` runs it, with
/// `upload: {id, size, name}` among its params — the SDK turns that into a
/// local `file_path` for the plugin, and removes the file afterwards. The
/// same role checks as `command`; the action must be on the manifest.
pub async fn post_plugin_upload(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Path((id, action)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use base64::Engine;
    let action_meta = {
        let map = s.plugins.read().await;
        map.get(&id)
            .and_then(|rec| rec.capabilities.as_ref())
            .and_then(|c| c.actions.iter().find(|a| a.id == action))
            .cloned()
    };
    let Some(meta) = action_meta else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "the plugin declares no such action" })),
        )
            .into_response();
    };
    if let Err(no) = crate::plugin_access::may_run(&claims, Some(meta.requires_role)) {
        return no;
    }
    if body.is_empty() || body.len() > PLUGIN_UPLOAD_MAX {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "a file of 1 byte to 32 MiB" })),
        )
            .into_response();
    }
    let Some(ref rpc) = s.management_rpc else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "management RPC not configured" })),
        )
            .into_response();
    };
    let upload_id = uuid::Uuid::new_v4().simple().to_string();
    for (n, piece) in body.chunks(UI_CHUNK).enumerate() {
        let sent = rpc
            .request(
                &id,
                "upload_chunk",
                Some(json!({
                    "upload_id": upload_id,
                    "offset": n * UI_CHUNK,
                    "data": base64::engine::general_purpose::STANDARD.encode(piece),
                })),
            )
            .await;
        if let Err(e) = sent {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("sending the file to the plugin: {e}") })),
            )
                .into_response();
        }
    }
    let name = query.get("name").cloned();
    let mut params: serde_json::Map<String, Value> = query
        .into_iter()
        .filter(|(k, _)| k != "action" && k != "upload" && k != "name")
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    params.insert("action".into(), json!(action));
    params.insert(
        "upload".into(),
        json!({
            "id": upload_id,
            "size": body.len(),
            "name": name,
        }),
    );
    run_plugin_action(s, claims, id, action, Value::Object(params)).await
}

/// Send a plugin action, once whoever asked has been allowed it.
async fn run_plugin_action(
    s: AppState,
    claims: hc_auth::Claims,
    id: String,
    action: String,
    body: Value,
) -> axum::response::Response {
    let action_meta = {
        let map = s.plugins.read().await;
        map.get(&id)
            .and_then(|rec| rec.capabilities.as_ref())
            .and_then(|c| c.actions.iter().find(|a| a.id == action))
            .cloned()
    };

    let Some(ref rpc) = s.management_rpc else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "management RPC not configured" })),
        )
            .into_response();
    };

    // Forward all fields except `action` as params, with who asked: the
    // verified caller, never one the client wrote into the body.
    let mut params = body.clone();
    if let Some(obj) = params.as_object_mut() {
        obj.remove("action");
    }
    crate::plugin_access::with_caller(
        &mut params,
        crate::plugin_access::caller_json(&s.store, &claims).await,
    );

    let is_streaming = action_meta.as_ref().map(|a| a.stream).unwrap_or(false);
    let concurrency = action_meta
        .as_ref()
        .map(|a| a.concurrency)
        .unwrap_or(hc_types::Concurrency::Multi);
    let timeout_ms = action_meta.as_ref().and_then(|a| a.timeout_ms);

    // Mint the request_id here so streaming slot reservation races cleanly.
    let request_id = uuid::Uuid::new_v4().to_string();

    if is_streaming {
        // Looking for a run in progress and taking the slot are one step
        // (`try_reserve`). They used to be two, so two requests for a
        // one-at-a-time action sent together both found it free and both
        // went to the plugin, which has no guard of its own.
        let reserved = s
            .streaming_registry
            .try_reserve(
                request_id.clone(),
                crate::streaming::StreamingEntry {
                    plugin_id: id.clone(),
                    action_id: action.clone(),
                    concurrency,
                },
            )
            .await;
        if let Err(active_rid) = reserved {
            let stream_topic = format!("homecore/plugins/{id}/commands/{active_rid}/events",);
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "status": "busy",
                    "active_request_id": active_rid,
                    "stream_topic": stream_topic,
                })),
            )
                .into_response();
        }
        s.streaming_registry
            .record_owner(
                request_id.clone(),
                crate::streaming::StreamOwner::new(
                    id.clone(),
                    action.clone(),
                    crate::plugin_access::starter_key(&claims),
                    crate::plugin_access::is_open(action_meta.as_ref().map(|a| a.requires_role)),
                ),
            )
            .await;
        if let (Some(ms), Some(pub_handle)) = (timeout_ms, s.publish.clone()) {
            crate::streaming::schedule_timeout(
                &s.streaming_registry,
                pub_handle,
                id.clone(),
                request_id.clone(),
                ms,
            )
            .await;
        }
    }

    // Streaming actions keep the convention-applying path: a `status:"error"`
    // ack means the stream never started, so release the reserved slot and
    // report 504. For non-streaming actions, a plugin reply of ANY status is
    // the action's result — return it verbatim (HTTP 200). Only a genuine
    // no-response timeout is a 504; a plugin's own business error (e.g. "no
    // devices configured to discover") is not a gateway timeout.
    let outcome = if is_streaming {
        rpc.send_command_with_id(&id, &action, &request_id, timeout_ms, params)
            .await
    } else {
        rpc.send_command_raw_with_id(&id, &action, &request_id, timeout_ms, params)
            .await
    };
    match outcome {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => {
            if is_streaming {
                s.streaming_registry.release(&request_id).await;
            }
            (StatusCode::GATEWAY_TIMEOUT, Json(json!({ "error": e }))).into_response()
        }
    }
}

// ---------- Area device assignment ----------

/// `PUT /api/v1/areas/{id}/devices`
/// Body: `["device_id_1", "device_id_2", ...]`
pub async fn set_area_devices(
    State(s): State<AppState>,
    _: AreasWrite,
    Path(id): Path<Uuid>,
    Json(device_ids): Json<Vec<String>>,
) -> impl IntoResponse {
    match rooms::set_devices(&s.store, Some(&s.event_bus), id, &device_ids).await {
        Ok(area) => (StatusCode::OK, Json(json!(area))).into_response(),
        Err(e) => room_error(e),
    }
}

// ---------- Automation PATCH (enable/disable/priority) ----------

#[derive(Deserialize)]
pub struct PatchAutomationBody {
    pub enabled: Option<bool>,
    pub priority: Option<i32>,
}

/// `PATCH /api/v1/automations/{id}`
/// Allows partial update of `enabled` and/or `priority` without replacing the whole rule.
pub async fn patch_automation(
    State(s): State<AppState>,
    _: AutomationsWrite,
    RuleId(id): RuleId,
    Json(patch): Json<PatchAutomationBody>,
) -> impl IntoResponse {
    match load_mode_definitions(&s) {
        Ok(definitions) => {
            if let Some(mode_id) = managed_rule_owner(&definitions, id) {
                return managed_rule_response(mode_id, id);
            }
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    let Some(source_rh) = &s.source_rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };

    // Read current rule from handle.
    let mut rule = match source_rh.read().await.iter().find(|r| r.id == id).cloned() {
        Some(r) => r,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "rule not found" })),
            )
                .into_response();
        }
    };

    if let Some(enabled) = patch.enabled {
        rule.enabled = enabled;
    }
    if let Some(priority) = patch.priority {
        // The same range as creating or replacing a rule. Without it a
        // priority outside the range was taken here, and from then on every
        // save of the whole rule was refused for it.
        if !(-1000..=1000).contains(&priority) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "priority must be between -1000 and 1000"
                })),
            )
                .into_response();
        }
        rule.priority = priority;
    }

    // Checked before anything is written: turning on a rule that can't run
    // (a device deleted, its alert deleted) is refused and changes nothing.
    // Turned off, it is kept as it is, saying why.
    let compiled_rule = match rule_resolver::compile_rule_for_store(&s.store, &rule).await {
        Ok(compiled) => {
            // One that can run carries no error. A rule saved off with a
            // reason (its device was gone) kept that reason when it was
            // turned on here after the device came back: it ran, and was
            // shown as not running.
            rule.error = None;
            compiled
        }
        Err(e) if !rule.enabled => {
            rule.error = Some(e.to_string());
            rule.clone()
        }
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    // Persist to file.
    if let Some(fs) = &s.rule_file_store {
        if let Err(e) = fs.write_rule(&rule) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    // Update live handle.
    {
        let mut rules = source_rh.write().await;
        if let Some(pos) = rules.iter().position(|r| r.id == id) {
            rules[pos] = rule.clone();
        }
    }

    if let Some(rh) = &s.rules_handle {
        let mut rules = rh.write().await;
        if let Some(pos) = rules.iter().position(|r| r.id == id) {
            rules[pos] = compiled_rule;
        }
    }

    announce_rules(&s, &[id]).await;
    (StatusCode::OK, Json(json!(rule))).into_response()
}

// ---------- Bulk automation PATCH ----------

#[derive(Deserialize, Default)]
pub struct BulkPatchQuery {
    /// Apply only to rules that have this tag.  Ignored when `ids` is present in the body.
    pub tag: Option<String>,
    /// Opt in to patching *every* rule.  Required to hit all rules; without it,
    /// a request carrying no selector is rejected rather than assumed to mean
    /// "all".
    #[serde(default)]
    pub all: bool,
}

#[derive(Deserialize)]
pub struct BulkPatchBody {
    /// When present, apply only to these specific rule IDs (overrides `?tag=`).
    #[serde(default)]
    pub ids: Option<Vec<Uuid>>,
    pub enabled: Option<bool>,
}

/// `PATCH /api/v1/automations?tag=<tag>|all=true`
///
/// Bulk enable/disable rules.  Exactly one selector is required:
/// 1. `ids` field in body — explicit list of rule UUIDs (takes precedence)
/// 2. `?tag=<tag>` — all rules carrying that tag
/// 3. `?all=true` — every rule, stated deliberately
///
/// A request with no selector is a **400**.  It used to mean "all rules", so
/// `PATCH /automations {"enabled": false}` — a plausible typo, or a client that
/// forgot to send `ids` — silently disabled every automation in the house.  The
/// blast radius of the default was the whole system, so the default is now to
/// refuse.
///
/// Returns `{ "updated": N, "rules": [...], "failed": [{ id, name, error }] }`: a
/// rule that can't be turned on (it names a device that is gone) is left as it
/// was and listed in `failed`; the rest are changed. 422 only when every rule
/// asked for was refused.
pub async fn bulk_patch_automations(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Query(params): Query<BulkPatchQuery>,
    Json(patch): Json<BulkPatchBody>,
) -> impl IntoResponse {
    // Refuse a request that names no target.  Hitting every rule must be said
    // out loud, not arrived at by omission.
    if patch.ids.is_none() && params.tag.is_none() && !params.all {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "no selector — send `ids` in the body, or ?tag=<tag>, or ?all=true to patch every rule"
            })),
        )
            .into_response();
    }

    let Some(source_rh) = &s.source_rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };

    let managed_rule_ids = match load_mode_definitions(&s) {
        Ok(definitions) => definitions
            .iter()
            .flat_map(|definition| definition.generated_rule_ids.iter().copied())
            .collect::<HashSet<_>>(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let mut wanted = Vec::new();
    for rule in source_rh.read().await.iter() {
        let selected = if let Some(ref ids) = patch.ids {
            ids.contains(&rule.id)
        } else if let Some(ref tag) = params.tag {
            rule.tags.contains(tag)
        } else {
            // Only reachable with ?all=true — the no-selector case was
            // rejected above.
            params.all
        };
        if selected && !managed_rule_ids.contains(&rule.id) {
            let mut rule = rule.clone();
            if let Some(enabled) = patch.enabled {
                rule.enabled = enabled;
            }
            wanted.push(rule);
        }
    }

    let (updated, failed) =
        match apply_rules_enabled(&s, source_rh, wanted, patch.enabled == Some(true)).await {
            Ok(done) => done,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        };
    bulk_enabled_answer(json!({}), updated, failed)
}

/// Save and apply `wanted` (rules as they should now be, differing from the
/// saved ones in `enabled` only), one rule at a time. Returns the rules that
/// were changed and, for each that was not, `{ id, name, error }`.
///
/// `turning_on`: a rule that can't be prepared to run (it names a device the
/// house does not have) is left as it was and reported. Turning rules on in
/// bulk used to change them all in memory, write every file, and only then
/// find that one didn't compile: the answer was 422 for the lot while the
/// files said on, the engine still held the old copies, and a group's rules
/// were switched on in the engine with their references unresolved. Turning a
/// rule off always works; one that doesn't compile is held off with its reason.
async fn apply_rules_enabled(
    s: &AppState,
    source_rh: &hc_core::RuleSet,
    wanted: Vec<Rule>,
    turning_on: bool,
) -> anyhow::Result<(Vec<Rule>, Vec<Value>)> {
    let devices = s.store.list_devices().await?;
    let mut updated = Vec::new();
    let mut compiled = Vec::new();
    let mut failed = Vec::new();
    // Rules saved with a reason they couldn't run that can run now.
    let mut runs_again = HashSet::new();
    for mut rule in wanted {
        match rule_resolver::compile_rule(&rule, &devices) {
            Ok(ready) => {
                // One that can run carries no error. Kept, a rule held off
                // while its device was gone was turned on here once the
                // device was back and still shown as not running.
                if rule.error.take().is_some() {
                    runs_again.insert(rule.id);
                }
                compiled.push(ready);
                updated.push(rule);
            }
            Err(e) if turning_on => {
                tracing::warn!(
                    rule_id = %rule.id,
                    error = %e,
                    "Did not turn on rule {:?} ({}): it can't run as it is ({e}). It is left \
                     off; the other rules in the request are turned on. Fix what it names, \
                     then turn it on",
                    rule.name,
                    rule.id
                );
                failed.push(json!({
                    "id": rule.id,
                    "name": rule.name,
                    "error": e.to_string(),
                }));
            }
            Err(e) => {
                let mut held = rule.clone();
                held.enabled = false;
                held.error = Some(e.to_string());
                compiled.push(held);
                updated.push(rule);
            }
        }
    }

    // Persist each changed rule to its RON file.
    if let Some(fs) = &s.rule_file_store {
        for rule in &updated {
            if let Err(e) = fs.write_rule(rule) {
                tracing::warn!(
                    rule_id = %rule.id,
                    error = %e,
                    "Changing rules in bulk: could not save rule {:?} ({}) to its file ({e}); the \
                     change applies now but is lost when homeCore restarts",
                    rule.name,
                    rule.id
                );
            }
        }
    }

    {
        // Only `enabled` is set (and an error that no longer holds taken
        // off), on the rule as it is now: one edited since it was read above
        // keeps that edit.
        let mut rules = source_rh.write().await;
        for rule in &updated {
            if let Some(current) = rules.iter_mut().find(|r| r.id == rule.id) {
                current.enabled = rule.enabled;
                if runs_again.contains(&rule.id) {
                    current.error = None;
                }
            }
        }
    }
    if let Some(rh) = &s.rules_handle {
        let mut compiled_rules = rh.write().await;
        for compiled_rule in compiled {
            if let Some(pos) = compiled_rules.iter().position(|r| r.id == compiled_rule.id) {
                compiled_rules[pos] = compiled_rule;
            }
        }
    }

    announce_rules(s, &updated.iter().map(|r| r.id).collect::<Vec<_>>()).await;
    Ok((updated, failed))
}

/// The answer to a bulk enable/disable: `{ updated, rules, failed }` on top of
/// `extra`. 200 when any rule changed or none was refused; 422 (with the same
/// fields and an `error`) when every rule asked for was refused.
fn bulk_enabled_answer(
    mut extra: Value,
    updated: Vec<Rule>,
    failed: Vec<Value>,
) -> axum::response::Response {
    let status = if updated.is_empty() && !failed.is_empty() {
        extra["error"] = json!(format!(
            "none of the {} rules could be turned on: {}",
            failed.len(),
            failed[0]["error"]
                .as_str()
                .unwrap_or("it can't run as it is")
        ));
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    extra["updated"] = json!(updated.len());
    extra["rules"] = json!(updated);
    extra["failed"] = json!(failed);
    (status, Json(extra)).into_response()
}

// ---------- Automation fire history ----------

/// `GET /api/v1/automations/{id}/history`
///
/// Returns the last 20 evaluation records for the rule (newest last).
/// Each record contains `timestamp`, `trigger_type`, `trigger_context`,
/// `outcome` (fired/condition_failed/cooldown/paused/…), `conditions[]`
/// (per-condition pass/fail with actual vs expected values), `actions[]`
/// (per-action type, description, outcome, duration_ms), and `eval_ms`.
pub async fn automation_history(
    State(s): State<AppState>,
    _: AutomationsRead,
    RuleId(id): RuleId,
) -> impl IntoResponse {
    // A rule that isn't there is 404 before anything else is asked.
    if !rule_exists(&s, id).await {
        return rule_not_found();
    }
    let Some(fh) = &s.fire_history else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "fire history not available" })),
        )
            .into_response();
    };

    let history: Vec<_> = fh
        .get(&id)
        .map(|buf| buf.iter().cloned().collect())
        .unwrap_or_default();

    (StatusCode::OK, Json(json!(history))).into_response()
}

/// How many days `GET /automations/runs-per-day` counts unless asked.
const RUN_DAYS: i64 = 14;

#[derive(serde::Deserialize, Default)]
pub struct RunDaysQuery {
    #[serde(default)]
    days: Option<i64>,
}

/// `GET /api/v1/automations/runs-per-day[?days=14]` — automation runs for
/// each of the last days, in the house's time zone, oldest first, today
/// last: `total` and how many had a step that `failed`.
pub async fn automation_runs_per_day(
    State(s): State<AppState>,
    _: AutomationsRead,
    Query(q): Query<RunDaysQuery>,
) -> impl IntoResponse {
    let days = q.days.unwrap_or(RUN_DAYS).clamp(1, 60);
    let tz = hc_time::configured_tz();
    let today = hc_time::now_local().date_naive();
    let first = today - chrono::Duration::days(days - 1);
    // A day early in UTC covers any time zone's first local day.
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days + 1)).to_rfc3339();
    let runs = match s.store.rule_runs_since(cutoff).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "Could not count automation runs per day from the run history: {e}. The Automations page shows no chart until this reads");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let mut counts: std::collections::BTreeMap<chrono::NaiveDate, (u64, u64)> = (0..days)
        .map(|i| (first + chrono::Duration::days(i), (0, 0)))
        .collect();
    for (at, failed) in runs {
        let Ok(at) = chrono::DateTime::parse_from_rfc3339(&at) else {
            continue;
        };
        if let Some(c) = counts.get_mut(&at.with_timezone(&tz).date_naive()) {
            c.0 += 1;
            c.1 += u64::from(failed);
        }
    }
    let out: Vec<_> = counts
        .into_iter()
        .map(|(day, (total, failed))| json!({ "day": day.to_string(), "total": total, "failed": failed }))
        .collect();
    Json(json!({ "days": out })).into_response()
}

// ---------- Clone automation ----------

/// `POST /api/v1/automations/{id}/clone`
///
/// Duplicates a rule with a new UUID.  The clone is disabled by default
/// to prevent accidental double-firing until the operator reviews it.
/// Returns `201 Created` with the new rule body.
pub async fn clone_automation(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    RuleId(id): RuleId,
) -> impl IntoResponse {
    let Some(source_rh) = &s.source_rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };

    let original = {
        let rules = source_rh.read().await;
        match rules.iter().find(|r| r.id == id).cloned() {
            Some(r) => r,
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "rule not found" })),
                )
                    .into_response();
            }
        }
    };

    let mut cloned = original.clone();
    cloned.id = Uuid::new_v4();
    cloned.name = format!("Copy of {}", original.name);
    cloned.enabled = false; // disabled until operator reviews
    cloned.error = None;
    // Decided once, before anything is written. A copy of a rule that can't
    // run (its device is gone) used to be written and listed, and only then
    // found not to compile: the answer was 422, so the copy looked like it
    // had failed, and every retry made one more. It is off anyway, so it is
    // kept like any rule saved off that can't run: with its reason.
    let compiled = match rule_resolver::compile_rule_for_store(&s.store, &cloned).await {
        Ok(compiled) => {
            // A copy is the copier's to enable: they must be one who may save it.
            if let Err(no) = crate::device_action_roles::may_save_rule(&s, &claims, &compiled).await
            {
                return no.into_response();
            }
            compiled
        }
        Err(e) => {
            cloned.error = Some(e.to_string());
            cloned.clone()
        }
    };

    if let Some(fs) = &s.rule_file_store {
        if let Err(e) = fs.write_rule(&cloned) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    hc_core::rule_loader::upsert_rules(&mut *source_rh.write().await, [cloned.clone()]);
    if let Some(rh) = &s.rules_handle {
        hc_core::rule_loader::upsert_rules(&mut *rh.write().await, [compiled]);
    }
    announce_rules(&s, &[cloned.id]).await;
    (StatusCode::CREATED, Json(json!(cloned))).into_response()
}

// ---------- Stale device references ----------

/// `GET /api/v1/automations/stale-refs`
///
/// Pick the likely orphans among one plugin's devices, given how many that
/// plugin says it manages.  `devices` is reordered (oldest `last_seen` first).
///
/// `None` when the counts agree, or when the plugin claims more devices than
/// homeCore holds — that is a plugin mid-registration, not an orphan.
fn orphan_suspects<'a>(
    devices: &mut Vec<&'a DeviceState>,
    plugin_reports: usize,
) -> Option<Vec<&'a DeviceState>> {
    let core_holds = devices.len();
    if core_holds <= plugin_reports {
        return None;
    }
    // Orphans are the devices the plugin stopped republishing, so they fall to
    // the back of the pack as its live devices keep being refreshed.
    devices.sort_by_key(|d| d.last_seen);
    Some(
        devices
            .iter()
            .take(core_holds - plugin_reports)
            .copied()
            .collect(),
    )
}

/// Is everything homeCore knows of `d` newer than the plugin's count?
///
/// A plugin counts its devices when it sends a heartbeat, once a minute as a
/// rule. A device it adds after that is held by homeCore at once but is not
/// in the count until the next heartbeat, and for that minute the plugin
/// looked as if it had dropped as many devices as it had just gained: a
/// plugin given its first two lights was told both "may be gone" while both
/// answered. Such a device is left out of the comparison. A device from
/// before the count whose every value changed since is left out too; that
/// can only hide an orphan until the next heartbeat, never invent one.
fn newer_than_count(d: &DeviceState, counted_at: chrono::DateTime<chrono::Utc>) -> bool {
    d.last_seen > counted_at && d.attributes_changed_at.values().all(|t| *t > counted_at)
}

/// `GET /api/v1/devices/orphaned`
///
/// An *orphaned* device is one homeCore still holds a registration and retained
/// state for, but which the owning plugin no longer manages — e.g. a Hue grouped
/// light after `publish_grouped_lights` is turned off.  Nothing else in the
/// system notices: the plugin subscribes to command topics per-device, so
/// commands published for an orphan have no subscriber and are dropped by the
/// broker, while its state stays frozen at whatever it last was and rule
/// conditions keep reading that as truth.  A toggle pair
/// (`on == false` → turn on / `on == true` → turn off) built on a frozen
/// attribute wedges permanently: one rule can never pass, the other always
/// does, and the rule engine records `fired: success` either way.
///
/// Detection is a **count comparison, not a staleness threshold**.  Every
/// management-capable plugin self-reports how many devices it manages
/// (`device_count`); if homeCore holds more devices for that plugin than the
/// plugin claims, the difference is exactly the orphan count.  A `last_seen`-age
/// rule was the obvious approach and is wrong: plugins that publish only on
/// change leave healthy devices untouched for months (a Caseta switch nobody
/// flips is not orphaned), so it produces false positives on precisely the
/// quiet devices operators care least about.
///
/// Identifying *which* devices are orphaned is necessarily a heuristic — the
/// plugin reports a count, not an id list — so the least-recently-seen
/// `orphan_count` devices are returned as `suspects`.  On real data the orphans
/// are frozen months behind their siblings and the ranking is unambiguous, but
/// callers should confirm before deleting.
///
/// Only `active` plugins with `supports_management` are checked: a stopped
/// plugin legitimately reports zero devices while homeCore still holds them,
/// and a plugin that never reports `device_count` would otherwise look
/// entirely orphaned.
pub async fn orphaned_devices(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    let devices = match s.store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let plugins = s.plugins.read().await;
    let now = chrono::Utc::now();
    let mut report = Vec::new();
    let mut total_orphans: usize = 0;

    for plugin in plugins.values() {
        if plugin.status != "active" || !plugin.supports_management {
            continue;
        }

        // No heartbeat, no count to compare with.
        let Some(counted_at) = plugin.last_heartbeat else {
            continue;
        };
        let mut owned: Vec<_> = devices
            .iter()
            .filter(|d| d.plugin_id == plugin.plugin_id)
            .filter(|d| !newer_than_count(d, counted_at))
            .collect();

        let core_holds = owned.len();
        let plugin_reports = plugin.device_count as usize;
        let Some(orphans) = orphan_suspects(&mut owned, plugin_reports) else {
            continue;
        };
        let orphan_count = orphans.len();
        total_orphans += orphan_count;

        let suspects: Vec<_> = orphans
            .iter()
            .map(|d| {
                json!({
                    "device_id":  d.device_id,
                    "name":       d.name,
                    "device_type": d.device_type,
                    "last_seen":  d.last_seen,
                    "stale_secs": (now - d.last_seen).num_seconds().max(0),
                })
            })
            .collect();

        report.push(json!({
            "plugin_id":      plugin.plugin_id,
            "status":         plugin.status,
            "plugin_reports": plugin_reports,
            "core_holds":     core_holds,
            "orphan_count":   orphan_count,
            "suspects":       suspects,
        }));
    }

    (
        StatusCode::OK,
        Json(json!({
            "total_orphans": total_orphans,
            "plugins":       report,
        })),
    )
        .into_response()
}

/// Returns rules that reference device IDs not currently registered in the
/// device store — modes included (a mode is a device, `core.mode_<name>`).
/// Useful for finding automations broken by device renames or deletions.
///
/// Response: `[{ rule_id, rule_name, stale_device_ids: [String] }]`
pub async fn stale_refs(State(s): State<AppState>, _: AutomationsRead) -> impl IntoResponse {
    let Some(rh) = &s.rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };

    let known_ids: HashSet<String> = match s.store.list_devices().await {
        Ok(devices) => devices.into_iter().map(|d| d.device_id).collect(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let rules = rh.read().await;
    let result: Vec<serde_json::Value> = rules
        .iter()
        .filter_map(|rule| {
            let stale: Vec<String> = collect_rule_device_refs(rule)
                .into_iter()
                .filter(|id| !id.starts_with("DELETED:") && !known_ids.contains(id.as_str()))
                .collect();
            if stale.is_empty() {
                None
            } else {
                Some(json!({
                    "rule_id":         rule.id,
                    "rule_name":       rule.name,
                    "stale_device_ids": stale,
                }))
            }
        })
        .collect();

    (StatusCode::OK, Json(json!(result))).into_response()
}

/// Collect every device ID referenced by a rule (triggers, checks, steps),
/// modes included, from the same lists of fields the resolver uses.
fn collect_rule_device_refs(rule: &Rule) -> Vec<String> {
    let mut ids = hc_core::rule_resolver::device_refs(rule);
    ids.extend(hc_core::rule_resolver::mode_refs(rule));
    ids.sort();
    ids.dedup();
    ids
}

// ---------- Rule groups ----------

/// `GET /api/v1/automations/groups`
pub async fn list_groups(State(s): State<AppState>, _: AutomationsRead) -> impl IntoResponse {
    match &s.rule_groups {
        Some(rg) => {
            let groups = rg.read().await;
            (StatusCode::OK, Json(json!(*groups))).into_response()
        }
        None => (StatusCode::OK, Json(json!([]))).into_response(),
    }
}

/// `POST /api/v1/automations/groups`
pub async fn create_group(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Json(mut group): Json<RuleGroup>,
) -> impl IntoResponse {
    let Some(rg) = &s.rule_groups else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "group store not available" })),
        )
            .into_response();
    };
    group.id = Uuid::new_v4();
    let mut groups = rg.write().await;
    groups.push(group.clone());
    if let Some(gs) = &s.group_store {
        if let Err(e) = gs.save(&groups) {
            tracing::warn!(
                error = %e,
                "Created automation group {:?} but could not save the groups file ({e}); it is \
                 lost when homeCore restarts",
                group.name
            );
        }
    }
    (StatusCode::CREATED, Json(json!(group))).into_response()
}

/// `GET /api/v1/automations/groups/{id}`
pub async fn get_group(
    State(s): State<AppState>,
    _: AutomationsRead,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let Some(rg) = &s.rule_groups else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response();
    };
    let groups = rg.read().await;
    match groups.iter().find(|g| g.id == id).cloned() {
        Some(g) => (StatusCode::OK, Json(json!(g))).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response(),
    }
}

/// `PATCH /api/v1/automations/groups/{id}`
///
/// Update group metadata (name, description, rule_ids).  Does not toggle rules.
#[derive(Deserialize)]
pub struct GroupPatch {
    pub name: Option<String>,
    pub description: Option<String>,
    pub rule_ids: Option<Vec<Uuid>>,
}

pub async fn patch_group(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path(id): Path<Uuid>,
    Json(patch): Json<GroupPatch>,
) -> impl IntoResponse {
    let Some(rg) = &s.rule_groups else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response();
    };
    let mut groups = rg.write().await;
    let Some(g) = groups.iter_mut().find(|g| g.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response();
    };
    if let Some(name) = patch.name {
        g.name = name;
    }
    if let Some(desc) = patch.description {
        g.description = Some(desc);
    }
    if let Some(ids) = patch.rule_ids {
        g.rule_ids = ids;
    }
    let updated = g.clone();
    if let Some(gs) = &s.group_store {
        if let Err(e) = gs.save(&groups) {
            tracing::warn!(
                error = %e,
                "Changed automation group {:?} but could not save the groups file ({e}); the \
                 change is lost when homeCore restarts",
                updated.name
            );
        }
    }
    (StatusCode::OK, Json(json!(updated))).into_response()
}

/// `DELETE /api/v1/automations/groups/{id}`
pub async fn delete_group(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let Some(rg) = &s.rule_groups else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response();
    };
    let mut groups = rg.write().await;
    let before = groups.len();
    groups.retain(|g| g.id != id);
    if groups.len() == before {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response();
    }
    if let Some(gs) = &s.group_store {
        if let Err(e) = gs.save(&groups) {
            tracing::warn!(
                error = %e,
                "Deleted automation group {id} but could not save the groups file ({e}); it \
                 comes back when homeCore restarts"
            );
        }
    }
    (StatusCode::OK, Json(json!({ "deleted": true }))).into_response()
}

/// `POST /api/v1/automations/groups/{id}/enable`
/// `POST /api/v1/automations/groups/{id}/disable`
///
/// Apply `enabled = true/false` to every rule in the group.
pub async fn set_group_enabled(
    State(s): State<AppState>,
    _: AutomationsWrite,
    Path((id, action)): Path<(Uuid, String)>,
) -> impl IntoResponse {
    let enabled =
        match action.as_str() {
            "enable" => true,
            "disable" => false,
            other => return (
                StatusCode::BAD_REQUEST,
                Json(
                    json!({ "error": format!("unknown action '{other}'; use enable or disable") }),
                ),
            )
                .into_response(),
        };

    let Some(rg) = &s.rule_groups else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response();
    };
    let groups = rg.read().await;
    let Some(group) = groups.iter().find(|g| g.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group not found" })),
        )
            .into_response();
    };
    let rule_ids = group.rule_ids.clone();
    drop(groups);

    // The authored rules are what gets written and shown; the compiled ones
    // (device names resolved to ids) only run. Writing the compiled form put
    // raw ids in the files, and leaving the authored form alone meant the
    // app still showed the old state and its next edit undid this.
    let Some(source_rh) = &s.source_rules_handle else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "rule engine not available" })),
        )
            .into_response();
    };

    let wanted: Vec<Rule> = source_rh
        .read()
        .await
        .iter()
        .filter(|r| rule_ids.contains(&r.id))
        .cloned()
        .map(|mut r| {
            r.enabled = enabled;
            r
        })
        .collect();
    // Each rule is compiled again, and one that can't run is left off and
    // reported: this used to set `enabled` on the engine's copy as it was, so
    // a rule the engine was holding off for a missing device was switched on
    // with its references unresolved.
    match apply_rules_enabled(&s, source_rh, wanted, enabled).await {
        Ok((updated, failed)) => {
            bulk_enabled_answer(json!({ "enabled": enabled }), updated, failed)
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------- Webhooks ----------

/// `POST /api/v1/webhooks/{path}`
///
/// Any POST to this endpoint fires a `Custom` event with `event_type = "webhook"` and
/// `payload = { "path": "...", "body": <request body>, "query": { ... } }`.  Rules with
/// `Trigger::WebhookReceived { path }` will match when the path matches.
///
/// In Rhai scripts:
/// - `trigger_value()` returns the request body (or `()` when empty)
/// - `trigger_extra()` returns a map of query-string parameters
pub async fn receive_webhook(
    State(s): State<AppState>,
    Path(path): Path<String>,
    Query(query_params): Query<std::collections::HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let body_value = body.map(|b| b.0).unwrap_or(Value::Null);
    let query_value: Value = if query_params.is_empty() {
        Value::Null
    } else {
        Value::Object(
            query_params
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect(),
        )
    };
    let event = hc_types::event::Event::Custom {
        timestamp: chrono::Utc::now(),
        event_type: "webhook".into(),
        payload: json!({ "path": path, "body": body_value, "query": query_value }),
    };
    let _ = s.event_bus.publish(event);
    (
        StatusCode::OK,
        Json(json!({ "status": "accepted", "path": path })),
    )
}

// ---------- Events log ----------

/// `GET /api/v1/events`
///
/// Query parameters:
/// - `limit`     — max entries to return (default 50, max 1000)
/// - `type`      — comma-separated event type names (e.g. `device_state_changed,rule_fired`)
/// - `device_id` — only events for this device
pub async fn list_events(
    State(s): State<AppState>,
    DevicesRead(claims): DevicesRead,
    axum::extract::Query(query): axum::extract::Query<crate::event_log::EventLogQuery>,
) -> impl IntoResponse {
    if let Some(bad) = not_device_ids(query.device_id.iter()) {
        return bad;
    }
    // Only what this caller may read through each event's own resource:
    // devices:read lets them in, not see every rule and webhook call.
    let entries = s.event_log.query(&query, &claims);
    (StatusCode::OK, Json(json!(entries)))
}

// ---------- Calendars ----------

/// Where a fetched calendar comes from, without what makes its address a
/// secret: `https://calendar.google.com` for a private iCal address there.
///
/// A calendar's subscription address is the key to it (the long token in a
/// Google or iCloud private address). The list used to give it whole to
/// anyone who may read automations: a read-only account or a household
/// member could copy it and keep reading the calendar from anywhere, after
/// their account was gone too. An address that can't be read as one is not
/// shown at all.
fn calendar_source_site(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) => match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            },
            None => format!("{}:", parsed.scheme()),
        },
        Err(_) => "hidden".to_string(),
    }
}

/// `GET /api/v1/calendars`
///
/// Lists all loaded calendars with metadata and event counts.
///
/// `source_url` is whole only for a caller who may fetch calendars
/// (`automations:write`); anyone else gets where it is from and no more.
pub async fn list_calendars(
    State(s): State<AppState>,
    AutomationsRead(claims): AutomationsRead,
) -> impl IntoResponse {
    let Some(cal_handle) = &s.calendar else {
        return (StatusCode::OK, Json(json!([]))).into_response();
    };
    let whole = claims.has_scope("automations:write");
    let calendars = cal_handle.read().await;
    let list: Vec<Value> = calendars
        .iter()
        .map(|c| {
            let source_url = match &c.source_url {
                Some(url) if !whole => Some(calendar_source_site(url)),
                other => other.clone(),
            };
            json!({
                "id":            c.id,
                "event_count":   c.events.len(),
                "upcoming_count": c.upcoming_count(),
                "source_url":    source_url,
                "fetched_at":    c.fetched_at,
                "refresh_hours": c.refresh_hours,
                "loaded_at":     c.loaded_at,
            })
        })
        .collect();
    (StatusCode::OK, Json(json!(list))).into_response()
}

/// `POST /api/v1/calendars/fetch`
///
/// Fetch an ICS file from a URL, save it to the calendar directory, reload.
///
/// Body: `{ "url": "https://...", "name": "my_cal", "refresh_hours": 24 }`
/// (`name` and `refresh_hours` are optional.)
#[derive(serde::Deserialize)]
pub struct FetchCalendarBody {
    pub url: String,
    pub name: Option<String>,
    pub refresh_hours: Option<u64>,
}

pub async fn fetch_calendar(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    Json(body): Json<FetchCalendarBody>,
) -> impl IntoResponse {
    let (Some(cal_handle), Some(cal_dir)) = (&s.calendar, &s.calendar_dir) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "calendar store not configured" })),
        )
            .into_response();
    };

    let expansion_days = s.calendar_expansion_days;
    let dir = cal_dir.as_ref().clone();

    match hc_core::calendar_store::fetch_and_save(
        &body.url,
        body.name.as_deref(),
        &dir,
        expansion_days,
        body.refresh_hours,
    )
    .await
    {
        Ok(entry) => {
            let id = entry.id.clone();
            let event_count = entry.events.len();
            // Upsert into the live handle.
            let mut calendars = cal_handle.write().await;
            if let Some(slot) = calendars.iter_mut().find(|c| c.id == id) {
                *slot = entry;
            } else {
                calendars.push(entry);
            }
            drop(calendars);

            let mut audit_e = audit::entry_from_claims(&claims, "calendar.fetched")
                .with_target("calendar", id.clone());
            audit_e.detail = json!({
                "url":         body.url,
                "event_count": event_count,
            });
            audit::emit(&s, audit_e).await;

            (
                StatusCode::OK,
                Json(json!({
                    "calendar_id": id,
                    "event_count": event_count,
                    "saved_path":  dir.join(format!("{id}.ics")).display().to_string(),
                })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `POST /api/v1/calendars/upload`
///
/// Upload an ICS file directly as text.  Saves it to the calendar directory
/// and reloads the live store.
///
/// Body: `{ "content": "BEGIN:VCALENDAR...", "name": "my_cal" }`
/// (`name` is optional; derived from content if omitted.)
#[derive(serde::Deserialize)]
pub struct UploadCalendarBody {
    pub content: String,
    pub name: Option<String>,
}

pub async fn upload_calendar(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    Json(body): Json<UploadCalendarBody>,
) -> impl IntoResponse {
    let (Some(cal_handle), Some(cal_dir)) = (&s.calendar, &s.calendar_dir) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "calendar store not configured" })),
        )
            .into_response();
    };

    if !body.content.contains("BEGIN:VCALENDAR") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "content does not appear to be a valid ICS file (missing BEGIN:VCALENDAR)" })),
        )
            .into_response();
    }

    let cal_name = body
        .name
        .as_deref()
        .unwrap_or("uploaded_calendar")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();

    let ics_path = cal_dir.as_ref().join(format!("{cal_name}.ics"));
    if let Err(e) = std::fs::write(&ics_path, &body.content) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("failed to write ICS file: {e}") })),
        )
            .into_response();
    }

    // Write meta sidecar (no source URL since this was uploaded).
    let meta = hc_core::calendar_store::CalendarMeta {
        source_url: None,
        fetched_at: None,
        refresh_hours: None,
    };
    let meta_path = cal_dir.as_ref().join(format!("{cal_name}.meta.json"));
    let _ = std::fs::write(
        &meta_path,
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    );

    // The file watcher will auto-reload, but also upsert into live handle immediately.
    let expansion_days = s.calendar_expansion_days;
    let dir = cal_dir.as_ref().clone();
    match tokio::task::spawn_blocking(move || {
        hc_core::calendar_store::load_dir(&dir, expansion_days)
    })
    .await
    {
        Ok(Ok(entries)) => {
            let event_count = entries
                .iter()
                .find(|e| e.id == cal_name)
                .map(|e| e.events.len())
                .unwrap_or(0);
            *cal_handle.write().await = entries;

            let mut audit_e = audit::entry_from_claims(&claims, "calendar.uploaded")
                .with_target("calendar", cal_name.clone());
            audit_e.detail = json!({
                "event_count": event_count,
                "bytes":       body.content.len(),
            });
            audit::emit(&s, audit_e).await;

            (
                StatusCode::OK,
                Json(json!({
                    "calendar_id": cal_name,
                    "event_count": event_count,
                })),
            )
                .into_response()
        }
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("calendar reload failed: {e}") })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("calendar reload task failed: {e}") })),
        )
            .into_response(),
    }
}

/// `DELETE /api/v1/calendars/:id`
///
/// Remove a calendar's `.ics` and `.meta.json` from disk and from the live
/// store.  Returns a warning list of rules that reference `calendar_id`.
/// Whether a rule names this calendar anywhere: a `CalendarEvent` trigger, or a
/// `CalendarActive` check — top-level, inside And/Or/Not, or in a step's `if`.
///
/// Walks the rule as JSON rather than its types so a check nested in a step
/// (where conditions hide inside `Conditional`, `RepeatWhile` and the rest) is
/// found without a visitor that has to learn every new step kind. Trigger-only,
/// it told an operator nothing about rules that merely ask "is the calendar on?"
/// — and those stop working the same.
fn names_calendar(v: &Value, id: &str) -> bool {
    match v {
        Value::Object(map) => {
            for kind in ["CalendarEvent", "CalendarActive"] {
                if map
                    .get(kind)
                    .and_then(|b| b.get("calendar_id"))
                    .and_then(Value::as_str)
                    == Some(id)
                {
                    return true;
                }
            }
            map.values().any(|x| names_calendar(x, id))
        }
        Value::Array(items) => items.iter().any(|x| names_calendar(x, id)),
        _ => false,
    }
}

#[cfg(test)]
mod calendar_reference_tests {
    use super::names_calendar;
    use serde_json::json;

    #[test]
    fn finds_a_calendar_as_trigger_or_as_any_check() {
        let trigger = json!({ "triggers": [{ "CalendarEvent": { "calendar_id": "bins" } }] });
        let check = json!({ "conditions": [{ "CalendarActive": { "calendar_id": "bins" } }] });
        let nested = json!({ "actions": [{ "action": { "Conditional": {
            "condition": { "Not": { "condition": { "CalendarActive": { "calendar_id": "bins" } } } },
            "then_actions": [], "else_actions": []
        } } }] });
        for rule in [trigger, check, nested] {
            assert!(names_calendar(&rule, "bins"), "{rule}");
        }
    }

    #[test]
    fn ignores_other_calendars_and_any_calendar() {
        let other = json!({ "conditions": [{ "CalendarActive": { "calendar_id": "holidays" } }] });
        let any = json!({ "triggers": [{ "CalendarEvent": { "calendar_id": null } }] });
        let words = json!({ "actions": [{ "action": { "Comment": { "text": "bins" } } }] });
        for rule in [other, any, words] {
            assert!(!names_calendar(&rule, "bins"), "{rule}");
        }
    }
}

pub async fn delete_calendar(
    State(s): State<AppState>,
    AutomationsWrite(claims): AutomationsWrite,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let (Some(cal_handle), Some(cal_dir)) = (&s.calendar, &s.calendar_dir) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "calendar store not configured" })),
        )
            .into_response();
    };

    let dir = cal_dir.as_ref();
    let ics_path = dir.join(format!("{id}.ics"));
    let meta_path = dir.join(format!("{id}.meta.json"));

    // Check calendar exists in the live store.
    {
        let calendars = cal_handle.read().await;
        if !calendars.iter().any(|c| c.id == id) {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": format!("calendar '{}' not found", id) })),
            )
                .into_response();
        }
    }

    // Delete files (non-fatal if already missing).
    if let Err(e) = std::fs::remove_file(&ics_path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("failed to delete {}: {}", ics_path.display(), e) })),
            )
                .into_response();
        }
    }
    let _ = std::fs::remove_file(&meta_path); // best-effort

    // Remove from live store.
    {
        let mut calendars = cal_handle.write().await;
        calendars.retain(|c| c.id != id);
    }

    // Check for rules that reference this calendar_id (warn only, don't delete).
    let referencing_rules: Vec<Value> = if let Some(rh) = &s.rules_handle {
        let rules = rh.read().await;
        rules
            .iter()
            .filter(|r| serde_json::to_value(r).is_ok_and(|v| names_calendar(&v, &id)))
            .map(|r| json!({ "rule_id": r.id, "rule_name": r.name }))
            .collect()
    } else {
        vec![]
    };

    let mut audit_e =
        audit::entry_from_claims(&claims, "calendar.deleted").with_target("calendar", id.clone());
    audit_e.detail = json!({
        "referencing_rules": referencing_rules.len(),
    });
    audit::emit(&s, audit_e).await;

    (
        StatusCode::OK,
        Json(json!({
            "deleted": id,
            "referencing_rules": referencing_rules,
        })),
    )
        .into_response()
}

/// `GET /api/v1/calendars/:id/events`
///
/// List events from a single calendar.  Query params: `from`, `to` (ISO-8601),
/// `limit` (default 100, max 1000).
#[derive(serde::Deserialize, Default)]
pub struct CalendarEventsQuery {
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    pub to: Option<chrono::DateTime<chrono::Utc>>,
    pub limit: Option<usize>,
}

pub async fn list_calendar_events(
    State(s): State<AppState>,
    _: AutomationsRead,
    Path(id): Path<String>,
    Query(q): Query<CalendarEventsQuery>,
) -> impl IntoResponse {
    let Some(cal_handle) = &s.calendar else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "calendar store not configured" })),
        )
            .into_response();
    };

    let calendars = cal_handle.read().await;
    let Some(cal) = calendars.iter().find(|c| c.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("calendar '{}' not found", id) })),
        )
            .into_response();
    };

    let now = chrono::Utc::now();
    let from = q.from.unwrap_or(now);
    let to = q.to.unwrap_or_else(|| now + chrono::Duration::days(400));
    let limit = q.limit.unwrap_or(100).min(1000);

    let events: Vec<Value> = cal
        .events
        .iter()
        .filter(|e| e.start >= from && e.start <= to)
        .take(limit)
        .map(|e| {
            json!({
                "uid":        e.uid,
                "summary":    e.summary,
                "start":      e.start,
                "is_all_day": e.is_all_day,
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "calendar_id": id,
            "events": events,
            "total":  events.len(),
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// System config + restart  (admin-only; modify homecore.toml at runtime)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct NotifyTestBody {
    /// A configured channel name, or `all` to fan out to every one.
    pub channel: String,
    /// What to send. Defaults to something that identifies itself, because the
    /// message arrives on somebody's phone and "test" alone is unhelpful three
    /// days later.
    pub message: Option<String>,
}

/// The notification channels a rule's `Notify` or an alert's `notify` can
/// name, sorted. Names only: a channel's token, chat or address stay in
/// `homecore.toml`.
pub fn notify_channel_names(notify: Option<&hc_notify::NotificationService>) -> Vec<String> {
    let mut names: Vec<String> = notify
        .map(|n| n.channel_names().into_iter().map(str::to_string).collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// `GET /api/v1/notify/channels`: what can be named to send a notification
/// to. `all` is every one of them and isn't listed.
pub async fn list_notify_channels(
    State(s): State<AppState>,
    _: AutomationsRead,
) -> impl IntoResponse {
    Json(json!({ "channels": notify_channel_names(s.notify.as_deref()) }))
}

/// `POST /api/v1/notify/test`
///
/// Send a message through a configured channel, so an operator can find out
/// whether it works without waiting for a rule to fire. Admin-only: a channel
/// reaches a real phone or inbox, and this is a send button.
///
/// Failure is reported as 502 with the provider's own error, not 500 — the
/// request was fine, the delivery was not, and the difference is the whole
/// answer the operator came for.
pub async fn notify_test(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Json(body): Json<NotifyTestBody>,
) -> impl IntoResponse {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }

    let Some(notify) = s.notify.as_ref() else {
        // No channels configured at all: `[[notify.channels]]` is empty or the
        // service was never built. Saying so beats "channel not found".
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "no notification channels are configured",
            })),
        )
            .into_response();
    };

    let channel = body.channel.trim();
    if channel.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "channel is required" })),
        )
            .into_response();
    }

    let message = body
        .message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("Test message from homeCore. If you are reading this, the channel works.");

    let result = notify.notify(channel, "homeCore", message).await;

    // Audited either way: this sends something to a person, and a burst of
    // tests is worth being able to see after the fact. The message body is
    // recorded — it is operator-authored and contains no credential — while
    // the channel's own configuration is not.
    let mut e =
        audit::entry_from_claims(&claims, "notify.test").with_target("notify_channel", channel);
    e.result = if result.is_ok() {
        hc_state::AuditResult::Success
    } else {
        hc_state::AuditResult::Error
    };
    e.detail = json!({ "channel": channel });
    audit::emit(&s, e).await;

    match result {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "sent": true, "channel": channel })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "sent": false,
                "channel": channel,
                // The provider's message, chained — "Notification channel 'x'
                // not configured" and an SMTP rejection are different problems
                // and the operator has to be able to tell them apart.
                "error": format!("{err:#}"),
            })),
        )
            .into_response(),
    }
}

/// `GET /api/v1/system/config/descriptor`
///
/// How to *present* homecore.toml: sections in a sensible order, a typed kind
/// per field, help text, and conditionals — the same vocabulary a plugin
/// publishes for its own config, so a client renders both with one renderer.
///
/// Values still come from `GET /system/config`; this says nothing about them.
/// Admin-only, matching the endpoint that serves the values.
pub async fn get_system_config_descriptor(AuthUser(claims): AuthUser) -> impl IntoResponse {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }

    // Same envelope as GET /plugins/:id/config/descriptor, so a client can
    // hand either to the same renderer without unwrapping them differently.
    (
        StatusCode::OK,
        Json(json!({
            "plugin_id": "homecore",
            "descriptor": hc_config::descriptor::system_config_descriptor(),
        })),
    )
        .into_response()
}

/// `GET /api/v1/system/config`
///
/// Returns the current homecore.toml — both the raw text (for the raw
/// editor in the admin UI) and a parsed JSON view (for the structured
/// per-section forms to bind against). Admin-only.
pub async fn get_system_config(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
) -> impl IntoResponse {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }

    let Some(path) = s.homecore_config_path.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({ "error": "config path not available — hc-core started without --config" }),
            ),
        )
            .into_response();
    };

    let raw = match std::fs::read_to_string(path.as_path()) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("read failed: {e}") })),
            )
                .into_response();
        }
    };

    // Secrets (`jwt_secret`, broker client hashes, notification tokens, …)
    // go out as `__redacted__`, as a plugin's config does; PUT puts them back.
    let parsed = parse_config_json(&raw).unwrap_or(Value::Null);
    let raw = redact_toml_text(&raw);

    (
        StatusCode::OK,
        Json(json!({
            "raw":    raw,
            "parsed": parsed,
            "path":   path.display().to_string(),
        })),
    )
        .into_response()
}

/// `current` homecore.toml as JSON, unmasked: what a masked value in a PUT
/// is put back from.
fn system_config_json(current: &str) -> Value {
    toml::from_str::<toml::Value>(current)
        .ok()
        .and_then(|t| serde_json::to_value(t).ok())
        .unwrap_or(Value::Null)
}

/// `PUT /api/v1/system/config`
///
/// Two write modes, mutually exclusive in the body:
///
/// - `{ "patch": { "section_name": { "field": value, ... }, ... } }`
///   Surgical edit via toml_edit — preserves comments, ordering, and
///   sections you didn't touch. Use for per-section Save buttons.
///
/// - `{ "raw": "..." }` Full-file replace. Use for the raw editor.
///
/// Both modes validate that the result parses as TOML before writing.
/// Admin-only. Returns the new content + a `restart_required` flag
/// that's true unless the only thing changed is hot-reloadable
/// (rules dir, modes — both already hot-reload elsewhere; this
/// endpoint is for the static config so the answer is essentially
/// always true for v0.1.0).
pub async fn put_system_config(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }

    let Some(path) = s.homecore_config_path.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({ "error": "config path not available — hc-core started without --config" }),
            ),
        )
            .into_response();
    };

    let path = path.as_path();

    // Resolve patch / raw / array_of_tables mode (mutually exclusive).
    let modes_set = [
        body.get("patch").is_some(),
        body.get("raw").is_some(),
        body.get("array_of_tables").is_some(),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    if modes_set > 1 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "specify exactly one of `patch`, `raw`, or `array_of_tables`" })),
        )
            .into_response();
    }

    let edit = crate::config_writer::core_config_lock();
    let new_raw: String = if let Some(patch) = body.get("patch") {
        let current = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("read failed: {e}") })),
                )
                    .into_response();
            }
        };
        // A masked value echoed back is one not being changed.
        let mut patch = patch.clone();
        restore_json_secrets(&mut patch, &system_config_json(&current));
        drop_redacted(&mut patch);
        match crate::config_writer::apply_section_patch(&current, &patch) {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": format!("patch failed: {e}") })),
                )
                    .into_response();
            }
        }
    } else if let Some(raw) = body.get("raw") {
        let Some(s) = raw.as_str() else {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": "`raw` must be a string" })),
            )
                .into_response();
        };
        match std::fs::read_to_string(path) {
            Ok(current) => restore_toml_secrets(s, &current),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("read failed: {e}") })),
                )
                    .into_response();
            }
        }
    } else if let Some(aot) = body.get("array_of_tables") {
        let section = aot.get("section").and_then(|v| v.as_str());
        let items = aot.get("items").and_then(|v| v.as_array());
        let (Some(section), Some(items)) = (section, items) else {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "`array_of_tables` requires `section` (string) and `items` (array)"
                })),
            )
                .into_response();
        };
        let current = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("read failed: {e}") })),
                )
                    .into_response();
            }
        };
        let mut items = Value::Array(items.clone());
        let stored = system_config_json(&current)
            .pointer(&format!("/{}", section.replace('.', "/")))
            .cloned()
            .unwrap_or(Value::Null);
        restore_json_secrets(&mut items, &stored);
        let items = items.as_array().cloned().unwrap_or_default();
        match crate::config_writer::replace_array_of_tables(&current, section, &items) {
            Ok(s) => s,
            Err(e) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({ "error": format!("array_of_tables write failed: {e}") })),
                )
                    .into_response();
            }
        }
    } else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "body must include `patch`, `raw`, or `array_of_tables`" })),
        )
            .into_response();
    };

    // A placeholder with no stored value to stand for (a renamed section, a
    // new entry copied from a masked one) would be written as the secret
    // itself: `jwt_secret = "__redacted__"` signs every token with that.
    if has_redaction(&system_config_json(&new_raw)) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "a hidden value (__redacted__) has no stored value to keep; type the real value in"
            })),
        )
            .into_response();
    }

    // The result must load as homeCore's config, not merely parse as TOML:
    // a file that doesn't load starts homeCore on defaults for everything
    // (`"port": "8080"` as a string, a latitude set to nothing). Keys
    // homeCore doesn't know are still accepted.
    if let Err(e) = toml::from_str::<hc_config::AppConfig>(&new_raw) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": format!("homeCore couldn't load this config: {e}") })),
        )
            .into_response();
    }

    // Atomic write via the same helper plugin-toggle persistence uses.
    if let Err(e) = crate::config_writer::write_atomic(path, new_raw.as_bytes()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("write failed: {e}") })),
        )
            .into_response();
    }
    drop(edit);

    tracing::info!(
        path = %path.display(),
        user = %claims.sub,
        "{} changed homeCore's settings in {} (PUT /system/config); they take effect when \
         homeCore restarts",
        claims.sub,
        path.display()
    );

    // Audit — record what the operator changed so the audit tab can
    // surface "who flipped X at when" without leaking secrets. We
    // record the mode + section path / section list, never the field
    // values (which can include passwords, API tokens, etc.).
    let detail = if let Some(patch) = body.get("patch").and_then(|v| v.as_object()) {
        json!({
            "mode": "patch",
            "sections": patch.keys().cloned().collect::<Vec<_>>(),
        })
    } else if body.get("raw").is_some() {
        json!({
            "mode": "raw",
            "bytes": new_raw.len(),
        })
    } else if let Some(aot) = body.get("array_of_tables") {
        let section = aot.get("section").and_then(|v| v.as_str()).unwrap_or("");
        let count = aot
            .get("items")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        json!({
            "mode": "array_of_tables",
            "section": section,
            "items": count,
        })
    } else {
        json!({})
    };
    let mut e = audit::entry_from_claims(&claims, "system.config_updated")
        .with_target("config", "homecore.toml");
    e.detail = detail;
    audit::emit(&s, e).await;

    (
        StatusCode::OK,
        Json(json!({
            "raw": redact_toml_text(&new_raw),
            "restart_required": true,
        })),
    )
        .into_response()
}

/// `GET /api/v1/system/temperature-unit`
///
/// The household's temperature unit (`"°C"` or `"°F"`): what server-side
/// text shows a temperature in, and what an app can fall back to before a
/// person picks their own. `chosen` is false while nobody has set it; the
/// unit is then °C for core's own text, and an app goes by the browser.
/// Any signed-in user may read it.
pub async fn get_temperature_unit(AuthUser(_claims): AuthUser) -> impl IntoResponse {
    Json(json!({
        "temperature_unit": hc_core::household::temperature_unit(),
        "chosen": hc_core::household::chosen_temperature_unit().is_some(),
    }))
}

/// `PUT /api/v1/system/temperature-unit` — `{"temperature_unit": "°F"}`.
///
/// Admin-only. Takes effect at once and is written to `[location]` in
/// homecore.toml, so it survives a restart. `"C"`, `"F"`, `"celsius"` and
/// `"fahrenheit"` are read too; the answer always spells it `°C` / `°F`.
/// `null` takes the setting out, back to unset.
pub async fn put_temperature_unit(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }
    let unit = match body.get("temperature_unit") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(u)) => hc_types::temperature::TemperatureUnit::parse(u)
            .map(Some)
            .ok_or(()),
        _ => Err(()),
    };
    let Ok(unit) = unit else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "`temperature_unit` must be \"°C\" or \"°F\"" })),
        )
            .into_response();
    };
    let Some(path) = s.homecore_config_path.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({ "error": "config path not available — hc-core started without --config" }),
            ),
        )
            .into_response();
    };

    let edit = crate::config_writer::core_config_lock();
    let written = std::fs::read_to_string(path.as_path())
        .map_err(|e| format!("read failed: {e}"))
        .and_then(|current| {
            crate::config_writer::apply_section_patch(
                &current,
                &json!({ "location": { "temperature_unit": unit.map(|u| u.symbol()) } }),
            )
            .map_err(|e| format!("patch failed: {e}"))
        })
        .and_then(|new_raw| {
            crate::config_writer::write_atomic(path.as_path(), new_raw.as_bytes())
                .map_err(|e| format!("write failed: {e}"))
        });
    drop(edit);
    if let Err(error) = written {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error })),
        )
            .into_response();
    }
    hc_core::household::set_temperature_unit(unit);
    tracing::info!(
        unit = unit.map_or("unset", |u| u.symbol()),
        "The household temperature unit is now {}, set by {}",
        unit.map_or("unset", |u| u.symbol()),
        claims.sub
    );

    let mut e = audit::entry_from_claims(&claims, "system.temperature_unit_updated")
        .with_target("config", "location.temperature_unit");
    e.detail = json!({ "temperature_unit": unit });
    audit::emit(&s, e).await;

    Json(json!({
        "temperature_unit": hc_core::household::temperature_unit(),
        "chosen": unit.is_some(),
    }))
    .into_response()
}

/// `POST /api/v1/system/restart`
///
/// Triggers graceful shutdown via the broadcast channel hc-core's
/// signal handler also uses. The runtime supervisor (systemd /
/// docker / hand-rolled) is expected to spawn the process again.
/// Returns 202 — the actual exit happens after the response flushes.
pub async fn system_restart(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
) -> impl IntoResponse {
    if !claims.is_admin() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "admin role required" })),
        )
            .into_response();
    }

    let Some(tx) = s.shutdown_tx.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "shutdown channel not configured" })),
        )
            .into_response();
    };

    tracing::warn!(
        actor = %claims.sub,
        "Restarting homeCore: {} asked for it (POST /system/restart). It stops, and whatever runs it \
         (Docker or systemd) is expected to start it again",
        claims.sub
    );

    let audit_e = audit::entry_from_claims(&claims, "system.restart_requested")
        .with_target("system", "homecore");
    audit::emit(&s, audit_e).await;

    s.restart_requested
        .store(true, std::sync::atomic::Ordering::SeqCst);

    // Spawn the broadcast on a delay so the HTTP response can flush
    // before the server starts tearing down.
    let tx = tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let _ = tx.send(true);
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "message": "restarting; homeCore exits with status 75 for its supervisor to start it again",
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {

    // ── GET /plugins/:id/config → the `config` half ────────────────────────
    //
    // These had no coverage, and the absence of `config` in a response is
    // indistinguishable from a plugin with no settings. hc-web read it as the
    // latter: it showed every field's descriptor default, then diffed a save
    // against an empty map, so `PUT /config` replaced the document with just
    // the form. That deleted `[homecore]` from a live plugin's config file and
    // left it exiting 1 on a 60-second restart loop for the better part of an
    // hour, while the UI insisted the server URL "would not save".

    #[test]
    fn parses_a_plugin_config_into_json() {
        // The Z-Wave file, as it should be.
        let toml = concat!(
            "[homecore]\n",
            "broker_host = \"127.0.0.1\"\n",
            "\n",
            "[server]\n",
            "url = \"ws://192.168.1.123:3000\"\n",
        );
        let cfg = super::parse_config_json(toml).expect("valid TOML must parse");
        assert_eq!(cfg["server"]["url"], "ws://192.168.1.123:3000");
        assert_eq!(cfg["homecore"]["broker_host"], "127.0.0.1");
    }

    #[test]
    fn nests_dotted_sections_rather_than_flattening_them() {
        // The plugin deserialises `[server] url` into a struct field. A flat
        // "server.url" key would not reach it, and the descriptor addresses
        // fields by that dotted path — so the two must not be confused.
        let cfg = super::parse_config_json("[server]\nurl = \"ws://x:3000\"\n").unwrap();
        assert!(cfg.get("server.url").is_none(), "flattened the section");
        assert!(cfg["server"].is_object());
    }

    #[test]
    fn redacts_secrets_but_keeps_the_shape() {
        let cfg =
            super::parse_config_json("[homecore]\npassword = \"hunter2\"\nbroker_port = 1883\n")
                .unwrap();
        assert_eq!(cfg["homecore"]["password"], super::REDACTED_SECRET);
        // Redaction must not eat the rest of the table — the editor patches
        // against this, so anything missing here is a key the next save drops.
        assert_eq!(cfg["homecore"]["broker_port"], 1883);
    }

    #[test]
    fn unparseable_toml_reports_why_instead_of_going_quiet() {
        // The case that cost a diagnosis: absence with no reason attached.
        let err = super::parse_config_json("[server\nurl = broken").unwrap_err();
        assert!(!err.is_empty(), "a parse failure must carry its reason");
    }

    #[test]
    fn a_document_parses_with_from_str_and_not_with_str_parse() {
        // The regression itself, pinned. Under toml 1.x `FromStr for Value`
        // parses a single value expression, so it rejects the first table
        // header of every config file this server reads or writes. It compiles
        // and it is plausible, which is why it survived the 0.8 -> 1.0 bump and
        // took out four separate code paths in silence.
        let doc = "[server]\nurl = \"ws://x:3000\"\n";
        assert!(
            doc.parse::<toml::Value>().is_err(),
            "toml gained document parsing on FromStr — the workarounds can go"
        );
        assert!(toml::from_str::<toml::Value>(doc).is_ok());
    }

    #[test]
    fn a_redacted_secret_is_restored_from_the_current_file() {
        // The nastier half. On PUT, a config carrying "__redacted__" is
        // supposed to have the real value put back from the file on disk. That
        // restore is gated on parsing the current file, so when the parse
        // failed the placeholder was written over the credential.
        let current = "[homecore]\npassword = \"hunter2\"\n";
        let parsed = toml::from_str::<toml::Value>(current).expect("document");
        let current_json = serde_json::to_value(parsed).unwrap();

        let mut incoming = serde_json::json!({
            "homecore": { "password": super::REDACTED_SECRET }
        });
        super::restore_json_secrets(&mut incoming, &current_json);

        assert_eq!(
            incoming["homecore"]["password"], "hunter2",
            "the placeholder was saved over the real credential"
        );
    }

    #[test]
    fn an_empty_config_is_still_an_object() {
        // "No settings yet" and "could not read the settings" must not arrive
        // at a client looking the same.
        let cfg = super::parse_config_json("").unwrap();
        assert!(cfg.is_object());
    }
    use super::*;

    #[test]
    fn a_patch_leaves_masked_secrets_alone() {
        let mut patch = json!({
            "homecore": { "password": "__redacted__", "broker_port": 1883 },
            "api": { "token": "__redacted__" }
        });
        drop_redacted(&mut patch);
        assert_eq!(patch, json!({ "homecore": { "broker_port": 1883 } }));
    }

    #[test]
    fn restore_json_secrets_realigns_after_array_element_removed() {
        // Current stored config: two bridges, each with a real key.
        let current = serde_json::json!({
            "bridges": [
                { "bridge_id": "aaa", "app_key": "KEY_A" },
                { "bridge_id": "bbb", "app_key": "KEY_B" },
            ]
        });
        // Client removed bridges[0] and echoed the survivor's key as redacted.
        // Positionally, incoming[0] (bbb) would line up with current[0] (aaa)
        // and wrongly receive KEY_A — identity matching must keep KEY_B.
        let mut incoming = serde_json::json!({
            "bridges": [
                { "bridge_id": "bbb", "app_key": "__redacted__" },
            ]
        });
        restore_json_secrets(&mut incoming, &current);
        assert_eq!(incoming["bridges"][0]["app_key"], "KEY_B");
    }

    #[test]
    fn restore_json_secrets_matches_host_before_a_shared_name() {
        // Two bridges with no bridge_id and the same default name: matching on
        // name would give both the first one's key. Host tells them apart.
        let current = serde_json::json!({
            "bridges": [
                { "name": "Hue Bridge", "host": "10.0.0.2", "app_key": "KEY_A" },
                { "name": "Hue Bridge", "host": "10.0.0.3", "app_key": "KEY_B" },
            ]
        });
        // Reordered, so positional matching would be wrong too.
        let mut incoming = serde_json::json!({
            "bridges": [
                { "name": "Hue Bridge", "host": "10.0.0.3", "app_key": "__redacted__" },
                { "name": "Hue Bridge", "host": "10.0.0.2", "app_key": "__redacted__" },
            ]
        });
        restore_json_secrets(&mut incoming, &current);
        assert_eq!(incoming["bridges"][0]["app_key"], "KEY_B");
        assert_eq!(incoming["bridges"][1]["app_key"], "KEY_A");
    }

    #[test]
    fn restore_json_secrets_bridges_that_swapped_addresses_keep_their_keys() {
        // Host says one row, name the other: neither wins, and the rows'
        // order (unchanged by a swap) keeps each key with its bridge.
        let current = serde_json::json!({
            "bridges": [
                { "name": "Upstairs", "host": "10.0.0.2", "app_key": "KEY_UP" },
                { "name": "Downstairs", "host": "10.0.0.3", "app_key": "KEY_DOWN" },
            ]
        });
        let mut incoming = serde_json::json!({
            "bridges": [
                { "name": "Upstairs", "host": "10.0.0.3", "app_key": "__redacted__" },
                { "name": "Downstairs", "host": "10.0.0.2", "app_key": "__redacted__" },
            ]
        });
        restore_json_secrets(&mut incoming, &current);
        assert_eq!(incoming["bridges"][0]["app_key"], "KEY_UP");
        assert_eq!(incoming["bridges"][1]["app_key"], "KEY_DOWN");
    }

    #[test]
    fn restore_json_secrets_positional_fallback_without_identity() {
        // No id fields → fall back to positional matching (unchanged behaviour).
        let current = serde_json::json!({ "keys": [{ "app_key": "K0" }, { "app_key": "K1" }] });
        let mut incoming =
            serde_json::json!({ "keys": [{ "app_key": "__redacted__" }, { "app_key": "K1b" }] });
        restore_json_secrets(&mut incoming, &current);
        assert_eq!(incoming["keys"][0]["app_key"], "K0");
        assert_eq!(incoming["keys"][1]["app_key"], "K1b");
    }

    use crate::auth_middleware::{
        whitelist_claims, AreasRead, AreasWrite, AuthUser, AutomationsWrite, DevicesWrite,
    };
    use axum::extract::{Path, Query, State};
    use axum::response::IntoResponse;
    use chrono::Utc;
    use hc_auth::{Claims, JwtService, Role};
    use hc_core::EventBus;
    use hc_types::device::{Area, DeviceState};
    use http_body_util::BodyExt;
    use serde::de::DeserializeOwned;
    use serde_json::json;
    use uuid::Uuid;

    fn temp_db_paths(prefix: &str) -> (String, String) {
        let base =
            std::env::temp_dir().join(format!("hc_api_handlers_{prefix}_{}", Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&base);
        (
            base.join("state.redb").to_string_lossy().to_string(),
            base.join("history.sqlite").to_string_lossy().to_string(),
        )
    }

    async fn mk_state() -> AppState {
        let (state_db, history_db) = temp_db_paths("areas");
        let store = hc_state::StateStore::open(&state_db, &history_db)
            .await
            .expect("state store opens");
        let bus = EventBus::new(128);
        let jwt = JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24);
        AppState::new(crate::AppStateParams::new(store, bus, jwt))
    }

    // A config with the shapes that actually occur: a secret at top level, one
    // inside a table, decoy keys that merely *reference* a secret, and repeated
    // [[array]] tables each carrying their own distinct token.
    const SAMPLE_CONFIG: &str = r#"# Hue plugin
app_key = "REAL-HUE-APP-KEY"
verify_tls = true

[mqtt]
host = "10.0.0.1"
password = "REAL-MQTT-PASSWORD"
key_path = "/etc/homecore/broker.key"   # a path, not a secret
token_url = "https://example.test/oauth"
refresh_token_expiry_days = 30

[[notify.channels]]
kind = "pushover"
token = "TOKEN-ONE"

[[notify.channels]]
kind = "telegram"
token = "TOKEN-TWO"
"#;

    #[test]
    fn secret_keys_exclude_things_that_merely_point_at_secrets() {
        for k in [
            "password",
            "app_key",
            "client_secret",
            "api_token",
            "user_key",
            "password_hash",
        ] {
            assert!(is_secret_key(k), "{k} should be treated as a secret");
        }
        // Redacting any of these would corrupt the config and protect nothing.
        for k in [
            "key_path",
            "cert_path",
            "capath",
            "token_url",
            "token_type",
            "refresh_token_expiry_days",
            "host",
            "kind",
        ] {
            assert!(!is_secret_key(k), "{k} must NOT be redacted");
        }
    }

    #[test]
    fn redaction_hides_secrets_but_keeps_the_document_intact() {
        let out = redact_toml_text(SAMPLE_CONFIG);
        for secret in [
            "REAL-HUE-APP-KEY",
            "REAL-MQTT-PASSWORD",
            "TOKEN-ONE",
            "TOKEN-TWO",
        ] {
            assert!(!out.contains(secret), "{secret} leaked through redaction");
        }
        // Comments, layout, and non-secret values survive — the admin UI shows
        // this text verbatim in an editor.
        assert!(out.contains("# Hue plugin"));
        assert!(out.contains("/etc/homecore/broker.key"));
        assert!(out.contains("https://example.test/oauth"));
        assert!(out.contains("refresh_token_expiry_days = 30"));
        assert!(out.contains("[[notify.channels]]"));
    }

    #[test]
    fn saving_a_redacted_config_does_not_destroy_the_secrets() {
        // Exactly what the admin UI does: GET the config, edit one visible
        // field, PUT the text back. Every secret it never saw must survive.
        let shown = redact_toml_text(SAMPLE_CONFIG);
        let edited = shown.replace("host = \"10.0.0.1\"", "host = \"10.0.0.9\"");
        let written = restore_toml_secrets(&edited, SAMPLE_CONFIG);

        assert!(written.contains("app_key = \"REAL-HUE-APP-KEY\""));
        assert!(written.contains("password = \"REAL-MQTT-PASSWORD\""));
        assert!(written.contains("host = \"10.0.0.9\""), "edit was lost");
        assert!(
            !written.contains(REDACTED_SECRET),
            "placeholder was written to disk"
        );
    }

    #[test]
    fn repeated_array_tables_keep_their_own_secrets() {
        // Both channels have a key literally named `token`. Keyed on name alone
        // they would collapse and one channel would inherit the other's secret.
        let written = restore_toml_secrets(&redact_toml_text(SAMPLE_CONFIG), SAMPLE_CONFIG);
        let one = written.find("TOKEN-ONE").expect("first token restored");
        let two = written.find("TOKEN-TWO").expect("second token restored");
        assert!(one < two, "the two channels' tokens were swapped");
        assert_eq!(written.matches("TOKEN-ONE").count(), 1);
        assert_eq!(written.matches("TOKEN-TWO").count(), 1);
    }

    #[test]
    fn a_secret_array_is_masked_and_put_back() {
        let shown = parse_config_json("api_tokens = [\"a\", \"b\"]\n").unwrap();
        assert_eq!(
            shown["api_tokens"],
            json!([REDACTED_SECRET, REDACTED_SECRET])
        );
        let mut back = shown.clone();
        restore_json_secrets(&mut back, &json!({ "api_tokens": ["a", "b"] }));
        assert_eq!(back["api_tokens"], json!(["a", "b"]));
    }

    #[test]
    fn json_config_round_trips_secrets_too() {
        let current = json!({
            "app_key": "REAL-KEY",
            "mqtt": { "password": "REAL-PW", "host": "10.0.0.1" },
        });
        let mut shown = current.clone();
        redact_json_secrets(&mut shown);
        assert_eq!(shown["app_key"], json!(REDACTED_SECRET));
        assert_eq!(shown["mqtt"]["password"], json!(REDACTED_SECRET));
        assert_eq!(shown["mqtt"]["host"], json!("10.0.0.1"));

        assert!(has_redaction(&shown));
        let mut incoming = shown.clone();
        incoming["mqtt"]["host"] = json!("10.0.0.9");
        restore_json_secrets(&mut incoming, &current);

        assert_eq!(incoming["app_key"], json!("REAL-KEY"));
        assert_eq!(incoming["mqtt"]["password"], json!("REAL-PW"));
        assert_eq!(incoming["mqtt"]["host"], json!("10.0.0.9"));
        assert!(!has_redaction(&incoming));
    }

    fn device_seen_days_ago(id: &str, days: i64) -> DeviceState {
        let mut d = DeviceState::new(id, id, "plugin.test");
        d.last_seen = Utc::now() - chrono::Duration::days(days);
        d
    }

    #[test]
    fn orphan_suspects_is_silent_when_counts_agree() {
        let a = device_seen_days_ago("fresh", 0);
        let b = device_seen_days_ago("quiet", 90);
        let mut owned = vec![&a, &b];
        // A device untouched for 90 days is NOT an orphan while the plugin still
        // claims it — plugins that publish only on change leave healthy devices
        // cold for months. Staleness alone must never raise a flag.
        assert!(orphan_suspects(&mut owned, 2).is_none());
    }

    #[test]
    fn orphan_suspects_returns_the_least_recently_seen() {
        let live_a = device_seen_days_ago("live_a", 0);
        let live_b = device_seen_days_ago("live_b", 0);
        let ghost_old = device_seen_days_ago("ghost_old", 100);
        let ghost_older = device_seen_days_ago("ghost_older", 120);
        let mut owned = vec![&live_a, &ghost_old, &live_b, &ghost_older];

        // Plugin manages 2, core holds 4 → the 2 coldest are the orphans.
        let found = orphan_suspects(&mut owned, 2).expect("orphans");
        let ids: Vec<&str> = found.iter().map(|d| d.device_id.as_str()).collect();
        assert_eq!(ids, vec!["ghost_older", "ghost_old"]);
    }

    #[test]
    fn a_device_added_after_the_count_is_not_compared_with_it() {
        let counted_at = Utc::now() - chrono::Duration::seconds(30);
        // Added ten seconds ago, with its first values: newer than the count.
        let mut added = device_seen_days_ago("added", 0);
        added
            .attributes_changed_at
            .insert("on".into(), Utc::now() - chrono::Duration::seconds(10));
        assert!(newer_than_count(&added, counted_at));
        // Added, and nothing said of it yet.
        assert!(newer_than_count(
            &device_seen_days_ago("bare", 0),
            counted_at
        ));
        // From before the count and heard since: it was counted.
        let mut old = device_seen_days_ago("old", 0);
        old.attributes_changed_at
            .insert("on".into(), Utc::now() - chrono::Duration::days(3));
        old.attributes_changed_at
            .insert("brightness_pct".into(), Utc::now());
        assert!(!newer_than_count(&old, counted_at));
        // Not heard since the count: the one an orphan check is about.
        assert!(!newer_than_count(
            &device_seen_days_ago("quiet", 90),
            counted_at
        ));
    }

    #[test]
    fn orphan_suspects_ignores_a_plugin_still_registering() {
        let a = device_seen_days_ago("a", 0);
        let mut owned = vec![&a];
        // Plugin claims 5 but core only knows 1 — mid-registration, not orphaned.
        assert!(orphan_suspects(&mut owned, 5).is_none());
    }

    async fn seed_device(state: &AppState, id: &str, area: Option<&str>) {
        let mut d = DeviceState::new(id, id, "plugin.test");
        d.available = true;
        d.last_seen = Utc::now();
        d.area = area.map(str::to_string);
        state.store.upsert_device(&d).await.expect("seed device");
    }

    async fn parse_json<T: DeserializeOwned>(resp: axum::response::Response) -> T {
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("body collect")
            .to_bytes();
        serde_json::from_slice::<T>(&bytes).expect("json parse")
    }

    fn claims_for(uid: &str, role: Role) -> Claims {
        Claims {
            sub: uid.to_string(),
            uid: uid.to_string(),
            exp: u64::MAX,
            role,
            scopes: role.scopes(),
            actor: None,
            tv: 0,
            sid: None,
        }
    }

    // ── notify channels ─────────────────────────────────────────────────

    #[test]
    fn notify_channels_are_names_only_and_sorted() {
        assert!(notify_channel_names(None).is_empty());
        let cfg = |name: &str| -> hc_notify::ChannelConfig {
            serde_json::from_value(json!({
                "name": name, "type": "pushover",
                "api_token": "secret-token", "user_key": "secret-user",
            }))
            .unwrap()
        };
        let svc = hc_notify::NotificationService::from_configs(vec![cfg("phone"), cfg("kitchen")])
            .unwrap();
        let names = notify_channel_names(Some(&svc));
        assert_eq!(names, ["kitchen", "phone"]);
        let body = json!({ "channels": names }).to_string();
        assert!(!body.contains("secret"));
    }

    // ── notify test ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn notify_test_is_admin_only() {
        // It sends something to a real phone or inbox. Read access to the
        // house is not consent to make it buzz.
        let state = mk_state().await;
        let resp = notify_test(
            State(state),
            AuthUser(claims_for("u1", Role::User)),
            Json(NotifyTestBody {
                channel: "phone".into(),
                message: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn notify_test_says_when_nothing_is_configured() {
        // The common case on a fresh house: no channels at all. 503 with a
        // plain reason beats "channel 'phone' not configured", which reads as
        // a typo in the name.
        let state = mk_state().await;
        let resp = notify_test(
            State(state),
            AuthUser(claims_for("admin", Role::Admin)),
            Json(NotifyTestBody {
                channel: "phone".into(),
                message: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = parse_json(resp).await;
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("configured"),
            "should explain that there are no channels: {body}"
        );
    }

    #[tokio::test]
    async fn notify_test_rejects_an_empty_channel_name() {
        let state = mk_state().await;
        let resp = notify_test(
            State(state),
            AuthUser(claims_for("admin", Role::Admin)),
            Json(NotifyTestBody {
                channel: "   ".into(),
                message: None,
            }),
        )
        .await
        .into_response();
        // 503 before 422 would be wrong the other way round too — but with no
        // service configured the missing service is the more useful answer.
        assert!(
            resp.status() == StatusCode::UNPROCESSABLE_ENTITY
                || resp.status() == StatusCode::SERVICE_UNAVAILABLE
        );
    }

    // ── system config descriptor ────────────────────────────────────────

    #[tokio::test]
    async fn config_descriptor_is_admin_only() {
        // The values behind it are admin-only, and the descriptor names every
        // path, port and secret field in the file — it should not be a map of
        // the deployment handed to anyone who can sign in.
        let resp = get_system_config_descriptor(AuthUser(claims_for("u1", Role::User)))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn config_descriptor_matches_the_plugin_envelope() {
        let resp = get_system_config_descriptor(AuthUser(claims_for("admin", Role::Admin)))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        let body: serde_json::Value = parse_json(resp).await;
        // Same two keys GET /plugins/:id/config/descriptor returns, so one
        // client-side renderer can consume either without special-casing.
        assert_eq!(body["plugin_id"], "homecore");
        let d = &body["descriptor"];
        assert_eq!(d["descriptor_version"], 1);
        assert!(
            d["sections"].as_array().is_some_and(|s| s.len() >= 15),
            "every section of homecore.toml should be described"
        );
    }

    #[tokio::test]
    async fn bulk_patch_without_a_selector_is_refused() {
        let state = mk_state().await;

        // This exact request used to mean "every rule in the system", so a
        // client that forgot to send `ids` disabled every automation in the
        // house and got a 200 for it.
        let resp = bulk_patch_automations(
            State(state.clone()),
            AutomationsWrite(whitelist_claims()),
            Query(BulkPatchQuery {
                tag: None,
                all: false,
            }),
            Json(BulkPatchBody {
                ids: None,
                enabled: Some(false),
            }),
        )
        .await
        .into_response();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn bulk_patch_all_true_is_allowed_through() {
        let state = mk_state().await;

        // Hitting every rule is still possible — it just has to be said out
        // loud. Past the selector guard this state has no rule engine, so any
        // status other than 400 proves the guard let it through.
        let resp = bulk_patch_automations(
            State(state.clone()),
            AutomationsWrite(whitelist_claims()),
            Query(BulkPatchQuery {
                tag: None,
                all: true,
            }),
            Json(BulkPatchBody {
                ids: None,
                enabled: Some(false),
            }),
        )
        .await
        .into_response();

        assert_ne!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// The id of the room a slug belongs to, after the startup migration has
    /// recorded the rooms the seeded devices are in — as it does at boot.
    async fn room_id(state: &AppState, slug: &str) -> Uuid {
        rooms::migrate(&state.store).await.expect("migrate");
        rooms::list(&state.store)
            .await
            .expect("list rooms")
            .into_iter()
            .find(|r| r.answers_to(slug))
            .unwrap_or_else(|| panic!("no room for {slug}"))
            .id
    }

    /// A device the user assigned to a room carries it in `area_override`,
    /// with `area` left as whatever the plugin said (often nothing). Deriving
    /// membership from `area` alone made every user assignment invisible: the
    /// room existed and the device pointed at it, but the area listed no
    /// devices, so "add to room" looked like it had done nothing.
    #[tokio::test]
    async fn area_membership_counts_user_assigned_devices() {
        let state = mk_state().await;

        let mut d = DeviceState::new("sonos_bathroom", "Bathroom", "plugin.sonos");
        d.area = None; // the plugin reports no room
        d.area_override = Some("studio_b".into()); // the user assigned one
        state.store.upsert_device(&d).await.expect("seed");
        rooms::migrate(&state.store).await.expect("migrate");

        let resp = list_areas(State(state.clone()), AreasRead(whitelist_claims()))
            .await
            .into_response();
        let areas: Vec<Area> = parse_json(resp).await;

        let studio = areas
            .iter()
            .find(|a| a.slug == "studio_b")
            .expect("user-assigned room should exist");
        assert_eq!(studio.device_ids, vec!["sonos_bathroom".to_string()]);
    }

    /// The override must follow a rename, or the device is left pointing at a
    /// room name that no longer exists.
    #[tokio::test]
    async fn renaming_an_area_follows_user_assignments() {
        let state = mk_state().await;

        let mut d = DeviceState::new("sonos_bathroom", "Bathroom", "plugin.sonos");
        d.area_override = Some("studio_b".into());
        state.store.upsert_device(&d).await.expect("seed");

        let area_id = room_id(&state, "studio_b").await;
        let resp = patch_area(
            State(state.clone()),
            AreasWrite(whitelist_claims()),
            Path(area_id),
            Json(PatchAreaBody {
                name: "Studio C".into(),
            }),
        )
        .await
        .into_response();
        // Assert it, rather than discard it: a rename that 500s would
        // otherwise leave this test asserting only that nothing changed.
        assert_eq!(resp.status(), StatusCode::OK);

        let stored = state
            .store
            .get_device("sonos_bathroom")
            .await
            .expect("load")
            .expect("device");
        assert_eq!(stored.area_override.as_deref(), Some("studio_c"));
    }

    #[tokio::test]
    async fn rooms_devices_were_in_are_recorded_with_their_devices() {
        let state = mk_state().await;
        seed_device(&state, "d1", Some("Kitchen")).await;
        seed_device(&state, "d2", Some("Kitchen")).await;
        seed_device(&state, "d3", Some("Office")).await;
        // Rooms that existed only because devices were in them are recorded
        // once, at startup.
        rooms::migrate(&state.store).await.expect("migrate");

        let resp = list_areas(State(state.clone()), AreasRead(whitelist_claims()))
            .await
            .into_response();

        assert_eq!(resp.status(), StatusCode::OK);
        let mut areas: Vec<Area> = parse_json(resp).await;
        areas.sort_by(|a, b| a.name.cmp(&b.name));

        assert_eq!(areas.len(), 2);
        let kitchen = areas
            .iter()
            .find(|a| a.name == "Kitchen")
            .expect("kitchen exists");
        assert_eq!(kitchen.device_ids.len(), 2);
        let office = areas
            .iter()
            .find(|a| a.name == "Office")
            .expect("office exists");
        assert_eq!(office.device_ids, vec!["d3".to_string()]);
        assert_eq!(office.slug, "office");
    }

    #[tokio::test]
    async fn create_area_persists_empty_area_for_listing() {
        let state = mk_state().await;

        let create_resp = create_area(
            State(state.clone()),
            AreasWrite(whitelist_claims()),
            Json(CreateAreaBody {
                name: "Library".to_string(),
            }),
        )
        .await
        .into_response();

        assert_eq!(create_resp.status(), StatusCode::CREATED);

        let list_resp = list_areas(State(state.clone()), AreasRead(whitelist_claims()))
            .await
            .into_response();
        assert_eq!(list_resp.status(), StatusCode::OK);

        let areas: Vec<Area> = parse_json(list_resp).await;
        let library = areas
            .iter()
            .find(|area| area.name == "Library")
            .expect("library exists, named as typed");
        assert_eq!(library.slug, "library");
        assert!(library.device_ids.is_empty());
    }

    #[tokio::test]
    async fn patch_area_renames_member_devices() {
        let state = mk_state().await;
        seed_device(&state, "d1", Some("Kitchen")).await;
        seed_device(&state, "d2", Some("Kitchen")).await;
        let kitchen_id = room_id(&state, "kitchen").await;

        let resp = patch_area(
            State(state.clone()),
            AreasWrite(whitelist_claims()),
            Path(kitchen_id),
            Json(PatchAreaBody {
                name: "Great Room".to_string(),
            }),
        )
        .await
        .into_response();

        assert_eq!(resp.status(), StatusCode::OK);
        let d1 = state
            .store
            .get_device("d1")
            .await
            .expect("load d1")
            .expect("d1 exists");
        let d2 = state
            .store
            .get_device("d2")
            .await
            .expect("load d2")
            .expect("d2 exists");
        assert_eq!(d1.area.as_deref(), Some("great_room"));
        assert_eq!(d2.area.as_deref(), Some("great_room"));
        // The same room, by the same id, under its new name.
        let renamed = state
            .store
            .get_area(kitchen_id)
            .await
            .expect("load renamed area")
            .expect("still there");
        assert_eq!(renamed.name, "Great Room");
        assert_eq!(renamed.aliases, vec!["kitchen".to_string()]);
    }

    #[tokio::test]
    async fn delete_area_unassigns_member_devices() {
        let state = mk_state().await;
        seed_device(&state, "d1", Some("Kitchen")).await;
        seed_device(&state, "d2", Some("Kitchen")).await;
        let kitchen_id = room_id(&state, "kitchen").await;

        let resp = delete_area(
            State(state.clone()),
            AreasWrite(whitelist_claims()),
            Path(kitchen_id),
        )
        .await
        .into_response();

        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let d1 = state
            .store
            .get_device("d1")
            .await
            .expect("load d1")
            .expect("d1 exists");
        let d2 = state
            .store
            .get_device("d2")
            .await
            .expect("load d2")
            .expect("d2 exists");
        assert_eq!(d1.area, None);
        assert_eq!(d2.area, None);
    }

    /// **The engravings, when the wall is wrong about them.**
    ///
    /// A keypad's button names arrive from the bridge — Lutron reads them out
    /// of DbXML — and arrive again on every re-registration, so a rename
    /// written where the plugin publishes would be wiped the next time it
    /// reconnected. This is the field registration never touches.
    #[tokio::test]
    async fn a_button_can_be_renamed_and_put_back() {
        let state = mk_state().await;
        seed_device(&state, "keypad_1", Some("Hallway")).await;

        let resp = update_device(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            DeviceIdPath("keypad_1".to_string()),
            Json(json!({ "button_names": { "2": "Overhead", "4": "All Off" } })),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        let stored = state
            .store
            .get_device("keypad_1")
            .await
            .expect("load")
            .expect("exists");
        let names = stored.button_names.clone().expect("names");
        assert_eq!(names.get("2").map(String::as_str), Some("Overhead"));
        assert_eq!(names.get("4").map(String::as_str), Some("All Off"));

        // One button back to whatever the bridge calls it, the other kept: a
        // blank is how you say "no opinion about this one".
        let resp = update_device(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            DeviceIdPath("keypad_1".to_string()),
            Json(json!({ "button_names": { "2": "  " } })),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        let stored = state
            .store
            .get_device("keypad_1")
            .await
            .expect("load")
            .expect("exists");
        let names = stored.button_names.clone().expect("names");
        assert!(!names.contains_key("2"));
        assert_eq!(names.get("4").map(String::as_str), Some("All Off"));

        // And null clears the lot, which is the revert-everything gesture.
        let resp = update_device(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            DeviceIdPath("keypad_1".to_string()),
            Json(json!({ "button_names": null })),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        let stored = state
            .store
            .get_device("keypad_1")
            .await
            .expect("load")
            .expect("exists");
        assert!(stored.button_names.is_none());
    }

    /// **Whether a device counts for security, chosen once for every UI.**
    ///
    /// `true` and `false` pin the choice, null hands it back to the device's
    /// type, and each change is announced so other open screens follow. The
    /// choice is on disk, so it outlives the store being reopened.
    #[tokio::test]
    async fn security_can_be_chosen_cleared_and_survives_a_reload() {
        let (state_db, history_db) = temp_db_paths("security");
        let store = hc_state::StateStore::open(&state_db, &history_db)
            .await
            .expect("state store opens");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let sink = std::sync::Arc::clone(&seen);
        store.on_change(move |e| {
            if matches!(e, hc_types::event::Event::DeviceMetadataChanged { .. }) {
                *sink.lock().unwrap() += 1;
            }
        });
        let bus = EventBus::new(128);
        let jwt = JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24);
        let state = AppState::new(crate::AppStateParams::new(store, bus, jwt));
        seed_device(&state, "door_1", Some("Hallway")).await;
        *seen.lock().unwrap() = 0;

        let patch = |body: Value| {
            let state = state.clone();
            async move {
                update_device(
                    State(state),
                    DevicesWrite(whitelist_claims()),
                    DeviceIdPath("door_1".to_string()),
                    Json(body),
                )
                .await
                .into_response()
            }
        };
        let stored = || async {
            state
                .store
                .get_device("door_1")
                .await
                .expect("load")
                .expect("exists")
                .security
        };

        let resp = patch(json!({ "security": false })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let wire: Value = parse_json(resp).await;
        assert_eq!(wire["security"], json!(false));
        assert_eq!(stored().await, Some(false));

        let resp = patch(json!({ "security": true })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(stored().await, Some(true));
        assert_eq!(*seen.lock().unwrap(), 2, "each change is announced");

        // Anything but a boolean or null is refused, and changes nothing —
        // not even the other fields in the same body.
        for bad in [json!("yes"), json!(1), json!({}), json!([true])] {
            let resp = patch(json!({ "security": bad, "name": "Renamed" })).await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let err: Value = parse_json(resp).await;
            assert!(err["error"].as_str().unwrap().contains("security"));
        }
        let device = state.store.get_device("door_1").await.unwrap().unwrap();
        assert_eq!(device.security, Some(true));
        assert_eq!(device.name_override, None);

        // A body that does not mention it leaves it alone.
        let resp = patch(json!({ "status_icon": "door" })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(stored().await, Some(true));

        let resp = patch(json!({ "security": null })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let wire: Value = parse_json(resp).await;
        assert!(wire.get("security").is_none(), "absent when unset: {wire}");
        assert_eq!(stored().await, None);

        // Persisted: set it again, close the store, open it afresh.
        let resp = patch(json!({ "security": false })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        drop(state);
        let reopened = hc_state::StateStore::open(&state_db, &history_db)
            .await
            .expect("state store reopens");
        let device = reopened.get_device("door_1").await.unwrap().unwrap();
        assert_eq!(device.security, Some(false));
    }

    #[tokio::test]
    async fn update_device_round_trips_status_icon() {
        let state = mk_state().await;
        seed_device(&state, "lamp_1", Some("Living Room")).await;

        let resp = update_device(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            DeviceIdPath("lamp_1".to_string()),
            Json(json!({ "status_icon": "lightbulb" })),
        )
        .await
        .into_response();

        assert_eq!(resp.status(), StatusCode::OK);
        let updated: DeviceState = parse_json(resp).await;
        assert_eq!(updated.status_icon.as_deref(), Some("lightbulb"));

        let stored = state
            .store
            .get_device("lamp_1")
            .await
            .expect("load lamp_1")
            .expect("lamp_1 exists");
        assert_eq!(stored.status_icon.as_deref(), Some("lightbulb"));

        let clear_resp = update_device(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            DeviceIdPath("lamp_1".to_string()),
            Json(json!({ "status_icon": null })),
        )
        .await
        .into_response();

        assert_eq!(clear_resp.status(), StatusCode::OK);
        let cleared: DeviceState = parse_json(clear_resp).await;
        assert_eq!(cleared.status_icon, None);

        let stored_cleared = state
            .store
            .get_device("lamp_1")
            .await
            .expect("reload lamp_1")
            .expect("lamp_1 still exists");
        assert_eq!(stored_cleared.status_icon, None);
    }

    #[tokio::test]
    async fn set_area_devices_reconciles_membership() {
        let state = mk_state().await;
        seed_device(&state, "d1", Some("Kitchen")).await;
        seed_device(&state, "d2", Some("Kitchen")).await;
        seed_device(&state, "d3", Some("Office")).await;
        let kitchen_id = room_id(&state, "kitchen").await;

        let resp = set_area_devices(
            State(state.clone()),
            AreasWrite(whitelist_claims()),
            Path(kitchen_id),
            Json(vec!["d3".to_string()]),
        )
        .await
        .into_response();

        assert_eq!(resp.status(), StatusCode::OK);
        let d1 = state
            .store
            .get_device("d1")
            .await
            .expect("load d1")
            .expect("d1 exists");
        let d2 = state
            .store
            .get_device("d2")
            .await
            .expect("load d2")
            .expect("d2 exists");
        let d3 = state
            .store
            .get_device("d3")
            .await
            .expect("load d3")
            .expect("d3 exists");

        // Assigning a device to a room is a *user* action, so it writes the
        // override — the same contract as PATCH /devices. Writing the
        // plugin-owned `area` here meant the next registration silently
        // reverted the assignment.
        assert_eq!(d1.effective_area(), None);
        assert_eq!(d2.effective_area(), None);
        assert_eq!(d3.effective_area(), Some("kitchen"));
        assert_eq!(d3.area_override.as_deref(), Some("kitchen"));
        // The plugin's own value is left untouched — it belongs to the plugin.
        assert_eq!(d3.area.as_deref(), Some("Office"));
    }

    #[tokio::test]
    async fn set_area_devices_can_assign_declared_empty_area() {
        let state = mk_state().await;
        seed_device(&state, "d1", None).await;

        let office = Area {
            id: Uuid::new_v4(),
            name: "office".to_string(),
            slug: "office".to_string(),
            aliases: vec![],
            named_by: hc_types::device::RoomNamedBy::Person,
            device_ids: vec![],
        };
        state
            .store
            .upsert_area(&office)
            .await
            .expect("declare area");

        let resp = set_area_devices(
            State(state.clone()),
            AreasWrite(whitelist_claims()),
            Path(office.id),
            Json(vec!["d1".to_string()]),
        )
        .await
        .into_response();

        assert_eq!(resp.status(), StatusCode::OK);
        let updated: Area = parse_json(resp).await;
        assert_eq!(updated.name, "office");
        assert_eq!(updated.device_ids, vec!["d1".to_string()]);

        let d1 = state
            .store
            .get_device("d1")
            .await
            .expect("load d1")
            .expect("d1 exists");
        assert_eq!(d1.effective_area(), Some("office"));
        assert_eq!(d1.area_override.as_deref(), Some("office"));
    }

    /// A timer made with a length and repeat keeps them: they were dropped,
    /// and a start without its own length then had none.
    #[tokio::test]
    async fn a_new_timer_keeps_its_length_and_repeat() {
        let state = mk_state().await;
        let made = |config: serde_json::Value, name: &str| CreateGlueBody {
            glue_type: "timer".into(),
            id: format!("core.timer_{name}"),
            name: name.into(),
            config: config.as_object().cloned().unwrap_or_default(),
        };
        let resp = create_glue(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            Json(made(json!({ "duration_secs": 300, "repeat": true }), "tea")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let tea = state
            .store
            .get_device("core.timer_tea")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tea.attributes["duration_secs"], json!(300));
        assert_eq!(tea.attributes["default_secs"], json!(300));
        assert_eq!(tea.attributes["repeat"], json!(true));

        // Without them, as before.
        let resp = create_glue(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            Json(made(json!({}), "egg")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let egg = state
            .store
            .get_device("core.timer_egg")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(egg.attributes["duration_secs"], json!(0));
        assert_eq!(egg.attributes["repeat"], json!(false));
        assert!(!egg.attributes.contains_key("default_secs"));

        // A length that isn't whole seconds is refused, not stored.
        let resp = create_glue(
            State(state.clone()),
            DevicesWrite(whitelist_claims()),
            Json(made(json!({ "duration_secs": "5 min" }), "bad")),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(state
            .store
            .get_device("core.timer_bad")
            .await
            .unwrap()
            .is_none());
    }

    /// `/automations/vocabulary` must not be swallowed by `/automations/:id`.
    ///
    /// It very nearly is. Against a core that does NOT have this route, the path
    /// falls through to `/automations/:id`, fails to parse "vocabulary" as a
    /// Uuid, and answers 400 — not 404. (That is what a live older core actually
    /// does, and it is why the client treats *any* failure as "could not ask"
    /// rather than looking for a 404.)
    ///
    /// So the static route winning here is load-bearing, not incidental: get it
    /// wrong and the endpoint is dead on arrival while every test that calls the
    /// handler directly still passes.
    #[tokio::test]
    async fn the_vocabulary_route_is_not_shadowed_by_the_id_route() {
        use tower::ServiceExt;

        let state = mk_state().await;
        let app = crate::router(state, None);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/automations/vocabulary")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Unauthenticated here, so 200 or 401 — either proves the route matched.
        // A 400 would mean `:id` swallowed it and tried to parse a Uuid.
        assert_ne!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "/automations/vocabulary was swallowed by /automations/{{id}}"
        );
        assert_ne!(
            response.status(),
            StatusCode::NOT_FOUND,
            "/automations/vocabulary is not routed at all"
        );
    }
}

#[cfg(test)]
mod event_stream_tests {
    use super::*;
    use crate::ws::{authenticate_ws, snapshot, EventStreamQuery};
    use hc_auth::{Actor, Claims, JwtService, Role};
    use hc_types::device::DeviceState;
    use std::net::IpAddr;

    async fn state_with_whitelist() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let store = hc_state::StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let jwt = JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24);
        let mut state = AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            jwt,
        ));
        state.whitelist = std::sync::Arc::new(vec!["192.168.1.200/32".parse().unwrap()]);
        (dir, state)
    }

    const UI_SERVER: &str = "192.168.1.200";

    /// A UI server on a whitelisted address passes the stream through for
    /// its signed-in people. Each must be streamed as who they are — as their
    /// REST calls already are — not as the address's admin.
    #[tokio::test]
    async fn a_token_wins_over_the_whitelist() {
        let (_dir, state) = state_with_whitelist().await;
        let user = hc_auth::user::User {
            id: Uuid::new_v4(),
            username: "kid".into(),
            password_hash: String::new(),
            role: Role::User,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        state.store.create_user(&user).await.unwrap();
        let token = state
            .jwt
            .issue(&user.id.to_string(), &user.username, Role::User, 0)
            .unwrap();
        let ip: IpAddr = UI_SERVER.parse().unwrap();

        let query = EventStreamQuery {
            token: Some(token),
            ..Default::default()
        };
        let claims = authenticate_ws(&query, &state, ip).await.unwrap();
        assert_eq!(claims.sub, "kid");
        assert_eq!(claims.role, Role::User);

        // No token at all is still the whitelist's, as before.
        let anonymous = authenticate_ws(&EventStreamQuery::default(), &state, ip)
            .await
            .unwrap();
        assert_eq!(anonymous.sub, "whitelist");

        // And a bad token is refused, not quietly upgraded to admin.
        let forged = EventStreamQuery {
            token: Some("not.a.jwt".into()),
            ..Default::default()
        };
        assert!(authenticate_ws(&forged, &state, ip).await.is_err());
    }

    /// The house on connect: devices with their schemas, rooms with their
    /// devices, scenes — each only for a caller who may read it.
    #[tokio::test]
    async fn a_snapshot_holds_what_the_caller_may_read() {
        let (_dir, state) = state_with_whitelist().await;
        let mut lamp = DeviceState::new("lamp", "Lamp", "plugin.test");
        lamp.area = Some("den".into());
        state.store.upsert_device(&lamp).await.unwrap();
        rooms::migrate(&state.store).await.unwrap();

        let frame = snapshot(&state, &crate::auth_middleware::whitelist_claims())
            .await
            .unwrap();
        assert_eq!(frame["type"], "snapshot");
        assert_eq!(frame["devices"][0]["device_id"], "lamp");
        assert!(frame["devices"][0].get("schema").is_some());
        assert_eq!(frame["rooms"][0]["name"], "Den");
        assert_eq!(frame["rooms"][0]["device_ids"][0], "lamp");
        assert_eq!(frame["scenes"], json!([]));

        // A key that may read devices and nothing else.
        let key = Claims {
            sub: "panel".into(),
            uid: Uuid::new_v4().to_string(),
            exp: u64::MAX,
            role: Role::Admin,
            scopes: vec!["devices:read".into()],
            actor: Some(Actor::ApiKey {
                id: Uuid::new_v4(),
                owner_uid: Uuid::new_v4(),
                label: "panel".into(),
            }),
            tv: 0,
            sid: None,
        };
        let frame = snapshot(&state, &key).await.unwrap();
        assert!(frame.get("devices").is_some());
        assert!(frame.get("rooms").is_none(), "left out, not sent empty");
        assert!(frame.get("scenes").is_none());
    }
}

#[cfg(test)]
mod temperature_unit_tests {
    //! The household temperature unit: anyone signed in reads it, only an
    //! admin changes it, and a change lands in homecore.toml.
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use hc_auth::{Role, User};
    use hc_types::temperature::TemperatureUnit;
    use tower::ServiceExt;
    use uuid::Uuid;

    async fn call(
        app: &axum::Router,
        method: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri("/api/v1/system/temperature-unit")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from((
                [10, 9, 8, 7],
                1234,
            ))));
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn anyone_reads_it_and_only_an_admin_changes_it() {
        let base = std::env::temp_dir().join(format!("hc_api_unit_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let config = base.join("homecore.toml");
        std::fs::write(&config, "[location]\nlatitude = 1.0\nlongitude = 2.0\n").unwrap();
        let store = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let mut people = Vec::new();
        for (name, role) in [("ada", Role::Admin), ("kid", Role::HouseholdMember)] {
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
            people.push(u);
        }
        const SECRET: &[u8] = b"unit-test-secret-32-bytes-minimum!";
        let jwt = hc_auth::JwtService::new_hs256(SECRET, 24);
        let token = |u: &User| {
            jwt.issue(&u.id.to_string(), &u.username, u.role, u.token_version)
                .unwrap()
        };
        let state = crate::AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(SECRET, 24),
        ))
        .with_homecore_config_path(config.clone());
        let app = crate::router(state, None);
        let (admin, kid) = (token(&people[0]), token(&people[1]));

        let (st, body) = call(&app, "GET", &kid, Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["temperature_unit"], json!("°C"));
        assert_eq!(body["chosen"], json!(false));

        let (st, _) = call(&app, "PUT", &kid, json!({"temperature_unit": "°F"})).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _) = call(&app, "PUT", &admin, json!({"temperature_unit": "K"})).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

        let (st, body) = call(&app, "PUT", &admin, json!({"temperature_unit": "F"})).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["temperature_unit"], json!("°F"));
        assert_eq!(body["chosen"], json!(true));
        assert_eq!(
            hc_core::household::temperature_unit(),
            TemperatureUnit::Fahrenheit
        );
        let written = std::fs::read_to_string(&config).unwrap();
        assert!(written.contains("temperature_unit = \"°F\""), "{written}");
        assert!(written.contains("latitude = 1.0"), "{written}");

        let (_, body) = call(&app, "GET", &kid, Value::Null).await;
        assert_eq!(body["temperature_unit"], json!("°F"));

        // Back to unset: the line leaves homecore.toml.
        let (st, body) = call(&app, "PUT", &admin, json!({"temperature_unit": null})).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["chosen"], json!(false));
        let written = std::fs::read_to_string(&config).unwrap();
        assert!(!written.contains("temperature_unit"), "{written}");
        hc_core::household::set_temperature_unit(None);
    }
}

#[cfg(test)]
mod command_device_tests {
    //! `PATCH /devices/{id}/state`: a known device answers 202 with the
    //! correlation id its events carry; an unknown one answers 404.
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use hc_auth::{Role, User};
    use tower::ServiceExt;
    use uuid::Uuid;

    /// Room lights, alert actions, scenes and rotations go through
    /// `publish_device_command` or `track_command`: their commands are held
    /// for confirmation too, under their own source.
    #[tokio::test]
    async fn every_way_of_commanding_a_device_is_held_for_confirmation() {
        let base = std::env::temp_dir().join(format!("hc_api_track_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        for (id, plugin) in [("test.lamp", "plugin.test")] {
            let mut d = hc_types::device::DeviceState::new(id, "x", plugin);
            d.attributes.insert("on".into(), json!(false));
            store.upsert_device(&d).await.unwrap();
        }
        let alerts = hc_core::alerts::AlertsHandle::new();
        let s = crate::AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(b"unit-test-secret-32-bytes-minimum!", 24),
        ))
        .with_alerts(alerts.clone());
        for source in ["room_lights", "alert"] {
            publish_device_command(
                &s,
                "test.lamp",
                json!({"on": true}),
                DeviceChange::homecore(source),
            )
            .await
            .unwrap();
        }
        assert_eq!(alerts.commands().pending_count(), 2);
        // Not one that leaves the device as it is, to a plugin never heard
        // answering: nothing would report it.
        publish_device_command(
            &s,
            "test.lamp",
            json!({"on": false}),
            DeviceChange::homecore("api"),
        )
        .await
        .unwrap();
        assert_eq!(alerts.commands().pending_count(), 2);
    }

    #[tokio::test]
    async fn a_command_says_what_to_follow_and_an_unknown_device_is_404() {
        let base = std::env::temp_dir().join(format!("hc_api_cmd_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let u = User {
            id: Uuid::new_v4(),
            username: "ada".into(),
            password_hash: hc_auth::hash_pin("correct horse").unwrap(),
            role: Role::Admin,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        store.create_user(&u).await.unwrap();
        let mut desk = hc_types::device::DeviceState::new("test.light_desk", "Desk", "plugin.test");
        desk.attributes.insert("on".into(), json!(false));
        store.upsert_device(&desk).await.unwrap();
        const SECRET: &[u8] = b"unit-test-secret-32-bytes-minimum!";
        let token = hc_auth::JwtService::new_hs256(SECRET, 24)
            .issue(&u.id.to_string(), &u.username, u.role, 0)
            .unwrap();
        let alerts = hc_core::alerts::AlertsHandle::new();
        let state = crate::AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(SECRET, 24),
        ))
        .with_alerts(alerts.clone());
        let app = crate::router(state, None);

        let call = |device: &str| {
            let mut req = Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/devices/{device}/state"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"on": true}).to_string()))
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(std::net::SocketAddr::from((
                    [10, 9, 8, 7],
                    1234,
                ))));
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };

        let (st, body) = call("test.light_desk").await;
        assert_eq!(st, StatusCode::ACCEPTED);
        assert_eq!(body["status"], json!("accepted"));
        let cid = body["correlation_id"].as_str().expect("a correlation id");
        assert!(Uuid::parse_str(cid).is_ok(), "{cid}");
        // Its plugin is well: no warning, and the command is held to see it work.
        assert!(body.get("warning").is_none(), "{body}");
        assert_eq!(alerts.commands().pending_count(), 1);

        // Its plugin keeps being knocked off: still 202, with a warning.
        let now = chrono::Utc::now();
        alerts.set_knocked(std::collections::BTreeMap::from([(
            "plugin.test".to_string(),
            hc_core::plugin_health::Knocked {
                count: 50,
                first: now - chrono::Duration::seconds(60),
                last: now,
            },
        )]));
        let (st, body) = call("test.light_desk").await;
        assert_eq!(st, StatusCode::ACCEPTED);
        let warning = body["warning"].as_str().expect("a warning");
        assert!(warning.starts_with("sent, but"), "{warning}");
        assert!(warning.contains("can't act on it"), "{warning}");

        let (st, body) = call("test.light_dsek").await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert!(body["error"].as_str().unwrap().contains("test.light_dsek"));

        // Not a device id at all: 400, saying what one is.
        let (st, body) = call("light_desk").await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("<instance>.<local id>"));
    }
}

/// A plugin as listed, with its `health`: whether it can do its job, as core
/// works it out — see `hc_core::plugin_health`. "ok" with no problems when
/// core has no alerts engine (tests).
fn with_health(s: &AppState, plugin_id: &str, mut v: serde_json::Value) -> serde_json::Value {
    let health = s
        .alerts
        .as_ref()
        .map(|a| a.plugin_health(plugin_id))
        .unwrap_or_else(hc_core::plugin_health::PluginHealth::ok);
    if let Some(o) = v.as_object_mut() {
        o.insert("health".into(), json!(health));
        if let Some(i) = s
            .alerts
            .as_ref()
            .and_then(|a| a.plugin_instances(plugin_id))
        {
            o.insert("instance".into(), instance_json(&i));
        }
    }
    v
}

/// `instance` on a plugin (core 0.1.133): who sent its latest heartbeat and
/// how its connection has gone (`instance_id`, `pid`, `connects`, `replaced`,
/// `dropped_commands`, `diagnostics`, each only when the plugin sends it), and
/// every copy heard from in the last 10 minutes, under `copies`; and
/// (core 0.3.11) the instance ids of those running at the same time, under
/// `together`: empty unless two or more overlap. A restart's old copy is in
/// `copies` for a while but never in `together`.
pub(crate) fn instance_json(i: &hc_core::plugin_identity::Instances) -> serde_json::Value {
    let mut v = json!(i.latest);
    if let Some(o) = v.as_object_mut() {
        o.insert("last_heartbeat_at".into(), json!(i.last_heartbeat));
        o.insert("copies".into(), json!(i.seen.values().collect::<Vec<_>>()));
        let together: Vec<&str> = i
            .running_together(chrono::Utc::now())
            .iter()
            .map(|s| s.instance_id.as_str())
            .collect();
        o.insert("together".into(), json!(together));
    }
    v
}

#[cfg(test)]
mod instance_tests {
    use super::*;

    #[test]
    fn a_plugins_instance_shows_its_heartbeat_fields_and_copies() {
        let mut i = hc_core::plugin_identity::Instances::default();
        let at = chrono::Utc::now();
        i.beat(
            &hc_types::plugin_instance::PluginInstance {
                instance_id: Some("a1b2".into()),
                pid: Some(42),
                connects: Some(1),
                replaced: Some(0),
                dropped_commands: Some(3),
                diagnostics: Some(json!({"event_stream": "up"})),
            },
            at,
        );
        let v = instance_json(&i);
        assert_eq!(v["instance_id"], "a1b2");
        assert_eq!(v["pid"], 42);
        assert_eq!(v["dropped_commands"], 3);
        assert_eq!(v["diagnostics"]["event_stream"], "up");
        assert_eq!(v["copies"][0]["instance_id"], "a1b2");
        assert_eq!(v["copies"][0]["pid"], 42);
        assert_eq!(v["together"], json!([]));
        assert!(v["last_heartbeat_at"].is_string());
        // An old plugin's heartbeat: no fields, nothing invented.
        let mut old = hc_core::plugin_identity::Instances::default();
        old.beat(&Default::default(), at);
        let v = instance_json(&old);
        assert!(v.get("instance_id").is_none());
        assert_eq!(v["copies"], json!([]));
    }

    /// A restart: the old copy stops before the new one starts. Both are
    /// copies heard lately, but they never ran together.
    #[test]
    fn a_restart_is_not_two_copies_running_together() {
        let mut i = hc_core::plugin_identity::Instances::default();
        let beat = |id: &str| hc_types::plugin_instance::PluginInstance {
            instance_id: Some(id.into()),
            ..Default::default()
        };
        let now = chrono::Utc::now();
        let t = |s: i64| now - chrono::Duration::seconds(s);
        i.beat(&beat("old"), t(120));
        i.beat(&beat("old"), t(90));
        i.beat(&beat("new"), t(60));
        i.beat(&beat("new"), t(30));
        i.beat(&beat("new"), now);
        let v = instance_json(&i);
        assert_eq!(v["copies"].as_array().unwrap().len(), 2);
        assert_eq!(v["together"], json!([]));
        // Both beating through the same stretch: running together.
        i.beat(&beat("old"), now);
        let v = instance_json(&i);
        assert_eq!(v["together"].as_array().unwrap().len(), 2);
    }
}

#[cfg(test)]
mod system_config_secret_tests {
    //! `GET /system/config` masks homecore.toml's secrets, and each way of
    //! saving puts the stored value back where the mask came back unchanged.
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use hc_auth::{Role, User};
    use tower::ServiceExt;
    use uuid::Uuid;

    const CONFIG: &str = r#"[auth]
jwt_secret = "the-real-signing-key"

[location]
latitude = 1.0
longitude = 2.0

[[notify.channels]]
name = "phone"
type = "pushover"
api_token = "PUSH-TOKEN"
user_key = "PUSH-USER"
"#;

    async fn call(
        app: &axum::Router,
        method: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri("/api/v1/system/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from((
                [10, 9, 8, 7],
                1234,
            ))));
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn setup() -> (std::path::PathBuf, axum::Router, String) {
        let base = std::env::temp_dir().join(format!("hc_api_cfg_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let config = base.join("homecore.toml");
        std::fs::write(&config, CONFIG).unwrap();
        let store = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let ada = User {
            id: Uuid::new_v4(),
            username: "ada".into(),
            password_hash: hc_auth::hash_pin("correct horse").unwrap(),
            role: Role::Admin,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        store.create_user(&ada).await.unwrap();
        const SECRET: &[u8] = b"unit-test-secret-32-bytes-minimum!";
        let token = hc_auth::JwtService::new_hs256(SECRET, 24)
            .issue(&ada.id.to_string(), &ada.username, ada.role, 0)
            .unwrap();
        let state = crate::AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(SECRET, 24),
        ))
        .with_homecore_config_path(config.clone());
        (config, crate::router(state, None), token)
    }

    #[tokio::test]
    async fn secrets_are_masked_and_every_save_keeps_them() {
        let (config, app, admin) = setup().await;

        let (st, body) = call(&app, "GET", &admin, Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        let raw = body["raw"].as_str().unwrap().to_string();
        let text = body.to_string();
        for secret in ["the-real-signing-key", "PUSH-TOKEN", "PUSH-USER"] {
            assert!(!text.contains(secret), "{secret} went out: {text}");
        }
        assert_eq!(body["parsed"]["auth"]["jwt_secret"], json!(REDACTED_SECRET));
        assert_eq!(body["parsed"]["location"]["latitude"], json!(1.0));

        // The raw editor: masked text saved back, with one real change.
        let edited = raw.replace("latitude = 1.0", "latitude = 3.0");
        let (st, body) = call(&app, "PUT", &admin, json!({ "raw": edited })).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(!body.to_string().contains("the-real-signing-key"));
        let written = std::fs::read_to_string(&config).unwrap();
        assert!(
            written.contains("jwt_secret = \"the-real-signing-key\""),
            "{written}"
        );
        assert!(written.contains("api_token = \"PUSH-TOKEN\""), "{written}");
        assert!(written.contains("latitude = 3.0"), "{written}");

        // A form section: the masked value is one not being changed.
        let patch = json!({ "patch": { "auth": { "jwt_secret": REDACTED_SECRET },
                                       "location": { "longitude": 4.0 } } });
        let (st, body) = call(&app, "PUT", &admin, patch).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let written = std::fs::read_to_string(&config).unwrap();
        assert!(
            written.contains("jwt_secret = \"the-real-signing-key\""),
            "{written}"
        );
        assert!(written.contains("longitude = 4.0"), "{written}");

        // The notifications screen: channels echoed back masked.
        let aot = json!({ "array_of_tables": { "section": "notify.channels", "items": [
            { "name": "phone", "type": "pushover", "api_token": REDACTED_SECRET, "user_key": REDACTED_SECRET }
        ] } });
        let (st, body) = call(&app, "PUT", &admin, aot).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let written = std::fs::read_to_string(&config).unwrap();
        assert!(
            written.contains("PUSH-TOKEN") && written.contains("PUSH-USER"),
            "{written}"
        );
    }

    /// A mask with no stored value behind it is refused, never written as
    /// the secret itself.
    #[tokio::test]
    async fn a_mask_with_nothing_behind_it_is_refused() {
        let (config, app, admin) = setup().await;
        let raw = format!("{CONFIG}\n[influx]\ntoken = \"{REDACTED_SECRET}\"\n");
        let (st, body) = call(&app, "PUT", &admin, json!({ "raw": raw })).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), CONFIG);
    }
}

#[cfg(test)]
mod system_status_tests {
    use super::*;

    async fn state() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let store = hc_state::StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let jwt = hc_auth::JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24);
        let state = AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            jwt,
        ));
        (dir, state)
    }

    async fn status(s: AppState) -> Value {
        let res = system_status(State(s)).await.into_response();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Anyone signed in learns how far back history goes, so an app can say
    /// why an older chart is empty.
    #[tokio::test]
    async fn status_says_how_long_history_is_kept() {
        let (_dir, s) = state().await;
        assert_eq!(status(s.clone()).await["history_retention_days"], json!(30));
        let s = s.with_history_retention_days(0);
        assert_eq!(status(s.clone()).await["history_retention_days"], json!(0));
        let s = s.with_history_retention_days(7);
        assert_eq!(status(s).await["history_retention_days"], json!(7));
    }
}

#[cfg(test)]
mod hold_rules_tests {
    use super::*;
    use std::sync::Arc;

    fn rule(id: Uuid, name: &str) -> Rule {
        serde_json::from_value(json!({
            "id": id, "name": name, "enabled": true, "priority": 0,
            "trigger": "ManualTrigger", "conditions": [], "actions": []
        }))
        .expect("a rule")
    }

    /// The watcher can load a rule the API just wrote before the API gets
    /// to it (the write's last sync to disk outlasting the watcher's 200 ms
    /// wait). The API's copy then replaces the watcher's: held twice, the
    /// rule ran twice on every trigger until homeCore restarted.
    #[tokio::test]
    async fn a_rule_the_watcher_loaded_first_is_held_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = hc_state::StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let id = Uuid::new_v4();
        let loaded = rule(id, "Garage close");
        let source = Arc::new(hc_core::RuleSet::new(vec![loaded.clone()]));
        let live = Arc::new(hc_core::RuleSet::new(vec![loaded.clone()]));
        let s = AppState::new(crate::AppStateParams {
            source_rules_handle: Some(Arc::clone(&source)),
            rules_handle: Some(Arc::clone(&live)),
            ..crate::AppStateParams::new(
                store,
                hc_core::EventBus::new(16),
                hc_auth::JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24),
            )
        });

        let other = rule(Uuid::new_v4(), "Another");
        hold_rules(&s, &[loaded.clone(), other.clone()], vec![loaded, other]).await;

        for list in [&source, &live] {
            let ids: Vec<Uuid> = list.read().await.iter().map(|r| r.id).collect();
            assert_eq!(ids.iter().filter(|i| **i == id).count(), 1, "{ids:?}");
            assert_eq!(ids.len(), 2, "{ids:?}");
        }
    }
}

#[cfg(test)]
mod install_tests {
    use super::*;
    use std::sync::Arc;

    fn admin() -> hc_auth::Claims {
        let uid = Uuid::new_v4();
        hc_auth::Claims {
            sub: "kim".into(),
            uid: uid.to_string(),
            exp: u64::MAX,
            role: hc_auth::Role::Admin,
            scopes: hc_auth::Role::Admin.scopes(),
            actor: Some(hc_auth::Actor::User {
                uid,
                username: "kim".into(),
            }),
            tv: 0,
            sid: None,
        }
    }

    async fn state(root: &std::path::Path) -> AppState {
        let store = hc_state::StateStore::open(
            root.join("state.redb").to_str().unwrap(),
            root.join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let config_plugins_dir = root.join("config").join("plugins");
        AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24),
        ))
        .with_managed_plugins(Arc::new(crate::ManagedPluginStore::load(
            config_plugins_dir.clone(),
        )))
        .with_plugin_install(Arc::new(crate::plugin_install::InstallContext {
            plugins_dir: root.join("plugins"),
            config_plugins_dir,
            broker_host: "127.0.0.1".into(),
            broker_port: 1883,
            listed_topics: Vec::new(),
        }))
    }

    /// A package with a binary large enough that installing it takes a while.
    fn archive(dir: &std::path::Path) -> std::path::PathBuf {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("plugin.toml"),
            "id = \"plugin.demo\"\nname = \"Demo\"\nversion = \"1.0.0\"\nbinary = \"hc-demo\"\n",
        )
        .unwrap();
        let bytes: Vec<u8> = (0..4_000_000u32)
            .map(|i| i.wrapping_mul(2_654_435_761) as u8)
            .collect();
        std::fs::write(src.join("hc-demo"), bytes).unwrap();
        let archive = dir.join("demo.tar.zst");
        let f = std::fs::File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(f, 0).unwrap());
        for name in ["plugin.toml", "hc-demo"] {
            tar.append_path_with_name(src.join(name), name).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        archive
    }

    async fn install(s: &AppState, body: Value) -> (StatusCode, Value) {
        let res = install_plugin(State(s.clone()), PluginsWrite(admin()), Json(body))
            .await
            .into_response();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// "Add another" twice at once makes two copies, not one copy installed
    /// twice: each install chose its id from what was there before either
    /// had written anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_copies_added_at_once_are_two_copies() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let path = archive.to_string_lossy().into_owned();
        for round in 0..5 {
            let root = dir.path().join(format!("home-{round}"));
            std::fs::create_dir_all(&root).unwrap();
            let s = state(&root).await;
            let (st, body) = install(&s, json!({ "path": path })).await;
            assert_eq!(st, StatusCode::OK, "{body}");

            let another = json!({ "path": path, "new_instance": true });
            let ((a, ab), (b, bb)) =
                tokio::join!(install(&s, another.clone()), install(&s, another));
            assert_eq!((a, b), (StatusCode::OK, StatusCode::OK), "{ab} {bb}");
            assert_ne!(ab["installed"], bb["installed"], "round {round}: {ab} {bb}");
            assert_eq!(s.managed_plugins.as_ref().unwrap().records().len(), 3);
        }
    }

    /// A package whose topic branch a plugin in homecore.toml already has
    /// is refused, as the broker would never give it the branch.
    #[tokio::test]
    async fn a_branch_listed_in_homecore_toml_is_not_given_to_an_install() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("plugin.toml"),
            "id = \"plugin.esp\"\nname = \"Esp\"\nversion = \"1.0.0\"\nbinary = \"hc-esp\"\ntopics = [\"espresense\"]\n",
        )
        .unwrap();
        std::fs::write(src.join("hc-esp"), b"binary").unwrap();
        let archive = dir.path().join("esp.tar.zst");
        let f = std::fs::File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(f, 0).unwrap());
        for name in ["plugin.toml", "hc-esp"] {
            tar.append_path_with_name(src.join(name), name).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        let path = archive.to_string_lossy().into_owned();

        let root = dir.path().join("home");
        std::fs::create_dir_all(&root).unwrap();
        let mut s = state(&root).await;
        let mut ctx = (**s.plugin_install.as_ref().unwrap()).clone();
        ctx.listed_topics = vec![("plugin.by-hand".into(), vec!["espresense".into()])];
        s.plugin_install = Some(Arc::new(ctx));
        let (st, body) = install(&s, json!({ "path": path })).await;
        assert_ne!(st, StatusCode::OK, "{body}");
        assert!(body.to_string().contains("plugin.by-hand"), "{body}");

        let root = dir.path().join("home-2");
        std::fs::create_dir_all(&root).unwrap();
        let s = state(&root).await;
        let (st, body) = install(&s, json!({ "path": path })).await;
        assert_eq!(st, StatusCode::OK, "{body}");

        // A second copy is not refused for the first's branch: it has its
        // own, marked as its id is, and a third its own again.
        for (n, branch) in [(2, "espresense-2"), (3, "espresense-3")] {
            let (st, body) = install(&s, json!({ "path": path, "new_instance": true })).await;
            assert_eq!(st, StatusCode::OK, "{body}");
            let id = format!("plugin.esp-{n}");
            assert_eq!(body["installed"], json!(id), "{body}");
            let records = s.managed_plugins.as_ref().unwrap().records();
            let copy = records.iter().find(|r| r.id == id).unwrap();
            assert_eq!(copy.topics, vec![branch.to_string()]);
        }
        let records = s.managed_plugins.as_ref().unwrap().records();
        let first = records.iter().find(|r| r.id == "plugin.esp").unwrap();
        assert_eq!(first.topics, vec!["espresense".to_string()]);
    }
}

#[cfg(test)]
mod bridge_edge_tests {
    //! Where a removal meets the broker: what a removed plugin leaves behind.
    use super::*;

    fn admin() -> hc_auth::Claims {
        let uid = Uuid::new_v4();
        hc_auth::Claims {
            sub: "kim".into(),
            uid: uid.to_string(),
            exp: u64::MAX,
            role: hc_auth::Role::Admin,
            scopes: hc_auth::Role::Admin.scopes(),
            actor: Some(hc_auth::Actor::User {
                uid,
                username: "kim".into(),
            }),
            tv: 0,
            sid: None,
        }
    }

    async fn store(root: &std::path::Path) -> hc_state::StateStore {
        hc_state::StateStore::open(
            root.join("state.redb").to_str().unwrap(),
            root.join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap()
    }

    fn jwt() -> hc_auth::JwtService {
        hc_auth::JwtService::new_hs256(b"unit-test-secret-32-bytes-minimum!", 24)
    }

    /// A broker on `listener` that CONNACKs one client and returns every
    /// retained PUBLISH it hears within `window`, by topic.
    async fn retained_heard(
        listener: tokio::net::TcpListener,
        window: std::time::Duration,
    ) -> Vec<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        async fn packet(sock: &mut tokio::net::TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
            let first = sock.read_u8().await?;
            let (mut len, mut shift) = (0usize, 0);
            loop {
                let b = sock.read_u8().await?;
                len |= ((b & 0x7f) as usize) << shift;
                if b & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            let mut body = vec![0; len];
            sock.read_exact(&mut body).await?;
            Ok((first, body))
        }
        let (mut sock, _) = listener.accept().await.unwrap();
        assert_eq!(packet(&mut sock).await.unwrap().0 >> 4, 1, "CONNECT");
        sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        // Up to `window` for the first retained message (the test sets up its
        // store meanwhile, slowly on a loaded machine), then until a second
        // goes by with none.
        let mut heard = Vec::new();
        loop {
            let wait = if heard.is_empty() {
                window
            } else {
                std::time::Duration::from_secs(1)
            };
            let Ok(Ok((first, body))) = tokio::time::timeout(wait, packet(&mut sock)).await else {
                break;
            };
            if first >> 4 == 3 {
                let len = u16::from_be_bytes([body[0], body[1]]) as usize;
                let topic = String::from_utf8(body[2..2 + len].to_vec()).unwrap();
                if (first >> 1) & 3 > 0 {
                    let at = 2 + len;
                    let _ = sock.write_all(&[0x40, 0x02, body[at], body[at + 1]]).await;
                }
                if first & 1 == 1 {
                    heard.push(topic);
                }
            }
        }
        heard
    }

    /// Uninstalling a plugin keeps its devices out, so a plugin still
    /// running for a moment after its Stop can't report them back; installing
    /// it again brings them back, but not one a person removed by hand.
    #[tokio::test]
    async fn uninstalled_devices_stay_out_until_the_plugin_is_installed_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path()).await;
        for id in ["hue.lamp", "hue.early", "hue.gone"] {
            store
                .upsert_device(&DeviceState::new(id, id, "plugin.hue"))
                .await
                .unwrap();
        }
        let s = AppState::new(crate::AppStateParams::new(
            store.clone(),
            hc_core::EventBus::new(64),
            jwt(),
        ));
        // Removed by hand before the uninstall.
        let r = delete_device(
            State(s.clone()),
            DevicesWrite(admin()),
            DeviceIdPath("hue.gone".into()),
            Query(Default::default()),
        )
        .await
        .into_response();
        assert_eq!(r.status(), StatusCode::OK);
        let r = deregister_plugin(
            State(s.clone()),
            PluginsWrite(admin()),
            Path("plugin.hue".into()),
            Query(UninstallQuery::default()),
        )
        .await
        .into_response();
        assert_eq!(r.status(), StatusCode::OK);
        for id in ["hue.lamp", "hue.early", "hue.gone"] {
            assert!(store.is_forgotten(id).await.unwrap(), "{id} not kept out");
        }
        let f = store.list_forgotten().await.unwrap();
        assert!(f.iter().any(|f| f.device_id == "hue.lamp" && f.uninstalled));
        assert!(f
            .iter()
            .any(|f| f.device_id == "hue.gone" && !f.uninstalled));

        // Another plugin's install brings back nothing of this one's.
        bring_back_uninstalled(&s, "plugin.wled").await;
        assert!(store.is_forgotten("hue.lamp").await.unwrap());
        bring_back_uninstalled(&s, "plugin.hue").await;
        assert!(!store.is_forgotten("hue.lamp").await.unwrap());
        assert!(!store.is_forgotten("hue.early").await.unwrap());
        assert!(store.is_forgotten("hue.gone").await.unwrap());
    }

    /// Uninstalling a plugin removes its devices, those filed under its
    /// instance before they registered included, and clears what the
    /// broker keeps for them: otherwise a broker that outlives core hands
    /// their state over at the next start and they come back with no plugin.
    #[tokio::test]
    async fn uninstalling_a_plugin_clears_its_devices_retained_topics() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (client, _rx) = hc_mqtt_client::MqttClient::new(hc_mqtt_client::MqttClientConfig {
            broker_port: port,
            client_id: "test.api".into(),
            ..Default::default()
        });
        let handle = client.publish_handle();
        let broker = tokio::spawn(retained_heard(listener, std::time::Duration::from_secs(30)));
        let run = tokio::spawn(client.run());
        handle.wait_connected().await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path()).await;
        for (id, plugin) in [
            ("hue.lamp", "plugin.hue"),
            ("hue.early", "hue"),
            ("hue-2.lamp", "plugin.hue-2"),
            ("wled.strip", "plugin.wled"),
        ] {
            store
                .upsert_device(&DeviceState::new(id, id, plugin))
                .await
                .unwrap();
        }
        let mut params =
            crate::AppStateParams::new(store.clone(), hc_core::EventBus::new(64), jwt());
        params.publish = Some(handle);
        let s = AppState::new(params);
        let r = deregister_plugin(
            State(s),
            PluginsWrite(admin()),
            Path("plugin.hue".into()),
            Query(UninstallQuery::default()),
        )
        .await
        .into_response();
        assert_eq!(r.status(), StatusCode::OK);
        let heard = broker.await.unwrap();
        run.abort();

        let left: Vec<String> = store
            .list_devices()
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.device_id)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        assert_eq!(left, ["hue-2.lamp", "wled.strip"]);
        for id in ["lamp", "early"] {
            for kind in ["state", "availability", "schema", "alerts"] {
                let t = format!("homecore/devices/hue/{id}/{kind}");
                assert!(heard.contains(&t), "{t} not cleared: {heard:?}");
            }
        }
        assert!(
            !heard
                .iter()
                .any(|t| t.contains("hue-2") || t.contains("wled")),
            "{heard:?}"
        );
    }
}

#[cfg(test)]
mod route_tests {
    //! Whole-router checks: which routes exist and how they answer ids.
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use hc_auth::{Role, User};
    use tower::ServiceExt;
    use uuid::Uuid;

    /// A router over a fresh store with one admin, its token, and the state.
    pub(super) async fn app() -> (axum::Router, String, AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = hc_state::StateStore::open(
            &dir.path().join("state.redb").to_string_lossy(),
            &dir.path().join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let u = User {
            id: Uuid::new_v4(),
            username: "ada".into(),
            password_hash: hc_auth::hash_pin("correct horse").unwrap(),
            role: Role::Admin,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        store.create_user(&u).await.unwrap();
        const SECRET: &[u8] = b"unit-test-secret-32-bytes-minimum!";
        let token = hc_auth::JwtService::new_hs256(SECRET, 24)
            .issue(&u.id.to_string(), &u.username, u.role, 0)
            .unwrap();
        let state = AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(SECRET, 24),
        ));
        (crate::router(state.clone(), None), token, state, dir)
    }

    pub(super) async fn call(
        app: &axum::Router,
        token: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from((
                [10, 9, 8, 7],
                1234,
            ))));
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The Matter controller routes are gone: hc-matter does commissioning,
    /// re-interviewing and removing nodes through its own plugin actions.
    /// Even with a `matter.controller` device (which they used to command),
    /// nothing answers them.
    #[tokio::test]
    async fn the_matter_controller_routes_are_gone() {
        let (app, token, s, _dir) = app().await;
        s.store
            .upsert_device(&DeviceState::new(
                "matter.controller",
                "Matter",
                "plugin.matter",
            ))
            .await
            .unwrap();
        for (method, uri) in [
            ("POST", "/api/v1/plugins/matter/commission"),
            ("POST", "/api/v1/plugins/matter/reinterview"),
            ("GET", "/api/v1/plugins/matter/nodes"),
            ("DELETE", "/api/v1/plugins/matter/nodes/1"),
        ] {
            let (st, _) = call(&app, &token, method, uri, Some(json!({}))).await;
            assert!(
                st == StatusCode::NOT_FOUND || st == StatusCode::METHOD_NOT_ALLOWED,
                "{method} {uri}: {st}"
            );
        }
    }

    /// Every route that takes a device id in its path answers a bare one
    /// (no instance) 400 with the shape, the same way; a valid id no device
    /// has stays 404.
    #[tokio::test]
    async fn device_id_routes_refuse_a_bare_id_with_400() {
        let (app, token, _s, _dir) = app().await;
        let routes = [
            ("GET", "/api/v1/devices/{}", None),
            ("PATCH", "/api/v1/devices/{}", Some(json!({"name": "x"}))),
            ("DELETE", "/api/v1/devices/{}", None),
            (
                "PATCH",
                "/api/v1/devices/{}/state",
                Some(json!({"on": true})),
            ),
            ("GET", "/api/v1/devices/{}/history", None),
            ("GET", "/api/v1/devices/{}/schema", None),
            ("GET", "/api/v1/devices/{}/media/art", None),
            ("DELETE", "/api/v1/devices/removed/{}", None),
            ("GET", "/api/v1/mqtt/devices/{}", None),
        ];
        for (method, uri, body) in &routes {
            let (st, b) = call(
                &app,
                &token,
                method,
                &uri.replace("{}", "lamp"),
                body.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{method} {uri}: {b}");
            let msg = b["error"].as_str().unwrap_or_default();
            assert!(msg.contains("<instance>.<local id>"), "{method} {uri}: {b}");
        }
        for (method, uri, body) in &routes {
            // An unknown device simply has no history; the profiles route
            // needs a profiles folder this state has none of.
            if uri.ends_with("/history") || uri.contains("/mqtt/") {
                continue;
            }
            let (st, b) = call(
                &app,
                &token,
                method,
                &uri.replace("{}", "test.nothing"),
                body.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::NOT_FOUND, "{method} {uri}: {b}");
        }
    }

    /// A rule that sets one device, as a person would save it.
    pub(super) fn rule_for(name: &str, device: &str, enabled: bool) -> Rule {
        serde_json::from_value(json!({
            "id": Uuid::new_v4(),
            "name": name,
            "enabled": enabled,
            "priority": 0,
            "tags": [],
            "trigger": "ManualTrigger",
            "actions": [{ "action": { "SetDeviceState": {
                "device_id": device, "state": { "on": true }
            } } }],
        }))
        .unwrap()
    }

    /// The router again, over `rules` as saved and as the engine compiled
    /// them against the store's devices.
    pub(super) async fn with_rules(mut s: AppState, rules: Vec<Rule>) -> (axum::Router, AppState) {
        let compiled = rule_resolver::compile_rules_for_store(&s.store, rules.clone())
            .await
            .unwrap();
        s.source_rules_handle = Some(std::sync::Arc::new(hc_core::RuleSet::new(rules)));
        s.rules_handle = Some(std::sync::Arc::new(hc_core::RuleSet::new(compiled)));
        (crate::router(s.clone(), None), s)
    }

    /// A rule naming a device the house does not have is turned off by the
    /// engine when it is compiled, but the list, the rule itself and the
    /// export all showed it as on with no error: it looked healthy and never
    /// ran.
    #[tokio::test]
    async fn a_rule_the_engine_holds_off_is_shown_with_its_reason() {
        let (_, token, s, _dir) = app().await;
        s.store
            .upsert_device(&DeviceState::new("test.lamp", "Lamp", "plugin.test"))
            .await
            .unwrap();
        let good = rule_for("Good", "test.lamp", true);
        let broken = rule_for("Broken", "test.ghost", true);
        let (app, _s) = with_rules(s, vec![good.clone(), broken.clone()]).await;

        for uri in ["/api/v1/automations", "/api/v1/automations/export"] {
            let (st, body) = call(&app, &token, "GET", uri, None).await;
            assert_eq!(st, StatusCode::OK, "{uri}: {body}");
            let by_name = |name: &str| {
                body.as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["name"] == name)
                    .unwrap()
                    .clone()
            };
            assert_eq!(by_name("Good")["enabled"], json!(true), "{uri}");
            assert!(by_name("Good")["error"].is_null(), "{uri}");
            // As saved: reading it and saving it back must not turn it off.
            assert_eq!(by_name("Broken")["enabled"], json!(true), "{uri}");
            assert!(by_name("Broken")["error"].is_string(), "{uri}: {body}");
        }
        let uri = format!("/api/v1/automations/{}", broken.id);
        let (st, body) = call(&app, &token, "GET", &uri, None).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], json!(true));
        assert!(body["error"].is_string(), "{body}");
        let (_, body) = call(&app, &token, "GET", "/api/v1/automations?stale=true", None).await;
        assert_eq!(body.as_array().unwrap().len(), 1, "{body}");
    }

    /// Turning rules on in bulk wrote every file as on, then answered 422 for
    /// the lot when one of them didn't compile, leaving the engine on the old
    /// copies. Each rule is decided on its own: what can run is turned on,
    /// what can't is left as it was and named.
    #[tokio::test]
    async fn bulk_enable_turns_on_what_can_run_and_names_what_cannot() {
        let (_, token, mut s, dir) = app().await;
        s.store
            .upsert_device(&DeviceState::new("test.lamp", "Lamp", "plugin.test"))
            .await
            .unwrap();
        let files = crate::rule_file_store::RuleFileStore::new(dir.path().join("rules"));
        std::fs::create_dir_all(dir.path().join("rules")).unwrap();
        let good = rule_for("Good", "test.lamp", false);
        let broken = rule_for("Broken", "test.ghost", false);
        files.write_rule(&good).unwrap();
        let broken_file = files.write_rule(&broken).unwrap();
        let broken_before = std::fs::read_to_string(&broken_file).unwrap();
        s.rule_file_store = Some(files);
        let (app, s) = with_rules(s, vec![good.clone(), broken.clone()]).await;

        let (st, body) = call(
            &app,
            &token,
            "PATCH",
            "/api/v1/automations",
            Some(json!({ "ids": [good.id, broken.id], "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], json!(1), "{body}");
        assert_eq!(body["rules"][0]["name"], json!("Good"));
        assert_eq!(body["failed"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["failed"][0]["id"], json!(broken.id));
        assert!(body["failed"][0]["error"].is_string(), "{body}");

        let on = |set: &[Rule], id: Uuid| set.iter().find(|r| r.id == id).unwrap().enabled;
        let saved = s.source_rules_handle.as_ref().unwrap().read().await.clone();
        let live = s.rules_handle.as_ref().unwrap().read().await.clone();
        assert!(on(&saved, good.id) && on(&live, good.id));
        assert!(!on(&saved, broken.id) && !on(&live, broken.id));
        assert_eq!(
            std::fs::read_to_string(&broken_file).unwrap(),
            broken_before,
            "the rule that can't run was written as on"
        );

        // Nothing could be turned on: that is the one case answered 422.
        let (st, body) = call(
            &app,
            &token,
            "PATCH",
            "/api/v1/automations",
            Some(json!({ "ids": [broken.id], "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["updated"], json!(0));
        assert!(body["error"].is_string(), "{body}");

        // Turning off always works, whatever the rule names.
        let (st, body) = call(
            &app,
            &token,
            "PATCH",
            "/api/v1/automations",
            Some(json!({ "ids": [good.id, broken.id], "enabled": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], json!(2), "{body}");
        assert_eq!(body["failed"], json!([]));
    }

    /// A mode a person made, deleted from the device list, used to stay in
    /// the modes file and come back at the next start.
    #[tokio::test]
    async fn a_mode_deleted_as_a_device_leaves_the_modes_file_too() {
        let (_, token, mut s, dir) = app().await;
        let modes = dir.path().join("modes.toml");
        std::fs::write(
            &modes,
            "[[modes]]\nid = \"core.mode_guests\"\nname = \"Guests\"\nkind = \"manual\"\n",
        )
        .unwrap();
        s.modes_path = Some(std::sync::Arc::new(modes.clone()));
        s.store
            .upsert_device(&DeviceState::new("core.mode_guests", "Guests", "core.mode"))
            .await
            .unwrap();
        let app = crate::router(s.clone(), None);
        let (st, body) = call(
            &app,
            &token,
            "DELETE",
            "/api/v1/devices/core.mode_guests",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let left = std::fs::read_to_string(&modes).unwrap();
        assert!(!left.contains("core.mode_guests"), "{left}");
    }

    /// `DELETE /devices/core.mode_night` removed the built-in mode's device
    /// and turned off every automation naming it, though `DELETE /modes/…`
    /// refuses the same mode. A helper a person made still goes.
    #[tokio::test]
    async fn a_built_in_mode_cannot_be_deleted_as_a_device() {
        let (app, token, s, _dir) = app().await;
        for (id, plugin) in [
            ("core.mode_night", "core.mode"),
            ("core.switch_porch", "core.glue"),
            ("test.lamp", "plugin.test"),
        ] {
            s.store
                .upsert_device(&DeviceState::new(id, id, plugin))
                .await
                .unwrap();
        }
        let (st, body) = call(
            &app,
            &token,
            "DELETE",
            "/api/v1/devices/core.mode_night",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["error"].as_str().unwrap().contains("built-in mode"));

        // In a list, it refuses the whole list before anything is deleted.
        let (st, body) = call(
            &app,
            &token,
            "DELETE",
            "/api/v1/devices",
            Some(json!({ "ids": ["test.lamp", "core.mode_night"] })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        for id in ["core.mode_night", "test.lamp"] {
            assert!(s.store.get_device(id).await.unwrap().is_some(), "{id}");
        }

        let (st, body) = call(
            &app,
            &token,
            "DELETE",
            "/api/v1/devices/core.switch_porch",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(s
            .store
            .get_device("core.switch_porch")
            .await
            .unwrap()
            .is_none());
    }

    /// A row added by copying another carries the other's masked secret, with
    /// no stored value behind it: it was saved as the secret itself, and the
    /// plugin signed in with "__redacted__". And a config file that is there
    /// but can't be read was treated as empty and replaced by the patch.
    #[tokio::test]
    async fn a_hidden_value_with_nothing_behind_it_is_refused_not_saved() {
        let (app, token, s, dir) = app().await;
        let path = dir.path().join("demo.toml");
        let stored = "[[bridges]]\nname = \"Upstairs\"\napp_key = \"K1\"\n";
        std::fs::write(&path, stored).unwrap();
        let record = |config: &std::path::Path| {
            crate::PluginRecord::managed_seed(
                "plugin.demo".into(),
                Some(config.to_string_lossy().into_owned()),
                None,
                true,
                None,
            )
        };
        s.plugins
            .write()
            .await
            .insert("plugin.demo".into(), record(&path));
        let put = |body: Value| {
            let (app, token) = (app.clone(), token.clone());
            async move {
                call(
                    &app,
                    &token,
                    "PUT",
                    "/api/v1/plugins/plugin.demo/config",
                    Some(body),
                )
                .await
            }
        };

        let masked = super::REDACTED_SECRET;
        let (st, body) = put(json!({ "config": { "bridges": [
            { "name": "Upstairs", "app_key": masked },
            { "name": "Downstairs", "app_key": masked },
        ] } }))
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), stored);

        // With a stored value behind each placeholder it is kept.
        let (st, body) = put(json!({ "config": { "bridges": [
            { "name": "Upstairs", "app_key": masked, "host": "10.0.0.2" },
        ] } }))
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("K1") && !written.contains(masked),
            "{written}"
        );

        // A folder where the file should be: there, and unreadable.
        let folder = dir.path().join("unreadable.toml");
        std::fs::create_dir(&folder).unwrap();
        s.plugins
            .write()
            .await
            .insert("plugin.demo".into(), record(&folder));
        let (st, body) = put(json!({ "patch": { "poll": { "seconds": 5 } } })).await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(folder.is_dir(), "the unreadable config was replaced");
    }

    /// The stale reference report names a mode that is gone as it does a
    /// device, but not one a deletion already marked `DELETED:`.
    #[tokio::test]
    async fn stale_refs_report_a_mode_that_is_gone() {
        let (app, token, s, _dir) = app().await;
        let rule: Rule = serde_json::from_value(json!({
            "id": Uuid::new_v4(),
            "name": "Away lights",
            "enabled": true,
            "priority": 0,
            "trigger": { "ModeChanged": { "mode_id": "core.mode_away" } },
            "conditions": [
                { "ModeIs": { "mode_id": "core.mode_night", "on": true } },
                { "ModeIs": { "mode_id": "DELETED:core.mode_guest", "on": true } }
            ],
            "actions": [],
        }))
        .unwrap();
        s.store
            .upsert_device(&DeviceState::new("core.mode_night", "Night", "core.mode"))
            .await
            .unwrap();
        let rules = std::sync::Arc::new(hc_core::RuleSet::new(vec![rule]));
        drop(app);
        let mut s = s;
        s.rules_handle = Some(rules);
        let app = crate::router(s, None);
        let (st, body) = call(&app, &token, "GET", "/api/v1/automations/stale-refs", None).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(
            body[0]["stale_device_ids"],
            json!(["core.mode_away"]),
            "{body}"
        );
    }
}

#[cfg(test)]
mod refused_and_kept_tests {
    //! Requests that used to be taken and then went wrong later, and answers
    //! that said one thing while another had happened.
    use super::route_tests::{app, call, rule_for, with_rules};
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    /// A progress stream's task noticed its reader had left only when it next
    /// had an event to send. For a request nothing more is said about, that
    /// was never: the task and its place on the event bus stayed for good.
    #[tokio::test]
    async fn a_progress_stream_ends_when_its_reader_leaves() {
        let bus = hc_core::EventBus::new(16);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let task = tokio::spawn(forward_stream_events(
            tx,
            bus.subscribe(),
            Vec::new(),
            "homecore/plugins/plugin.test/commands/r-1/events".to_string(),
        ));
        // Reading, it stays: other traffic on the bus does not end it.
        bus.publish(hc_types::event::Event::MqttMessage {
            timestamp: chrono::Utc::now(),
            topic: "homecore/devices/test/lamp/state".into(),
            payload: b"{}".to_vec(),
            retain: false,
        })
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!task.is_finished());

        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("the task went on after its reader left")
            .unwrap();
    }

    /// `Authorization: bearer <token>` (the scheme in lower case) was no
    /// token at all on the progress stream, so from a whitelisted address the
    /// caller read it as the address's admin, whatever its own token allowed.
    #[tokio::test]
    async fn a_lower_case_bearer_is_still_its_own_token_on_a_progress_stream() {
        let (_, _admin, mut s, _dir) = app().await;
        s.whitelist = std::sync::Arc::new(vec!["192.168.1.200/32".parse().unwrap()]);
        let reader = hc_auth::User {
            id: Uuid::new_v4(),
            username: "guest".into(),
            password_hash: String::new(),
            role: hc_auth::Role::ReadOnly,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        s.store.create_user(&reader).await.unwrap();
        let token = s
            .jwt
            .issue(&reader.id.to_string(), &reader.username, reader.role, 0)
            .unwrap();
        let app = crate::router(s.clone(), None);
        for scheme in ["Bearer", "bearer", "BEARER"] {
            let mut req = Request::builder()
                .uri("/api/v1/plugins/plugin.test/command/r-1/stream")
                .header("authorization", format!("{scheme} {token}"))
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(std::net::SocketAddr::from((
                    [192, 168, 1, 200],
                    1234,
                ))));
            let res = app.clone().oneshot(req).await.unwrap();
            // A read-only account holds no `plugins:read`.
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{scheme}");
        }
    }

    /// A command that is not a JSON object was answered "accepted" and sent
    /// as it was; nothing can act on it, and it then counted as a command its
    /// plugin never confirmed.
    #[tokio::test]
    async fn a_command_that_is_not_an_object_is_refused() {
        let (app, token, s, _dir) = app().await;
        s.store
            .upsert_device(&DeviceState::new("test.lamp", "Lamp", "plugin.test"))
            .await
            .unwrap();
        for body in [json!("on"), json!(42), json!([{ "on": true }]), json!(null)] {
            let (st, answer) = call(
                &app,
                &token,
                "PATCH",
                "/api/v1/devices/test.lamp/state",
                Some(body.clone()),
            )
            .await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
            assert!(answer["error"].is_string(), "{answer}");
        }
        let (st, answer) = call(
            &app,
            &token,
            "PATCH",
            "/api/v1/devices/test.lamp/state",
            Some(json!({ "on": true })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    }

    /// An import skipped the check every other way of saving a scene makes:
    /// a scene naming something that is no device id was stored, and failed
    /// part way each time it ran.
    #[tokio::test]
    async fn an_imported_scene_names_device_ids_or_nothing_is_stored() {
        let (app, token, s, _dir) = app().await;
        let scenes = json!([
            { "id": Uuid::new_v4(), "name": "Good", "states": { "test.lamp": { "on": true } } },
            { "id": Uuid::new_v4(), "name": "Old", "states": { "lamp": { "on": true } } },
        ]);
        let (st, answer) = call(&app, &token, "POST", "/api/v1/scenes/import", Some(scenes)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(answer["invalid_device_ids"], json!(["lamp"]), "{answer}");
        assert!(s.store.list_scenes().await.unwrap().is_empty());

        let good = json!([
            { "id": Uuid::new_v4(), "name": "Good", "states": { "test.lamp": { "on": true } } },
        ]);
        let (st, answer) = call(&app, &token, "POST", "/api/v1/scenes/import", Some(good)).await;
        assert_eq!(st, StatusCode::CREATED, "{answer}");
        assert_eq!(s.store.list_scenes().await.unwrap().len(), 1);
    }

    /// `PATCH /automations/{id}` took any priority, and a rule given one
    /// outside the range could no longer be saved whole.
    #[tokio::test]
    async fn a_priority_out_of_range_is_refused_on_a_patch_too() {
        let (_, token, s, _dir) = app().await;
        s.store
            .upsert_device(&DeviceState::new("test.lamp", "Lamp", "plugin.test"))
            .await
            .unwrap();
        let rule = rule_for("Lamp on", "test.lamp", true);
        let (app, s) = with_rules(s, vec![rule.clone()]).await;
        let uri = format!("/api/v1/automations/{}", rule.id);
        for priority in [1001, -1001, 5000] {
            let (st, answer) = call(
                &app,
                &token,
                "PATCH",
                &uri,
                Some(json!({ "priority": priority })),
            )
            .await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{priority}: {answer}");
        }
        let saved = s.source_rules_handle.as_ref().unwrap().read().await.clone();
        assert_eq!(saved[0].priority, 0);
        let (st, answer) = call(
            &app,
            &token,
            "PATCH",
            &uri,
            Some(json!({ "priority": 1000 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{answer}");
        assert_eq!(answer["priority"], json!(1000));
    }

    /// A rule saved off with the reason it couldn't run kept that reason when
    /// it was turned on after its device came back, alone or in bulk: it ran
    /// and was shown as not running.
    #[tokio::test]
    async fn turning_on_a_rule_that_can_run_again_takes_its_old_error_off() {
        let (_, token, s, _dir) = app().await;
        s.store
            .upsert_device(&DeviceState::new("test.lamp", "Lamp", "plugin.test"))
            .await
            .unwrap();
        let mut one = rule_for("One", "test.lamp", false);
        one.error = Some("references a device that is gone".into());
        let mut two = rule_for("Two", "test.lamp", false);
        two.error = Some("references a device that is gone".into());
        let (app, s) = with_rules(s, vec![one.clone(), two.clone()]).await;

        let uri = format!("/api/v1/automations/{}", one.id);
        let (st, answer) = call(
            &app,
            &token,
            "PATCH",
            &uri,
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{answer}");
        assert_eq!(answer["enabled"], json!(true));
        assert!(answer["error"].is_null(), "{answer}");

        let (st, answer) = call(
            &app,
            &token,
            "PATCH",
            "/api/v1/automations",
            Some(json!({ "ids": [two.id], "enabled": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{answer}");
        assert!(answer["rules"][0]["error"].is_null(), "{answer}");

        let saved = s.source_rules_handle.as_ref().unwrap().read().await.clone();
        for rule in &saved {
            assert!(rule.enabled, "{}", rule.name);
            assert_eq!(rule.error, None, "{}", rule.name);
        }
        let (_, listed) = call(&app, &token, "GET", "/api/v1/automations", None).await;
        for rule in listed.as_array().unwrap() {
            assert!(rule["error"].is_null(), "{rule}");
        }
    }

    /// A copy of a rule that can't run was written and listed, and then
    /// answered 422 as if it had not been made; each retry made another.
    #[tokio::test]
    async fn a_copy_of_a_rule_that_cannot_run_is_made_and_says_why() {
        let (_, token, mut s, dir) = app().await;
        let files = crate::rule_file_store::RuleFileStore::new(dir.path().join("rules"));
        std::fs::create_dir_all(dir.path().join("rules")).unwrap();
        let broken = rule_for("Broken", "test.ghost", false);
        files.write_rule(&broken).unwrap();
        s.rule_file_store = Some(files);
        let (app, s) = with_rules(s, vec![broken.clone()]).await;

        let uri = format!("/api/v1/automations/{}/clone", broken.id);
        let (st, copy) = call(&app, &token, "POST", &uri, None).await;
        assert_eq!(st, StatusCode::CREATED, "{copy}");
        assert_eq!(copy["name"], json!("Copy of Broken"));
        assert_eq!(copy["enabled"], json!(false));
        assert!(copy["error"].is_string(), "{copy}");

        let id: Uuid = serde_json::from_value(copy["id"].clone()).unwrap();
        let saved = s.source_rules_handle.as_ref().unwrap().read().await.clone();
        let live = s.rules_handle.as_ref().unwrap().read().await.clone();
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().any(|r| r.id == id && r.error.is_some()));
        // The engine holds it too, off.
        assert!(live.iter().any(|r| r.id == id && !r.enabled));
        assert_eq!(
            std::fs::read_dir(dir.path().join("rules")).unwrap().count(),
            2
        );
    }

    /// A calendar's subscription address is the key to it. The list gave it
    /// whole to anyone who may read automations.
    #[tokio::test]
    async fn only_who_may_fetch_calendars_is_given_their_addresses() {
        let (_, admin, mut s, _dir) = app().await;
        let entry = |id: &str, source_url: Option<&str>| hc_core::calendar_store::CalendarEntry {
            id: id.into(),
            path: std::path::PathBuf::from(format!("{id}.ics")),
            source_url: source_url.map(str::to_string),
            fetched_at: None,
            refresh_hours: Some(24),
            events: Vec::new(),
            loaded_at: chrono::Utc::now(),
        };
        const SECRET: &str =
            "https://calendar.google.com/calendar/ical/someone/private-0123abcd/basic.ics?key=k";
        s.calendar = Some(std::sync::Arc::new(tokio::sync::RwLock::new(vec![
            entry("family", Some(SECRET)),
            entry("holidays", None),
        ])));
        let reader = hc_auth::User {
            id: Uuid::new_v4(),
            username: "guest".into(),
            password_hash: String::new(),
            role: hc_auth::Role::ReadOnly,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        s.store.create_user(&reader).await.unwrap();
        let guest = s
            .jwt
            .issue(&reader.id.to_string(), &reader.username, reader.role, 0)
            .unwrap();
        let app = crate::router(s.clone(), None);

        let (st, list) = call(&app, &admin, "GET", "/api/v1/calendars", None).await;
        assert_eq!(st, StatusCode::OK, "{list}");
        assert_eq!(list[0]["source_url"], json!(SECRET));
        assert!(list[1]["source_url"].is_null());

        let (st, list) = call(&app, &guest, "GET", "/api/v1/calendars", None).await;
        assert_eq!(st, StatusCode::OK, "{list}");
        assert_eq!(list[0]["source_url"], json!("https://calendar.google.com"));
        assert!(!list.to_string().contains("private-0123abcd"), "{list}");
        // An uploaded one still reads as uploaded.
        assert!(list[1]["source_url"].is_null());
    }

    #[test]
    fn a_calendars_site_holds_no_path_login_or_key() {
        assert_eq!(
            calendar_source_site("https://user:pw@p12-caldav.icloud.com:8443/published/2/abc?x=1"),
            "https://p12-caldav.icloud.com:8443"
        );
        assert_eq!(
            calendar_source_site("webcal://example.org/a/secret.ics"),
            "webcal://example.org"
        );
        assert_eq!(calendar_source_site("not an address/secret"), "hidden");
    }

    /// `[auth] whitelist` makes a request with no credential an admin's. Any
    /// web page open in a browser at such an address could send one (no JSON
    /// body, so no preflight) and have it run: a scene, a plugin stopped,
    /// homeCore restarted. A program there is still let in.
    #[tokio::test]
    async fn the_whitelist_does_not_cover_another_sites_page_in_a_browser() {
        let (_, _token, mut s, _dir) = app().await;
        s.whitelist = std::sync::Arc::new(vec!["192.168.1.200/32".parse().unwrap()]);
        let app = crate::router(s.clone(), None);
        let ask =
            |method: &'static str, uri: String, marks: &'static [(&'static str, &'static str)]| {
                let app = app.clone();
                async move {
                    let mut req = Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("host", "core.lan:8080");
                    for (name, value) in marks {
                        req = req.header(*name, *value);
                    }
                    let mut req = req.body(Body::empty()).unwrap();
                    req.extensions_mut()
                        .insert(ConnectInfo(std::net::SocketAddr::from((
                            [192, 168, 1, 200],
                            1234,
                        ))));
                    app.oneshot(req).await.unwrap().status()
                }
            };
        let run_scene = || format!("/api/v1/scenes/{}/activate", Uuid::new_v4());

        // A script, and the web app's server (Node marks its requests so).
        assert_eq!(
            ask("POST", run_scene(), &[]).await,
            StatusCode::NOT_FOUND,
            "let in, and there is no such scene"
        );
        assert_eq!(
            ask(
                "GET",
                "/api/v1/devices".into(),
                &[("sec-fetch-mode", "cors")]
            )
            .await,
            StatusCode::OK
        );
        // A page homeCore itself served.
        assert_eq!(
            ask("POST", run_scene(), &[("origin", "http://core.lan:8080")]).await,
            StatusCode::NOT_FOUND
        );
        // Another site's page.
        for marks in [
            &[("sec-fetch-site", "cross-site")][..],
            &[("sec-fetch-site", "same-site")][..],
            &[("origin", "https://evil.example")][..],
            &[("origin", "null")][..],
        ] {
            assert_eq!(
                ask("POST", run_scene(), marks).await,
                StatusCode::FORBIDDEN,
                "{marks:?}"
            );
        }
    }

    /// A new threshold said `above: false` whatever its source read, until
    /// the source next changed.
    #[tokio::test]
    async fn a_new_threshold_is_worked_out_as_it_is_made() {
        let (_, _token, s, _dir) = app().await;
        let mut freezer = DeviceState::new("test.freezer", "Freezer", "plugin.test");
        freezer.attributes.insert("temperature".into(), json!(-2.0));
        s.store.upsert_device(&freezer).await.unwrap();
        let made = |name: &str, line: f64| CreateGlueBody {
            glue_type: "threshold".into(),
            id: format!("core.threshold_{name}"),
            name: name.into(),
            config: json!({
                "source_device_id": "test.freezer",
                "source_attribute": "temperature",
                "threshold": line,
            })
            .as_object()
            .cloned()
            .unwrap(),
        };
        for (name, line, above) in [("warm", -10.0, true), ("fine", 5.0, false)] {
            let resp = create_glue(
                State(s.clone()),
                DevicesWrite(crate::auth_middleware::whitelist_claims()),
                Json(made(name, line)),
            )
            .await
            .into_response();
            assert_eq!(resp.status(), StatusCode::CREATED);
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                answer["attributes"]["above"],
                json!(above),
                "{name}: {answer}"
            );
            let kept = s
                .store
                .get_device(&format!("core.threshold_{name}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(kept.attributes["above"], json!(above), "{name}");
        }
    }
}

#[cfg(test)]
mod containment_tests {
    use super::route_tests::{app, call};
    use super::*;
    use crate::managed_plugins::{ManagedPluginStore, ManagedRecord};

    /// A router whose state keeps installed plugins, with one uploaded
    /// (contained) plugin and one from the registry, both supervised.
    async fn with_plugins() -> (
        axum::Router,
        String,
        AppState,
        std::sync::Arc<ManagedPluginStore>,
        tokio::sync::mpsc::Receiver<crate::PluginCommand>,
        tempfile::TempDir,
    ) {
        let (_, token, state, dir) = app().await;
        let mp = std::sync::Arc::new(ManagedPluginStore::load(dir.path().join("plugins")));
        let state = state.with_managed_plugins(mp.clone());
        let uploaded = ManagedRecord {
            id: "plugin.shelly".into(),
            source: "local".into(),
            publisher: "local".into(),
            version: "0.1.0".into(),
            enabled: true,
            contained: true,
            listen: vec![8123],
            devices: vec!["/dev/ttyUSB0".into()],
            ..Default::default()
        };
        let official = ManagedRecord {
            id: "plugin.hue".into(),
            source: "registry".into(),
            publisher: "prod-1".into(),
            enabled: true,
            ..Default::default()
        };
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        for rec in [&uploaded, &official] {
            mp.install(rec.clone()).unwrap();
            let mut live =
                crate::PluginRecord::managed_seed(rec.id.clone(), None, None, true, None);
            live.contain_as(rec);
            state.plugins.write().await.insert(rec.id.clone(), live);
        }
        // Declared by hand: a live record with no installed record behind it.
        state.plugins.write().await.insert(
            "plugin.byhand".into(),
            crate::PluginRecord::managed_seed("plugin.byhand".into(), None, None, true, None),
        );
        state
            .plugin_commands
            .write()
            .await
            .insert("plugin.shelly".into(), tx);
        (
            crate::router(state.clone(), None),
            token,
            state,
            mp,
            rx,
            dir,
        )
    }

    /// The list and the single record say whether a plugin is contained,
    /// what is enforced, and what its package asks for.
    #[tokio::test]
    async fn a_plugin_s_record_shows_its_containment() {
        let (app, token, s, _mp, _rx, _dir) = with_plugins().await;
        s.plugins
            .write()
            .await
            .get_mut("plugin.shelly")
            .unwrap()
            .containment = Some(crate::Containment {
            files: true,
            listening: false,
        });

        let (st, one) = call(&app, &token, "GET", "/api/v1/plugins/plugin.shelly", None).await;
        assert_eq!(st, StatusCode::OK, "{one}");
        assert_eq!(one["contained"], json!(true));
        assert_eq!(
            one["containment"],
            json!({ "files": true, "listening": false })
        );
        assert_eq!(
            one["asks"],
            json!({ "listen": [8123], "devices": ["/dev/ttyUSB0"] })
        );

        let (st, list) = call(&app, &token, "GET", "/api/v1/plugins", None).await;
        assert_eq!(st, StatusCode::OK, "{list}");
        let of = |id: &str| {
            list.as_array()
                .unwrap()
                .iter()
                .find(|p| p["plugin_id"] == id)
                .cloned()
                .unwrap()
        };
        assert_eq!(of("plugin.shelly")["contained"], json!(true));
        let hue = of("plugin.hue");
        assert_eq!(hue["contained"], json!(false));
        assert_eq!(hue["containment"], Value::Null);
        assert_eq!(hue["asks"], json!({ "listen": [], "devices": [] }));
    }

    /// An admin turns containment off: it is saved, the live record follows,
    /// a notice that it could not be contained goes, and the plugin is
    /// restarted (if running). Turning it on again does the same.
    #[tokio::test]
    async fn an_admin_turns_containment_off_and_the_plugin_restarts() {
        let (app, token, s, mp, mut rx, _dir) = with_plugins().await;
        s.plugins
            .write()
            .await
            .get_mut("plugin.shelly")
            .unwrap()
            .notices
            .push(hc_types::PluginNotice::error(
                crate::CANNOT_CONTAIN,
                "not started",
            ));
        let patch = |body: Value| {
            let (app, token) = (app.clone(), token.clone());
            async move {
                call(
                    &app,
                    &token,
                    "PATCH",
                    "/api/v1/plugins/plugin.shelly",
                    Some(body),
                )
                .await
            }
        };

        let (st, body) = patch(json!({ "contained": false })).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["contained"], json!(false));
        assert!(!mp.record("plugin.shelly").unwrap().contained);
        {
            let map = s.plugins.read().await;
            let rec = &map["plugin.shelly"];
            assert!(!rec.contained);
            assert!(rec.notices.is_empty(), "the notice stayed");
            // What it asks for is kept for when it is contained again.
            assert_eq!(rec.asks.listen, vec![8123]);
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::PluginCommand::RestartIfRunning)
        ));
        // Saved: a restart of homeCore reads the same.
        let reloaded = ManagedPluginStore::load(_dir.path().join("plugins"));
        assert!(!reloaded.record("plugin.shelly").unwrap().contained);

        // The same again changes nothing and restarts nothing.
        let (st, _) = patch(json!({ "contained": false })).await;
        assert_eq!(st, StatusCode::OK);
        assert!(rx.try_recv().is_err(), "an unchanged setting restarted it");

        let (st, body) = patch(json!({ "contained": true })).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(mp.record("plugin.shelly").unwrap().contained);
        assert!(s.plugins.read().await["plugin.shelly"].contained);
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::PluginCommand::RestartIfRunning)
        ));

        let (st, body) = patch(json!({ "contained": "no" })).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    /// Only an admin may, and only for an installed package.
    #[tokio::test]
    async fn containment_is_an_admin_s_to_change() {
        let (app, admin, s, mp, mut rx, _dir) = with_plugins().await;
        for role in [hc_auth::Role::User, hc_auth::Role::ReadOnly] {
            let user = hc_auth::user::User {
                id: uuid::Uuid::new_v4(),
                username: format!("{role:?}").to_lowercase(),
                password_hash: String::new(),
                role,
                created_at: chrono::Utc::now(),
                token_version: 0,
                pin_hash: None,
            };
            s.store.create_user(&user).await.unwrap();
            let token = s
                .jwt
                .issue(&user.id.to_string(), &user.username, role, 0)
                .unwrap();
            let (st, body) = call(
                &app,
                &token,
                "PATCH",
                "/api/v1/plugins/plugin.shelly",
                Some(json!({ "contained": false })),
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{role:?}: {body}");
        }
        assert!(mp.record("plugin.shelly").unwrap().contained);
        assert!(s.plugins.read().await["plugin.shelly"].contained);
        assert!(rx.try_recv().is_err(), "a refused change restarted it");

        // A plugin set up by hand has no installed record to contain.
        let (st, body) = call(
            &app,
            &admin,
            "PATCH",
            "/api/v1/plugins/plugin.byhand",
            Some(json!({ "contained": true })),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        let (st, _) = call(
            &app,
            &admin,
            "PATCH",
            "/api/v1/plugins/plugin.nobody",
            Some(json!({ "contained": true })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    /// Right after containment is turned on the plugin has not started again,
    /// so what is in force is not known: the answer says so, where a bare
    /// `containment: null` read as "not contained".
    #[test]
    fn the_answer_to_turning_containment_on_says_when_it_is_pending() {
        let pending = contained_answer("plugin.shelly", true, None);
        assert_eq!(pending["contained"], true);
        assert_eq!(pending["containment"], serde_json::Value::Null);
        assert_eq!(pending["containment_pending"], true);
        let in_force = contained_answer(
            "plugin.shelly",
            true,
            Some(crate::Containment {
                files: true,
                listening: true,
            }),
        );
        assert_eq!(in_force["containment_pending"], false);
        assert_eq!(in_force["containment"]["files"], true);
        let off = contained_answer("plugin.shelly", false, None);
        assert_eq!(off["containment_pending"], false);
    }

    /// A plugin placed on a plugin runtime is contained by its runtime: the
    /// change is kept on its placement, which is what the runtime is served,
    /// and an update or a move keeps it.
    #[tokio::test]
    async fn a_plugin_on_a_runtime_is_contained_through_its_placement() {
        use hc_state::plugin_runtime_store::{PlacementRecord, RuntimeRecord};
        let (app, admin, s, _mp, _rx, _dir) = with_plugins().await;
        let rts = s.store.plugin_runtimes();
        rts.upsert(&RuntimeRecord {
            runtime_id: "rt-1".into(),
            name: "Python".into(),
            kind: "python".into(),
            abi: "manylinux_2_28".into(),
            plugin_id: "plugin.python-rt1".into(),
            key_hash: "hash".into(),
            homecore_url: "http://homecore.local:8080/".into(),
            created_at: chrono::Utc::now(),
            max_plugins: None,
            arch: None,
            host_version: None,
            hostname: None,
            network_mode: None,
            source_ip: None,
            page_port: None,
            page_url: None,
            last_seen_at: None,
        })
        .unwrap();
        rts.place(&PlacementRecord {
            runtime_id: "rt-1".into(),
            plugin_id: "plugin.mcp".into(),
            package: String::new(),
            version: "0.1.0".into(),
            artifact_url: String::new(),
            sha256: String::new(),
            config: String::new(),
            placed_at: chrono::Utc::now(),
            interpreter: None,
            engines: Vec::new(),
            topics: Vec::new(),
            contained: false,
            source: String::new(),
            publisher: String::new(),
            asks: None,
            uncontained_by: String::new(),
            uncontained_at: String::new(),
        })
        .unwrap();
        s.plugins.write().await.insert(
            "plugin.mcp".into(),
            crate::PluginRecord::managed_seed("plugin.mcp".into(), None, None, true, None),
        );

        let (st, body) = call(
            &app,
            &admin,
            "PATCH",
            "/api/v1/plugins/plugin.mcp",
            Some(json!({ "contained": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["contained"], true, "{body}");
        assert!(rts.placement_of("plugin.mcp").unwrap().unwrap().contained);
        // The list says so from the placement, also after homeCore restarts
        // and the live record is made anew.
        s.plugins
            .write()
            .await
            .get_mut("plugin.mcp")
            .unwrap()
            .contained = false;
        let (_, list) = call(&app, &admin, "GET", "/api/v1/plugins", None).await;
        let mcp = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["plugin_id"] == "plugin.mcp")
            .unwrap();
        assert_eq!(mcp["contained"], true, "{mcp}");

        let (st, body) = call(
            &app,
            &admin,
            "PATCH",
            "/api/v1/plugins/plugin.mcp",
            Some(json!({ "contained": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let off = rts.placement_of("plugin.mcp").unwrap().unwrap();
        assert!(!off.contained);
        // Who turned it off is kept, and the plugin's record says so.
        assert!(!off.uncontained_by.is_empty(), "{off:?}");
        assert!(!off.uncontained_at.is_empty(), "{off:?}");
        let (_, one) = call(&app, &admin, "GET", "/api/v1/plugins/plugin.mcp", None).await;
        assert_eq!(one["uncontained_by"], json!(off.uncontained_by), "{one}");
        assert_eq!(one["uncontained_at"], json!(off.uncontained_at), "{one}");

        // Contained again, nobody is named.
        let (st, body) = call(
            &app,
            &admin,
            "PATCH",
            "/api/v1/plugins/plugin.mcp",
            Some(json!({ "contained": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let on = rts.placement_of("plugin.mcp").unwrap().unwrap();
        assert!(on.contained && on.uncontained_by.is_empty() && on.uncontained_at.is_empty());
        let (_, one) = call(&app, &admin, "GET", "/api/v1/plugins/plugin.mcp", None).await;
        assert!(one.get("uncontained_by").is_none(), "{one}");
    }
}
