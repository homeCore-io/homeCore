//! Per-caller rate limiting for unauthenticated endpoints.
//!
//! Sliding window over the last `WINDOW`. If the same caller submits more
//! than `MAX_ATTEMPTS` requests in that window, further requests get 429 with
//! a `Retry-After` header until older entries age out.
//!
//! Counts every request, not just failures — keeps the implementation small.
//! 5/min is comfortable for a normal login while killing scripted brute force.
//!
//! **Who the caller is.** The connection's own address, unless it is one of
//! `[auth] trusted_proxies`: then the address that proxy reports in
//! `X-Forwarded-For` ([`client_ip`]). The web app's server makes every
//! sign-in itself, so keyed on the connection alone everybody in the house
//! shared one bucket, and five wrong passwords a minute from anyone locked
//! everyone out. With the list empty (the default) the header is never read,
//! and a proxy's callers still share its bucket.
//!
//! An IPv6 caller is counted by its /64: one network holds 2^64 addresses,
//! so counting each address alone limited nobody who could pick another.
//!
//! The address read here is for counting only. It never decides
//! `[auth] whitelist` or an API key's address limit: those go by the
//! connection's own address, which no header can change.

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use ipnet::IpNet;
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use crate::auth_middleware::{canonical_ip, parse_cidr};
use crate::AppState;

const MAX_ATTEMPTS: usize = 5;
const WINDOW: Duration = Duration::from_secs(60);

/// Whose tries are counted together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Caller {
    /// The admin socket, which has no client address: its sign-ins share one
    /// bucket of their own, never alongside a network client's.
    Socket,
    /// An IPv4 address, or an IPv6 /64 (its first address).
    Net(IpAddr),
}

impl Caller {
    /// The bucket `ip` counts in: itself for IPv4 (an IPv4-mapped IPv6
    /// address as its IPv4 one), its /64 for IPv6.
    fn of(ip: IpAddr) -> Self {
        match canonical_ip(ip) {
            IpAddr::V6(v6) => {
                let net = u128::from(v6) & !u128::from(u64::MAX);
                Caller::Net(IpAddr::V6(Ipv6Addr::from(net)))
            }
            v4 => Caller::Net(v4),
        }
    }
}

impl std::fmt::Display for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Caller::Socket => f.write_str("the admin socket"),
            Caller::Net(IpAddr::V6(net)) => write!(f, "{net}/64"),
            Caller::Net(ip) => write!(f, "{ip}"),
        }
    }
}

type Buckets = Mutex<HashMap<Caller, Vec<Instant>>>;

/// Read `[auth] trusted_proxies`: addresses and CIDR ranges.
///
/// An entry that doesn't read as either is skipped with a warning, as a
/// typo in the other address lists is. So is one that covers every address
/// (`0.0.0.0/0`, `::/0`): with it any caller could name the address it is
/// counted under, and the sign-in limit would hold nobody.
pub fn parse_trusted_proxies(entries: &[String]) -> Vec<IpNet> {
    entries
        .iter()
        .filter_map(|s| {
            let Some(net) = parse_cidr(s) else {
                tracing::warn!(
                    entry = %s,
                    "Ignored {s:?} in [auth] trusted_proxies: not an address or CIDR range. \
                     Sign-ins through that proxy stay counted together until it is fixed"
                );
                return None;
            };
            if net.prefix_len() == 0 {
                tracing::warn!(
                    entry = %s,
                    "Ignored {s:?} in [auth] trusted_proxies: it covers every address, so any \
                     caller could choose the address its sign-in tries are counted under. \
                     List the proxy's own address or network instead"
                );
                return None;
            }
            Some(net)
        })
        .collect()
}

/// One `X-Forwarded-For` entry as an address: bare, or with a port
/// (`10.0.0.5:1234`, `[fd00::1]:1234`) or brackets as some proxies write it.
fn parse_forwarded(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| {
            entry
                .strip_prefix('[')?
                .strip_suffix(']')?
                .parse::<IpAddr>()
                .ok()
        })
        .map(canonical_ip)
}

/// The address a request's sign-in tries are counted under.
///
/// The connection's own address (`peer`), unless that is a trusted proxy.
/// Then `X-Forwarded-For` is read from the right, the end the nearest proxy
/// wrote: the first entry that is not itself a trusted proxy is the caller.
/// Everything to the left of it was sent by that caller and is never
/// believed, so a client cannot pick its own bucket by sending the header.
///
/// When every entry is a trusted proxy the left-most one is the caller (a
/// sign-in made on the proxy's own host). When the proxy sent no header, or
/// an entry that is no address, the caller is the last hop known: the proxy
/// itself, so its callers are counted together, as with no list at all.
pub(crate) fn client_ip(peer: IpAddr, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    let peer = canonical_ip(peer);
    let is_trusted = |ip: &IpAddr| trusted.iter().any(|net| net.contains(ip));
    if !is_trusted(&peer) {
        return peer;
    }
    // Several header lines read as one list, in order.
    let lines: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        // A line that is not text holds no address: an empty entry, refused below.
        .map(|v| v.to_str().unwrap_or(""))
        .collect();
    if lines.is_empty() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                proxy = %peer,
                "A sign-in came from {peer}, which is in [auth] trusted_proxies, with no \
                 X-Forwarded-For header, so everyone signing in through it shares one limit \
                 of {MAX_ATTEMPTS} tries in {} s. Have that proxy send the header (the web \
                 app does from the release that added it). Not logged again until restart",
                WINDOW.as_secs()
            );
        });
        return peer;
    }
    let mut last_hop = peer;
    for entry in lines.iter().flat_map(|l| l.split(',')).rev() {
        let Some(ip) = parse_forwarded(entry) else {
            tracing::warn!(
                proxy = %last_hop,
                entry = %entry.trim(),
                "The trusted proxy {last_hop} sent an X-Forwarded-For entry that is not an \
                 address ({:?}), so this sign-in is counted under {last_hop} itself, along \
                 with its other callers",
                entry.trim()
            );
            return last_hop;
        };
        if !is_trusted(&ip) {
            return ip;
        }
        last_hop = ip;
    }
    last_hop
}

fn login_buckets() -> &'static Buckets {
    static B: OnceLock<Buckets> = OnceLock::new();
    B.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record an attempt from `caller`. Returns `Ok(())` if accepted, or
/// `Err(retry_after_seconds)` if the caller has hit the limit.
fn record_in(buckets: &'static Buckets, caller: Caller, now: Instant) -> Result<(), u64> {
    let mut state = buckets.lock().expect("rate limiter mutex poisoned");

    // GC empty / fully-aged-out entries opportunistically. Cheap because the
    // map only ever holds callers that recently touched the login endpoint.
    state.retain(|_, ts| {
        ts.retain(|t| now.duration_since(*t) < WINDOW);
        !ts.is_empty()
    });

    let entry = state.entry(caller).or_default();
    if entry.len() >= MAX_ATTEMPTS {
        let oldest = *entry.first().expect("len>=MAX_ATTEMPTS implies non-empty");
        let retry_after = WINDOW
            .saturating_sub(now.duration_since(oldest))
            .as_secs()
            .saturating_add(1);
        return Err(retry_after);
    }
    entry.push(now);
    Ok(())
}

fn record(caller: Caller, now: Instant) -> Result<(), u64> {
    record_in(login_buckets(), caller, now)
}

pub async fn login_rate_limit(
    State(state): State<AppState>,
    addr: crate::auth_middleware::AddrExt,
    request: Request,
    next: Next,
) -> Response {
    let caller = match addr {
        Some(axum::Extension(ConnectInfo(a))) => {
            Caller::of(client_ip(a.ip(), request.headers(), &state.trusted_proxies))
        }
        None => Caller::Socket,
    };
    match record(caller, Instant::now()) {
        Ok(()) => next.run(request).await,
        Err(retry_after) => {
            tracing::warn!(
                %caller,
                retry_after_seconds = retry_after,
                "Refused a sign-in from {caller} with 429: more than {MAX_ATTEMPTS} tries in \
                 {} s from there. It may try again in {retry_after} s",
                WINDOW.as_secs()
            );
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", retry_after.to_string())],
                Json(json!({
                    "error": "too many login attempts",
                    "retry_after_seconds": retry_after,
                })),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(n: u8) -> Caller {
        Caller::of(IpAddr::V4(Ipv4Addr::new(127, 0, 0, n)))
    }

    fn addr(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn nets(xs: &[&str]) -> Vec<IpNet> {
        parse_trusted_proxies(&xs.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    /// Headers with one `X-Forwarded-For` line per value given.
    fn forwarded(lines: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for l in lines {
            h.append("x-forwarded-for", l.parse().unwrap());
        }
        h
    }

    // No shared `reset()`. These buckets are process-global statics and the
    // test harness runs tests in parallel, so clearing them clobbered whichever
    // test happened to be mid-run: `cargo test -p hc-api --lib rate_limit`
    // failed every time while the whole-suite run passed, because a different
    // interleaving hid it. Each test owns its own address instead, which is
    // isolation by construction rather than by timing.

    #[test]
    fn allows_up_to_max_attempts() {
        let now = Instant::now();
        for i in 0..MAX_ATTEMPTS {
            assert!(record(ip(1), now).is_ok(), "attempt {i} should pass");
        }
    }

    #[test]
    fn rejects_after_max_attempts() {
        let now = Instant::now();
        for _ in 0..MAX_ATTEMPTS {
            record(ip(2), now).unwrap();
        }
        let err = record(ip(2), now).unwrap_err();
        assert!(err >= 1 && err <= WINDOW.as_secs() + 1);
    }

    #[test]
    fn separate_ips_have_separate_buckets() {
        let now = Instant::now();
        for _ in 0..MAX_ATTEMPTS {
            record(ip(3), now).unwrap();
        }
        // ip(3) is over its limit; ip(4) should still be fine.
        assert!(record(ip(3), now).is_err());
        assert!(record(ip(4), now).is_ok());
    }

    #[test]
    fn old_attempts_age_out() {
        let past = Instant::now() - WINDOW - Duration::from_secs(1);
        for _ in 0..MAX_ATTEMPTS {
            record(ip(5), past).unwrap();
        }
        // After the window, the bucket should be empty again.
        assert!(record(ip(5), Instant::now()).is_ok());
    }

    /// The web app's server makes every sign-in itself, so everybody in the
    /// house was one address: five wrong passwords from anyone, and nobody
    /// could sign in for a minute. Each is counted alone now.
    #[test]
    fn people_behind_a_trusted_proxy_are_counted_one_by_one() {
        let proxies = nets(&["10.9.0.2"]);
        let proxy = addr("10.9.0.2");
        let now = Instant::now();
        let guesser = Caller::of(client_ip(proxy, &forwarded(&["10.9.1.10"]), &proxies));
        let someone = Caller::of(client_ip(proxy, &forwarded(&["10.9.1.11"]), &proxies));
        assert_ne!(guesser, someone);
        for _ in 0..MAX_ATTEMPTS {
            record(guesser, now).unwrap();
        }
        assert!(record(guesser, now).is_err());
        assert!(record(someone, now).is_ok());
    }

    /// Anyone can send the header. Believed from any address, it would let a
    /// guesser move to a fresh bucket on every try.
    #[test]
    fn a_forwarded_address_is_not_read_from_an_untrusted_peer() {
        let h = forwarded(&["1.2.3.4"]);
        assert_eq!(client_ip(addr("10.9.1.10"), &h, &[]), addr("10.9.1.10"));
        assert_eq!(
            client_ip(addr("10.9.1.10"), &h, &nets(&["10.9.0.2"])),
            addr("10.9.1.10")
        );
    }

    /// A proxy adds the address it saw to the right of whatever the client
    /// sent, so what a client sends is to the left of the entry that counts.
    #[test]
    fn what_the_client_put_in_the_header_is_not_believed() {
        let proxies = nets(&["10.9.0.0/24", "127.0.0.1"]);
        let proxy = addr("10.9.0.2");
        // The client claimed 1.2.3.4; the proxy saw 10.9.1.10.
        assert_eq!(
            client_ip(proxy, &forwarded(&["1.2.3.4, 10.9.1.10"]), &proxies),
            addr("10.9.1.10")
        );
        // Through two proxies, on two header lines: still the first address
        // from the right that is no proxy.
        assert_eq!(
            client_ip(
                proxy,
                &forwarded(&["1.2.3.4, 10.9.1.10", "10.9.0.7"]),
                &proxies
            ),
            addr("10.9.1.10")
        );
        // A client naming a proxy's address gains nothing either.
        assert_eq!(
            client_ip(proxy, &forwarded(&["127.0.0.1, 10.9.1.10"]), &proxies),
            addr("10.9.1.10")
        );
    }

    #[test]
    fn a_sign_in_from_the_proxys_own_host_is_the_left_most_proxy() {
        let proxies = nets(&["10.9.0.0/24", "127.0.0.1"]);
        assert_eq!(
            client_ip(
                addr("10.9.0.2"),
                &forwarded(&["127.0.0.1, 10.9.0.7"]),
                &proxies
            ),
            addr("127.0.0.1")
        );
    }

    #[test]
    fn a_proxy_that_reports_nothing_readable_is_counted_as_itself() {
        let proxies = nets(&["10.9.0.0/24"]);
        let proxy = addr("10.9.0.2");
        assert_eq!(client_ip(proxy, &HeaderMap::new(), &proxies), proxy);
        assert_eq!(client_ip(proxy, &forwarded(&["unknown"]), &proxies), proxy);
        assert_eq!(client_ip(proxy, &forwarded(&[""]), &proxies), proxy);
        // The hop that vouched for the unreadable entry, not what is left of it.
        assert_eq!(
            client_ip(proxy, &forwarded(&["10.9.1.10, junk, 10.9.0.7"]), &proxies),
            addr("10.9.0.7")
        );
    }

    #[test]
    fn a_forwarded_address_may_carry_a_port_or_brackets() {
        let proxies = nets(&["10.9.0.2"]);
        let proxy = addr("10.9.0.2");
        for (sent, want) in [
            ("10.9.1.10:51234", "10.9.1.10"),
            ("[fd00::7]:51234", "fd00::7"),
            ("[fd00::7]", "fd00::7"),
            ("::ffff:10.9.1.10", "10.9.1.10"),
        ] {
            assert_eq!(
                client_ip(proxy, &forwarded(&[sent]), &proxies),
                addr(want),
                "{sent}"
            );
        }
    }

    /// One IPv6 network is 2^64 addresses. Counted one address at a time, a
    /// guesser on IPv6 took a new address for every five tries.
    #[test]
    fn an_ipv6_caller_is_counted_by_its_64() {
        let a = Caller::of(addr("2001:db8:1:2::1"));
        assert_eq!(a, Caller::of(addr("2001:db8:1:2:ffff:ffff:ffff:ffff")));
        assert_ne!(a, Caller::of(addr("2001:db8:1:3::1")));
        assert_eq!(a.to_string(), "2001:db8:1:2::/64");
        // An IPv4 caller on a dual-stack listener is its IPv4 address.
        assert_eq!(
            Caller::of(addr("::ffff:10.9.1.10")),
            Caller::of(addr("10.9.1.10"))
        );
        // Loopback's /64 is `::`, which must not be the admin socket's bucket.
        assert_ne!(Caller::of(addr("::1")), Caller::Socket);
    }

    #[test]
    fn trusted_proxies_are_addresses_or_ranges_but_never_everything() {
        let got = nets(&[
            "127.0.0.1",
            "172.18.0.0/16",
            "fd00::/8",
            "0.0.0.0/0",
            "::/0",
            "proxy",
        ]);
        assert_eq!(
            got,
            vec![
                "127.0.0.1/32".parse::<IpNet>().unwrap(),
                "172.18.0.0/16".parse().unwrap(),
                "fd00::/8".parse().unwrap(),
            ]
        );
    }
}
