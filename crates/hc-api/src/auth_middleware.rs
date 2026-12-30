//! Axum middleware that validates Bearer JWT tokens and injects `Claims` into
//! request extensions.  Routes that don't need auth are in the public router
//! and bypass this middleware entirely.
//!
//! ## Scope guards
//!
//! Individual handlers declare their required scope by adding a typed extractor
//! parameter.  Axum calls `from_request_parts` on every extractor before the
//! handler body runs, so a missing or insufficient scope returns HTTP 403
//! without any boilerplate inside the handler.
//!
//! ```rust,ignore
//! pub async fn list_devices(
//!     State(s): State<AppState>,
//!     _: DevicesRead,          // 403 if token lacks "devices:read"
//! ) -> impl IntoResponse { ... }
//! ```
//!
//! Available guards: [`DevicesRead`], [`DevicesWrite`], [`DevicesCommand`],
//! [`AutomationsRead`], [`AutomationsWrite`], [`ScenesRead`], [`ScenesWrite`],
//! [`ScenesRun`], [`AreasRead`], [`AreasWrite`], [`PluginsRead`], [`PluginsWrite`].

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use hc_auth::api_key::{self, API_KEY_PREFIX};
use hc_auth::{Actor, Claims, Role};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};

use crate::AppState;

/// Marker inserted by the admin UDS listener for every request that arrives
/// over the Unix domain socket. Carries the connecting peer's effective UID
/// when `SO_PEERCRED` is available.
///
/// Presence of this marker is the trust boundary for local admin access —
/// filesystem permissions on the socket gate who can connect.
#[derive(Clone, Copy, Debug)]
pub struct LocalAdminMarker {
    pub peer_uid: Option<u32>,
}

/// How a request reached homeCore, for the handlers outside [`require_auth`]
/// that judge their caller themselves: the event, log and plugin-command
/// streams, metrics, login's rate limit and a runtime's hello.
///
/// The admin socket carries no client address. Those handlers took one with
/// `ConnectInfo`, which every request on the socket failed with a 500 (a
/// missing extension), so `hc-cli` and tooling on the socket couldn't follow
/// a plugin action's progress or the logs. They take [`MarkerExt`] and
/// [`AddrExt`] instead, and ask [`peer`].
pub(crate) enum Peer {
    /// The admin socket, from a permitted user: an admin, as in
    /// [`require_auth`].
    LocalAdmin(Claims),
    /// Over the network, from this address (an IPv4-mapped IPv6 address as
    /// its IPv4 one).
    Remote(IpAddr),
}

/// The admin socket's marker, as a handler extracts it: there only on the
/// socket.
pub(crate) type MarkerExt = Option<axum::Extension<LocalAdminMarker>>;
/// The network client's address, as a handler extracts it: there on TCP
/// only.
pub(crate) type AddrExt = Option<axum::Extension<ConnectInfo<SocketAddr>>>;

/// Sort a request by how it came: the admin socket (a peer whose UID isn't
/// permitted is refused, as in [`require_auth`]) or the network.
pub(crate) fn peer(
    state: &AppState,
    marker: MarkerExt,
    addr: AddrExt,
) -> Result<Peer, Box<Response>> {
    if let Some(axum::Extension(marker)) = marker {
        if !state.uds_uid_allowed(marker.peer_uid) {
            tracing::warn!(
                peer_uid = ?marker.peer_uid,
                "Refused a request on the admin socket with 403: the connecting process's user \
                 id ({:?}) is not in [auth.admin_uds] allowed_uids. Add it there to let it in",
                marker.peer_uid
            );
            return Err(Box::new(
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "UDS peer UID not permitted" })),
                )
                    .into_response(),
            ));
        }
        return Ok(Peer::LocalAdmin(local_admin_claims(marker.peer_uid)));
    }
    match addr {
        Some(axum::Extension(ConnectInfo(a))) => Ok(Peer::Remote(canonical_ip(a.ip()))),
        // Every listener sets one or the other; a router served some other
        // way would land here, and must not be treated as a network address.
        None => Err(Box::new(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "the connection carries no client address" })),
            )
                .into_response(),
        )),
    }
}

/// Middleware that enforces authentication on protected routes.
///
/// **UDS admin bypass:** if a `LocalAdminMarker` was inserted by the UDS
/// listener, synthesise `Claims` with `Actor::LocalAdmin` and pass through.
/// A defensive check against `AppState::uds_allowed_uids` prevents a
/// misconfigured socket mode from leaking admin access to unintended users.
///
/// **Bearer path (first):** a `Bearer` token, when one is sent, is always
/// judged as itself, whatever address it comes from — a bad one is 401 even
/// from a whitelisted address.
///
/// **Whitelist bypass:** only for a request with no `Bearer` token: if its
/// source IP matches any entry in `AppState::whitelist`, synthetic Admin
/// `Claims` are injected. Whitelisted requests emit a warn-level deprecation
/// log — migrate to UDS + API keys.
///
/// Otherwise a valid `Bearer` token must be present in the `Authorization`
/// header. API keys (`hc_sk_...` prefix)
/// dispatch to the api_keys store; other bearer tokens are validated as JWT.
pub async fn require_auth(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // ── 0. UDS admin bypass (if the connection arrived on the admin UDS) ──
    if let Some(marker) = request.extensions().get::<LocalAdminMarker>().copied() {
        // Defensive peer-uid check: empty allow-list = "only the homecore
        // service user itself", unless the admin explicitly allows more.
        if !state.uds_uid_allowed(marker.peer_uid) {
            tracing::warn!(
                peer_uid = ?marker.peer_uid,
                method = %request.method(),
                path = %request.uri().path(),
                "Refused {} {} on the admin socket with 403: the connecting process's user id \
                 ({:?}) is not in [auth.admin_uds] allowed_uids. Add it there to let it in",
                request.method(),
                request.uri().path(),
                marker.peer_uid
            );
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "UDS peer UID not permitted" })),
            )
                .into_response();
        }
        let claims = local_admin_claims(marker.peer_uid);
        request.extensions_mut().insert(claims);
        return next.run(request).await;
    }
    // ── 1. JWT validation (preferred) ─────────────────────────────────────
    // Always try the Bearer token first so that authenticated users on
    // whitelisted IPs get their real claims (required for change-password
    // and other identity-sensitive endpoints).
    let bearer_token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_of)
        .map(|t| t.to_string());

    let remote_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| canonical_ip(ci.0.ip()));

    if let Some(token) = bearer_token {
        // API key path — `hc_sk_...` tokens are validated against the
        // api_keys table, not the JWT signing secret.
        if let Some(body) = token.strip_prefix(API_KEY_PREFIX) {
            match verify_api_key(&state, &token, body, remote_ip).await {
                Ok(claims) => {
                    request.extensions_mut().insert(claims);
                    return next.run(request).await;
                }
                Err(resp) => return *resp,
            }
        }

        match state.jwt.validate(&token) {
            Ok(claims) => {
                // Signature and expiry are good; the token may still have been
                // invalidated server-side by a password change. See
                // `token_version_current`.
                if let Err(resp) = token_version_current(&state, &claims).await {
                    return *resp;
                }
                request.extensions_mut().insert(claims);
                return next.run(request).await;
            }
            Err(_) => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "invalid or expired token" })),
                )
                    .into_response();
            }
        }
    }

    // ── 2. IP whitelist fallback (deprecated — use UDS + API keys) ─────────
    // Only grant whitelist access when the client did not present any token.
    // This ensures whitelisted IPs can call the API without a token while
    // still receiving their real JWT claims when one is provided.
    //
    // The CIDR whitelist was the original "localhost admin bypass" and is
    // being replaced by the UDS admin listener — see auth.admin_uds config.
    // Kept functional for one release so operators can migrate; emits a
    // warn-level log on every bypass.
    if !state.whitelist.is_empty() {
        if let Some(ip) = remote_ip {
            if state.whitelist.iter().any(|net| net.contains(&ip)) {
                let method = request.method().clone();
                let path = request.uri().path().to_string();
                // The address is trusted; a web page open in a browser there
                // is not. Any page could have that browser send a request
                // here with no credential (a form, or a `fetch` that needs
                // no preflight: one with no JSON body), and it ran as an
                // admin: restart homeCore, stop a plugin, run a scene.
                if let Some(from) = sent_by_another_site(request.headers(), request.uri()) {
                    tracing::warn!(
                        %ip,
                        %method,
                        %path,
                        from = %from,
                        "Refused {method} {path} from {ip} with 403: it came with no credential \
                         from a browser page of another site ({from}), and [auth] whitelist \
                         trusts the programs at {ip}, not the pages its browser opens. A page \
                         that should call homeCore sends a token or an API key"
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": "a request from another site's page needs a credential"
                        })),
                    )
                        .into_response();
                }
                tracing::warn!(
                    %ip,
                    %method,
                    %path,
                    "{method} {path} from {ip} came with no credential and was let in as an \
                     admin, because {ip} is in [auth] whitelist. That rule is going away: \
                     give whatever runs there an API key (Settings › People › API keys), \
                     or use the admin socket (auth.admin_uds)"
                );
                let claims = whitelist_claims();
                request.extensions_mut().insert(claims);
                return next.run(request).await;
            }
        }
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "missing or malformed Authorization header" })),
    )
        .into_response()
}

/// Where a browser says a request came from, when that is a page of another
/// site: `None` for one a program sent (no such headers) and for a page of
/// this server's own.
///
/// A browser marks every request a page makes: `Sec-Fetch-Site` (anything
/// but `same-origin`, or `none` for an address typed by a person, is another
/// site's page), and on older ones `Origin`, which must then name this
/// server as the request's `Host` does. Scripts, curl, the web app's server
/// and hc-cli send neither.
pub(crate) fn sent_by_another_site(
    headers: &axum::http::HeaderMap,
    uri: &axum::http::Uri,
) -> Option<String> {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(site) = text("sec-fetch-site") {
        let site = site.trim();
        if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
            return Some(format!("Sec-Fetch-Site: {site}"));
        }
        return None;
    }
    let origin = text("origin")?.trim();
    // `scheme://host[:port]`; `null` for a sandboxed page or a file.
    let named = origin.split_once("://").map(|(_, host)| host);
    let here = text("host").or_else(|| uri.authority().map(|a| a.as_str()));
    match (named, here) {
        (Some(named), Some(here)) if named.eq_ignore_ascii_case(here.trim()) => None,
        _ => Some(format!("Origin: {origin}")),
    }
}

/// Validate a credential that arrived in a query parameter.
///
/// **The same dispatch the header path uses**, and it exists because the two
/// had drifted. A browser cannot set a header on a WebSocket upgrade, so
/// `/events/stream`, `/logs/stream` and the media routes take `?token=` — and
/// each validated it as a JWT, which meant an API key opened none of them.
/// That made a key a credential for half the API: a wall panel authenticated
/// with one would load its dashboard and then never hear another word from the
/// house, showing a frozen picture with nothing saying why.
///
/// Keys are the credential for exactly that kind of caller, so they work here
/// on the same terms as anywhere else.
pub(crate) async fn validate_query_token(
    state: &AppState,
    token: &str,
    remote_ip: IpAddr,
) -> Result<Claims, Box<Response>> {
    if token.is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing token query parameter" })),
        )
            .into_response()
            .into());
    }

    if let Some(body) = token.strip_prefix(API_KEY_PREFIX) {
        return match verify_api_key(state, token, body, Some(canonical_ip(remote_ip))).await {
            Ok(claims) => Ok(claims),
            Err(resp) => Err(resp),
        };
    }

    // The JWT branch is ws.rs's, which has the unit tests for every way a
    // token can be wrong and needs no store to run.
    match crate::ws::validate_ws_token(Some(token), &state.jwt) {
        Ok(claims) => {
            // A session a password change killed must not keep a stream open.
            // The header path has always checked this and the events stream
            // never did, so routing both through here closes that too.
            token_version_current(state, &claims).await?;
            Ok(claims)
        }
        Err(boxed) => Err(boxed),
    }
}

/// Validate a bearer token with the `hc_sk_` prefix against the api_keys
/// store. On success, returns synthetic `Claims` carrying the API key's
/// owner identity and granted scopes.
/// How often a key's `last_used_at` is written: at most once a minute, so a
/// busy key is not a store write with every request.
const LAST_USED_EVERY: chrono::Duration = chrono::Duration::seconds(60);

/// Keys whose secret already passed Argon2, by key id: the stored hash it
/// passed against and a SHA-256 of the token presented. Argon2 costs ~40 ms
/// of CPU and 19 MiB, and every request with a key used to pay it; a key's
/// tokens are 256-bit random, so a SHA-256 match is as good a check. The
/// record is still read from the store on every request, so a revoked,
/// expired or narrowed key takes effect at once, and a rotated key's new hash
/// misses here and is verified again. Only keys that passed are kept, one
/// entry per key — but plugin keys are made anew at every plugin start and
/// their entries never come out, so past [`VERIFIED_MAX`] the map starts over
/// (the keys still in use pay Argon2 once more).
static VERIFIED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<uuid::Uuid, (String, [u8; 32])>>,
> = std::sync::LazyLock::new(Default::default);

/// Far more keys than a house uses at once.
const VERIFIED_MAX: usize = 4096;

fn token_fingerprint(full_token: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(full_token.as_bytes()).into()
}

fn verified_before(id: uuid::Uuid, stored_hash: &str, full_token: &str) -> bool {
    let fp = token_fingerprint(full_token);
    VERIFIED
        .lock()
        .map(|m| {
            m.get(&id)
                .is_some_and(|(hash, seen)| hash == stored_hash && *seen == fp)
        })
        .unwrap_or(false)
}

fn remember_verified(id: uuid::Uuid, stored_hash: &str, full_token: &str) {
    let fp = token_fingerprint(full_token);
    if let Ok(mut m) = VERIFIED.lock() {
        if m.len() >= VERIFIED_MAX && !m.contains_key(&id) {
            m.clear();
        }
        m.insert(id, (stored_hash.to_string(), fp));
    }
}

async fn verify_api_key(
    state: &AppState,
    full_token: &str,
    body: &str,
    remote_ip: Option<IpAddr>,
) -> Result<Claims, Box<Response>> {
    let Some(prefix) = api_key::lookup_prefix_from_body(body) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "malformed API key" })),
        )
            .into_response()
            .into());
    };

    let record = match state.store.get_api_key_by_prefix(prefix).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid API key" })),
            )
                .into_response()
                .into());
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Could not check an API key against the key store: {e}. The request was \
                 refused with 500; check the data directory's disk"
            );
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "auth store unavailable" })),
            )
                .into_response()
                .into());
        }
    };

    let now = chrono::Utc::now();
    if !record.is_usable(now) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "API key revoked or expired" })),
        )
            .into_response()
            .into());
    }

    let cidrs = record.allowed_cidrs.clone();
    let ok = if verified_before(record.id, &record.hash, full_token) {
        true
    } else {
        // Hash verification is CPU-bound — run on a blocking thread.
        let stored_hash = record.hash.clone();
        let token_owned = full_token.to_string();
        let ok =
            tokio::task::spawn_blocking(move || api_key::verify_token(&token_owned, &stored_hash))
                .await
                .unwrap_or(false);
        if ok {
            remember_verified(record.id, &record.hash, full_token);
        }
        ok
    };
    if !ok {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid API key" })),
        )
            .into_response()
            .into());
    }

    // Checked after the secret, so a wrong address says nothing about whether
    // a guessed key exists.
    if !address_allowed(&cidrs, remote_ip) {
        tracing::warn!(
            key = %record.label,
            ip = ?remote_ip,
            "Refused API key {:?} with 403: it was used from {}, which is outside the addresses \
             it is limited to ({}). Use it from an allowed address or change the key's limits",
            record.label,
            remote_ip.map_or_else(|| "an unknown address".to_string(), |ip| ip.to_string()),
            cidrs.join(", ")
        );
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "this API key may not be used from this address" })),
        )
            .into_response()
            .into());
    }

    // Fire-and-forget: update last_used_at without blocking the request, at
    // most once a minute per key. It is a store write, which would otherwise
    // come with every request and queue behind device state writes.
    if record
        .last_used_at
        .is_none_or(|t| now.signed_duration_since(t) >= LAST_USED_EVERY)
    {
        let store_handle = state.store.clone();
        let id = record.id;
        tokio::spawn(async move {
            if let Err(e) = store_handle.touch_api_key_last_used(id).await {
                tracing::debug!(error = %e, "touch_api_key_last_used failed");
            }
        });
    }

    Ok(Claims {
        sub: format!("api_key:{}", record.label),
        uid: record.owner_uid.to_string(),
        exp: u64::MAX,     // Expiry already enforced by record.is_usable.
        role: Role::Admin, // Role is decorative when an Actor is present —
        // scope enforcement uses `scopes` directly.
        // A display holds what a display may do now, not what was stored
        // when it was made: displays from before 0.1.81 were given
        // `devices:write`, which they no longer have.
        scopes: if record.display {
            hc_auth::user::display_scopes()
        } else {
            record.scopes.clone()
        },
        actor: Some(Actor::ApiKey {
            id: record.id,
            owner_uid: record.owner_uid,
            label: record.label,
        }),
        // Not password-backed; `token_version_current` skips API-key claims.
        tv: 0,
        sid: None,
    })
}

/// Reject a JWT that a password change has invalidated.
///
/// A signed, unexpired JWT is not sufficient on its own: changing a password
/// bumps `User::token_version`, and every token minted before that carries the
/// older `Claims::tv`. Comparing the two is what turns a password change into
/// an actual session revocation rather than a cosmetic one.
///
/// Only password-backed tokens are checked. API keys are a separate credential
/// with their own revocation path (`revoke_api_key`) and are deliberately left
/// alive by a password change; UDS and whitelist claims are synthetic and have
/// no user record behind them. Those all short-circuit before the store read,
/// so the common machine-to-machine paths stay lookup-free.
///
/// Costs one redb read per authenticated user request. If that ever shows up in
/// a profile, the fix is a uid→version cache in `AppState` invalidated on bump,
/// not dropping the check.
///
/// Fails closed: a user record that cannot be read, or no longer exists, denies
/// the request. A deleted user's outstanding tokens die here too, which they
/// previously did not.
pub(crate) async fn token_version_current(
    state: &AppState,
    claims: &Claims,
) -> Result<(), Box<Response>> {
    // Synthetic principals carry no password and no user record.
    if !claims.actor().is_user() {
        return Ok(());
    }

    let deny = || {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "token has been invalidated — sign in again" })),
        )
            .into_response()
    };

    // A session that has been ended — signed out, or ended from another
    // device — takes its access tokens with it.
    if claims.sid.is_some_and(|sid| state.session_ended(sid)) {
        return Err(deny().into());
    }

    let Ok(uid) = uuid::Uuid::parse_str(&claims.uid) else {
        tracing::warn!(
            uid = %claims.uid,
            user = %claims.sub,
            "Refused a sign-in token for {}: its user id {:?} is not a valid id, so it can't be \
             matched to a user. The client must sign in again",
            claims.sub,
            claims.uid
        );
        return Err(deny().into());
    };

    match state.store.get_user_by_id(uid).await {
        Ok(Some(user)) if user.token_version == claims.tv => Ok(()),
        Ok(Some(user)) => {
            tracing::debug!(
                %uid,
                token_tv = claims.tv,
                current_tv = user.token_version,
                "rejected a token predating a password change"
            );
            Err(deny().into())
        }
        Ok(None) => {
            tracing::debug!(%uid, "rejected a token for a user that no longer exists");
            Err(deny().into())
        }
        Err(e) => {
            tracing::error!(
                %uid,
                user = %claims.sub,
                error = %e,
                "Could not look up user {} ({uid}) while checking their sign-in token: {e}. \
                 The request was refused with 401 and the client must sign in again; check \
                 the data directory's disk",
                claims.sub
            );
            Err(deny().into())
        }
    }
}

/// Synthetic Admin claims for a request arriving on the admin UDS.
/// `peer_uid` is recorded on the Actor so audit events can attribute.
pub fn local_admin_claims(peer_uid: Option<u32>) -> Claims {
    Claims {
        sub: "local_admin".into(),
        uid: "local_admin".into(),
        exp: u64::MAX,
        role: Role::Admin,
        scopes: Role::Admin.scopes(),
        actor: Some(Actor::LocalAdmin { peer_uid }),
        tv: 0,
        sid: None,
    }
}

/// Synthetic Admin claims injected for whitelisted source IPs.
/// The `uid` and `sub` identify the request as a whitelist bypass in logs.
pub fn whitelist_claims() -> Claims {
    Claims {
        sub: "whitelist".into(),
        uid: "whitelist".into(),
        exp: u64::MAX,
        role: Role::Admin,
        scopes: Role::Admin.scopes(),
        // CIDR whitelist bypass predates the Actor refactor and has no
        // meaningful user identity; LocalAdmin with peer_uid=None captures
        // "trusted transport, no known principal" for audit purposes.
        actor: Some(hc_auth::Actor::LocalAdmin { peer_uid: None }),
        tv: 0,
        sid: None,
    }
}

/// Extractor that pulls `Claims` from request extensions (inserted by `require_auth`).
/// Handlers add `AuthUser(claims): AuthUser` to receive the authenticated user.
pub struct AuthUser(pub Claims);

impl AuthUser {
    pub fn is_admin(&self) -> bool {
        self.0.is_admin()
    }
}

// No #[async_trait]: axum 0.8 declares FromRequestParts with a native
// `async fn` in trait, and the macro's desugaring no longer matches it.
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for AuthUser {
    type Rejection = (StatusCode, Json<serde_json::Value>);

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Claims>()
            .cloned()
            .map(AuthUser)
            .ok_or_else(|| {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "authentication required" })),
                )
            })
    }
}

// ---------------------------------------------------------------------------
// Scope guard extractors
// ---------------------------------------------------------------------------

/// Generate a zero-cost scope guard extractor.
///
/// The generated type implements `FromRequestParts`.  When used as a handler
/// parameter it causes Axum to reject the request with HTTP 403 before the
/// handler body runs if the authenticated user's JWT lacks the required scope.
/// The inner `Claims` are exposed as `.0` if the handler needs them.
macro_rules! scope_extractor {
    ($name:ident, $scope:literal) => {
        #[doc = concat!("Scope guard: requires `", $scope, "` in the JWT claims.")]
        pub struct $name(pub Claims);

        impl<S: Send + Sync> axum::extract::FromRequestParts<S> for $name {
            type Rejection = (StatusCode, Json<serde_json::Value>);

            async fn from_request_parts(
                parts: &mut axum::http::request::Parts,
                _state: &S,
            ) -> Result<Self, Self::Rejection> {
                let claims = parts
                    .extensions
                    .get::<Claims>()
                    .cloned()
                    .ok_or_else(|| {
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "authentication required" })),
                        )
                    })?;
                if !claims.has_scope($scope) {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": concat!("scope '", $scope, "' required") })),
                    ));
                }
                Ok(Self(claims))
            }
        }
    };
}

scope_extractor!(DevicesRead, "devices:read");
scope_extractor!(DevicesWrite, "devices:write");
scope_extractor!(AutomationsRead, "automations:read");
scope_extractor!(AutomationsWrite, "automations:write");
scope_extractor!(ScenesRead, "scenes:read");
scope_extractor!(ScenesWrite, "scenes:write");
scope_extractor!(AreasRead, "areas:read");
scope_extractor!(AreasWrite, "areas:write");
scope_extractor!(PluginsRead, "plugins:read");
scope_extractor!(PluginsWrite, "plugins:write");

/// Scope guard for commanding a device: `devices:write`, or `devices:command`
/// — which the household-member role holds (T5) so a family member can use
/// every device without being able to rename, move or delete one.
pub struct DevicesCommand(pub Claims);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for DevicesCommand {
    type Rejection = (StatusCode, Json<serde_json::Value>);

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let claims = parts.extensions.get::<Claims>().cloned().ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "authentication required" })),
            )
        })?;
        if !(claims.has_scope("devices:write") || claims.has_scope("devices:command")) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "scope 'devices:command' required" })),
            ));
        }
        Ok(Self(claims))
    }
}

/// Scope guard for running a scene: `scenes:write`, or `scenes:run` — which
/// a display key holds (H3) so a wall tablet can run scenes without being
/// able to change them.
pub struct ScenesRun(pub Claims);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ScenesRun {
    type Rejection = (StatusCode, Json<serde_json::Value>);

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let claims = parts.extensions.get::<Claims>().cloned().ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "authentication required" })),
            )
        })?;
        if !(claims.has_scope("scenes:write") || claims.has_scope("scenes:run")) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "scope 'scenes:run' required" })),
            ));
        }
        Ok(Self(claims))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The token in an `Authorization: Bearer <token>` header. The scheme is
/// matched in any case, as HTTP says it is. Matched exactly, `bearer <key>`
/// from a client that lowercases it was no token at all, and on a
/// whitelisted address the request went on as a local admin, whatever the
/// key was narrowed to.
pub(crate) fn bearer_of(header: &str) -> Option<&str> {
    let (scheme, token) = header.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim_start())
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use hc_auth::user::Role;
    use hc_auth::JwtService;
    use tower::ServiceExt; // for `oneshot`

    /// Minimal router that requires `DevicesRead` — used for all scope tests.
    fn make_router(jwt: JwtService) -> Router {
        let jwt = std::sync::Arc::new(jwt);
        Router::new()
            .route("/guarded", get(guarded_handler))
            .route("/guarded-write", get(guarded_write_handler))
            .route_layer(axum::middleware::from_fn_with_state(
                jwt.clone(),
                |axum::extract::State(j): axum::extract::State<std::sync::Arc<JwtService>>,
                 mut req: Request<Body>,
                 next: axum::middleware::Next| async move {
                    let auth_header = req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok());
                    let token = match auth_header.and_then(|h| h.strip_prefix("Bearer ")) {
                        Some(t) => t.to_string(),
                        None => {
                            return (
                                StatusCode::UNAUTHORIZED,
                                axum::Json(serde_json::json!({ "error": "missing auth" })),
                            )
                                .into_response()
                        }
                    };
                    match j.validate(&token) {
                        Ok(claims) => {
                            req.extensions_mut().insert(claims);
                            next.run(req).await
                        }
                        Err(_) => (
                            StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({ "error": "invalid token" })),
                        )
                            .into_response(),
                    }
                },
            ))
            .with_state(jwt)
    }

    async fn guarded_handler(_: DevicesRead) -> impl IntoResponse {
        StatusCode::OK
    }

    async fn guarded_write_handler(_: DevicesWrite) -> impl IntoResponse {
        StatusCode::OK
    }

    fn jwt() -> JwtService {
        JwtService::new_hs256(b"scope-test-secret-32-bytes-minimum", 24)
    }

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    #[tokio::test]
    async fn admin_token_passes_devices_read() {
        let svc = jwt();
        let token = svc.issue("uid", "alice", Role::Admin, 0).unwrap();
        let app = make_router(svc);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded")
                    .header("Authorization", bearer(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn user_token_passes_devices_read() {
        let svc = jwt();
        let token = svc.issue("uid", "bob", Role::User, 0).unwrap();
        let app = make_router(svc);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded")
                    .header("Authorization", bearer(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn readonly_token_passes_devices_read() {
        let svc = jwt();
        let token = svc.issue("uid", "carol", Role::ReadOnly, 0).unwrap();
        let app = make_router(svc);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded")
                    .header("Authorization", bearer(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn no_token_returns_401() {
        let svc = jwt();
        let app = make_router(svc);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn invalid_token_returns_401() {
        let svc = jwt();
        let app = make_router(svc);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded")
                    .header("Authorization", "Bearer not-a-jwt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// Token that has no scopes at all — simulates a token with a stripped-down
    /// role that lacks `devices:read`.  We build a Claims struct manually via
    /// `jsonwebtoken` since `JwtService::issue` always uses a known Role.
    #[tokio::test]
    async fn a_stale_scope_list_is_overruled_by_the_role() {
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let secret = b"scope-test-secret-32-bytes-minimum";
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        // A session minted before a scope existed looks exactly like this: the
        // role is right and the frozen list is short. It used to be refused,
        // which is what stranded every logged-in browser when 0.1.30 added
        // `skins:write` — a 403 is not a 401, so nothing refreshed it.
        let claims = Claims {
            sub: "dave".into(),
            uid: "uid-dave".into(),
            exp,
            role: hc_auth::user::Role::ReadOnly,
            scopes: vec![],
            actor: None,
            tv: 0,
            sid: None,
        };
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret),
        )
        .unwrap();

        let app = make_router(JwtService::new_hs256(secret, 24));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded")
                    .header("Authorization", bearer(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "read_only grants devices:read, so the role should allow it \
             however old the token is"
        );
    }

    #[tokio::test]
    async fn a_role_that_lacks_the_scope_is_still_refused() {
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let secret = b"scope-test-secret-32-bytes-minimum";
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        // Deriving from the role must not mean granting everything: read_only
        // has no devices:write, and a generously-stuffed scope list must not
        // buy one either.
        let claims = Claims {
            sub: "dave".into(),
            uid: "uid-dave".into(),
            exp,
            role: hc_auth::user::Role::ReadOnly,
            scopes: vec!["devices:write".into()],
            actor: None,
            tv: 0,
            sid: None,
        };
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret),
        )
        .unwrap();

        let app = make_router(JwtService::new_hs256(secret, 24));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded-write")
                    .header("Authorization", bearer(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn a_remembered_key_matches_only_its_own_token_and_stored_hash() {
        let id = uuid::Uuid::new_v4();
        assert!(!verified_before(id, "$argon2id$one", "hc_sk_right"));
        remember_verified(id, "$argon2id$one", "hc_sk_right");
        assert!(verified_before(id, "$argon2id$one", "hc_sk_right"));
        // Another token for the same key is verified properly, not waved through.
        assert!(!verified_before(id, "$argon2id$one", "hc_sk_wrong"));
        // A rotated key has a new hash, so even its old token is checked again.
        assert!(!verified_before(id, "$argon2id$two", "hc_sk_right"));
        // Another key never matches this one's entry.
        assert!(!verified_before(
            uuid::Uuid::new_v4(),
            "$argon2id$one",
            "hc_sk_right"
        ));
    }

    #[tokio::test]
    async fn an_api_key_is_judged_on_its_own_scopes_not_its_role() {
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let secret = b"scope-test-secret-32-bytes-minimum";
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        // API-key claims carry `role: Admin` as a placeholder because the role
        // is unused for keys. If scope checks derived from it, every key in the
        // house would become an administrator — so this is the guard on the
        // change above, at the layer that actually refuses requests.
        let claims = Claims {
            sub: "api_key:dashboard".into(),
            uid: uuid::Uuid::nil().to_string(),
            exp,
            role: hc_auth::user::Role::Admin,
            scopes: vec![],
            actor: Some(hc_auth::actor::Actor::ApiKey {
                id: uuid::Uuid::nil(),
                owner_uid: uuid::Uuid::nil(),
                label: "dashboard".into(),
            }),
            tv: 0,
            sid: None,
        };
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret),
        )
        .unwrap();

        let app = make_router(JwtService::new_hs256(secret, 24));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/guarded")
                    .header("Authorization", bearer(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "a key granted nothing may do nothing, whatever its role says"
        );
    }

    #[tokio::test]
    async fn readonly_token_blocked_on_devices_write() {
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let secret = b"scope-test-secret-32-bytes-minimum";
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        // Only devices:read — no devices:write.
        let claims = Claims {
            sub: "dave".into(),
            uid: "uid-dave".into(),
            exp,
            role: hc_auth::user::Role::ReadOnly,
            scopes: vec!["devices:read".into()],
            actor: None,
            tv: 0,
            sid: None,
        };
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret),
        )
        .unwrap();

        // Router guarded by DevicesWrite.
        let jwt = std::sync::Arc::new(JwtService::new_hs256(secret, 24));
        let app = Router::new()
            .route("/write", get(write_handler))
            .route_layer(axum::middleware::from_fn_with_state(
                jwt.clone(),
                |axum::extract::State(j): axum::extract::State<std::sync::Arc<JwtService>>,
                 mut req: Request<Body>,
                 next: axum::middleware::Next| async move {
                    let token = req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|h| h.strip_prefix("Bearer "))
                        .map(|t| t.to_string());
                    match token.and_then(|t| j.validate(&t).ok()) {
                        Some(claims) => {
                            req.extensions_mut().insert(claims);
                            next.run(req).await
                        }
                        None => StatusCode::UNAUTHORIZED.into_response(),
                    }
                },
            ))
            .with_state(jwt);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/write")
                    .header("Authorization", bearer(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    async fn write_handler(_: DevicesWrite) -> impl IntoResponse {
        StatusCode::OK
    }
}

/// IPv4-mapped IPv6 (`::ffff:10.0.0.5`) as the IPv4 address it is, so a
/// dual-stack listener matches IPv4 entries.
pub(crate) fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Whether a key limited to `cidrs` may be used from `ip`.
///
/// No limit, any address. A limit fails closed: no address to judge, or no
/// entry that reads as an address or a network, and the key is refused — a
/// limit that cannot be read must not become no limit. A bare address is that
/// one address. The address is the connection's own; through a proxy, such as
/// the UI server, that is the proxy's.
pub(crate) fn address_allowed(cidrs: &[String], ip: Option<IpAddr>) -> bool {
    if cidrs.is_empty() {
        return true;
    }
    let Some(ip) = ip.map(canonical_ip) else {
        return false;
    };
    cidrs.iter().any(|c| match parse_cidr(c) {
        Some(net) => net.contains(&ip),
        None => false,
    })
}

/// A network (`192.168.1.0/24`) or one address (`192.168.1.5`), or `None`.
pub(crate) fn parse_cidr(s: &str) -> Option<ipnet::IpNet> {
    let s = s.trim();
    s.parse::<ipnet::IpNet>()
        .ok()
        .or_else(|| s.parse::<IpAddr>().ok().map(ipnet::IpNet::from))
}

#[cfg(test)]
mod address_tests {
    use super::{address_allowed, parse_cidr};
    use std::net::IpAddr;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }
    fn cidrs(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn no_limit_is_anywhere() {
        assert!(address_allowed(&[], ip("8.8.8.8")));
        assert!(address_allowed(&[], None));
    }

    #[test]
    fn a_network_or_one_address() {
        let l = cidrs(&["192.168.1.0/24", "192.168.5.7"]);
        assert!(address_allowed(&l, ip("192.168.1.10")));
        assert!(address_allowed(&l, ip("192.168.5.7")));
        assert!(!address_allowed(&l, ip("192.168.5.8")));
        assert!(!address_allowed(&l, ip("192.168.2.1")));
        // A dual-stack listener reports IPv4 callers as mapped IPv6.
        assert!(address_allowed(&l, ip("::ffff:192.168.1.9")));
    }

    #[test]
    fn a_limit_fails_closed() {
        assert!(!address_allowed(&cidrs(&["192.168.1.0/24"]), None));
        assert!(!address_allowed(
            &cidrs(&["not an address"]),
            ip("192.168.1.1")
        ));
        assert!(parse_cidr("fd00::/8").is_some());
        assert!(parse_cidr(" 10.0.0.1 ").is_some());
        assert!(parse_cidr("10.0.0.0/33").is_none());
    }

    #[test]
    fn the_bearer_scheme_is_read_in_any_case() {
        assert_eq!(super::bearer_of("Bearer abc"), Some("abc"));
        assert_eq!(super::bearer_of("bearer abc"), Some("abc"));
        assert_eq!(super::bearer_of("BEARER  abc"), Some("abc"));
        assert_eq!(super::bearer_of("Basic abc"), None);
        assert_eq!(super::bearer_of("Bearer "), None);
        assert_eq!(super::bearer_of("Bearerabc"), None);
    }

    /// A program's request carries no word of a page; a page of this server
    /// is its own; anything else a browser marks is another site's.
    #[test]
    fn a_browser_says_when_a_request_is_another_sites() {
        let from = |pairs: &[(&str, &str)]| {
            let mut headers = axum::http::HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    value.parse().unwrap(),
                );
            }
            super::sent_by_another_site(&headers, &"/api/v1/devices".parse().unwrap())
        };
        // curl, a script, the web app's server (Node sends `sec-fetch-mode`).
        assert_eq!(from(&[("host", "core:8080")]), None);
        assert_eq!(
            from(&[("host", "core:8080"), ("sec-fetch-mode", "cors")]),
            None
        );
        // A page of this server's own, and an address typed by a person.
        assert_eq!(from(&[("sec-fetch-site", "same-origin")]), None);
        assert_eq!(from(&[("sec-fetch-site", "none")]), None);
        assert_eq!(
            from(&[("host", "Core:8080"), ("origin", "http://core:8080")]),
            None
        );
        // Another site's page, however the browser says it.
        assert!(from(&[("sec-fetch-site", "cross-site")]).is_some());
        assert!(from(&[("sec-fetch-site", "same-site")]).is_some());
        assert!(from(&[("host", "core:8080"), ("origin", "https://evil.example")]).is_some());
        assert!(from(&[("host", "core:8080"), ("origin", "http://core:5173")]).is_some());
        assert!(from(&[("host", "core:8080"), ("origin", "null")]).is_some());
        // What the browser states outright wins over an Origin that looks right.
        assert!(from(&[
            ("host", "core:8080"),
            ("origin", "http://core:8080"),
            ("sec-fetch-site", "cross-site"),
        ])
        .is_some());
    }
}
