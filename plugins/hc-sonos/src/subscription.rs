//! UPnP GENA subscription management for Sonos speakers.
//!
//! Sends raw HTTP `SUBSCRIBE` / renewal requests over a TCP connection (Sonos
//! doesn't need a full HTTP client — a socket write and a header read). One
//! background task per service renews before the lease the speaker granted
//! runs out, and starts a fresh subscription when a renewal is refused (the
//! speaker restarted and forgot it).
//!
//! **Cancelling says goodbye.** Subscriptions used to be dropped by aborting
//! their task and nothing else — and the bridge re-subscribed every speaker on
//! every discovery sweep, once a minute. Each speaker therefore held a fresh
//! set of orphaned subscriptions every minute, each sending its own copy of
//! every event until its lease ran out. [`Subscriptions::cancel`] now sends
//! `UNSUBSCRIBE` for whatever it held, and the bridge only re-subscribes when
//! a speaker has moved or come back.
//!
//! **Only this run's subscriptions are listened to.** Every SID this run
//! holds is kept in [`Sids`]. An event under any other SID — one from before
//! a crash or restart, whose lease runs on for up to five minutes, or one
//! already cancelled — is answered 412 (UPnP's "no such subscription") and
//! not acted on, and its speaker is sent `UNSUBSCRIBE` for it once, so the
//! duplicates stop at once instead of when the lease lapses.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};

const LEASE_SECS: u32 = 300;
const RETRY_AFTER: u64 = 30; // back-off after a failed SUBSCRIBE
/// How long one request to a speaker may take, connect and answer each.
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// No speaker sends headers this long; something that does is not a speaker.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Stale SIDs remembered as already unsubscribed; past this the memory is
/// started again (at worst one more UNSUBSCRIBE each).
const MAX_FAREWELLS: usize = 1024;

/// The services this plugin listens to, with the callback path's last part.
///
/// ZoneGroupTopology is what makes a group show at once: Sonos says when a
/// speaker joins or leaves, and the bridge reads the topology then instead of
/// on its five-minute poll. GroupRenderingControl carries the group's volume.
pub const SERVICES: &[(&str, &str)] = &[
    ("/MediaRenderer/AVTransport/Event", "avt"),
    ("/MediaRenderer/RenderingControl/Event", "rc"),
    ("/MediaRenderer/GroupRenderingControl/Event", "grc"),
    ("/ZoneGroupTopology/Event", "zgt"),
];

/// A service's event path, from the callback path's last part.
pub fn event_path(kind: &str) -> Option<&'static str> {
    SERVICES.iter().find(|(_, k)| *k == kind).map(|(p, _)| *p)
}

/// The SIDs this run holds, shared by the subscription tasks (which add and
/// drop them) and the callback route (which checks each event against them).
#[derive(Clone, Default)]
pub struct Sids(Arc<Mutex<SidBook>>);

#[derive(Default)]
struct SidBook {
    live: HashSet<String>,
    /// SUBSCRIBEs in flight, by callback (`uuid/kind`). A speaker sends its
    /// first event as soon as it answers — sometimes before the answer, and
    /// the SID in it, has been read here — so an unknown SID on a callback
    /// being subscribed is taken as this run's.
    pending: HashMap<String, u32>,
    /// Stale SIDs already sent UNSUBSCRIBE, so each is sent it once.
    farewelled: HashSet<String>,
}

/// What to do with an event, from its SID.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// This run's: act on it.
    Ours,
    /// Not this run's: ignore it, and when `unsubscribe`, tell the speaker
    /// to stop sending it.
    Stale { unsubscribe: bool },
}

impl Sids {
    fn book(&self) -> MutexGuard<'_, SidBook> {
        // A panic while holding it left plain sets behind; still usable.
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether an event under `sid`, sent to `uuid/kind`'s callback, is ours.
    pub fn check(&self, sid: Option<&str>, uuid: &str, kind: &str) -> Verdict {
        let mut b = self.book();
        if let Some(sid) = sid {
            if b.live.contains(sid) {
                return Verdict::Ours;
            }
        }
        if b.pending
            .get(&format!("{uuid}/{kind}"))
            .is_some_and(|n| *n > 0)
        {
            return Verdict::Ours;
        }
        let Some(sid) = sid else {
            // No SID to unsubscribe; its lease will lapse.
            return Verdict::Stale { unsubscribe: false };
        };
        if b.farewelled.len() >= MAX_FAREWELLS {
            b.farewelled.clear();
        }
        Verdict::Stale {
            unsubscribe: b.farewelled.insert(sid.to_string()),
        }
    }

    /// A SUBSCRIBE to `key` is going out; [`Pending`] says when it is done.
    fn begin(&self, key: &str) -> Pending {
        *self.book().pending.entry(key.to_string()).or_insert(0) += 1;
        Pending {
            sids: self.clone(),
            key: key.to_string(),
        }
    }

    /// `old` (if any) is replaced by `new` (if any).
    fn replace(&self, old: Option<&str>, new: Option<&str>) {
        let mut b = self.book();
        if let Some(old) = old {
            b.live.remove(old);
        }
        if let Some(new) = new {
            b.live.insert(new.to_string());
        }
    }

    /// No longer ours, and already told to stop.
    fn retire(&self, sid: &str) {
        let mut b = self.book();
        b.live.remove(sid);
        if b.farewelled.len() >= MAX_FAREWELLS {
            b.farewelled.clear();
        }
        b.farewelled.insert(sid.to_string());
    }

    #[cfg(test)]
    pub fn insert_for_test(&self, sid: &str) {
        self.replace(None, Some(sid));
    }
}

/// A SUBSCRIBE in flight. Dropped when it is answered — or when its task is
/// aborted mid-request, so an abandoned one never leaves its callback open
/// to any SID.
struct Pending {
    sids: Sids,
    key: String,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut b = self.sids.book();
        if let Some(n) = b.pending.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                b.pending.remove(&self.key);
            }
        }
    }
}

struct Loop {
    handle: AbortHandle,
    path: &'static str,
    sid: Arc<Mutex<Option<String>>>,
}

/// One speaker's subscriptions, at one address.
pub struct Subscriptions {
    pub host_port: String,
    loops: Vec<Loop>,
    sids: Sids,
}

impl Subscriptions {
    /// Stop renewing, and tell the speaker to stop sending — best effort, in
    /// the background, under a deadline.
    pub fn cancel(self) {
        for l in self.loops {
            l.handle.abort();
            let sid = l.sid.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(sid) = sid {
                self.sids.retire(&sid);
                unsubscribe(self.host_port.clone(), l.path, sid);
            }
        }
    }
}

/// Tell a speaker to stop sending a subscription's events — in the
/// background, under a deadline. A failure is logged: the lease lapses on
/// its own, and events sent meanwhile are ignored as not this run's.
pub fn unsubscribe(host_port: String, path: &'static str, sid: String) {
    tokio::spawn(async move {
        let req = format!(
            "UNSUBSCRIBE {path} HTTP/1.1\r\nHOST: {host_port}\r\nSID: {sid}\r\nConnection: close\r\n\r\n"
        );
        match raw_http(&host_port, &req).await {
            Ok(answer) if answer.lines().next().unwrap_or("").contains(" 200") => {
                debug!(host = host_port, path, "Unsubscribed");
            }
            Ok(answer) => debug!(
                host = host_port,
                path,
                answer = answer.lines().next().unwrap_or(""),
                "UNSUBSCRIBE refused (the speaker had already dropped it)"
            ),
            Err(e) => {
                warn!(host = host_port, path, error = %e, "Could not cancel the event subscription {path} at speaker {host_port}: {e}. Nothing to do: the speaker drops it when its lease runs out, and events sent on it meanwhile are ignored")
            }
        }
    });
}

/// An event under a SID this run doesn't hold: unsubscribe it, once, at the
/// speaker it came from.
pub fn unsubscribe_stale(host_port: String, kind: &str, sid: String) {
    let Some(path) = event_path(kind) else {
        return;
    };
    info!(host = host_port, path, "Speaker {host_port} sent {path} events on a subscription this run does not hold (left from before a restart); cancelling it at the speaker");
    unsubscribe(host_port, path, sid);
}

/// Subscribe to every service in [`SERVICES`] for a speaker.
///
/// `speaker_host_port` — e.g. `"192.168.1.40:1400"`
/// `uuid`              — Sonos speaker UUID (embedded in the callback URL path)
/// `callback_base`     — e.g. `"http://192.168.1.10:5005"` (reachable by Sonos)
pub fn subscribe_speaker(
    speaker_host_port: String,
    uuid: String,
    callback_base: String,
    sids: &Sids,
) -> Subscriptions {
    let loops = SERVICES
        .iter()
        .map(|(path, kind)| {
            let sid = Arc::new(Mutex::new(None));
            let handle = spawn_loop(
                speaker_host_port.clone(),
                path,
                format!("{callback_base}/sonos/callback/{uuid}/{kind}"),
                format!("{uuid}/{kind}"),
                sid.clone(),
                sids.clone(),
            );
            Loop { handle, path, sid }
        })
        .collect();
    Subscriptions {
        host_port: speaker_host_port,
        loops,
        sids: sids.clone(),
    }
}

/// When to renew a lease of `granted` seconds: three quarters of the way, and
/// never sooner than 30 s.
pub fn renew_after(granted: u32) -> Duration {
    Duration::from_secs(u64::from(granted) * 3 / 4).max(Duration::from_secs(30))
}

fn spawn_loop(
    host_port: String,
    event_path: &'static str,
    callback_url: String,
    callback_key: String,
    shared_sid: Arc<Mutex<Option<String>>>,
    sids: Sids,
) -> AbortHandle {
    let pending_sids = sids.clone();
    let set_sid = move |v: Option<String>| {
        let mut g = shared_sid.lock().unwrap_or_else(|p| p.into_inner());
        sids.replace(g.as_deref(), v.as_deref());
        *g = v;
    };
    tokio::spawn(async move {
        let mut sid: Option<String> = None;
        let mut lease = LEASE_SECS;
        let mut failures = 0u32;
        loop {
            // ── Fresh SUBSCRIBE if we have no SID ────────────────────────────
            if sid.is_none() {
                let pending = pending_sids.begin(&callback_key);
                let answer =
                    send_subscribe(&host_port, event_path, &callback_url, LEASE_SECS).await;
                match answer {
                    Ok((new_sid, granted)) => {
                        debug!(%host_port, event_path, "GENA subscribed (SID: {new_sid})");
                        set_sid(Some(new_sid.clone()));
                        drop(pending);
                        sid = Some(new_sid);
                        lease = granted.unwrap_or(LEASE_SECS);
                        failures = 0;
                    }
                    Err(e) => {
                        drop(pending);
                        // Once loudly; after that the heartbeat is already
                        // saying the speaker is offline.
                        if failures == 0 {
                            warn!(error = %e, %host_port, event_path, "Could not subscribe to {event_path} events at speaker {host_port}: {e}. Its changes are not heard as they happen; retrying every {RETRY_AFTER} s (said once)");
                        } else {
                            debug!(error = %e, %host_port, event_path, "SUBSCRIBE failed again");
                        }
                        failures += 1;
                        tokio::time::sleep(Duration::from_secs(RETRY_AFTER)).await;
                        continue;
                    }
                }
            }

            tokio::time::sleep(renew_after(lease)).await;

            // ── Renew ─────────────────────────────────────────────────────────
            if let Some(current_sid) = sid.clone() {
                match send_resubscribe(&host_port, event_path, &current_sid, LEASE_SECS).await {
                    Ok((new_sid, granted)) => {
                        debug!(%host_port, event_path, "GENA renewed");
                        set_sid(Some(new_sid.clone()));
                        sid = Some(new_sid);
                        lease = granted.unwrap_or(LEASE_SECS);
                    }
                    Err(e) => {
                        // 412: the speaker restarted and forgot us.
                        debug!(error = %e, %host_port, event_path, "Renewal refused; subscribing afresh");
                        set_sid(None);
                        sid = None;
                    }
                }
            }
        }
    })
    .abort_handle()
}

// ── HTTP helpers ──────────────────────────────────────────────────────────────

async fn send_subscribe(
    host_port: &str,
    event_path: &str,
    callback_url: &str,
    timeout_secs: u32,
) -> anyhow::Result<(String, Option<u32>)> {
    let req = format!(
        "SUBSCRIBE {event_path} HTTP/1.1\r\n\
         HOST: {host_port}\r\n\
         CALLBACK: <{callback_url}>\r\n\
         NT: upnp:event\r\n\
         TIMEOUT: Second-{timeout_secs}\r\n\
         Connection: close\r\n\
         \r\n"
    );
    sid_of(&raw_http(host_port, &req).await?)
}

async fn send_resubscribe(
    host_port: &str,
    event_path: &str,
    sid: &str,
    timeout_secs: u32,
) -> anyhow::Result<(String, Option<u32>)> {
    let req = format!(
        "SUBSCRIBE {event_path} HTTP/1.1\r\n\
         HOST: {host_port}\r\n\
         SID: {sid}\r\n\
         TIMEOUT: Second-{timeout_secs}\r\n\
         Connection: close\r\n\
         \r\n"
    );
    sid_of(&raw_http(host_port, &req).await?)
}

/// A subscription's answer: its SID and the lease granted, when it says.
pub fn sid_of(response: &str) -> anyhow::Result<(String, Option<u32>)> {
    let first = response.lines().next().unwrap_or("");
    if first.split_whitespace().nth(1) != Some("200") {
        return Err(anyhow::anyhow!("non-200 response: {first}"));
    }
    let header = |name: &str| {
        response.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
    };
    let sid = header("SID")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("SUBSCRIBE response contained no SID header"))?;
    let granted = header("TIMEOUT").and_then(|t| {
        t.to_ascii_lowercase()
            .strip_prefix("second-")
            .and_then(|n| n.parse().ok())
    });
    Ok((sid, granted))
}

/// Open a TCP connection, write `request`, read the headers.
async fn raw_http(host_port: &str, request: &str) -> anyhow::Result<String> {
    let mut stream = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(host_port)).await??;

    stream.write_all(request.as_bytes()).await?;

    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    loop {
        let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(anyhow::anyhow!(
                "no end of headers in {MAX_HEADER_BYTES} bytes"
            ));
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sid_and_the_lease_granted() {
        let ok = "HTTP/1.1 200 OK\r\nSID: uuid:RINCON_SUB_7\r\nTIMEOUT: Second-1800\r\nServer: Sonos\r\n\r\n";
        assert_eq!(
            sid_of(ok).unwrap(),
            ("uuid:RINCON_SUB_7".into(), Some(1800))
        );
        let lower = "HTTP/1.1 200 OK\r\nsid: uuid:x\r\n\r\n";
        assert_eq!(sid_of(lower).unwrap(), ("uuid:x".into(), None));
        assert!(sid_of("HTTP/1.1 412 Precondition Failed\r\n\r\n").is_err());
        assert!(sid_of("HTTP/1.1 200 OK\r\n\r\n").is_err());
        // "200" somewhere else on the line is not a 200.
        assert!(sid_of("HTTP/1.1 500 Error 200\r\nSID: x\r\n\r\n").is_err());
    }

    /// Only this run's SIDs are acted on. One from before a restart is
    /// ignored and unsubscribed once; while a SUBSCRIBE to a callback is in
    /// flight, its first event (which may beat the answer) is taken.
    #[test]
    fn only_this_runs_subscriptions_are_heard() {
        let sids = Sids::default();
        sids.insert_for_test("uuid:ours");
        assert_eq!(sids.check(Some("uuid:ours"), "R", "avt"), Verdict::Ours);
        assert_eq!(
            sids.check(Some("uuid:old"), "R", "avt"),
            Verdict::Stale { unsubscribe: true }
        );
        assert_eq!(
            sids.check(Some("uuid:old"), "R", "avt"),
            Verdict::Stale { unsubscribe: false }
        );
        assert_eq!(
            sids.check(None, "R", "avt"),
            Verdict::Stale { unsubscribe: false }
        );

        let pending = sids.begin("R/rc");
        assert_eq!(sids.check(Some("uuid:new"), "R", "rc"), Verdict::Ours);
        assert_eq!(
            sids.check(Some("uuid:new"), "R", "avt"),
            Verdict::Stale { unsubscribe: true }
        );
        drop(pending);
        assert_eq!(
            sids.check(Some("uuid:other"), "R", "rc"),
            Verdict::Stale { unsubscribe: true }
        );

        // A renewal that hands back a new SID: the old one is no longer ours.
        sids.replace(Some("uuid:ours"), Some("uuid:renewed"));
        assert_eq!(sids.check(Some("uuid:renewed"), "R", "avt"), Verdict::Ours);
        assert!(matches!(
            sids.check(Some("uuid:ours"), "R", "avt"),
            Verdict::Stale { .. }
        ));
        assert_eq!(event_path("zgt"), Some("/ZoneGroupTopology/Event"));
        assert_eq!(event_path("nope"), None);
    }

    #[test]
    fn a_lease_is_renewed_three_quarters_through() {
        assert_eq!(renew_after(300), Duration::from_secs(225));
        assert_eq!(renew_after(3600), Duration::from_secs(2700));
        assert_eq!(renew_after(10), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn cancelling_unsubscribes_what_it_held() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut b = [0u8; 1024];
                    let n = s.read(&mut b).await.unwrap_or(0);
                    let _ = tx.send(String::from_utf8_lossy(&b[..n]).into_owned()).await;
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                });
            }
        });
        let sid = Arc::new(Mutex::new(Some("uuid:held".to_string())));
        let task = tokio::spawn(std::future::pending::<()>());
        let sids = Sids::default();
        sids.insert_for_test("uuid:held");
        let subs = Subscriptions {
            host_port: addr,
            loops: vec![Loop {
                handle: task.abort_handle(),
                path: "/MediaRenderer/AVTransport/Event",
                sid,
            }],
            sids: sids.clone(),
        };
        subs.cancel();
        // No longer ours, and already told to stop: a late event from it is
        // ignored without a second UNSUBSCRIBE.
        assert_eq!(
            sids.check(Some("uuid:held"), "RINCON_A", "avt"),
            Verdict::Stale { unsubscribe: false }
        );
        let got = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            got.starts_with("UNSUBSCRIBE /MediaRenderer/AVTransport/Event"),
            "{got}"
        );
        assert!(got.contains("SID: uuid:held"));
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
