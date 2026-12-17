//! `/broker/*` (core 0.1.133): who is connected to the embedded broker and
//! from where, who it keeps knocking off, and the logins it refuses.
//! Admins only.
//!
//! Built so a remote operator can find a second copy of a plugin without a
//! shell on the host: two live connections can't share a client id, but the
//! one knocked off shows in `recent` with its peer address, and
//! `knocked_off` counts the fight. The deny list then refuses one of them
//! at its next login. See `hc_broker::connections`.

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use hc_broker::{Connection, DenyEntry, DenyError, Login};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{auth_middleware::AuthUser, AppState};

/// What the API holds of the embedded broker.
#[derive(Clone)]
pub struct BrokerState {
    pub watch: hc_broker::BrokerWatch,
    pub knocked: hc_broker::KnockedOff,
}

/// The shortest and longest a deny entry may last, and its default.
pub const DENY_MIN_SECS: i64 = 60;
pub const DENY_MAX_SECS: i64 = 7 * 24 * 3600;
pub const DENY_DEFAULT_SECS: i64 = 3600;

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn broker_for_admin(s: &AppState, claims: &hc_auth::Claims) -> Result<BrokerState, Box<Response>> {
    if !claims.is_admin() {
        return Err(Box::new(err(StatusCode::FORBIDDEN, "admin role required")));
    }
    s.broker.clone().ok_or_else(|| {
        Box::new(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "homeCore is using an external MQTT broker; ask that broker who is connected",
        ))
    })
}

fn connection_json(c: &Connection, knock_offs: usize) -> Value {
    let mut v = json!({
        "id": c.id,
        "client_id": c.client_id,
        "user": c.user,
        "peer": c.peer.map(|p| p.to_string()),
        "listener": c.listener,
        "connected_at": c.connected_at,
        "login": c.login.as_ref().map(Login::as_str),
        "replaced": c.replaced,
        "knock_offs": knock_offs,
    });
    if let Some(Login::Denied(id)) = &c.login {
        v["deny_id"] = json!(id);
    }
    if let Some(at) = c.closed_at {
        v["closed_at"] = json!(at);
        v["reason"] = json!(c.reason);
    }
    v
}

pub fn deny_json(e: &DenyEntry) -> Value {
    json!({
        "id": e.id,
        "client_id": e.client_id,
        "peer": e.peer.map(|p| p.to_string()),
        "label": e.label(),
        "reason": e.reason,
        "created_at": e.created_at,
        "expires_at": e.expires_at,
        "created_by": e.created_by,
        "refused": e.refused,
        "last_refused_at": e.last_refused_at,
    })
}

/// One client id the broker knocked off lately, as `knocked_off` lists it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct KnockedOffEntry {
    pub client_id: String,
    pub count: usize,
    pub first: chrono::DateTime<Utc>,
    pub last: chrono::DateTime<Utc>,
}

/// `knocked`, most knocked off first.
pub fn knocked_off_entries(
    knocked: &std::collections::HashMap<String, hc_broker::knocked::Knocks>,
) -> Vec<KnockedOffEntry> {
    let mut out: Vec<KnockedOffEntry> = knocked
        .iter()
        .map(|(id, k)| KnockedOffEntry {
            client_id: id.clone(),
            count: k.count,
            first: k.first,
            last: k.last,
        })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(a.client_id.cmp(&b.client_id)));
    out
}

/// The deny list as `GET /broker/deny` answers it.
pub fn deny_list_json(b: &BrokerState) -> Value {
    let entries: Vec<Value> = b.watch.deny.list().iter().map(deny_json).collect();
    json!({ "enforced": b.watch.deny.enforced(), "entries": entries })
}

/// `GET /broker/connections`.
pub async fn list_connections(State(s): State<AppState>, AuthUser(claims): AuthUser) -> Response {
    let b = match broker_for_admin(&s, &claims) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let knocked = b.knocked.since(Utc::now() - hc_broker::knocked::KEPT_FOR);
    let count = |c: &Connection| {
        c.client_id
            .as_deref()
            .and_then(|id| knocked.get(id))
            .map_or(0, |k| k.count)
    };
    let live: Vec<Value> = b
        .watch
        .connections
        .live()
        .iter()
        .map(|c| connection_json(c, count(c)))
        .collect();
    let recent: Vec<Value> = b
        .watch
        .connections
        .recent()
        .iter()
        .map(|c| connection_json(c, count(c)))
        .collect();
    let knocked_off = knocked_off_entries(&knocked);
    Json(json!({
        "live": live,
        "recent": recent,
        "knocked_off": knocked_off,
        "knocked_off_window_secs": hc_broker::knocked::KEPT_FOR.num_seconds(),
        "deny_enforced": b.watch.deny.enforced(),
    }))
    .into_response()
}

/// `GET /broker/deny`.
pub async fn list_deny(State(s): State<AppState>, AuthUser(claims): AuthUser) -> Response {
    let b = match broker_for_admin(&s, &claims) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    Json(deny_list_json(&b)).into_response()
}

#[derive(Deserialize)]
pub struct NewDeny {
    #[serde(default)]
    pub client_id: Option<String>,
    /// An IP address; a port, if given, is ignored.
    #[serde(default)]
    pub peer: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub reason: Option<String>,
}

fn parse_peer(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    s.parse::<IpAddr>()
        .ok()
        .or_else(|| s.parse::<SocketAddr>().ok().map(|a| a.ip()))
}

/// Whether `ip` is this machine: loopback, unspecified, or an address of
/// one of its own interfaces (one a socket can be bound to here).
fn this_host(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    ip.is_loopback() || ip.is_unspecified() || std::net::UdpSocket::bind((ip, 0)).is_ok()
}

/// What a new entry does and doesn't do, in plain words.
fn deny_note(enforced: bool) -> String {
    let mut note = String::from(
        "Refused from its next login: a client connected now stays connected until it \
         connects again.",
    );
    if !enforced {
        note.push_str(
            " This broker asks for no logins (no [[broker.clients]]), so nothing will be \
             refused until it does.",
        );
    }
    note
}

/// `POST /broker/deny`.
pub async fn add_deny(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Json(body): Json<NewDeny>,
) -> Response {
    let b = match broker_for_admin(&s, &claims) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let peer = match body.peer.as_deref().filter(|p| !p.trim().is_empty()) {
        None => None,
        Some(p) => match parse_peer(p) {
            Some(ip) => Some(ip),
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    format!("peer {p:?} is not an IP address"),
                )
            }
        },
    };
    let client_id = body.client_id.filter(|c| !c.trim().is_empty());
    if let (None, Some(ip)) = (&client_id, peer) {
        if this_host(ip) {
            return err(
                StatusCode::BAD_REQUEST,
                format!(
                    "{ip} is this machine's own address: every plugin homeCore runs connects \
                     from it, so refusing everything from it would lock them all out. Give the \
                     client_id to refuse as well."
                ),
            );
        }
    }
    let secs = body.duration_secs.unwrap_or(DENY_DEFAULT_SECS);
    if !(DENY_MIN_SECS..=DENY_MAX_SECS).contains(&secs) {
        return err(
            StatusCode::BAD_REQUEST,
            format!("duration_secs must be from {DENY_MIN_SECS} to {DENY_MAX_SECS} (7 days)"),
        );
    }
    let reason = body.reason.filter(|r| !r.trim().is_empty());
    match b.watch.deny.add(
        client_id,
        peer,
        chrono::Duration::seconds(secs),
        reason,
        Some(claims.sub.clone()),
    ) {
        Ok(e) => {
            tracing::warn!(
                deny_id = %e.id,
                what = %e.label(),
                by = %claims.sub,
                expires_at = %e.expires_at,
                "Broker deny list: {} added {}, refused until {}{}",
                claims.sub,
                e.label(),
                e.expires_at,
                e.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()
            );
            let enforced = b.watch.deny.enforced();
            let mut v = deny_json(&e);
            v["enforced"] = json!(enforced);
            v["note"] = json!(deny_note(enforced));
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e @ DenyError::Empty) => err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e @ DenyError::Protected(_)) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// `DELETE /broker/deny/{id}`.
pub async fn remove_deny(
    State(s): State<AppState>,
    AuthUser(claims): AuthUser,
    Path(id): Path<String>,
) -> Response {
    let b = match broker_for_admin(&s, &claims) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    match b.watch.deny.remove(&id) {
        Some(e) => {
            tracing::info!(
                deny_id = %e.id,
                what = %e.label(),
                by = %claims.sub,
                "Broker deny list: {} removed {}, which may connect again",
                claims.sub,
                e.label()
            );
            StatusCode::NO_CONTENT.into_response()
        }
        None => err(StatusCode::NOT_FOUND, format!("no deny entry {id}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::extract::ConnectInfo;
    use axum::http::Request as HttpRequest;
    use hc_auth::{Role, User};
    use tower::ServiceExt;
    use uuid::Uuid;

    async fn call(
        app: &axum::Router,
        method: &str,
        path: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let text = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let mut req = HttpRequest::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("content-length", text.len())
            .body(Body::from(text))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from((
                [10, 9, 8, 7],
                1234,
            ))));
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn make_app(broker: Option<BrokerState>) -> (axum::Router, String, String) {
        let base = std::env::temp_dir().join(format!("hc_api_broker_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let mut tokens = Vec::new();
        const SECRET: &[u8] = b"broker-handlers-secret-32-bytes!!";
        for (name, role) in [("ada", Role::Admin), ("bob", Role::User)] {
            let u = User {
                id: Uuid::new_v4(),
                username: name.into(),
                password_hash: hc_auth::hash_pin("correct horse").unwrap(),
                role,
                created_at: Utc::now(),
                token_version: 0,
                pin_hash: None,
            };
            store.create_user(&u).await.unwrap();
            tokens.push(
                hc_auth::JwtService::new_hs256(SECRET, 24)
                    .issue(&u.id.to_string(), name, role, 0)
                    .unwrap(),
            );
        }
        let mut state = crate::AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(SECRET, 24),
        ));
        if let Some(b) = broker {
            state = state.with_broker(b.watch, b.knocked);
        }
        let user = tokens.pop().unwrap();
        let admin = tokens.pop().unwrap();
        (crate::router(state, None), admin, user)
    }

    fn broker() -> BrokerState {
        BrokerState {
            watch: hc_broker::BrokerWatch {
                deny: hc_broker::DenyList::protecting(["internal.core"]),
                ..Default::default()
            },
            knocked: hc_broker::KnockedOff::new(),
        }
    }

    #[tokio::test]
    async fn the_deny_list_is_admin_only_checked_and_audited() {
        let b = broker();
        let (app, admin, user) = make_app(Some(b.clone())).await;

        let (st, _) = call(&app, "GET", "/broker/deny", &user, Value::Null).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let body = json!({"client_id": "plugin.hue", "peer": "10.0.0.5:51234", "duration_secs": 600, "reason": "second copy"});
        let (st, _) = call(&app, "POST", "/broker/deny", &user, body.clone()).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, made) = call(&app, "POST", "/broker/deny", &admin, body).await;
        assert_eq!(st, StatusCode::CREATED, "{made}");
        assert_eq!(made["client_id"], "plugin.hue");
        assert_eq!(made["peer"], "10.0.0.5");
        assert_eq!(made["label"], "plugin.hue from 10.0.0.5");
        assert_eq!(made["created_by"], "ada");
        let id = made["id"].as_str().unwrap().to_string();
        assert!(b
            .watch
            .deny
            .refuses("plugin.hue", Some("10.0.0.5".parse().unwrap()))
            .is_some());

        for bad in [
            json!({"client_id": "internal.core"}),
            json!({}),
            json!({"peer": "not-an-ip"}),
            json!({"client_id": "x", "duration_secs": 5}),
        ] {
            let (st, e) = call(&app, "POST", "/broker/deny", &admin, bad.clone()).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{bad} {e}");
        }

        let (_, list) = call(&app, "GET", "/broker/deny", &admin, Value::Null).await;
        assert_eq!(list["entries"].as_array().unwrap().len(), 1);
        assert_eq!(list["entries"][0]["refused"], 1);

        let (st, _) = call(
            &app,
            "DELETE",
            &format!("/broker/deny/{id}"),
            &admin,
            Value::Null,
        )
        .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (st, _) = call(
            &app,
            "DELETE",
            &format!("/broker/deny/{id}"),
            &admin,
            Value::Null,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        let (_, audit) = call(
            &app,
            "GET",
            "/audit?target_kind=broker_deny",
            &admin,
            Value::Null,
        )
        .await;
        let rows: Vec<(String, String, String)> = audit
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["event_type"].as_str().unwrap().to_string(),
                    e["target_id"].as_str().unwrap_or("").to_string(),
                    e["detail"]["name"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        let label = "plugin.hue from 10.0.0.5".to_string();
        assert_eq!(
            rows,
            vec![
                ("broker.deny_removed".into(), id.clone(), label.clone()),
                ("broker.deny_added".into(), id, label),
            ]
        );
        assert_eq!(audit[0]["actor_label"], "user:ada");
    }

    /// Refusing everything from this machine would lock out every plugin
    /// homeCore runs: refused, with why. One client id from it is fine.
    #[tokio::test]
    async fn this_machine_s_own_address_alone_is_not_denied() {
        let (app, admin, _) = make_app(Some(broker())).await;
        for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "0.0.0.0"] {
            let (st, e) = call(
                &app,
                "POST",
                "/broker/deny",
                &admin,
                json!({ "peer": peer }),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{peer} {e}");
            assert!(
                e["error"].as_str().unwrap().contains("lock them all out"),
                "{e}"
            );
        }
        let (st, made) = call(
            &app,
            "POST",
            "/broker/deny",
            &admin,
            json!({ "peer": "127.0.0.1", "client_id": "plugin.copy" }),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{made}");

        // Somewhere else, alone, is fine; the answer says what it does.
        let (st, made) = call(
            &app,
            "POST",
            "/broker/deny",
            &admin,
            json!({ "peer": "192.0.2.10" }),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{made}");
        assert_eq!(made["enforced"], false);
        let note = made["note"].as_str().unwrap();
        assert!(note.contains("stays connected"), "{note}");
        assert!(note.contains("nothing will be refused"), "{note}");
    }

    #[test]
    fn the_note_says_nothing_is_refused_only_when_it_isn_t() {
        assert!(!deny_note(true).contains("nothing will be refused"));
        assert!(deny_note(false).contains("nothing will be refused"));
    }

    #[tokio::test]
    async fn connections_are_listed_for_admins_and_need_the_embedded_broker() {
        let b = broker();
        b.knocked.record("plugin.hue", Utc::now());
        let (app, admin, user) = make_app(Some(b)).await;
        let (st, _) = call(&app, "GET", "/broker/connections", &user, Value::Null).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, v) = call(&app, "GET", "/broker/connections", &admin, Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["live"], json!([]));
        assert_eq!(v["recent"], json!([]));
        assert_eq!(v["knocked_off"][0]["client_id"], "plugin.hue");
        assert_eq!(v["knocked_off"][0]["count"], 1);
        assert_eq!(v["deny_enforced"], false);

        let (app, admin, _) = make_app(None).await;
        let (st, _) = call(&app, "GET", "/broker/connections", &admin, Value::Null).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    }
}
