//! Who is connected to the broker, from where, and who was refused.
//!
//! rumqttd keeps no list a caller can read, so this one is built from its
//! log, the same way [`crate::knocked`] is. Three things in rumqttd 0.20 make
//! it possible (`src/server/broker.rs`, `src/link/remote.rs`):
//!
//! 1. The listener task logs a line marked `close = "accept"` with the peer's `addr`, then, in the
//!    same synchronous stretch of code with no `.await` between, opens the
//!    `remote_link` span the new connection's task runs in. Both happen on
//!    the same thread, one straight after the other, so the address seen on
//!    a thread belongs to the next `remote_link` span opened on it. The
//!    pairing is certain, not a guess by timing.
//! 2. Reading the CONNECT packet records `client_id` on that span, and the
//!    login check (core's [`crate::check_login`]) runs inside it, so it can
//!    find its connection by the current span.
//! 3. The span closes when the connection's task ends, after a last log line
//!    saying why.
//!
//! When the `accept` line is filtered out of the log (`hc-logging` keeps it
//! whatever the level), a connection is still listed, without a peer.
//! Upgrading rumqttd can change any of this; `tests/connections.rs` runs the
//! real broker to catch it.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

/// How many closed connections are kept. A fight between two clients under
/// one id closes one every couple of seconds, so this is minutes of one.
pub const RECENT_KEPT: usize = 200;

/// How a connection's login went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Login {
    Accepted,
    /// Wrong or unknown username or password.
    Refused,
    /// On the broker's deny list: the entry's id.
    Denied(String),
}

impl Login {
    pub fn as_str(&self) -> &'static str {
        match self {
            Login::Accepted => "accepted",
            Login::Refused => "refused",
            Login::Denied(_) => "denied",
        }
    }
}

/// One network connection to the broker.
#[derive(Debug, Clone, PartialEq)]
pub struct Connection {
    /// Counts up from 1 as connections arrive; never reused.
    pub id: u64,
    /// The listener it came in on (`homecore-tcp`, `homecore-tcp-v5`, `homecore-tls`).
    pub listener: Option<String>,
    /// The peer's address and port. `None` when the broker's `accept` log
    /// line was not seen.
    pub peer: Option<SocketAddr>,
    /// From the CONNECT packet. `None` until it arrives.
    pub client_id: Option<String>,
    /// The login's username. Only known when the broker asks for logins.
    pub user: Option<String>,
    /// `None` when the broker asks for no login, or it hasn't been checked yet.
    pub login: Option<Login>,
    /// When the network connection was accepted.
    pub connected_at: DateTime<Utc>,
    /// Another connection came in with this one's client id, and the broker
    /// dropped this one for it.
    pub replaced: bool,
    pub closed_at: Option<DateTime<Utc>>,
    /// Why it ended, in plain words.
    pub reason: Option<String>,
}

#[derive(Default)]
struct Table {
    next: u64,
    live: HashMap<u64, Connection>,
    /// Span id → connection id, for the login check.
    by_span: HashMap<u64, u64>,
    recent: VecDeque<Connection>,
}

/// The broker's live connections and the last [`RECENT_KEPT`] closed ones.
#[derive(Clone, Default)]
pub struct Connections(Arc<Mutex<Table>>);

impl Connections {
    pub fn new() -> Self {
        Self::default()
    }

    /// The layer that fills this from rumqttd's log.
    pub fn layer(&self) -> ConnectionsLayer {
        ConnectionsLayer(self.clone())
    }

    /// Live connections, oldest first.
    pub fn live(&self) -> Vec<Connection> {
        let Ok(t) = self.0.lock() else {
            return Vec::new();
        };
        let mut v: Vec<_> = t.live.values().cloned().collect();
        v.sort_by_key(|c| c.id);
        v
    }

    /// Closed connections, newest first.
    pub fn recent(&self) -> Vec<Connection> {
        self.0
            .lock()
            .map(|t| t.recent.iter().rev().cloned().collect())
            .unwrap_or_default()
    }

    /// The connection whose task is running now: for the login check, which
    /// rumqttd runs inside the connection's span.
    pub fn current(&self) -> Option<u64> {
        let span = tracing::Span::current().id()?.into_u64();
        self.0.lock().ok()?.by_span.get(&span).copied()
    }

    /// The peer address of a live connection, when known.
    pub fn peer_of(&self, id: u64) -> Option<SocketAddr> {
        self.0.lock().ok()?.live.get(&id)?.peer
    }

    /// How the login on connection `id` went.
    pub fn note_login(&self, id: u64, user: &str, login: Login) {
        if let Ok(mut t) = self.0.lock() {
            if let Some(c) = t.live.get_mut(&id) {
                c.user = Some(user.to_string());
                c.login = Some(login);
            }
        }
    }

    fn opened(&self, span: u64, accept: Option<Accept>) -> u64 {
        let Ok(mut t) = self.0.lock() else { return 0 };
        t.next += 1;
        let id = t.next;
        let (peer, listener, at) = match accept {
            Some(a) => (Some(a.peer), a.listener, a.at),
            None => (None, None, Utc::now()),
        };
        t.live.insert(
            id,
            Connection {
                id,
                listener,
                peer,
                client_id: None,
                user: None,
                login: None,
                connected_at: at,
                replaced: false,
                closed_at: None,
                reason: None,
            },
        );
        t.by_span.insert(span, id);
        id
    }

    fn with_live(&self, id: u64, f: impl FnOnce(&mut Connection)) {
        if let Ok(mut t) = self.0.lock() {
            if let Some(c) = t.live.get_mut(&id) {
                f(c);
            }
        }
    }

    /// A newer connection took `client_id`: every older live one under it
    /// is being dropped.
    ///
    /// Only connections let in count, on both sides: one refused or denied
    /// at login under the same id is still open for a moment but neither
    /// took the id nor is being pushed off it. A login not checked at all (a
    /// broker that asks for none) counts as let in.
    fn replaced(&self, client_id: &str) {
        let Ok(mut t) = self.0.lock() else { return };
        let holds = |c: &Connection| {
            c.client_id.as_deref() == Some(client_id)
                && !matches!(c.login, Some(Login::Refused | Login::Denied(_)))
        };
        let newest = t.live.values().filter(|c| holds(c)).map(|c| c.id).max();
        for c in t.live.values_mut() {
            if holds(c) && Some(c.id) != newest {
                c.replaced = true;
            }
        }
    }

    fn closed(&self, span: u64, id: u64) {
        let Ok(mut t) = self.0.lock() else { return };
        t.by_span.remove(&span);
        let Some(mut c) = t.live.remove(&id) else {
            return;
        };
        c.closed_at = Some(Utc::now());
        if c.replaced {
            c.reason =
                Some("knocked off: another connection came in with the same client id".into());
        } else if c.reason.is_none() {
            c.reason = Some("closed".into());
        }
        t.recent.push_back(c);
        while t.recent.len() > RECENT_KEPT {
            t.recent.pop_front();
        }
    }
}

/// The broker's `accept` line, waiting for its `remote_link` span.
struct Accept {
    peer: SocketAddr,
    listener: Option<String>,
    at: DateTime<Utc>,
}

thread_local! {
    /// The last `accept` seen on this thread. rumqttd opens the connection's
    /// span straight after it on the same thread (see the module docs).
    static PENDING: RefCell<Option<Accept>> = const { RefCell::new(None) };
}

/// A `tracing` layer that fills [`Connections`] from rumqttd's log.
pub struct ConnectionsLayer(Connections);

/// Which connection a `remote_link` span is.
struct ConnId(u64);

/// The client id the router's `incoming_connect` span was opened with.
struct RouterClient(String);

#[derive(Default)]
struct Grab {
    message: Option<String>,
    addr: Option<String>,
    name: Option<String>,
    client_id: Option<String>,
    error: Option<String>,
    close: Option<String>,
}

fn unquote(s: String) -> String {
    s.trim_matches('"').to_string()
}

impl Visit for Grab {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.set(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.set(field, format!("{value:?}"));
    }
}

impl Grab {
    fn set(&mut self, field: &Field, value: String) {
        match field.name() {
            "message" => self.message = Some(value),
            "addr" => self.addr = Some(value),
            // `name=?self.config.name`: a debug-printed String, quoted.
            "name" => self.name = Some(unquote(value)),
            "client_id" => self.client_id = Some(unquote(value)),
            "error" => self.error = Some(value),
            "close" => self.close = Some(unquote(value)),
            _ => {}
        }
    }
}

const LISTENER: &str = "rumqttd::server::broker";
const ROUTER: &str = "rumqttd::router::routing";
const LINK_SPAN: &str = "remote_link";
const CONNECT_SPAN: &str = "incoming_connect";
/// An `accept` older than this is not the next span's: something in between
/// was missed.
const ACCEPT_FRESH: Duration = Duration::seconds(1);

impl<S> Layer<S> for ConnectionsLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let meta = attrs.metadata();
        if meta.name() == CONNECT_SPAN && meta.target() == ROUTER {
            let mut grab = Grab::default();
            attrs.record(&mut grab);
            if let (Some(client_id), Some(span)) = (grab.client_id, ctx.span(id)) {
                span.extensions_mut().insert(RouterClient(client_id));
            }
            return;
        }
        if meta.name() != LINK_SPAN || meta.target() != LISTENER {
            return;
        }
        let accept = PENDING
            .with(|p| p.borrow_mut().take())
            .filter(|a| Utc::now() - a.at < ACCEPT_FRESH);
        let conn = self.0.opened(id.into_u64(), accept);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(ConnId(conn));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let Some(conn) = span.extensions().get::<ConnId>().map(|c| c.0) else {
            return;
        };
        let mut grab = Grab::default();
        values.record(&mut grab);
        if let Some(client_id) = grab.client_id {
            self.0.with_live(conn, |c| c.client_id = Some(client_id));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let target = meta.target();
        if target != LISTENER && target != ROUTER {
            return;
        }
        let mut grab = Grab::default();
        event.record(&mut grab);
        let message = grab.message.clone().unwrap_or_default();

        if target == LISTENER && grab.close.as_deref() == Some("accept") {
            if let Some(peer) = grab.addr.as_deref().and_then(|a| a.parse().ok()) {
                PENDING.with(|p| {
                    *p.borrow_mut() = Some(Accept {
                        peer,
                        listener: grab.name.clone(),
                        at: Utc::now(),
                    })
                });
            }
            return;
        }

        let Some(scope) = ctx.event_scope(event) else {
            return;
        };
        if target == ROUTER {
            if message.starts_with("Duplicate client_id") {
                let client = scope
                    .into_iter()
                    .find_map(|s| s.extensions().get::<RouterClient>().map(|c| c.0.clone()));
                if let Some(id) = client {
                    self.0.replaced(&id);
                }
            }
            return;
        }

        let Some(conn) = scope
            .into_iter()
            .find_map(|s| s.extensions().get::<ConnId>().map(|c| c.0))
        else {
            return;
        };
        let reason = describe(grab.close.as_deref(), grab.error.as_deref());
        if let Some(reason) = reason {
            self.0.with_live(conn, |c| {
                c.reason = Some(match &c.login {
                    Some(Login::Denied(_)) => "refused: on the broker's deny list".into(),
                    Some(Login::Refused) => "refused: wrong or unknown login".into(),
                    _ => reason,
                })
            });
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let Some(conn) = span.extensions().get::<ConnId>().map(|c| c.0) else {
            return;
        };
        self.0.closed(id.into_u64(), conn);
    }
}

/// rumqttd's last words on a connection, in plain ones. homeCore's patched
/// rumqttd marks each such line with a `close` field saying which it is.
fn describe(close: Option<&str>, error: Option<&str>) -> Option<String> {
    let error = error.unwrap_or("no reason given");
    let r = match close? {
        "refused_at_connect" => format!("refused at connect: {error}"),
        "router_drop" => format!("dropped by the broker: {error}"),
        "disconnected" => format!("disconnected: {error}"),
        "closed_by_client" => "closed by the client".into(),
        "could_not_start" => format!("could not start: {error}"),
        _ => return None,
    };
    Some(r)
}

/// One entry on the deny list.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DenyEntry {
    pub id: String,
    /// Refuse logins with this client id.
    pub client_id: Option<String>,
    /// Refuse logins from this address. With `client_id` as well, only that
    /// client id from this address.
    pub peer: Option<IpAddr>,
    pub reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub created_by: Option<String>,
    /// Logins refused by this entry.
    pub refused: u64,
    pub last_refused_at: Option<DateTime<Utc>>,
}

impl DenyEntry {
    fn matches(&self, client_id: &str, peer: Option<IpAddr>) -> bool {
        let id_ok = self.client_id.as_deref().is_none_or(|c| c == client_id);
        let peer_ok = match self.peer {
            None => true,
            Some(want) => peer.is_some_and(|p| same_ip(p, want)),
        };
        id_ok && peer_ok
    }

    /// "plugin.hue from 10.0.0.5", for saying which one in a few words.
    pub fn label(&self) -> String {
        match (&self.client_id, self.peer) {
            (Some(c), Some(p)) => format!("{c} from {p}"),
            (Some(c), None) => c.clone(),
            (None, Some(p)) => format!("anything from {p}"),
            (None, None) => "nothing".into(),
        }
    }
}

/// `::ffff:10.0.0.5` is `10.0.0.5`.
fn same_ip(a: IpAddr, b: IpAddr) -> bool {
    let canon = |ip: IpAddr| match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    canon(a) == canon(b)
}

/// Why an entry could not be added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyError {
    /// Neither a client id nor an address.
    Empty,
    /// The client id is one the broker must never refuse (core's own).
    Protected(String),
}

impl std::fmt::Display for DenyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DenyError::Empty => f.write_str("give a client_id, a peer address, or both"),
            DenyError::Protected(id) => write!(
                f,
                "{id} is homeCore's own connection to its broker and can't be refused"
            ),
        }
    }
}

#[derive(Default)]
struct DenyInner {
    next: u64,
    entries: Vec<DenyEntry>,
    /// Where the list is kept between restarts, if anywhere.
    file: Option<std::path::PathBuf>,
}

/// The deny list as saved: the entries, and the last id given out, so ids
/// aren't reused after a restart (the audit log names them).
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Saved {
    next: u64,
    entries: Vec<DenyEntry>,
}

impl DenyInner {
    /// Write the entries still in force to [`DenyInner::file`]. A failure is
    /// logged: the list still works, it just won't outlive a restart.
    fn save(&self) {
        let Some(path) = &self.file else { return };
        let now = Utc::now();
        let live = Saved {
            next: self.next,
            entries: self
                .entries
                .iter()
                .filter(|e| e.expires_at > now)
                .cloned()
                .collect(),
        };
        let tmp = path.with_extension("json.tmp");
        // On disk before the rename, so a crash leaves the old list or the
        // new one, never an empty file.
        let write = |bytes: Vec<u8>| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)?;
            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                // The rename itself; not every platform can open a directory.
                let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
            }
            Ok(())
        };
        let res = serde_json::to_vec_pretty(&live)
            .map_err(std::io::Error::other)
            .and_then(write);
        if let Err(e) = res {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "Could not save the broker deny list to {} after it changed: {e}. The change is in force now but will be lost when homeCore restarts",
                path.display()
            );
        }
    }
}

/// Logins the broker refuses for a while, by client id and/or peer address.
///
/// Checked on each login, so a connection already up stays up until it next
/// connects. Kept on disk with [`DenyList::kept_in`], so a restart of
/// homeCore keeps it; entries end when they expire or are removed.
#[derive(Clone, Default)]
pub struct DenyList {
    inner: Arc<Mutex<DenyInner>>,
    /// Client ids never refused, whatever the list says: core's own.
    protected: Arc<Vec<String>>,
    /// Whether the broker asks for logins at all. A broker with no
    /// `[[broker.clients]]` checks nothing, so nothing can be refused.
    enforced: Arc<AtomicBool>,
}

impl DenyList {
    /// A list that never refuses these client ids.
    pub fn protecting(ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            protected: Arc::new(ids.into_iter().map(Into::into).collect()),
            ..Self::default()
        }
    }

    /// Keep the list in `path` from now on, starting with the entries saved
    /// there that are still in force. A missing file is an empty list; one
    /// that can't be read or parsed is logged and set aside as
    /// `<path>.bad`. If it can't even be set aside, the list isn't saved
    /// this run, rather than written over a file someone may want back.
    pub fn kept_in(self, path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        let unreadable = |e: &dyn std::fmt::Display| -> bool {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "Could not read the saved broker deny list {}: {e}. Starting with an empty deny list, so logins it refused are allowed again; setting the file aside as {}",
                path.display(),
                path.with_extension("json.bad").display()
            );
            let bad = path.with_extension("json.bad");
            match std::fs::rename(&path, &bad) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "Could not set the unreadable broker deny list {} aside as {}: {e}. It is left as it is and not saved over, so changes to the deny list this run will be lost when homeCore restarts",
                        path.display(),
                        bad.display()
                    );
                    false
                }
            }
        };
        let (loaded, keep): (Saved, bool) = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(v) => (v, true),
                Err(e) => (Saved::default(), unreadable(&e)),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Saved::default(), true),
            Err(e) => (Saved::default(), unreadable(&e)),
        };
        if let Ok(mut inner) = self.inner.lock() {
            let now = Utc::now();
            let protected = &self.protected;
            inner.entries = loaded
                .entries
                .into_iter()
                .filter(|e| e.expires_at > now)
                // Saved untrimmed before: trimmed, they match what they named.
                .map(|mut e| {
                    e.client_id = e.client_id.map(|c| c.trim().to_string());
                    e
                })
                .filter(|e| e.client_id.as_deref() != Some(""))
                .filter(|e| {
                    e.client_id
                        .as_deref()
                        .is_none_or(|c| !protected.iter().any(|p| p == c))
                })
                .collect();
            inner.next = loaded.next;
            inner.file = keep.then_some(path);
        }
        self
    }

    pub fn is_protected(&self, client_id: &str) -> bool {
        self.protected.iter().any(|p| p == client_id)
    }

    pub fn enforced(&self) -> bool {
        self.enforced.load(Ordering::Relaxed)
    }

    pub(crate) fn set_enforced(&self, on: bool) {
        self.enforced.store(on, Ordering::Relaxed);
    }

    /// Add an entry lasting `duration` from now.
    pub fn add(
        &self,
        client_id: Option<String>,
        peer: Option<IpAddr>,
        duration: Duration,
        reason: Option<String>,
        created_by: Option<String>,
    ) -> Result<DenyEntry, DenyError> {
        // As typed, " plugin.hue" would never match a login (nor be seen as
        // core's own, which is never refused).
        let client_id = client_id
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        if client_id.is_none() && peer.is_none() {
            return Err(DenyError::Empty);
        }
        if let Some(c) = client_id.as_deref().filter(|c| self.is_protected(c)) {
            return Err(DenyError::Protected(c.to_string()));
        }
        let now = Utc::now();
        let mut inner = self.inner.lock().map_err(|_| DenyError::Empty)?;
        inner.next += 1;
        let entry = DenyEntry {
            id: format!("deny-{}", inner.next),
            client_id,
            peer,
            reason,
            created_at: now,
            expires_at: now + duration,
            created_by,
            refused: 0,
            last_refused_at: None,
        };
        inner.entries.push(entry.clone());
        inner.save();
        Ok(entry)
    }

    /// Remove an entry. Whether there was one.
    pub fn remove(&self, id: &str) -> Option<DenyEntry> {
        let mut inner = self.inner.lock().ok()?;
        let at = inner.entries.iter().position(|e| e.id == id)?;
        let gone = inner.entries.remove(at);
        inner.save();
        Some(gone)
    }

    /// Entries still in force.
    pub fn list(&self) -> Vec<DenyEntry> {
        let now = Utc::now();
        let Ok(mut inner) = self.inner.lock() else {
            return Vec::new();
        };
        inner.entries.retain(|e| e.expires_at > now);
        inner.entries.clone()
    }

    pub fn get(&self, id: &str) -> Option<DenyEntry> {
        self.list().into_iter().find(|e| e.id == id)
    }

    /// The entry refusing this login, counted as having refused it. `None`
    /// to let it through; core's own client id always is.
    pub fn refuses(&self, client_id: &str, peer: Option<IpAddr>) -> Option<DenyEntry> {
        if self.is_protected(client_id) {
            return None;
        }
        let now = Utc::now();
        let mut inner = self.inner.lock().ok()?;
        inner.entries.retain(|e| e.expires_at > now);
        let e = inner
            .entries
            .iter_mut()
            .find(|e| e.matches(client_id, peer))?;
        e.refused += 1;
        e.last_refused_at = Some(now);
        Some(e.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// A client id typed with a space around it is the client id: as typed,
    /// the entry never matched a login, and " internal.core" got past the
    /// check that core's own is never refused.
    #[test]
    fn a_client_id_is_trimmed() {
        let d = DenyList::protecting(["internal.core"]);
        let e = d
            .add(
                Some(" plugin.hue\t".into()),
                None,
                Duration::hours(1),
                None,
                None,
            )
            .unwrap();
        assert_eq!(e.client_id.as_deref(), Some("plugin.hue"));
        assert!(d.refuses("plugin.hue", None).is_some());
        assert_eq!(
            d.add(
                Some(" internal.core ".into()),
                None,
                Duration::hours(1),
                None,
                None
            ),
            Err(DenyError::Protected("internal.core".into()))
        );
        assert_eq!(
            d.add(Some("  ".into()), None, Duration::hours(1), None, None),
            Err(DenyError::Empty)
        );
    }

    #[test]
    fn a_client_id_is_refused_from_anywhere_and_an_address_for_anything() {
        let d = DenyList::protecting(["internal.core"]);
        d.add(
            Some("plugin.hue".into()),
            None,
            Duration::hours(1),
            None,
            None,
        )
        .unwrap();
        d.add(None, Some(ip("10.0.0.9")), Duration::hours(1), None, None)
            .unwrap();
        assert!(d.refuses("plugin.hue", Some(ip("127.0.0.1"))).is_some());
        assert!(d.refuses("plugin.hue", None).is_some());
        assert!(d.refuses("plugin.sonos", Some(ip("10.0.0.9"))).is_some());
        assert!(d
            .refuses("plugin.sonos", Some(ip("::ffff:10.0.0.9")))
            .is_some());
        assert!(d.refuses("plugin.sonos", Some(ip("10.0.0.8"))).is_none());
        // Without a known address, an address entry can't apply.
        assert!(d.refuses("plugin.sonos", None).is_none());
        assert_eq!(d.list()[0].refused, 2);
    }

    #[test]
    fn both_together_mean_that_client_from_that_address() {
        let d = DenyList::default();
        d.add(
            Some("plugin.hue".into()),
            Some(ip("10.0.0.9")),
            Duration::hours(1),
            None,
            None,
        )
        .unwrap();
        assert!(d.refuses("plugin.hue", Some(ip("10.0.0.9"))).is_some());
        assert!(d.refuses("plugin.hue", Some(ip("127.0.0.1"))).is_none());
        assert!(d.refuses("plugin.x", Some(ip("10.0.0.9"))).is_none());
    }

    #[test]
    fn core_itself_is_never_refused() {
        let d = DenyList::protecting(["internal.core"]);
        assert_eq!(
            d.add(
                Some("internal.core".into()),
                None,
                Duration::hours(1),
                None,
                None
            ),
            Err(DenyError::Protected("internal.core".into()))
        );
        d.add(None, Some(ip("127.0.0.1")), Duration::hours(1), None, None)
            .unwrap();
        assert!(d.refuses("internal.core", Some(ip("127.0.0.1"))).is_none());
        assert!(d.refuses("plugin.hue", Some(ip("127.0.0.1"))).is_some());
        assert_eq!(
            d.add(None, None, Duration::hours(1), None, None),
            Err(DenyError::Empty)
        );
    }

    #[test]
    fn the_list_outlives_a_restart() {
        let dir = std::env::temp_dir().join(format!(
            "hc_deny_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("broker_deny.json");
        let d = DenyList::protecting(["internal.core"]).kept_in(&file);
        let kept = d
            .add(
                Some("plugin.hue".into()),
                Some(ip("10.0.0.9")),
                Duration::hours(1),
                Some("second copy".into()),
                Some("ada".into()),
            )
            .unwrap();
        let removed = d
            .add(
                Some("plugin.x".into()),
                None,
                Duration::hours(1),
                None,
                None,
            )
            .unwrap();
        d.remove(&removed.id);

        // homeCore restarts.
        let again = DenyList::protecting(["internal.core"]).kept_in(&file);
        assert_eq!(again.list(), vec![kept.clone()]);
        assert!(again.refuses("plugin.hue", Some(ip("10.0.0.9"))).is_some());
        // New entries don't reuse an id.
        let next = again
            .add(
                Some("plugin.y".into()),
                None,
                Duration::hours(1),
                None,
                None,
            )
            .unwrap();
        assert_ne!(next.id, kept.id);
        assert_ne!(next.id, removed.id);

        // A file that can't be read is set aside, not fatal.
        std::fs::write(&file, b"not json").unwrap();
        assert!(DenyList::default().kept_in(&file).list().is_empty());
        assert!(dir.join("broker_deny.json.bad").exists());

        // So is one that can't be read at all (here, a directory), and the
        // next save doesn't go over it.
        std::fs::remove_file(dir.join("broker_deny.json.bad")).unwrap();
        std::fs::create_dir(&file).unwrap();
        std::fs::write(file.join("keep"), b"x").unwrap();
        let d = DenyList::default().kept_in(&file);
        assert!(d.list().is_empty());
        assert!(dir.join("broker_deny.json.bad").join("keep").exists());
        d.add(Some("a".into()), None, Duration::hours(1), None, None)
            .unwrap();
        assert_eq!(DenyList::default().kept_in(&file).list().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_end_on_time_and_can_be_removed() {
        let d = DenyList::default();
        let gone = d
            .add(Some("a".into()), None, Duration::seconds(-1), None, None)
            .unwrap();
        let kept = d
            .add(Some("b".into()), None, Duration::hours(1), None, None)
            .unwrap();
        assert!(d.refuses("a", None).is_none());
        assert_eq!(d.list().len(), 1);
        assert!(d.get(&gone.id).is_none());
        assert_eq!(d.remove(&kept.id).map(|e| e.id), Some(kept.id));
        assert!(d.refuses("b", None).is_none());
    }

    #[test]
    fn closed_connections_say_why_and_are_kept_newest_first() {
        let c = Connections::new();
        let a = c.opened(
            7,
            Some(Accept {
                peer: "127.0.0.1:5000".parse().unwrap(),
                listener: Some("homecore-tcp".into()),
                at: Utc::now(),
            }),
        );
        let b = c.opened(8, None);
        c.with_live(a, |x| x.client_id = Some("plugin.hue".into()));
        c.with_live(b, |x| x.client_id = Some("plugin.hue".into()));
        c.replaced("plugin.hue");
        assert!(c.live().iter().find(|x| x.id == a).unwrap().replaced);
        assert!(!c.live().iter().find(|x| x.id == b).unwrap().replaced);
        c.closed(7, a);
        let recent = c.recent();
        assert_eq!(recent.len(), 1);
        assert!(recent[0]
            .reason
            .as_deref()
            .unwrap()
            .starts_with("knocked off"));
        assert_eq!(recent[0].peer.unwrap().port(), 5000);
        assert_eq!(c.live().len(), 1);
    }

    /// A newer login refused under the same id took nothing: the one let in
    /// before it is not the one being dropped.
    #[test]
    fn a_refused_login_does_not_replace_the_one_let_in() {
        let c = Connections::new();
        let old = c.opened(1, None);
        let held = c.opened(2, None);
        let refused = c.opened(3, None);
        for id in [old, held, refused] {
            c.with_live(id, |x| x.client_id = Some("plugin.hue".into()));
        }
        c.note_login(old, "plugin.hue", Login::Accepted);
        c.note_login(held, "plugin.hue", Login::Accepted);
        c.note_login(refused, "plugin.hue", Login::Denied("deny-1".into()));
        c.replaced("plugin.hue");
        let replaced = |id: u64| c.live().iter().find(|x| x.id == id).unwrap().replaced;
        assert!(replaced(old));
        assert!(!replaced(held));
        assert!(!replaced(refused));
    }
}
