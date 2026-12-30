//! Handlers for API key management endpoints.
//!
//! Two-tier permission model:
//! - **Self-scoped** (any authenticated user): create/list/revoke/rotate
//!   keys whose `owner_uid` equals the caller's uid. Requested scopes must
//!   be a subset of the caller's own scopes.
//! - **Admin-scoped** (`api_keys:admin` scope, Admin role): manage any key
//!   system-wide, set `owner_uid` to any user.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::{Duration, Utc};
use hc_api_types::api_keys::{
    ApiKeySummary, CreateApiKeyRequest, CreateApiKeyResponse, UpdateApiKeyRequest,
};
use hc_auth::api_key;
use hc_state::ApiKeyRecord;
use serde_json::json;
use std::collections::HashSet;
use uuid::Uuid;

use crate::{audit, auth_middleware::AuthUser, AppState};

const MAX_PREFIX_COLLISION_RETRIES: u32 = 3;

fn record_to_summary(r: &ApiKeyRecord) -> ApiKeySummary {
    ApiKeySummary {
        id: r.id,
        label: r.label.clone(),
        prefix: r.prefix.clone(),
        owner_uid: r.owner_uid,
        // A key made before dashboards and skins left core still holds their
        // scopes. Nothing checks them, so they are not shown as if they meant
        // something; the stored record is left as it was.
        scopes: r
            .scopes
            .iter()
            .filter(|sc| !hc_auth::user::is_retired_scope(sc))
            .cloned()
            .collect(),
        created_at: r.created_at,
        last_used_at: r.last_used_at,
        expires_at: r.expires_at,
        allowed_cidrs: r.allowed_cidrs.clone(),
        revoked_at: r.revoked_at,
        display: r.display,
        plugin: r.plugin.clone(),
    }
}

fn err(status: StatusCode, msg: &str) -> axum::response::Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

/// A key manages keys only if it was given `api_keys:admin`. Otherwise
/// whoever holds a key — a wall tablet's display key, a script's narrowed
/// key — could mint, widen, unfence or revoke keys as its owner.
fn key_may_not_manage(claims: &hc_auth::Claims) -> Option<axum::response::Response> {
    (claims.actor().is_api_key() && !claims.has_scope("api_keys:admin")).then(|| {
        err(
            StatusCode::FORBIDDEN,
            "an API key can't manage keys unless it holds api_keys:admin",
        )
    })
}

/// What a key made or changed by this caller may hold: what its owner's role
/// allows, and no more than the caller holds itself.
fn grantable(claims: &hc_auth::Claims, owner_role: HashSet<String>) -> HashSet<String> {
    if claims.actor().is_local_admin() {
        return owner_role;
    }
    owner_role
        .into_iter()
        .filter(|sc| claims.scopes.contains(sc))
        .collect()
}

/// Take out scopes that no longer mean anything (see
/// [`hc_auth::user::RETIRED_SCOPES`]). Dropped rather than refused: a session
/// minted by an older build still lists them among its own scopes, and a
/// client editing an old key sends back the list it was given — neither should
/// fail over a scope nothing checks. Never written to a key again either way.
fn drop_retired_scopes(scopes: &mut Vec<String>) {
    scopes.retain(|sc| !hc_auth::user::is_retired_scope(sc));
}

/// `POST /api/v1/auth/api-keys`
pub async fn create_api_key(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Json(mut body): Json<CreateApiKeyRequest>,
) -> impl IntoResponse {
    drop_retired_scopes(&mut body.scopes);
    if let Some(no) = key_may_not_manage(&claims) {
        return no;
    }
    if body.label.trim().is_empty() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "label is required");
    }

    // The caller's identity comes from the Actor enum — not every authenticated
    // principal has a parseable uid (LocalAdmin on the UDS doesn't).
    let actor = claims.actor();
    let caller_uid = actor.effective_uid();

    // Resolve owner:
    // - User / ApiKey: default to self, require api_keys:admin if different.
    // - LocalAdmin: owner_uid MUST be supplied explicitly; admin bypass
    //   implies api_keys:admin scope.
    let owner_uid = match (body.owner_uid, caller_uid, actor.is_local_admin()) {
        (Some(u), _, _) => u,
        (None, Some(u), _) => u,
        (None, None, true) => {
            return err(
                StatusCode::BAD_REQUEST,
                "owner_uid is required when issuing via the admin UDS",
            );
        }
        (None, None, false) => {
            return err(StatusCode::BAD_REQUEST, "invalid caller identity");
        }
    };
    if !actor.is_local_admin()
        && Some(owner_uid) != caller_uid
        && !claims.has_scope("api_keys:admin")
    {
        return err(
            StatusCode::FORBIDDEN,
            "api_keys:admin scope required to issue keys for other users",
        );
    }

    // Scope subset check.
    // - User caller (self-scoped): requested ⊆ caller's own scopes.
    // - ApiKey or LocalAdmin or cross-owner: requested ⊆ owner's role scopes,
    //   and never more than the caller holds (`grantable`).
    let allowed_scopes: HashSet<String> = if actor.is_user() && Some(owner_uid) == caller_uid {
        claims.scopes.iter().cloned().collect()
    } else {
        match s.store.get_user_by_id(owner_uid).await {
            Ok(Some(u)) => grantable(&claims, u.role.scopes().into_iter().collect()),
            Ok(None) => return err(StatusCode::NOT_FOUND, "owner user not found"),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    owner = %owner_uid,
                    "Could not look up user {owner_uid}, the owner of a new API key {:?} asked \
                     for by {}: {e}. The request got 500; check the data directory's disk",
                    body.label,
                    claims.sub
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        }
    };
    for requested in &body.scopes {
        if !allowed_scopes.contains(requested) {
            return err(
                StatusCode::FORBIDDEN,
                &format!("scope `{requested}` is not held by the key owner and you"),
            );
        }
    }

    if let Some(bad) = unreadable_cidr(&body.allowed_cidrs) {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("`{bad}` is not an address or a network (like 192.168.1.0/24)"),
        );
    }

    let expires_at = match body.expires_in_days.map(expiry_in_days) {
        None => None,
        Some(Some(at)) => Some(at),
        Some(None) => return expiry_too_far(),
    };

    // Generate token with prefix-collision retry.
    let mut attempt = 0u32;
    let (new_key, record) = loop {
        let candidate = match api_key::generate() {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Could not generate API key {:?} asked for by {}: {e}. The request got 500",
                    body.label,
                    claims.sub
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "key generation failed");
            }
        };
        let exists = match s
            .store
            .api_key_prefix_exists(&candidate.lookup_prefix)
            .await
        {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Could not check that new API key {:?}, asked for by {}, is unique in the key \
                     store: {e}. The request got 500; check the data directory's disk",
                    body.label,
                    claims.sub
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable");
            }
        };
        if !exists {
            let rec = ApiKeyRecord {
                id: Uuid::new_v4(),
                prefix: candidate.lookup_prefix.clone(),
                hash: candidate.hash.clone(),
                owner_uid,
                scopes: body.scopes.clone(),
                label: body.label.trim().to_string(),
                created_at: Utc::now(),
                last_used_at: None,
                expires_at,
                allowed_cidrs: tidy_cidrs(&body.allowed_cidrs),
                revoked_at: None,
                display: false,
                plugin: None,
            };
            break (candidate, rec);
        }
        attempt += 1;
        if attempt >= MAX_PREFIX_COLLISION_RETRIES {
            tracing::error!(
                attempts = attempt,
                "Gave up making API key {:?} for {}: {attempt} new keys in a row matched the \
                 lookup prefix of an existing key, which points to a problem with the random \
                 number source. The request got 500",
                body.label,
                claims.sub
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "key generation failed");
        }
        tracing::warn!(
            attempt,
            "A new API key {:?} matched the lookup prefix of an existing key (try {attempt}); \
             making another",
            body.label
        );
    };

    if let Err(e) = s.store.create_api_key(&record).await {
        tracing::warn!(
            error = %e,
            "Could not store new API key {:?} asked for by {}: {e}. The request got 500; check \
             the data directory's disk",
            record.label,
            claims.sub
        );
        return err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable");
    }

    let mut audit_e = audit::entry_from_claims(&claims, "api_key.created")
        .with_target("api_key", record.id.to_string());
    audit_e.detail = serde_json::json!({
        "label": record.label,
        "owner_uid": record.owner_uid,
        "scopes": record.scopes,
    });
    audit::emit(&s, audit_e).await;

    let resp = CreateApiKeyResponse {
        id: record.id,
        label: record.label,
        token: new_key.full_token,
        owner_uid: record.owner_uid,
        scopes: record.scopes,
        created_at: record.created_at,
        expires_at: record.expires_at,
    };
    (StatusCode::CREATED, Json(resp)).into_response()
}

/// `GET /api/v1/auth/api-keys`
///
/// Self-scoped callers get their own keys. Callers with `api_keys:admin`
/// get every key system-wide.
pub async fn list_api_keys(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
) -> impl IntoResponse {
    let actor = claims.actor();
    // LocalAdmin and any api_keys:admin holder see everything.
    let admin = actor.is_local_admin() || claims.has_scope("api_keys:admin");
    let records = if admin {
        s.store.list_api_keys().await
    } else {
        let Some(caller_uid) = actor.effective_uid() else {
            return err(StatusCode::BAD_REQUEST, "invalid caller identity");
        };
        s.store.list_api_keys_by_owner(caller_uid).await
    };
    match records {
        Ok(recs) => {
            let out: Vec<ApiKeySummary> = recs.iter().map(record_to_summary).collect();
            (StatusCode::OK, Json(out)).into_response()
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Could not list API keys for {}: {e}. The request got 500; check the data \
                 directory's disk",
                claims.sub
            );
            err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable")
        }
    }
}

/// `DELETE /api/v1/auth/api-keys/{id}` — revoke.
pub async fn revoke_api_key(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let actor = claims.actor();
    if let Some(no) = key_may_not_manage(&claims) {
        return no;
    }
    // Load to check ownership.
    let rec = match s.store.get_api_key_by_id(id).await {
        Ok(Some(r)) => r,
        Ok(None) => return err(StatusCode::NOT_FOUND, "API key not found"),
        Err(e) => {
            tracing::warn!(
                error = %e,
                key_id = %id,
                "Could not read API key {id} to revoke it for {}: {e}. The request got 500; \
                 check the data directory's disk",
                claims.sub
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable");
        }
    };
    let is_admin = actor.is_local_admin() || claims.has_scope("api_keys:admin");
    let is_self = actor.effective_uid() == Some(rec.owner_uid);
    if !is_admin && !is_self {
        return err(StatusCode::FORBIDDEN, "not authorised to revoke this key");
    }

    match s.store.revoke_api_key(id).await {
        Ok(true) => {
            let audit_e = audit::entry_from_claims(&claims, "api_key.revoked")
                .with_target("api_key", id.to_string());
            audit::emit(&s, audit_e).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "API key not found"),
        Err(e) => {
            tracing::warn!(
                error = %e,
                key = %rec.label,
                "Could not revoke API key {:?} for {}: {e}. The key still works; the request \
                 got 500, so try again after checking the data directory's disk",
                rec.label,
                claims.sub
            );
            err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable")
        }
    }
}

/// `PATCH /api/v1/auth/api-keys/{id}` — rotate metadata (not the secret).
pub async fn update_api_key(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateApiKeyRequest>,
) -> impl IntoResponse {
    let actor = claims.actor();
    if let Some(no) = key_may_not_manage(&claims) {
        return no;
    }
    let mut rec = match s.store.get_api_key_by_id(id).await {
        Ok(Some(r)) => r,
        Ok(None) => return err(StatusCode::NOT_FOUND, "API key not found"),
        Err(e) => {
            tracing::warn!(
                error = %e,
                key_id = %id,
                "Could not read API key {id} to change it for {}: {e}. The request got 500; \
                 check the data directory's disk",
                claims.sub
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable");
        }
    };
    let is_admin = actor.is_local_admin() || claims.has_scope("api_keys:admin");
    let is_self = actor.effective_uid() == Some(rec.owner_uid);
    if !is_admin && !is_self {
        return err(StatusCode::FORBIDDEN, "not authorised to update this key");
    }

    if let Some(label) = body.label {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return err(StatusCode::UNPROCESSABLE_ENTITY, "label cannot be blank");
        }
        rec.label = trimmed.to_string();
    }
    if let Some(mut new_scopes) = body.scopes {
        drop_retired_scopes(&mut new_scopes);
        // Enforce scope subset against key owner's current role scopes — and
        // the caller's own.
        let owner_scopes: HashSet<String> = match s.store.get_user_by_id(rec.owner_uid).await {
            Ok(Some(u)) => grantable(&claims, u.role.scopes().into_iter().collect()),
            Ok(None) => return err(StatusCode::NOT_FOUND, "owner user not found"),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    owner = %rec.owner_uid,
                    "Could not look up user {}, the owner of API key {:?}, to check the scopes \
                     {} asked for: {e}. The request got 500; check the data directory's disk",
                    rec.owner_uid,
                    rec.label,
                    claims.sub
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        };
        for requested in &new_scopes {
            if !owner_scopes.contains(requested) {
                return err(
                    StatusCode::FORBIDDEN,
                    &format!("scope `{requested}` is not held by the key owner and you"),
                );
            }
        }
        rec.scopes = new_scopes;
    }
    if let Some(days) = body.expires_in_days {
        match expiry_in_days(days) {
            Some(at) => rec.expires_at = Some(at),
            None => return expiry_too_far(),
        }
    }
    if let Some(cidrs) = body.allowed_cidrs {
        if let Some(bad) = unreadable_cidr(&cidrs) {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("`{bad}` is not an address or a network (like 192.168.1.0/24)"),
            );
        }
        rec.allowed_cidrs = tidy_cidrs(&cidrs);
    }

    match s.store.update_api_key(&rec).await {
        Ok(_) => {
            let audit_e = audit::entry_from_claims(&claims, "api_key.updated")
                .with_target("api_key", rec.id.to_string());
            audit::emit(&s, audit_e).await;
            (StatusCode::OK, Json(record_to_summary(&rec))).into_response()
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                key = %rec.label,
                "Could not save changes to API key {:?} asked for by {}: {e}. The key is \
                 unchanged; the request got 500, check the data directory's disk",
                rec.label,
                claims.sub
            );
            err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable")
        }
    }
}

/// `POST /api/v1/auth/api-keys/{id}/rotate`
///
/// Replaces the secret material on an existing key. Owner, scopes, label,
/// CIDRs, and expiry are preserved. Returns the new token once — same
/// "save it now" contract as create.
pub async fn rotate_api_key(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let actor = claims.actor();
    if let Some(no) = key_may_not_manage(&claims) {
        return no;
    }
    let rec = match s.store.get_api_key_by_id(id).await {
        Ok(Some(r)) => r,
        Ok(None) => return err(StatusCode::NOT_FOUND, "API key not found"),
        Err(e) => {
            tracing::warn!(
                error = %e,
                key_id = %id,
                "Could not read API key {id} to rotate it for {}: {e}. The request got 500; \
                 check the data directory's disk",
                claims.sub
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable");
        }
    };
    let is_admin = actor.is_local_admin() || claims.has_scope("api_keys:admin");
    let is_self = actor.effective_uid() == Some(rec.owner_uid);
    if !is_admin && !is_self {
        return err(StatusCode::FORBIDDEN, "not authorised to rotate this key");
    }
    // Rotating hands the caller the key's new secret, so it is a way to hold
    // whatever the key holds. A person rotating their own key gains nothing;
    // anyone else (an API key, or a caller with `api_keys:admin` rotating
    // someone else's key) may only rotate a key that holds no more than they
    // do. Without this, a key narrowed to `api_keys:admin` could rotate an
    // admin's full key and read its token from the answer.
    let own_as_person = actor.is_user() && is_self;
    if !actor.is_local_admin() && !own_as_person {
        let beyond: Vec<&String> = rec
            .scopes
            .iter()
            .filter(|sc| !claims.scopes.contains(sc))
            .collect();
        if !beyond.is_empty() {
            tracing::warn!(
                key = %rec.label, key_id = %id, caller = %claims.sub,
                "{} asked to rotate API key {:?}, which holds {} permissions the caller does not; refused with 403. Its owner or an admin signed in as a person can rotate it",
                claims.sub, rec.label, beyond.len()
            );
            return err(
                StatusCode::FORBIDDEN,
                "this key holds permissions you don't; its owner or an admin has to rotate it",
            );
        }
    }
    // A revoked key stays revoked. Rotating it would hand its owner a working
    // key that an admin took away; they can make a new one instead.
    if rec.is_revoked() {
        return err(
            StatusCode::CONFLICT,
            "this key is revoked; make a new key instead of rotating it",
        );
    }

    // Mint a fresh secret (with prefix-collision retry) and swap it in.
    let mut attempt = 0u32;
    let new_key = loop {
        let candidate = match api_key::generate() {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    key = %rec.label,
                    "Could not generate a new secret to rotate API key {:?} for {}: {e}. The old \
                     secret still works; the request got 500",
                    rec.label,
                    claims.sub
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "key generation failed");
            }
        };
        let exists = match s
            .store
            .api_key_prefix_exists(&candidate.lookup_prefix)
            .await
        {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    key = %rec.label,
                    "Could not check that the new secret for API key {:?}, rotated by {}, is \
                     unique in the key store: {e}. The old secret still works; the request got \
                     500, check the data directory's disk",
                    rec.label,
                    claims.sub
                );
                return err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable");
            }
        };
        if !exists {
            break candidate;
        }
        attempt += 1;
        if attempt >= MAX_PREFIX_COLLISION_RETRIES {
            return err(StatusCode::INTERNAL_SERVER_ERROR, "key generation failed");
        }
    };

    let rotated = match s
        .store
        .replace_api_key_secret(id, new_key.lookup_prefix.clone(), new_key.hash)
        .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return err(StatusCode::NOT_FOUND, "API key vanished during rotate"),
        Err(e) => {
            tracing::warn!(
                error = %e,
                key = %rec.label,
                "Could not store the new secret for API key {:?}, rotated by {}: {e}. The old \
                 secret still works; the request got 500, check the data directory's disk",
                rec.label,
                claims.sub
            );
            return err(StatusCode::INTERNAL_SERVER_ERROR, "store unavailable");
        }
    };

    let audit_e = audit::entry_from_claims(&claims, "api_key.rotated")
        .with_target("api_key", rotated.id.to_string());
    audit::emit(&s, audit_e).await;

    let resp = CreateApiKeyResponse {
        id: rotated.id,
        label: rotated.label,
        token: new_key.full_token,
        owner_uid: rotated.owner_uid,
        scopes: rotated.scopes,
        created_at: rotated.created_at,
        expires_at: rotated.expires_at,
    };
    (StatusCode::OK, Json(resp)).into_response()
}

/// `days` from now, or `None` when that is past the last date the clock can
/// hold. `expires_in_days` is any `u32`, and `now + days` with an unchecked add
/// panics for anything beyond about 95 million days: a typo'd lifetime dropped
/// the connection instead of saying what was wrong with it.
fn expiry_in_days(days: u32) -> Option<chrono::DateTime<Utc>> {
    Utc::now().checked_add_signed(Duration::days(i64::from(days)))
}

fn expiry_too_far() -> axum::response::Response {
    err(
        StatusCode::UNPROCESSABLE_ENTITY,
        "expires_in_days is further ahead than a date can be",
    )
}

/// The first address limit that reads as neither an address nor a network.
/// Refused at the door: the check fails closed on one, which would make the
/// key unusable without saying why.
fn unreadable_cidr(cidrs: &[String]) -> Option<&str> {
    cidrs
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .find(|c| crate::auth_middleware::parse_cidr(c).is_none())
}

/// Address limits trimmed, blanks dropped.
fn tidy_cidrs(cidrs: &[String]) -> Vec<String> {
    cidrs
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect()
}

#[cfg(test)]
mod retired_scope_tests {
    use super::drop_retired_scopes;

    #[test]
    fn retired_scopes_are_dropped_and_the_rest_kept_in_order() {
        let mut scopes = vec![
            "devices:read".to_string(),
            "dashboards:read".to_string(),
            "content:read".to_string(),
            "skins:write".to_string(),
        ];
        drop_retired_scopes(&mut scopes);
        assert_eq!(scopes, vec!["devices:read", "content:read"]);
    }
}

#[cfg(test)]
mod expiry_tests {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use hc_auth::{Role, User};
    use serde_json::json;
    use tower::ServiceExt;
    use uuid::Uuid;

    async fn app_and_admin() -> (axum::Router, String) {
        let base = std::env::temp_dir().join(format!("hc_api_key_expiry_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let admin = User {
            id: Uuid::new_v4(),
            username: "ada".into(),
            password_hash: "x".into(),
            role: Role::Admin,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        store.create_user(&admin).await.unwrap();
        let jwt = hc_auth::JwtService::new_hs256(b"api-key-expiry-secret-32-bytes!!", 24);
        let token = jwt
            .issue(&admin.id.to_string(), &admin.username, admin.role, 0)
            .unwrap();
        let state = crate::AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            jwt,
        ));
        (crate::router(state, None), token)
    }

    async fn call(
        app: &axum::Router,
        method: &str,
        path: &str,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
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
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A lifetime past the end of the calendar is refused, not a panic that
    /// drops the connection — on create and on update alike.
    #[tokio::test]
    async fn an_expiry_past_the_last_date_is_refused_not_a_panic() {
        let (app, admin) = app_and_admin().await;
        let too_far = json!({"label": "k", "scopes": [], "expires_in_days": u32::MAX});
        let (st, _) = call(&app, "POST", "/auth/api-keys", &admin, too_far).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

        let ok = json!({"label": "k", "scopes": ["devices:read"], "expires_in_days": 30});
        let (st, made) = call(&app, "POST", "/auth/api-keys", &admin, ok).await;
        assert_eq!(st, StatusCode::CREATED);
        let id = made["id"].as_str().unwrap();

        let path = format!("/auth/api-keys/{id}");
        let patch = json!({"expires_in_days": u32::MAX});
        let (st, _) = call(&app, "PATCH", &path, &admin, patch).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        let (st, _) = call(&app, "PATCH", &path, &admin, json!({"expires_in_days": 7})).await;
        assert_eq!(st, StatusCode::OK);
    }

    /// Rotating a key answers with its new secret. A key narrowed to
    /// `api_keys:admin` rotated an admin's full key and held everything.
    #[tokio::test]
    async fn rotating_a_key_never_hands_over_more_than_the_caller_holds() {
        let (app, admin) = app_and_admin().await;
        let full =
            json!({"label": "full", "scopes": ["api_keys:admin", "devices:read", "devices:write"]});
        let (st, full) = call(&app, "POST", "/auth/api-keys", &admin, full).await;
        assert_eq!(st, StatusCode::CREATED);
        let narrow = json!({"label": "narrow", "scopes": ["api_keys:admin"]});
        let (st, narrow) = call(&app, "POST", "/auth/api-keys", &admin, narrow).await;
        assert_eq!(st, StatusCode::CREATED);
        let narrow_token = narrow["token"].as_str().unwrap();

        let stronger = format!("/auth/api-keys/{}/rotate", full["id"].as_str().unwrap());
        let (st, body) = call(&app, "POST", &stronger, narrow_token, json!(null)).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
        assert!(body.get("token").is_none());
        // The stronger key's secret is unchanged.
        let old = full["token"].as_str().unwrap();
        let (st, _) = call(&app, "GET", "/auth/api-keys", old, json!(null)).await;
        assert_eq!(st, StatusCode::OK);

        // Its owner, signed in, still rotates it; and the narrow key rotates itself.
        let (st, _) = call(&app, "POST", &stronger, &admin, json!(null)).await;
        assert_eq!(st, StatusCode::OK);
        let own = format!("/auth/api-keys/{}/rotate", narrow["id"].as_str().unwrap());
        let (st, _) = call(&app, "POST", &own, narrow_token, json!(null)).await;
        assert_eq!(st, StatusCode::OK);
    }
}
