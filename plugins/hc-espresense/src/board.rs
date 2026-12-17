//! A node's own settings, over its web page's API: everything on its
//! Settings page (scanning, querying, counting, filtering, calibration).
//!
//! The node keeps these in its flash and takes them only from that page:
//! `GET /wifi/extras` answers `{ values, defaults }` (a value is there only
//! when it differs from the default), and saving is the page's own form
//! `POST` to the same path, every field at once (an empty field is the
//! default), then `POST /restart`, as the page does.
//!
//! Not here, on purpose: the node's `/wifi/main` (Wi-Fi, the MQTT login, the
//! room's name). That page hands its passwords to anyone who asks, so this
//! plugin never reads or writes it; the node's own page is linked instead.
//!
//! The node is reached only at the address it reported in its telemetry,
//! and only if that is a private IPv4 address.

use std::net::Ipv4Addr;
use std::time::Duration;

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// Whole numbers.
    Int,
    /// Any number.
    Number,
    /// Words separated by spaces (ids, addresses, keys).
    Words,
}

#[derive(Debug, Clone, Copy)]
pub struct Field {
    pub key: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub unit: Option<&'static str>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub help: &'static str,
    /// The MQTT setting it is also, whose live value the node reports: that
    /// value, not the page's stored one, is kept when saving the others.
    pub live_attr: Option<&'static str>,
}

const fn f(
    key: &'static str,
    section: &'static str,
    label: &'static str,
    kind: Kind,
    unit: Option<&'static str>,
    range: (Option<f64>, Option<f64>),
    help: &'static str,
) -> Field {
    Field {
        key,
        section,
        label,
        kind,
        unit,
        min: range.0,
        max: range.1,
        help,
        live_attr: None,
    }
}

const fn live(mut field: Field, attr: &'static str) -> Field {
    field.live_attr = Some(attr);
    field
}

const ANY: (Option<f64>, Option<f64>) = (None, None);

/// Every setting on the node's Settings page, in its order.
pub const FIELDS: &[Field] = &[
    f("known_macs", "Scanning", "Known Bluetooth addresses", Kind::Words, None, ANY,
      "Addresses to track by address, without colons, separated by spaces."),
    f("known_irks", "Scanning", "Known identity keys", Kind::Words, None, ANY,
      "Identity keys of phones and watches, 32 hex characters each, separated by spaces. Enrolling adds these for you."),
    f("forget_ms", "Scanning", "Forget a device not heard for", Kind::Int, Some("ms"), (Some(1000.0), None),
      "How long the node keeps a device it no longer hears."),
    f("max_fingerprints", "Scanning", "Most devices to follow", Kind::Int, None, (Some(1.0), Some(1000.0)),
      "How many Bluetooth devices the node keeps track of at once."),
    f("query", "Querying", "Ask these devices for details", Kind::Words, None, ANY,
      "Id prefixes whose devices the node connects to for their name and model (for example flora:)."),
    f("requery_ms", "Querying", "Ask again every", Kind::Int, Some("s"), (Some(0.0), None),
      "How often to ask those devices again."),
    f("count_ids", "Counting", "Count devices whose id starts with", Kind::Words, None, ANY,
      "Id prefixes to count in the room, separated by spaces."),
    f("count_enter", "Counting", "Count a device nearer than", Kind::Number, Some("m"), (Some(0.0), Some(100.0)),
      "A counted device comes into the count within this distance."),
    f("count_exit", "Counting", "Stop counting it beyond", Kind::Number, Some("m"), (Some(0.0), Some(100.0)),
      "And leaves the count beyond this one."),
    f("count_ms", "Counting", "Count devices heard within", Kind::Int, Some("ms"), (Some(0.0), None),
      "How recently a device must have been heard to be counted."),
    f("include", "Filtering", "Report only these ids", Kind::Words, None, ANY,
      "Id prefixes to report, separated by spaces; empty reports everything."),
    f("exclude", "Filtering", "Never report these ids", Kind::Words, None, ANY,
      "Id prefixes never to report, separated by spaces."),
    live(f("max_dist", "Filtering", "Reach", Kind::Number, Some("m"), (Some(0.0), Some(100.0)),
      "Devices farther than this aren't reported. Room presence is set by it most of all."), "max_distance_m"),
    f("skip_dist", "Filtering", "Report early after moving", Kind::Number, Some("m"), (Some(0.0), Some(10.0)),
      "A device that moved more than this is reported at once."),
    f("skip_ms", "Filtering", "Report each device at most every", Kind::Int, Some("ms"), (Some(0.0), Some(60000.0)),
      "Lower reports sooner and sends more messages."),
    f("rssi_window_ms", "Filtering", "Smooth the signal over", Kind::Int, Some("ms"), (Some(0.0), Some(60000.0)),
      "Lower follows people sooner and is noisier."),
    f("ref_rssi", "Calibration", "Signal at 1 m, for devices with no calibration", Kind::Int, Some("dBm"), (Some(-100.0), Some(0.0)),
      "A device's own calibration (Calibrate, on its row) is used before this."),
    live(f("rx_offset_rssi", "Calibration", "Receiver offset", Kind::Int, Some("dB"), (Some(-30.0), Some(30.0)),
      "Added to every signal this node hears: +5 if it reads 5 dB weak next to the others."), "rx_offset_rssi"),
    live(f("absorption", "Calibration", "Absorption", Kind::Number, None, (Some(1.0), Some(5.0)),
      "How much walls and furniture weaken the signal: about 2.7 in an open room, up to 4 in a cluttered one."), "absorption"),
    live(f("tx_ref_rssi", "Calibration", "This node's own beacon at 1 m", Kind::Int, Some("dBm"), (Some(-100.0), Some(0.0)),
      "Used by the other nodes to measure their distance to this one."), "tx_ref_rssi"),
];

pub fn field(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.key == key)
}

/// The fields, for the page.
pub fn schema() -> Value {
    Value::Array(
        FIELDS
            .iter()
            .map(|f| {
                json!({
                    "key": f.key,
                    "section": f.section,
                    "label": f.label,
                    "kind": match f.kind { Kind::Int => "int", Kind::Number => "number", Kind::Words => "words" },
                    "unit": f.unit,
                    "min": f.min,
                    "max": f.max,
                    "help": f.help,
                    "live": f.live_attr,
                })
            })
            .collect(),
    )
}

/// A value for a field as the node's form takes it, or why not. `null` or
/// an empty string is the default.
pub fn form_value(f: &Field, v: &Value) -> Result<String, String> {
    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(String::new());
    }
    match f.kind {
        Kind::Words => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("{} takes words", f.label))?;
            if s.len() > 2000 || s.chars().any(|c| c.is_control()) {
                return Err(format!("{} is too long, or has a line break", f.label));
            }
            Ok(s.split_whitespace().collect::<Vec<_>>().join(" "))
        }
        Kind::Int | Kind::Number => {
            let n = match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            }
            .filter(|n| n.is_finite())
            .ok_or_else(|| format!("{} takes a number", f.label))?;
            if f.kind == Kind::Int && n.fract() != 0.0 {
                return Err(format!("{} takes a whole number", f.label));
            }
            if f.min.is_some_and(|m| n < m) || f.max.is_some_and(|m| n > m) {
                let range = match (f.min, f.max) {
                    (Some(a), Some(b)) => format!("{a} to {b}"),
                    (Some(a), None) => format!("{a} or more"),
                    (None, Some(b)) => format!("{b} or less"),
                    _ => String::new(),
                };
                return Err(format!("{} takes {range}", f.label));
            }
            Ok(if f.kind == Kind::Int {
                format!("{}", n as i64)
            } else {
                format!("{n}")
            })
        }
    }
}

/// The node's address, if it is one this plugin may reach: a private IPv4
/// address, as the node reported it.
pub fn address(ip: Option<&str>) -> Result<Ipv4Addr, String> {
    let ip =
        ip.ok_or("The node hasn't said its address yet; it does within 15 seconds of starting")?;
    let a: Ipv4Addr = ip
        .parse()
        .map_err(|_| format!("The node's address {ip} isn't an IPv4 address"))?;
    if !a.is_private() {
        return Err(format!(
            "The node's address {ip} isn't on a private network, so it isn't reached"
        ));
    }
    Ok(a)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("a plain HTTP client")
}

/// The device configs the node holds (`GET /json/configs`), as it answers.
pub async fn configs(ip: Ipv4Addr) -> Result<Value, String> {
    let r = client()
        .get(format!("http://{ip}/json/configs"))
        .send()
        .await
        .map_err(|e| format!("The node at {ip} didn't answer: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("The node answered {}", r.status()));
    }
    r.json()
        .await
        .map_err(|e| format!("The node's device configs couldn't be read: {e}"))
}

/// `{ values, defaults }` from the node, only the fields above.
pub async fn read(ip: Ipv4Addr) -> Result<Value, String> {
    let url = format!("http://{ip}/wifi/extras");
    let r = client()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("The node at {ip} didn't answer: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("The node answered {}", r.status()));
    }
    let v: Value = r
        .json()
        .await
        .map_err(|e| format!("The node's settings couldn't be read: {e}"))?;
    let pick = |m: Option<&Value>| -> Map<String, Value> {
        let m = m.and_then(Value::as_object);
        FIELDS
            .iter()
            .filter_map(|f| {
                m.and_then(|m| m.get(f.key))
                    .map(|v| (f.key.to_string(), v.clone()))
            })
            .collect()
    };
    Ok(json!({
        "values": pick(v.get("values")),
        "defaults": pick(v.get("defaults")),
    }))
}

/// A value made to fit a field: rounded for whole numbers, held in range.
fn fit(f: &Field, v: &Value) -> Value {
    if !matches!(f.kind, Kind::Int | Kind::Number) {
        return v.clone();
    }
    let n = match v {
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => v.as_f64(),
    };
    let Some(mut n) = n.filter(|n| n.is_finite()) else {
        return v.clone();
    };
    if f.kind == Kind::Int {
        n = n.round();
    }
    if let Some(m) = f.min {
        n = n.max(m);
    }
    if let Some(m) = f.max {
        n = n.min(m);
    }
    json!(n)
}

/// The whole form to send: the node's stored values, then the live ones
/// (`live`, by MQTT attribute), then the changes; every field, as the page
/// sends it.
pub fn form(
    stored: &Map<String, Value>,
    live: &Map<String, Value>,
    changes: &Map<String, Value>,
) -> Result<Vec<(String, String)>, String> {
    for k in changes.keys() {
        if field(k).is_none() {
            return Err(format!("{k} isn't a setting of a node"));
        }
    }
    FIELDS
        .iter()
        .map(|f| {
            let v = if let Some(v) = changes.get(f.key) {
                v.clone()
            } else if let Some(v) = f
                .live_attr
                .and_then(|a| live.get(a))
                .filter(|v| !v.is_null())
            {
                // Set over MQTT, where the node allows more than its page
                // does: kept as near as the page takes, never in the way of
                // saving the other settings.
                fit(f, v)
            } else {
                // Stored by older firmware, or by hand, outside what the page
                // takes: fitted too, so it never blocks the other settings.
                stored.get(f.key).map(|v| fit(f, v)).unwrap_or(Value::Null)
            };
            Ok((f.key.to_string(), form_value(f, &v)?))
        })
        .collect()
}

/// `application/x-www-form-urlencoded`, as a browser sends a form.
pub fn encode(form: &[(String, String)]) -> String {
    fn esc(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                    (b as char).to_string()
                }
                b' ' => "+".to_string(),
                b => format!("%{b:02X}"),
            })
            .collect()
    }
    form.iter()
        .map(|(k, v)| format!("{}={}", esc(k), esc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Save the form on the node and restart it, as its page does.
pub async fn write(ip: Ipv4Addr, form: &[(String, String)]) -> Result<(), String> {
    let c = client();
    let r = c
        .post(format!("http://{ip}/wifi/extras"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(encode(form))
        .send()
        .await
        .map_err(|e| format!("The node at {ip} didn't answer: {e}"))?;
    if !r.status().is_success() {
        let body = r.text().await.unwrap_or_default();
        let body = body.trim();
        return Err(if body.is_empty() {
            "The node refused the settings".to_string()
        } else {
            format!(
                "The node refused the settings: {}",
                body.chars().take(200).collect::<String>()
            )
        });
    }
    // It restarts to take them; the answer may never come.
    let _ = c
        .post(format!("http://{ip}/restart"))
        .timeout(Duration::from_secs(1))
        .send()
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_checked_and_written_as_the_form_takes_them() {
        let skip = field("skip_ms").unwrap();
        assert_eq!(form_value(skip, &json!(2000)).unwrap(), "2000");
        assert_eq!(form_value(skip, &json!("1500")).unwrap(), "1500");
        assert!(form_value(skip, &json!(1.5)).is_err());
        assert!(form_value(skip, &json!(90000)).is_err());
        assert_eq!(form_value(skip, &Value::Null).unwrap(), "");
        let reach = field("max_dist").unwrap();
        assert_eq!(form_value(reach, &json!(3.5)).unwrap(), "3.5");
        let ids = field("exclude").unwrap();
        assert_eq!(
            form_value(ids, &json!("  sonos:  apple:findmy ")).unwrap(),
            "sonos: apple:findmy"
        );
        assert!(form_value(ids, &json!("a\nb")).is_err());
    }

    #[test]
    fn the_form_keeps_live_values_over_stale_stored_ones() {
        let stored = json!({"max_dist": 3.5, "skip_ms": 2000})
            .as_object()
            .unwrap()
            .clone();
        let live = json!({"max_distance_m": 5.0}).as_object().unwrap().clone();
        let changes = json!({"rssi_window_ms": 4000}).as_object().unwrap().clone();
        let form: std::collections::HashMap<_, _> = form(&stored, &live, &changes)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(form["max_dist"], "5");
        assert_eq!(form["skip_ms"], "2000");
        assert_eq!(form["rssi_window_ms"], "4000");
        assert_eq!(form["absorption"], "");
        assert_eq!(form.len(), FIELDS.len());
        // A live value the page wouldn't take is made to fit, not refused.
        let odd = json!({"rx_offset_rssi": 40, "tx_ref_rssi": -59.5})
            .as_object()
            .unwrap()
            .clone();
        let form: std::collections::HashMap<_, _> = super::form(&stored, &odd, &changes)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(form["rx_offset_rssi"], "30");
        assert_eq!(form["tx_ref_rssi"], "-60");
        let bad = json!({"wifi-password": "x"}).as_object().unwrap().clone();
        assert!(super::form(&stored, &live, &bad).is_err());
        // So is a stored one (older firmware, or set by hand), as text too.
        let old = json!({"skip_ms": "90000", "max_dist": 3.5})
            .as_object()
            .unwrap()
            .clone();
        let form: std::collections::HashMap<_, _> = super::form(&old, &Map::new(), &changes)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(form["skip_ms"], "60000");
        assert_eq!(form["rssi_window_ms"], "4000");
    }

    #[test]
    fn the_form_is_encoded_as_a_browser_does() {
        let f = vec![
            ("exclude".to_string(), "sonos: a&b=c".to_string()),
            ("skip_ms".into(), "".into()),
        ];
        assert_eq!(encode(&f), "exclude=sonos%3A+a%26b%3Dc&skip_ms=");
    }

    #[test]
    fn only_private_addresses_are_reached() {
        assert!(address(Some("10.1.2.3")).is_ok());
        assert!(address(Some("192.168.1.4")).is_ok());
        assert!(address(Some("8.8.8.8")).is_err());
        assert!(address(Some("localhost")).is_err());
        assert!(address(None).is_err());
    }
}
