//! GET /api/v1/logs/stream — live log streaming over WebSocket.
//!
//! Query parameters:
//!   token=<JWT>         Authentication (same as /events/stream)
//!   level=info          Minimum log level (error|warn|info|debug|trace)
//!   target=hc_core      Optional target prefix filter
//!   history=50          Lines of ring-buffer history to send first (max 500)
//!   q=duplicate         Case-insensitive substring of the message or fields (0.1.133)
//!   notices=true        Also send `{"type":"lagged","dropped":N}` when this
//!                       client was too slow and lines were dropped

use crate::metrics::MetricsCollector;
use crate::ws::{register_connection, send_bounded, WsConnections};
use crate::AppState;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use hc_types::LogLine;
use serde::Deserialize;
use serde_json::json;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::debug;

/// Shared state for the log streaming endpoint, held in `AppState`.
#[derive(Clone)]
pub struct LogStreamState {
    pub tx: broadcast::Sender<LogLine>,
    pub ring: Arc<Mutex<VecDeque<LogLine>>>,
}

#[derive(Deserialize)]
pub struct LogStreamQuery {
    pub token: Option<String>,
    #[serde(default = "default_level")]
    pub level: String,
    pub target: Option<String>,
    /// Only lines forwarded by this plugin. Exact match on the id core stamps
    /// from the MQTT topic, so it catches everything the plugin's process
    /// emitted — its own modules, the SDK's and its dependencies' — which a
    /// `target` prefix cannot.
    pub plugin_id: Option<String>,
    /// Case-insensitive substring of the message or any field (core 0.1.133).
    pub q: Option<String>,
    #[serde(default = "default_history")]
    pub history: usize,
    /// Also send a notice frame when lines were dropped for this client (see
    /// [`lagged_notice`]). Asked for, not sent to everyone: the web app
    /// takes every frame for a log line.
    #[serde(default)]
    pub notices: bool,
    /// Optional per-tab fingerprint, mirrors `/events/stream`. Surfaces
    /// in the active-connection registry (OPS-1 piece 3) so an operator
    /// can tell apart simultaneous logs/stream subscribers.
    pub client_id: Option<String>,
}

fn default_level() -> String {
    "info".to_string()
}
fn default_history() -> usize {
    50
}

/// A network caller of `/logs/stream`: its claims, and the name it has in the
/// connection list.
async fn authenticate(
    state: &AppState,
    params: &LogStreamQuery,
    ip: IpAddr,
) -> Result<(hc_auth::Claims, String), Box<Response>> {
    let is_whitelisted =
        !state.whitelist.is_empty() && state.whitelist.iter().any(|net| net.contains(&ip));

    // `user` for the active-connection registry. Whitelisted callers
    // are recorded as "whitelist"; JWT callers as the validated subject.
    //
    // A token, when one is sent, is judged as itself, as on /events/stream
    // and in REST: a person's browser behind a whitelisted proxy that sends
    // its own token was let in as an admin here.
    let token = params.token.as_deref().unwrap_or("");
    let claims = if token.is_empty() && is_whitelisted {
        crate::auth_middleware::whitelist_claims()
    } else {
        // The same dispatch every other credential path uses: an API key
        // against the api_keys store, anything else as a JWT. A key that
        // opened the event stream and not this one would be a credential with
        // an undocumented hole in it.
        match crate::auth_middleware::validate_query_token(state, token, ip).await {
            // Logs say everything about the house — hosts, ids, errors with
            // their context. Admins only, like backups.
            Ok(claims) if !claims.is_admin() => {
                return Err(Box::new(
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": "admin role required" })),
                    )
                        .into_response(),
                ))
            }
            Ok(claims) => claims,
            Err(resp) => return Err(resp),
        }
    };
    let user = if token.is_empty() && is_whitelisted {
        "whitelist".to_string()
    } else {
        claims.sub.clone()
    };
    Ok((claims, user))
}

pub async fn log_stream_handler(
    ws: WebSocketUpgrade,
    Query(params): Query<LogStreamQuery>,
    State(state): State<AppState>,
    marker: crate::auth_middleware::MarkerExt,
    addr: crate::auth_middleware::AddrExt,
    headers: HeaderMap,
) -> Response {
    // Authenticate — same pattern as /events/stream. The admin socket is an
    // admin, and shows in the connection list as this machine.
    let (claims, ip, user) = match crate::auth_middleware::peer(&state, marker, addr) {
        Err(resp) => return *resp,
        Ok(crate::auth_middleware::Peer::LocalAdmin(c)) => {
            let user = c.sub.clone();
            (c, IpAddr::from(std::net::Ipv4Addr::LOCALHOST), user)
        }
        Ok(crate::auth_middleware::Peer::Remote(ip)) => {
            match authenticate(&state, &params, ip).await {
                Ok((c, user)) => (c, ip, user),
                Err(resp) => return *resp,
            }
        }
    };

    // Check that the log stream feature is enabled.
    let log_stream = match &state.log_stream {
        Some(ls) => ls.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "log streaming not enabled" })),
            )
                .into_response();
        }
    };

    let filter = LineFilter::new(
        &params.level,
        params.target.clone(),
        params.plugin_id.clone(),
        params.q.as_deref(),
    );
    let history_count = params.history.min(500);
    let notices = params.notices;
    let client_id = params.client_id.clone();
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let connections = state.ws_connections.clone();
    let metrics = state.metrics.clone();

    ws.on_upgrade(move |socket| {
        handle_socket(
            socket,
            log_stream,
            filter,
            (history_count, notices),
            connections,
            client_id,
            ip,
            user,
            user_agent,
            metrics,
            (state, claims),
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_socket(
    mut socket: WebSocket,
    state: LogStreamState,
    filter: LineFilter,
    (history_count, notices): (usize, bool),
    connections: WsConnections,
    client_id: Option<String>,
    ip: IpAddr,
    user: String,
    user_agent: Option<String>,
    metrics: Arc<MetricsCollector>,
    // Checked every half minute, as on /events/stream: a session signed out
    // or a key revoked went on receiving the logs until the socket dropped.
    (app, claims): (AppState, hc_auth::Claims),
) {
    // Register in the active-connection map; guard auto-removes on
    // every return path. OPS-1 piece 3.
    let _registry_guard =
        register_connection(&connections, "logs_stream", client_id, ip, user, user_agent);
    // Bump connect counter (OPS-1 piece 4); disconnect counter is
    // incremented after the labelled block below with the categorised
    // reason — same scheme as `/events/stream`.
    metrics
        .ws_connects_total
        .with_label_values(&["logs_stream"])
        .inc();

    // Send ring-buffer history first, then the live tail. Each break
    // path sets a `reason` label that flows through to the disconnect
    // counter and any future log-line we add.
    //
    //   history_send_failed — couldn't write a queued line to the socket
    //   event_send_failed   — couldn't write a live broadcast line
    //   notice_send_failed  — couldn't write a "lines were dropped" notice
    //   send_timeout        — a line took longer than ws::SEND_TIMEOUT to go out
    //   bus_closed          — log broadcast channel closed (server shutdown)
    //   socket_closed       — recv returned None (client went away)
    let reason: &'static str = 'sock: {
        // History, and a receiver for everything after it, taken together.
        // Subscribing only once the history had been sent lost every line
        // logged while it was going out.
        let (history, mut rx) = hc_logging::broadcast_layer::subscribe_with_history(
            &state.ring,
            &state.tx,
            history_count,
        );
        for line in history {
            if !filter.passes(&line) {
                continue;
            }
            if let Ok(json) = serde_json::to_string(&line) {
                let frame = Message::Text(json.into());
                if let Err(reason) = send_bounded(&mut socket, frame, "history_send_failed").await {
                    break 'sock reason;
                }
            }
        }

        // Live tail.
        let mut recheck = tokio::time::interval(std::time::Duration::from_secs(30));
        recheck.tick().await;
        loop {
            tokio::select! {
                _ = recheck.tick() => {
                    if let Err(reason) = crate::ws::credential_holds(&app, &claims).await {
                        let _ = send_bounded(&mut socket, Message::Close(None), reason).await;
                        break 'sock reason;
                    }
                }
                result = rx.recv() => {
                    match result {
                        Ok(line) => {
                            if !filter.passes(&line) {
                                continue;
                            }
                            match serde_json::to_string(&line) {
                                Ok(json) => {
                                    let frame = Message::Text(json.into());
                                    if let Err(reason) = send_bounded(&mut socket, frame, "event_send_failed").await {
                                        break 'sock reason;
                                    }
                                }
                                Err(e) => debug!(error = %e, "log_stream: serialise error"),
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            // Debug, not a warning: a warning is itself a
                            // line for a stream that is already behind.
                            debug!(
                                dropped = n,
                                notices,
                                "A log stream client read too slowly and lines were dropped for it; the stream goes on from the oldest line still held"
                            );
                            // The client was never told: its log simply had
                            // a hole in it.
                            if notices {
                                let frame = Message::Text(lagged_notice(n).into());
                                if let Err(reason) = send_bounded(&mut socket, frame, "notice_send_failed").await {
                                    break 'sock reason;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break 'sock "bus_closed",
                    }
                }
                result = socket.recv() => {
                    if result.is_none() { break 'sock "socket_closed"; }
                }
            }
        }
    };

    metrics
        .ws_disconnects_total
        .with_label_values(&["logs_stream", reason])
        .inc();
}

/// The frame a `notices=true` client gets when it read too slowly and
/// `dropped` lines went by unsent (counted before its filters, so at most
/// that many of the lines it asked for). Told apart from a log line by
/// `type`, which no line has.
fn lagged_notice(dropped: u64) -> String {
    json!({ "type": "lagged", "dropped": dropped }).to_string()
}

// ── REST log-tail endpoint (OPS-1 piece 2) ──────────────────────────────────
//
// `/api/v1/logs/stream` is WebSocket-only — friendly to browsers, hostile to
// `curl | jq` scripting. This REST companion serves the same ring-buffer
// contents synchronously so CLI tooling (and one-off troubleshooting from
// the operator's laptop) doesn't need a WS client.

const DEFAULT_TAIL_LIMIT: usize = 100;
const MAX_TAIL_LIMIT: usize = 1000;

#[derive(Deserialize)]
pub struct LogTailQuery {
    /// Minimum level (`error|warn|info|debug|trace`). Default: `info`.
    #[serde(default = "default_level")]
    pub level: String,
    /// Optional target prefix filter (matches `starts_with`, same as
    /// `/logs/stream`). Example: `target=hc_api::ws`.
    pub target: Option<String>,
    /// Only lines forwarded by this plugin — same exact match as
    /// `/logs/stream`, so a pane can load history and then stream with one
    /// filter rather than two that disagree.
    pub plugin_id: Option<String>,
    /// Case-insensitive substring of the message or any field (core 0.1.133).
    pub q: Option<String>,
    /// Read the warn-and-above lines kept on disk across restarts instead of
    /// the in-memory ring (core 0.1.133).
    #[serde(default)]
    pub persisted: bool,
    /// Optional RFC3339 timestamp; only lines newer than this are
    /// returned. Useful for incremental polling.
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    /// Only lines with a sequence greater than this (each line's `seq`):
    /// the way to follow the log. With it, `limit` takes the oldest matches,
    /// not the newest, so a reader pages forward and misses none.
    pub after_seq: Option<u64>,
    /// Maximum number of lines (default 100, cap 1000). Returns the
    /// most recent matching entries.
    pub limit: Option<usize>,
}

fn bad_request(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "admin role required" })),
    )
        .into_response()
}

fn unavailable(msg: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": msg })),
    )
        .into_response()
}

/// `GET /api/v1/logs` — REST tail of the same ring buffer the
/// `/logs/stream` WebSocket reads from. Same filter semantics
/// (`level`, `target` prefix, `plugin_id`, `q`); plus `since` for incremental
/// polling and a `limit` cap. With `persisted=true`, the warn-and-above lines
/// kept on disk ([`hc_logging::WarnFile`]) instead, so the evidence survives
/// a restart.
///
/// Returns:
/// ```text
/// {
///   "count": <usize>,
///   "lines": [LogLine, ...],  // in the order they were logged, oldest first
///   "persisted": bool,
///   // from the ring only (see `tail_of_ring`):
///   "boot_id": <string>, "next_after_seq": <u64>, "dropped": <u64>
/// }
/// ```
/// and each ring line carries its `seq`. `after_seq=N` returns the lines
/// after sequence N.
///
/// Admins only, as `/logs/stream`. 503 when the log-stream feature isn't
/// enabled in config (or, for `persisted=true`, when nothing is kept on disk).
pub async fn list_logs(
    State(state): State<AppState>,
    crate::auth_middleware::AuthUser(claims): crate::auth_middleware::AuthUser,
    Query(params): Query<LogTailQuery>,
) -> Response {
    if !claims.is_admin() {
        return forbidden();
    }
    let filter = LineFilter::new(
        &params.level,
        params.target.clone(),
        params.plugin_id.clone(),
        params.q.as_deref(),
    );
    let limit = params
        .limit
        .unwrap_or(DEFAULT_TAIL_LIMIT)
        .min(MAX_TAIL_LIMIT);

    let snapshot: Vec<LogLine> = if params.persisted {
        // The lines on disk have no sequence: answering as if `after_seq`
        // were not there would hand a follower the same lines every time.
        if params.after_seq.is_some() {
            return bad_request(
                "after_seq reads the in-memory log; it cannot be used with persisted=true",
            );
        }
        match &state.warn_log {
            Some(w) => {
                let w = w.clone();
                tokio::task::spawn_blocking(move || w.read())
                    .await
                    .unwrap_or_default()
            }
            None => return unavailable("warnings are not being kept on disk"),
        }
    } else {
        match &state.log_stream {
            Some(ls) => {
                let ring = hc_logging::broadcast_layer::sequenced_snapshot(&ls.ring, &ls.tx);
                return Json(tail_of_ring(
                    ring,
                    &filter,
                    params.since,
                    params.after_seq,
                    limit,
                ))
                .into_response();
            }
            None => return unavailable("log streaming not enabled"),
        }
    };
    let since = params.since;

    let filtered: Vec<LogLine> = snapshot
        .into_iter()
        .filter(|l| filter.passes(l))
        .filter(|l| since.map(|t| l.timestamp > t).unwrap_or(true))
        .collect();

    // "Last N matching" — take from the tail of the chronological list.
    let start = filtered.len().saturating_sub(limit);
    let lines: Vec<LogLine> = filtered.into_iter().skip(start).collect();

    Json(json!({
        "count": lines.len(),
        "lines": lines,
        "persisted": params.persisted,
    }))
    .into_response()
}

/// The answer of `GET /logs` from the ring.
///
/// Following the log by time (`since`, a few seconds back, skipping what was
/// seen) lost a line that reached homeCore later than that and showed two
/// equal lines once. So every line carries its `seq`, and a follower asks
/// with `after_seq`:
///
/// - without `after_seq`, the newest `limit` matches, as ever;
/// - with it, the *oldest* `limit` matches after that sequence, so a reader
///   that is more than `limit` behind pages forward and misses none;
/// - `next_after_seq` is the `after_seq` to ask with next: the last line
///   returned when there are more to page through, otherwise the newest line
///   the ring has been given, matching or not;
/// - `dropped` is how many lines after `after_seq` had already left the ring
///   (0 without `after_seq`): the reader fell further behind than the ring
///   holds, and is told so;
/// - `boot_id` names this run of homeCore. Sequences start again at 1 after
///   a restart: a reader that sees it change must ask again from 0.
fn tail_of_ring(
    ring: hc_logging::broadcast_layer::Sequenced,
    filter: &LineFilter,
    since: Option<chrono::DateTime<chrono::Utc>>,
    after_seq: Option<u64>,
    limit: usize,
) -> serde_json::Value {
    let oldest_seq = ring.lines.first().map_or(ring.latest_seq + 1, |(s, _)| *s);
    let dropped = after_seq.map_or(0, |after| oldest_seq.saturating_sub(after + 1));
    let mut matching: Vec<(u64, LogLine)> = ring
        .lines
        .into_iter()
        .filter(|(seq, _)| after_seq.is_none_or(|after| *seq > after))
        .filter(|(_, l)| filter.passes(l))
        .filter(|(_, l)| since.is_none_or(|t| l.timestamp > t))
        .collect();
    let mut next_after_seq = ring.latest_seq;
    if after_seq.is_some() {
        if matching.len() > limit {
            matching.truncate(limit);
            next_after_seq = matching.last().map_or(next_after_seq, |(seq, _)| *seq);
        }
    } else {
        // "Last N matching": from the tail.
        let start = matching.len().saturating_sub(limit);
        matching.drain(..start);
    }
    let lines: Vec<serde_json::Value> = matching
        .into_iter()
        .map(|(seq, line)| {
            // A line is always an object; were it not, it goes out as it is
            // and the reader's time cursor still follows it.
            let mut v = json!(line);
            if let Some(o) = v.as_object_mut() {
                o.insert("seq".into(), json!(seq));
            }
            v
        })
        .collect();
    json!({
        "count": lines.len(),
        "lines": lines,
        "persisted": false,
        "boot_id": ring.boot_id,
        "next_after_seq": next_after_seq,
        "dropped": dropped,
    })
}

/// The ring, copied under its lock so filtering doesn't block live writers.
pub(crate) fn ring_snapshot(ls: &LogStreamState) -> Vec<LogLine> {
    ls.ring
        .lock()
        .map(|r| r.iter().cloned().collect())
        .unwrap_or_default()
}

/// The ring's lines, preceded by the persisted ones older than anything the
/// ring still holds (the ring holds every warning the file does, for as far
/// back as it reaches). Oldest first.
pub(crate) fn with_older_persisted(ring: Vec<LogLine>, persisted: Vec<LogLine>) -> Vec<LogLine> {
    let oldest = ring.first().map(|l| l.timestamp);
    let mut out: Vec<LogLine> = persisted
        .into_iter()
        .filter(|l| oldest.is_none_or(|o| l.timestamp < o))
        .collect();
    out.extend(ring);
    out
}

/// What a log request asks for.
#[derive(Clone, Debug)]
pub(crate) struct LineFilter {
    min_level: u8,
    target: Option<String>,
    plugin_id: Option<String>,
    /// Lower-cased.
    q: Option<String>,
}

impl LineFilter {
    pub(crate) fn new(
        level: &str,
        target: Option<String>,
        plugin_id: Option<String>,
        q: Option<&str>,
    ) -> Self {
        Self {
            min_level: parse_level(level),
            target,
            plugin_id,
            q: q.map(str::trim)
                .filter(|q| !q.is_empty())
                .map(str::to_lowercase),
        }
    }

    pub(crate) fn passes(&self, line: &LogLine) -> bool {
        if level_to_u8(&line.level) < self.min_level {
            return false;
        }
        if let Some(t) = &self.target {
            if !line.target.starts_with(t.as_str()) {
                return false;
            }
        }
        // Exact, and absent means core's own logging — so asking for one plugin
        // never yields core lines that merely share a module prefix.
        if let Some(p) = &self.plugin_id {
            if line.plugin_id() != Some(p.as_str()) {
                return false;
            }
        }
        if let Some(q) = &self.q {
            if !matches_q(line, q) {
                return false;
            }
        }
        true
    }
}

/// Whether `q` (lower-cased) is in the line's message or any of its fields,
/// names or values.
fn matches_q(line: &LogLine, q: &str) -> bool {
    if line.message.to_lowercase().contains(q) {
        return true;
    }
    match &line.fields {
        serde_json::Value::Null => false,
        f => f.to_string().to_lowercase().contains(q),
    }
}

/// Higher number = more severe (matches tracing convention).
pub(crate) fn level_to_u8(level: &str) -> u8 {
    match level.trim().to_uppercase().as_str() {
        "TRACE" => 1,
        "DEBUG" => 2,
        "INFO" => 3,
        "WARN" | "WARNING" => 4,
        "ERROR" | "CRITICAL" | "FATAL" => 5,
        _ => 3,
    }
}

fn parse_level(s: &str) -> u8 {
    level_to_u8(s)
}

// ── Log summary (core 0.1.133) ──────────────────────────────────────────────

/// The most groups `/logs/summary` returns.
pub const MAX_SUMMARY_GROUPS: usize = 100;
/// The longest window `/logs/summary` looks over: a week.
pub const MAX_SUMMARY_SECS: i64 = 7 * 24 * 3600;

#[derive(Deserialize)]
pub struct LogSummaryQuery {
    /// How far back, in seconds (default 3600, at most a week).
    pub since_secs: Option<i64>,
    /// Minimum level (default `warn`).
    #[serde(default = "default_summary_level")]
    pub level: String,
    /// Also count the lines kept on disk, older than the ring reaches.
    #[serde(default)]
    pub persisted: bool,
}

fn default_summary_level() -> String {
    "warn".to_string()
}

/// One kind of line: the same level, target and message once the numbers in
/// it are taken out.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LogGroup {
    pub level: String,
    pub target: String,
    /// The plugin the lines came from; absent for core's own. Plugins share
    /// targets (the SDK's modules, `rumqttc`), so it is part of the kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    /// The message with digits, hex and uuids as `#`.
    pub message: String,
    pub count: usize,
    pub first: chrono::DateTime<chrono::Utc>,
    pub last: chrono::DateTime<chrono::Utc>,
    /// The latest line's message as it was written.
    pub example: String,
}

/// `message` with what changes from one line to the next taken out, so
/// "…connection_id: 16" and "…connection_id: 17" read the same: a word made
/// only of hex digits and dashes that has a digit in it (a number, a uuid, a
/// hex id) or `0x…` becomes `#`, and in any other word each run of digits
/// becomes `#`.
pub fn normalise_message(message: &str) -> String {
    fn is_word(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '-'
    }
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(c) = rest.chars().next() {
        if !is_word(c) {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let end = rest.find(|c: char| !is_word(c)).unwrap_or(rest.len());
        let word = &rest[..end];
        rest = &rest[end..];
        let has_digit = word.bytes().any(|b| b.is_ascii_digit());
        if !has_digit {
            out.push_str(word);
            continue;
        }
        let hexish = word.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
        let prefixed = word.len() > 2
            && (word.starts_with("0x") || word.starts_with("0X"))
            && word[2..].bytes().all(|b| b.is_ascii_hexdigit());
        if hexish || prefixed {
            out.push('#');
            continue;
        }
        let mut in_digits = false;
        for ch in word.chars() {
            if ch.is_ascii_digit() {
                if !in_digits {
                    out.push('#');
                }
                in_digits = true;
            } else {
                out.push(ch);
                in_digits = false;
            }
        }
    }
    out
}

/// Group `lines` at `min_level` or above since `since` by level, target and
/// normalised message; most frequent first (then most recent), at most
/// [`MAX_SUMMARY_GROUPS`].
pub fn summarise<'a>(
    lines: impl IntoIterator<Item = &'a LogLine>,
    min_level: &str,
    since: chrono::DateTime<chrono::Utc>,
) -> Vec<LogGroup> {
    let min = parse_level(min_level);
    type Key = (String, String, Option<String>, String);
    let mut groups: std::collections::HashMap<Key, LogGroup> = std::collections::HashMap::new();
    for l in lines {
        if l.timestamp < since || level_to_u8(&l.level) < min {
            continue;
        }
        let level = l.level.to_uppercase();
        let message = normalise_message(&l.message);
        let plugin_id = l.plugin_id().map(str::to_string);
        let g = groups
            .entry((
                level.clone(),
                l.target.clone(),
                plugin_id.clone(),
                message.clone(),
            ))
            .or_insert_with(|| LogGroup {
                level,
                target: l.target.clone(),
                plugin_id,
                message,
                count: 0,
                first: l.timestamp,
                last: l.timestamp,
                example: l.message.clone(),
            });
        g.count += 1;
        g.first = g.first.min(l.timestamp);
        if l.timestamp >= g.last {
            g.last = l.timestamp;
            g.example = l.message.clone();
        }
    }
    let mut out: Vec<LogGroup> = groups.into_values().collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(b.last.cmp(&a.last)));
    out.truncate(MAX_SUMMARY_GROUPS);
    out
}

/// `GET /api/v1/logs/summary?since_secs=3600&level=warn&persisted=false` —
/// what has been logged lately, counted by kind (see [`summarise`]), from the
/// ring and, with `persisted=true`, the lines kept on disk. Admins only.
///
/// `{"window_secs", "groups": [{"level","target","plugin_id"?,"message","count","first","last","example"}]}`
pub async fn log_summary(
    State(state): State<AppState>,
    crate::auth_middleware::AuthUser(claims): crate::auth_middleware::AuthUser,
    Query(params): Query<LogSummaryQuery>,
) -> Response {
    if !claims.is_admin() {
        return forbidden();
    }
    if state.log_stream.is_none() && !(params.persisted && state.warn_log.is_some()) {
        return unavailable("log streaming not enabled");
    }
    let window = params.since_secs.unwrap_or(3600).clamp(1, MAX_SUMMARY_SECS);
    let ring = state
        .log_stream
        .as_ref()
        .map(ring_snapshot)
        .unwrap_or_default();
    let lines = match (&state.warn_log, params.persisted) {
        (Some(w), true) => {
            let w = w.clone();
            let persisted = tokio::task::spawn_blocking(move || w.read())
                .await
                .unwrap_or_default();
            with_older_persisted(ring, persisted)
        }
        _ => ring,
    };
    let since = chrono::Utc::now() - chrono::Duration::seconds(window);
    Json(json!({
        "window_secs": window,
        "groups": summarise(&lines, &params.level, since),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    fn line(level: &str, target: &str, message: &str, ago_secs: i64) -> LogLine {
        LogLine {
            timestamp: Utc::now() - Duration::seconds(ago_secs),
            level: level.into(),
            target: target.into(),
            message: message.into(),
            fields: serde_json::Value::Null,
        }
    }

    fn ring_of(messages: &[&str]) -> hc_logging::broadcast_layer::Sequenced {
        // Sequences 11.. : ten lines have already left the ring.
        hc_logging::broadcast_layer::Sequenced {
            boot_id: "boot-a".into(),
            latest_seq: 10 + messages.len() as u64,
            lines: messages
                .iter()
                .enumerate()
                .map(|(i, m)| (11 + i as u64, line("INFO", "hc_core", m, 0)))
                .collect(),
        }
    }

    fn all() -> LineFilter {
        LineFilter::new("info", None, None, None)
    }

    fn seqs(answer: &serde_json::Value) -> Vec<u64> {
        answer["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["seq"].as_u64().unwrap())
            .collect()
    }

    /// `GET /logs` could only be followed by time, which lost a line that
    /// arrived late and showed two equal lines once. Lines carry `seq` and
    /// `after_seq` returns the ones after it, equal or not, whatever their
    /// timestamps.
    #[test]
    fn after_seq_returns_every_later_line_whatever_its_time() {
        let mut ring = ring_of(&["a", "same", "same", "late"]);
        // Written by a plugin a minute before it reached homeCore.
        ring.lines[3].1.timestamp = Utc::now() - Duration::seconds(60);
        let got = tail_of_ring(ring.clone(), &all(), None, Some(11), 100);
        assert_eq!(seqs(&got), [12, 13, 14]);
        assert_eq!(got["lines"][2]["message"], "late");
        assert_eq!(got["count"], 3);
        assert_eq!(got["boot_id"], "boot-a");
        assert_eq!(got["next_after_seq"], 14);
        assert_eq!(got["dropped"], 0);
        // Nothing new: nothing back, and the same place to ask from.
        let got = tail_of_ring(ring.clone(), &all(), None, Some(14), 100);
        assert_eq!(got["count"], 0);
        assert_eq!(got["next_after_seq"], 14);
        // The other filters still apply, and what they pass over is not
        // asked for again.
        let only = LineFilter::new("info", None, None, Some("late"));
        let got = tail_of_ring(ring.clone(), &only, None, Some(0), 100);
        assert_eq!(seqs(&got), [14]);
        let none = LineFilter::new("error", None, None, None);
        let got = tail_of_ring(ring, &none, None, Some(11), 100);
        assert_eq!(got["count"], 0);
        assert_eq!(got["next_after_seq"], 14);
    }

    /// With more new lines than `limit`, the newest were returned and the
    /// ones before them never were. A follower gets the oldest and is told
    /// where to ask from next.
    #[test]
    fn after_seq_pages_forward_from_the_oldest_line() {
        let ring = ring_of(&["a", "b", "c", "d", "e"]);
        let got = tail_of_ring(ring.clone(), &all(), None, Some(11), 2);
        assert_eq!(seqs(&got), [12, 13]);
        assert_eq!(got["next_after_seq"], 13);
        let got = tail_of_ring(ring.clone(), &all(), None, Some(13), 2);
        assert_eq!(seqs(&got), [14, 15]);
        assert_eq!(got["next_after_seq"], 15);
        // Without after_seq the newest are returned, as before, with their
        // sequences and the place to follow from.
        let got = tail_of_ring(ring, &all(), None, None, 2);
        assert_eq!(seqs(&got), [14, 15]);
        assert_eq!(got["next_after_seq"], 15);
        assert_eq!(got["dropped"], 0);
        assert_eq!(got["persisted"], false);
    }

    /// A reader further behind than the ring reaches got what was left and
    /// no word that lines were gone.
    #[test]
    fn a_reader_behind_the_ring_is_told_how_many_lines_it_lost() {
        let ring = ring_of(&["a", "b"]);
        // Has read up to 4: 5..=10 are gone.
        let got = tail_of_ring(ring.clone(), &all(), None, Some(4), 100);
        assert_eq!(got["dropped"], 6);
        assert_eq!(seqs(&got), [11, 12]);
        // Has read up to 10: nothing lost.
        assert_eq!(
            tail_of_ring(ring, &all(), None, Some(10), 100)["dropped"],
            0
        );
        // An empty ring that has had no lines.
        let empty = hc_logging::broadcast_layer::Sequenced {
            boot_id: "boot-a".into(),
            latest_seq: 0,
            lines: vec![],
        };
        let got = tail_of_ring(empty, &all(), None, Some(0), 100);
        assert_eq!(
            (got["dropped"].as_u64(), got["count"].as_u64()),
            (Some(0), Some(0))
        );
    }

    /// A slow stream client's log had a hole and nothing said so. The notice
    /// is not a line: it has a `type`, and none of a line's required names.
    #[test]
    fn the_lagged_notice_cannot_be_taken_for_a_log_line() {
        let notice = lagged_notice(37);
        let v: serde_json::Value = serde_json::from_str(&notice).unwrap();
        assert_eq!(v, json!({"type": "lagged", "dropped": 37}));
        assert!(serde_json::from_str::<LogLine>(&notice).is_err());
    }

    #[test]
    fn q_matches_message_and_fields_ignoring_case() {
        let mut l = line("WARN", "hc_core", "Device command NOT confirmed", 0);
        l.fields = serde_json::json!({"device_id": "Hue_Kitchen"});
        let f = |q: &str| LineFilter::new("info", None, None, Some(q));
        assert!(f("not confirmed").passes(&l));
        assert!(f("hue_kitchen").passes(&l));
        assert!(f("DEVICE_ID").passes(&l));
        assert!(!f("caseta").passes(&l));
        // Blank is no filter.
        assert!(f("  ").passes(&l));
        // q works with the other filters, not instead of them.
        assert!(!LineFilter::new("error", None, None, Some("confirmed")).passes(&l));
        let plugin = l.clone().with_plugin_id("plugin.hue");
        assert!(
            LineFilter::new("info", None, Some("plugin.hue".into()), Some("kitchen"))
                .passes(&plugin)
        );
        assert!(
            !LineFilter::new("info", None, Some("plugin.hue".into()), Some("kitchen")).passes(&l)
        );
    }

    #[test]
    fn numbers_hex_and_uuids_are_normalised() {
        assert_eq!(
            normalise_message(
                "Duplicate client_id, dropping previous connection with connection_id: 16"
            ),
            "Duplicate client_id, dropping previous connection with connection_id: #"
        );
        assert_eq!(
            normalise_message("rule 550e8400-e29b-41d4-a716-446655440000 failed"),
            "rule # failed"
        );
        assert_eq!(
            normalise_message("addr 0x7ffe at 10.0.0.12:1883"),
            "addr # at #.#.#.#:#"
        );
        assert_eq!(normalise_message("id deadbeef01 hue_2 v2"), "id # hue_# v#");
        // Words without digits are left alone, even hex-looking ones.
        assert_eq!(normalise_message("added a bed"), "added a bed");
        assert_eq!(normalise_message("ünïcode 5 ok"), "ünïcode # ok");
    }

    #[test]
    fn summary_groups_by_level_target_and_template() {
        let lines = vec![
            line(
                "ERROR",
                "rumqttd::router",
                "Duplicate client_id, dropping previous connection with connection_id: 16",
                300,
            ),
            line(
                "ERROR",
                "rumqttd::router",
                "Duplicate client_id, dropping previous connection with connection_id: 17",
                200,
            ),
            line(
                "ERROR",
                "rumqttd::router",
                "Duplicate client_id, dropping previous connection with connection_id: 18",
                100,
            ),
            line(
                "WARN",
                "hc_core::command_confirm",
                "device command not confirmed",
                50,
            ),
            line(
                "WARN",
                "rumqttd::router",
                "Duplicate client_id, dropping previous connection with connection_id: 19",
                40,
            ),
            line("INFO", "hc_core", "fine 1", 10),
            line(
                "ERROR",
                "rumqttd::router",
                "Duplicate client_id, dropping previous connection with connection_id: 2",
                7200,
            ),
        ];
        let groups = summarise(&lines, "warn", Utc::now() - Duration::seconds(3600));
        assert_eq!(groups.len(), 3, "{groups:?}");
        assert_eq!(groups[0].count, 3);
        assert_eq!(groups[0].level, "ERROR");
        assert_eq!(groups[0].target, "rumqttd::router");
        assert!(groups[0].message.ends_with("connection_id: #"));
        assert!(groups[0].example.ends_with("connection_id: 18"));
        assert!(groups[0].first < groups[0].last);
        // Same template at another level is its own group.
        assert!(groups
            .iter()
            .any(|g| g.level == "WARN" && g.target == "rumqttd::router"));
        assert!(groups.iter().all(|g| g.level != "INFO"));
        assert!(groups.iter().all(|g| g.plugin_id.is_none()));

        // The same line from two plugins is two kinds; Python's WARNING is
        // a warning.
        let shared = |p: &str, level: &str| {
            line(level, "rumqttc::state", "MQTT connection lost", 5).with_plugin_id(p)
        };
        let lines = [
            shared("plugin.hue", "WARN"),
            shared("plugin.hue", "WARN"),
            shared("plugin.weather", "WARNING"),
        ];
        let groups = summarise(&lines, "warn", Utc::now() - Duration::seconds(60));
        let by: Vec<_> = groups
            .iter()
            .map(|g| (g.plugin_id.as_deref(), g.count))
            .collect();
        assert_eq!(
            by,
            vec![(Some("plugin.hue"), 2), (Some("plugin.weather"), 1)]
        );
        // Capped.
        let many: Vec<_> = (0..300)
            .map(|i| line("WARN", &format!("t{}", i % 150), "x", 1))
            .collect();
        assert_eq!(
            summarise(&many, "warn", Utc::now() - Duration::seconds(60)).len(),
            MAX_SUMMARY_GROUPS
        );
    }

    #[test]
    fn persisted_lines_fill_in_only_what_the_ring_no_longer_holds() {
        let ring = vec![line("WARN", "a", "in ring", 10)];
        let persisted = vec![
            line("WARN", "a", "only on disk", 500),
            line("WARN", "a", "in ring", 10),
        ];
        let got: Vec<_> = with_older_persisted(ring, persisted)
            .into_iter()
            .map(|l| l.message)
            .collect();
        assert_eq!(got, ["only on disk", "in ring"]);
        let got = with_older_persisted(vec![], vec![line("WARN", "a", "disk", 5)]);
        assert_eq!(got.len(), 1);
    }
}
