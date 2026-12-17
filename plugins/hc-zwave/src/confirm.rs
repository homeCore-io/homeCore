//! Checking that a write was taken by the device, not only sent.
//!
//! zwave-js answers a `node.set_value` with how far it got. With Supervision
//! the device itself says "done" (or "working on it"), and that is believed.
//! Without it the answer is "success, unsupervised": the controller sent the
//! frame and the device acknowledged the radio packet — nothing more. A
//! dimmer that ignored the level, a thermostat that clamped the setpoint, a
//! lock whose bolt never moved all answered "ok" here.
//!
//! So an unsupervised write is checked against the device:
//!
//! - **A target with its own reading** (`targetValue` → `currentValue`, a
//!   lock's `targetMode` → `currentMode`, a garage door's `targetState` →
//!   `currentState`, a colour): the device reports where it got to on its
//!   own, and zwave-js polls it after a set as well. That report is waited
//!   for (a few seconds, plus any fade); if it doesn't come or doesn't match,
//!   the device is asked (`node.poll_value`).
//! - **A value that is its own reading** (a setpoint, a mode, a setting):
//!   zwave-js already shows the new value whether or not the device took
//!   it, so the device is asked straight away.
//!
//! Either way the command fails, with what the device reports, if it is not
//! what was asked for. A lock's code is never read back. Neither is anything
//! on a sleeping battery device, which can't be asked until it wakes.

use crate::bridge::{self, Shared};
use crate::translator::Write;
use crate::zwclient::REQUEST_TIMEOUT;
use serde_json::{json, Map, Value};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How often what the plugin knows is looked at while waiting for a report.
const LOOK_EVERY: Duration = Duration::from_millis(200);
/// How long a switch or dimmer has to report where it got to.
const REPORT_WITHIN: Duration = Duration::from_secs(5);
/// A lock's bolt or a garage door is slower.
const SLOW_REPORT_WITHIN: Duration = Duration::from_secs(10);
/// The longest fade waited for.
const FADE_CAP: Duration = Duration::from_secs(20);

/// What a reading must say for the write to count as taken.
#[derive(Debug, Clone, PartialEq)]
pub enum Expect {
    Equal(Value),
    /// A number, within a tolerance.
    Near(f64, f64),
    /// Anything but 0 (a dimmer asked for "its last level").
    NonZero,
    /// One of these numbers (a garage door: there, or on its way).
    AnyOf(Vec<u64>),
    /// Every component named, each within a tolerance (a colour).
    Components(Map<String, Value>, f64),
}

impl Expect {
    pub fn met(&self, v: &Value) -> bool {
        match self {
            Expect::Equal(want) => {
                v == want || matches!((v.as_f64(), want.as_f64()), (Some(a), Some(b)) if a == b)
            }
            Expect::Near(want, tol) => v.as_f64().is_some_and(|n| (n - want).abs() <= *tol),
            Expect::NonZero => match v {
                Value::Bool(b) => *b,
                _ => v.as_f64().is_some_and(|n| n != 0.0),
            },
            Expect::AnyOf(ok) => v.as_u64().is_some_and(|n| ok.contains(&n)),
            Expect::Components(want, tol) => {
                want.iter().all(
                    |(k, w)| match (v.get(k).and_then(Value::as_f64), w.as_f64()) {
                        (Some(a), Some(b)) => (a - b).abs() <= *tol,
                        _ => false,
                    },
                )
            }
        }
    }
}

/// Which value to read back for a write, and what it must say.
#[derive(Debug, Clone, PartialEq)]
pub struct Readback {
    pub command_class: u32,
    pub endpoint: u32,
    pub property: String,
    pub property_key: Option<Value>,
    /// A reading of its own, which the device reports by itself: wait for
    /// that before asking.
    pub reported: bool,
    pub expect: Expect,
    /// How long to wait for the report.
    pub within: Duration,
}

/// What to read back for a write, or `None` where nothing can be (a code,
/// which is never read back; a target this does not know the reading of).
pub fn readback(w: &Write) -> Option<Readback> {
    let reading = |property: &str, expect: Expect, within: Duration| Readback {
        command_class: w.command_class,
        endpoint: w.endpoint,
        property: property.to_string(),
        property_key: w.property_key.clone(),
        reported: true,
        expect,
        within: within + fade(w),
    };
    let number = w.value.as_f64();
    match (w.command_class, w.property.as_str()) {
        (99, "userCode" | "adminCode" | "masterCode") => None,
        (37, "targetValue") => Some(reading(
            "currentValue",
            Expect::Equal(w.value.clone()),
            REPORT_WITHIN,
        )),
        (38 | 106, "targetValue") => {
            let expect = match number? {
                n if n >= 255.0 => Expect::NonZero,
                n => Expect::Near(n, 1.0),
            };
            Some(reading("currentValue", expect, REPORT_WITHIN))
        }
        (102, "targetState") => {
            // Open (255) or opening (254); closed (0) or closing (252).
            let ok = if w.value.as_u64()? == 0 {
                vec![0, 252]
            } else {
                vec![255, 254]
            };
            Some(reading(
                "currentState",
                Expect::AnyOf(ok),
                SLOW_REPORT_WITHIN,
            ))
        }
        (98, "targetMode") => Some(reading(
            "currentMode",
            Expect::Equal(w.value.clone()),
            SLOW_REPORT_WITHIN,
        )),
        (51, "targetColor") => Some(reading(
            "currentColor",
            Expect::Components(w.value.as_object()?.clone(), 2.0),
            REPORT_WITHIN,
        )),
        // Some other target: its reading is not known here.
        (_, p) if p.starts_with("target") => None,
        // The value is its own reading: asked for at once.
        (cc, p) => Some(Readback {
            command_class: cc,
            endpoint: w.endpoint,
            property: p.to_string(),
            property_key: w.property_key.clone(),
            reported: false,
            expect: match number {
                // A setpoint is kept to the device's precision (half a
                // degree at worst); anything else exactly.
                Some(n) if cc == 67 => Expect::Near(n, 0.5),
                Some(n) => Expect::Near(n, 0.001),
                None => Expect::Equal(w.value.clone()),
            },
            within: Duration::ZERO,
        }),
    }
}

/// The fade a write asked for (`transitionDuration` "2s", "1m30s").
fn fade(w: &Write) -> Duration {
    let Some(text) = w
        .options
        .as_ref()
        .and_then(|o| o.get("transitionDuration"))
        .and_then(Value::as_str)
    else {
        return Duration::ZERO;
    };
    let mut secs = 0u64;
    let mut n = 0u64;
    for c in text.chars() {
        match c {
            '0'..='9' => {
                n = n
                    .saturating_mul(10)
                    .saturating_add(u64::from(c) - u64::from('0'))
            }
            'm' => {
                secs = secs.saturating_add(n.saturating_mul(60));
                n = 0;
            }
            's' => {
                secs = secs.saturating_add(n);
                n = 0;
            }
            _ => {}
        }
    }
    Duration::from_secs(secs).min(FADE_CAP)
}

/// What the plugin knows the value to be now.
fn known(s: &Shared, node_id: u32, rb: &Readback) -> Option<Value> {
    let key = crate::types::value_key(
        rb.command_class,
        rb.endpoint,
        &rb.property,
        rb.property_key.as_ref(),
    );
    s.net()
        .nodes
        .get(&node_id)?
        .values
        .iter()
        .find(|v| v.key() == key)?
        .value
        .clone()
}

/// Check an unsupervised write against the device. `Ok` once it reads what
/// was asked for; otherwise why not, in words.
pub async fn confirm(s: &Shared, node_id: u32, w: &Write) -> Result<(), String> {
    let Some(rb) = readback(w) else {
        debug!(node_id, cc = w.command_class, property = %w.property, "Nothing to read back for this write");
        return Ok(());
    };
    // A sleeping battery device can't be asked until it wakes, and reports
    // when it does.
    if s.node(node_id)
        .is_some_and(|n| !n.is_mains() && !n.is_flirs())
    {
        debug!(node_id, "A sleeping device: its write is not read back");
        return Ok(());
    }
    if rb.reported {
        let until = Instant::now() + rb.within;
        loop {
            if known(s, node_id, &rb).is_some_and(|v| rb.expect.met(&v)) {
                return Ok(());
            }
            if Instant::now() >= until {
                break;
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
        info!(
            node_id,
            property = %rb.property,
            "Z-Wave node {node_id} has not reported taking the write to {} within {} s; asking it for the value directly",
            rb.property,
            rb.within.as_secs()
        );
    }
    let answer = s
        .client
        .request(
            json!({
                "command": "node.poll_value",
                "nodeId": node_id,
                "valueId": bridge::value_id(rb.command_class, rb.endpoint, &rb.property, rb.property_key.as_ref()),
            }),
            REQUEST_TIMEOUT,
        )
        .await
        .map_err(|e| {
            warn!(
                node_id,
                property = %rb.property,
                error = %e,
                "Could not ask Z-Wave node {node_id} whether it took the write to {}: {e}. The command is reported failed: sent, but not confirmed",
                rb.property
            );
            format!("sent, but the device did not confirm it ({e})")
        })?;
    let now = answer.get("value").cloned().unwrap_or(Value::Null);
    if rb.expect.met(&now) {
        return Ok(());
    }
    warn!(
        node_id,
        property = %rb.property,
        reads = %now,
        "Z-Wave node {node_id} did not take the write to {}: asked directly, it still reports {now}. The command is reported failed",
        rb.property
    );
    Err(format!("the device did not take it: it reports {now}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(cc: u32, property: &str, value: Value) -> Write {
        Write {
            command_class: cc,
            endpoint: 0,
            property: property.into(),
            property_key: None,
            value,
            options: None,
            attribute: "x".into(),
        }
    }

    #[test]
    fn each_write_is_read_back_from_its_reading() {
        let rb = readback(&w(37, "targetValue", json!(true))).unwrap();
        assert_eq!((rb.property.as_str(), rb.reported), ("currentValue", true));
        assert!(rb.expect.met(&json!(true)) && !rb.expect.met(&json!(false)));

        // A dimmer asked for its last level: any level but off.
        let rb = readback(&w(38, "targetValue", json!(255))).unwrap();
        assert!(rb.expect.met(&json!(40)) && !rb.expect.met(&json!(0)));
        let rb = readback(&w(38, "targetValue", json!(50))).unwrap();
        assert!(rb.expect.met(&json!(49)) && !rb.expect.met(&json!(30)));

        let rb = readback(&w(98, "targetMode", json!(255))).unwrap();
        assert_eq!(rb.property, "currentMode");
        assert_eq!(rb.within, SLOW_REPORT_WITHIN);
        assert!(rb.expect.met(&json!(255)) && !rb.expect.met(&json!(0)));

        // A garage door on its way counts.
        let rb = readback(&w(102, "targetState", json!(255))).unwrap();
        assert!(rb.expect.met(&json!(254)) && !rb.expect.met(&json!(252)));

        let rb = readback(&w(51, "targetColor", json!({ "red": 255, "green": 0 }))).unwrap();
        assert!(rb.expect.met(&json!({ "red": 254, "green": 0, "blue": 3 })));
        assert!(!rb.expect.met(&json!({ "red": 100, "green": 0 })));

        // Its own reading: asked at once.
        let mut sp = w(67, "setpoint", json!(70.5));
        sp.property_key = Some(json!(1));
        let rb = readback(&sp).unwrap();
        assert_eq!((rb.property.as_str(), rb.reported), ("setpoint", false));
        assert_eq!(rb.property_key, Some(json!(1)));
        assert!(rb.expect.met(&json!(70)) && !rb.expect.met(&json!(68)));
        let rb = readback(&w(112, "3", json!(10))).unwrap();
        assert!(rb.expect.met(&json!(10)) && !rb.expect.met(&json!(11)));

        // A code is never read back.
        assert!(readback(&w(99, "userCode", json!("1234"))).is_none());
    }

    #[test]
    fn a_fade_is_waited_for() {
        let mut d = w(38, "targetValue", json!(50));
        d.options = Some(json!({ "transitionDuration": "1m30s" }));
        assert_eq!(fade(&d), FADE_CAP);
        d.options = Some(json!({ "transitionDuration": "3s" }));
        assert_eq!(fade(&d), Duration::from_secs(3));
        assert_eq!(
            readback(&d).unwrap().within,
            REPORT_WITHIN + Duration::from_secs(3)
        );
    }
}
