//! Per-IP rate limiting for unauthenticated endpoints.
//!
//! Sliding window over the last `WINDOW`. If the same source IP submits more
//! than `MAX_ATTEMPTS` requests in that window, further requests get 429 with
//! a `Retry-After` header until older entries age out.
//!
//! Counts every request, not just failures — keeps the implementation small.
//! 5/min is comfortable for a normal login while killing scripted brute force.
//!
//! Note: when homeCore sits behind a reverse proxy that doesn't forward the
//! original client IP, every request looks like it came from the proxy and
//! the limiter degrades to a global cap. Operators who terminate TLS upstream
//! should ensure they pass the real client IP through (or limit at the proxy).

use axum::{
    extract::{ConnectInfo, Request},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_ATTEMPTS: usize = 5;
const WINDOW: Duration = Duration::from_secs(60);

type Buckets = Mutex<HashMap<IpAddr, Vec<Instant>>>;

fn login_buckets() -> &'static Buckets {
    static B: OnceLock<Buckets> = OnceLock::new();
    B.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record an attempt from `ip`. Returns `Ok(())` if accepted, or
/// `Err(retry_after_seconds)` if the IP has hit the limit.
fn record_in(buckets: &'static Buckets, ip: IpAddr, now: Instant) -> Result<(), u64> {
    let mut state = buckets.lock().expect("rate limiter mutex poisoned");

    // GC empty / fully-aged-out entries opportunistically. Cheap because the
    // map only ever holds IPs that recently touched the login endpoint.
    state.retain(|_, ts| {
        ts.retain(|t| now.duration_since(*t) < WINDOW);
        !ts.is_empty()
    });

    let entry = state.entry(ip).or_default();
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

fn record(ip: IpAddr, now: Instant) -> Result<(), u64> {
    record_in(login_buckets(), ip, now)
}

/// The bucket for sign-ins over the admin socket.
const UDS_BUCKET: IpAddr = IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED);

pub async fn login_rate_limit(
    addr: crate::auth_middleware::AddrExt,
    request: Request,
    next: Next,
) -> Response {
    // The admin socket has no client address: its sign-ins share one bucket
    // of their own (an address no network client has), so they are limited
    // too, and never alongside a real client's.
    let ip = addr.map_or(UDS_BUCKET, |axum::Extension(ConnectInfo(a))| a.ip());
    match record(ip, Instant::now()) {
        Ok(()) => next.run(request).await,
        Err(retry_after) => {
            tracing::warn!(
                %ip,
                retry_after_seconds = retry_after,
                "Refused a sign-in from {} with 429: more than {MAX_ATTEMPTS} tries in {} s from \
                 that address. It may try again in {retry_after} s",
                if ip == UDS_BUCKET { "the admin socket".to_string() } else { ip.to_string() },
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

    fn ip(n: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, n))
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
}
