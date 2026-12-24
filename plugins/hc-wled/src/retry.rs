//! Commands tried again when a controller drops them.
//!
//! A WLED on weak Wi-Fi, or busy with its own WebSocket clients, now and then
//! takes a connection and closes it without answering ("connection closed
//! before message completed"), refuses one, or answers 503 while its JSON
//! buffer is in use. Each of those is usually gone a moment later, so a
//! command that met one is sent again: `wled.command_retries` more times,
//! waiting `wled.command_retry_delay_ms`, then twice that, and so on.
//!
//! Sending something twice must do no harm, so what is tried again depends on
//! the request ([`Repeat`]): a request that sets values (on, a brightness, a
//! preset) is the same however often it lands, and is tried again after any
//! of these failures. One that changes by what is there (`"on": "t"`, a
//! `~` step, a restart) is tried again only when it certainly never reached
//! the controller (the connection was refused), since a dropped answer can
//! mean it was applied.

use std::future::Future;
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;
use tracing::{info, warn};

use crate::config::{DeviceConfig, WledGlobalConfig};

/// The most retries the settings may ask for.
pub const MAX_RETRIES: u32 = 10;
/// The longest wait between two tries, however far the doubling got.
pub const MAX_DELAY: Duration = Duration::from_secs(10);
/// How long after it came a command may still be sent or tried again: core's
/// longest wait for any command (`command_confirm::MAX_WINDOW`). Past it a
/// command is stale; sent then, it would undo whatever came after.
pub const COMMAND_DEADLINE: Duration = Duration::from_secs(30);
/// How long core waits for a command's answer when nothing else is waiting
/// on this plugin (`command_confirm::CONFIRM_WINDOW`). A `cmd/result` carries
/// no correlation id, and core settles the oldest command it holds with it:
/// sent later than this, it could settle a newer command instead of its own.
pub const RESULT_WINDOW: Duration = Duration::from_secs(5);

/// How often, and how far apart, a failed request is tried again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    /// Tries after the first.
    pub times: u32,
    /// The wait before the first retry; each later one waits twice as long.
    pub first_delay: Duration,
    /// No retry starts after this (the command's [`COMMAND_DEADLINE`]).
    pub until: Option<tokio::time::Instant>,
}

impl Retry {
    /// From the settings, held to [`MAX_RETRIES`] and [`MAX_DELAY`].
    pub fn from_config(w: &WledGlobalConfig) -> Self {
        Self {
            times: w.command_retries.min(MAX_RETRIES),
            first_delay: Duration::from_millis(w.command_retry_delay_ms).min(MAX_DELAY),
            until: None,
        }
    }

    /// No retry starting after `until`.
    pub fn until(self, until: tokio::time::Instant) -> Self {
        Self {
            until: Some(until),
            ..self
        }
    }

    /// The wait before retry `n` (1 is the first).
    pub fn delay(&self, n: u32) -> Duration {
        let factor = 1u32 << n.saturating_sub(1).min(16);
        self.first_delay.saturating_mul(factor).min(MAX_DELAY)
    }
}

/// Whether a request may be sent again after a failure that leaves unknown
/// whether it landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    /// The same however often it lands: reads, and writes of plain values.
    Safe,
    /// Changes by what is there: sent again only when it never left.
    OnlyIfUnsent,
}

impl Repeat {
    /// For a `/json/state` body.
    pub fn of_state(body: &Value) -> Self {
        if changes_by_what_is_there(body) {
            Repeat::OnlyIfUnsent
        } else {
            Repeat::Safe
        }
    }
}

/// A toggle (`"t"`), a relative step or cycle (anything with `~`), or a
/// restart (`rb`), anywhere in the body.
fn changes_by_what_is_there(v: &Value) -> bool {
    match v {
        Value::String(s) => s == "t" || s.contains('~'),
        Value::Array(a) => a.iter().any(changes_by_what_is_there),
        Value::Object(o) => o
            .iter()
            .any(|(k, v)| k == "rb" || changes_by_what_is_there(v)),
        _ => false,
    }
}

/// What the controller answered when it wasn't a success.
#[derive(Debug)]
pub struct Status {
    pub code: u16,
    pub body: String,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WLED answered {}: {}", self.code, self.body)
    }
}

impl std::error::Error for Status {}

/// The controller answered busy (503): it is there, just occupied.
pub fn is_busy(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<Status>().is_some_and(|s| s.code == 503))
}

/// Whether a failure is one that is often gone a moment later, and the
/// request may be sent again.
pub fn worth_retrying(e: &anyhow::Error, repeat: Repeat) -> bool {
    for cause in e.chain() {
        if let Some(s) = cause.downcast_ref::<Status>() {
            // 503 is WLED's "busy, nothing done" (its JSON buffer was in
            // use); other 5xx answers may come after it acted.
            return s.code == 503 || (s.code >= 500 && repeat == Repeat::Safe);
        }
        if let Some(r) = cause.downcast_ref::<reqwest::Error>() {
            if r.is_connect() {
                return true;
            }
            return repeat == Repeat::Safe
                && (r.is_timeout() || r.is_request() || r.is_body() || r.is_decode());
        }
    }
    false
}

/// Runs `op`, and again after a failure worth retrying, up to `retry.times`
/// more times. `what` names the request in the log ("POST /json/state").
pub async fn run<T, F, Fut>(
    retry: Retry,
    dev: &DeviceConfig,
    what: &str,
    repeat: Repeat,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut tried = 0u32;
    loop {
        match op().await {
            Ok(v) => {
                if tried > 0 {
                    info!(hc_id = %dev.device_id, host = %dev.host, retries = tried, "{what} to WLED {} at {} worked on retry {tried}", dev.name, dev.host);
                }
                return Ok(v);
            }
            Err(e) => {
                if !worth_retrying(&e, repeat) {
                    return Err(if tried > 0 {
                        e.context(format!("failed on retry {tried} of {}", retry.times))
                    } else {
                        e
                    });
                }
                if tried >= retry.times {
                    return Err(if retry.times > 0 {
                        e.context(format!(
                            "failed {} times (the first try and {} retries)",
                            tried + 1,
                            retry.times
                        ))
                    } else {
                        e
                    });
                }
                let wait = retry.delay(tried + 1);
                if retry
                    .until
                    .is_some_and(|until| tokio::time::Instant::now() + wait > until)
                {
                    return Err(e.context(format!(
                        "gave up after {tried} of {} retries: the next would start more than {} s after the command came",
                        retry.times,
                        COMMAND_DEADLINE.as_secs()
                    )));
                }
                tried += 1;
                warn!(hc_id = %dev.device_id, host = %dev.host, error = %e, retry = tried, of = retry.times, "{what} to WLED {} at {} failed: {e:#}. Trying again in {} ms (retry {tried} of {})", dev.name, dev.host, wait.as_millis(), retry.times);
                tokio::time::sleep(wait).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_values_are_safe_to_send_again_and_toggles_are_not() {
        for body in [
            json!({"on": true, "bri": 128}),
            json!({"ps": 4}),
            json!({"seg": [{"id": 0, "fx": 2, "col": [[255, 0, 0]]}]}),
            json!({"psave": 3, "n": "Evening"}),
        ] {
            assert_eq!(Repeat::of_state(&body), Repeat::Safe, "{body}");
        }
        for body in [
            json!({"on": "t"}),
            json!({"seg": [{"id": 1, "on": "t"}]}),
            json!({"bri": "~10"}),
            json!({"ps": "1~4~"}),
            json!({"rb": true}),
        ] {
            assert_eq!(Repeat::of_state(&body), Repeat::OnlyIfUnsent, "{body}");
        }
    }

    #[test]
    fn the_wait_doubles_up_to_the_cap() {
        let r = Retry {
            times: 6,
            first_delay: Duration::from_millis(500),
            until: None,
        };
        let waits: Vec<u128> = (1..=6).map(|n| r.delay(n).as_millis()).collect();
        assert_eq!(waits, [500, 1000, 2000, 4000, 8000, 10_000]);
        assert_eq!(r.delay(40), MAX_DELAY);
    }

    #[test]
    fn the_settings_are_held_to_their_limits() {
        let mut w = WledGlobalConfig::default();
        assert_eq!(
            Retry::from_config(&w),
            Retry {
                times: 3,
                first_delay: Duration::from_millis(500),
                until: None,
            }
        );
        w.command_retries = 500;
        w.command_retry_delay_ms = 600_000;
        let r = Retry::from_config(&w);
        assert_eq!((r.times, r.first_delay), (MAX_RETRIES, MAX_DELAY));
    }

    #[test]
    fn busy_is_retried_and_turned_down_is_not() {
        let busy = anyhow::Error::new(Status {
            code: 503,
            body: "{\"error\":3}".into(),
        });
        assert!(worth_retrying(&busy, Repeat::OnlyIfUnsent));
        let crashed = anyhow::Error::new(Status {
            code: 500,
            body: String::new(),
        });
        assert!(worth_retrying(&crashed, Repeat::Safe));
        assert!(!worth_retrying(&crashed, Repeat::OnlyIfUnsent));
        let refused = anyhow::Error::new(Status {
            code: 400,
            body: "{\"error\":9}".into(),
        });
        assert!(!worth_retrying(&refused, Repeat::Safe));
        assert!(!worth_retrying(
            &anyhow::anyhow!("not a WLED"),
            Repeat::Safe
        ));
    }
}
