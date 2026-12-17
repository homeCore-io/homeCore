//! What homeCore holds for a sensor or switch the thermostat hasn't heard from.
//!
//! The thermostat follows its sensors over MQTT and starts from what the
//! broker kept for them. A plugin that only ever sends partial updates (YoLink
//! reports each change as `state/partial`, which is not retained) leaves the
//! broker nothing to keep, so a thermostat starting up had no reading until
//! the sensor's next report, an hour later for a YoLink temperature sensor.
//!
//! homeCore has the device's current state all along. Once the plugin has
//! REST access, and every [`RECHECK`] after that, each sensor and switch not
//! heard from yet is read with `GET {api}/devices/{id}` (scope
//! `devices:read`) and handed to the controller with the device's
//! `last_seen`, which the reading keeps as its age. Anything MQTT says first
//! wins; once every device has spoken this does nothing.

use crate::bridge::Event;
use chrono::{DateTime, Utc};
use plugin_sdk_rs::ApiAccess;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

/// The scope reading a device takes.
pub const SCOPE: &str = "devices:read";
/// How often devices still not heard from are read again.
pub const RECHECK: Duration = Duration::from_secs(60);

/// `{base}/devices/{id}`, the id as one path segment.
pub fn device_url(base: &str, id: &str) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(&format!("{}/devices", base.trim_end_matches('/')))
        .map_err(|e| format!("homeCore's API address {base:?} isn't a URL: {e}"))?;
    url.path_segments_mut()
        .map_err(|_| format!("homeCore's API address {base:?} can't take a path"))?
        .push(id);
    Ok(url)
}

/// A device as `GET /devices/{id}` returns it: its attributes, and when it
/// last spoke. None when it has no attributes to give.
pub fn parse_device(body: &Value) -> Option<(Value, Option<DateTime<Utc>>)> {
    let attrs = body.get("attributes").filter(|a| a.is_object())?.clone();
    let last_seen = body
        .get("last_seen")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc));
    Some((attrs, last_seen))
}

/// Whether `access` may read devices. A key that lists no scopes is tried.
pub fn may_read(access: &ApiAccess) -> bool {
    access.scopes.is_empty() || access.scopes.iter().any(|s| s == SCOPE)
}

/// Start the reading task.
pub fn spawn(mut access: watch::Receiver<Option<ApiAccess>>, events: mpsc::UnboundedSender<Event>) {
    let http = crate::switch::http_client();
    tokio::spawn(async move {
        loop {
            let usable = access.borrow_and_update().clone().filter(may_read);
            if let Some(a) = usable {
                if !read_unheard(&http, &a, &events).await {
                    return; // the actor is gone: stopping
                }
            }
            tokio::select! {
                changed = access.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = tokio::time::sleep(RECHECK) => {}
            }
        }
    });
}

/// Read every device not heard from. False when the actor has gone.
async fn read_unheard(
    http: &reqwest::Client,
    access: &ApiAccess,
    events: &mpsc::UnboundedSender<Event>,
) -> bool {
    let (tx, rx) = oneshot::channel();
    if events.send(Event::Unheard(tx)).is_err() {
        return false;
    }
    let Ok(ids) = rx.await else { return false };
    for id in ids {
        match read(http, access, &id).await {
            Ok(Some((attrs, last_seen))) => {
                info!(device = %id, ?last_seen, "Took the state of {id} from homeCore's API, as it has not been heard over MQTT yet");
                if events.send(Event::Current(id, attrs, last_seen)).is_err() {
                    return false;
                }
            }
            Ok(None) => debug!(device = %id, "homeCore has no state for it yet"),
            // Its thermostat says what that leaves it without (a reading
            // missing, a switch unknown); asked again in a minute.
            Err(e) => {
                warn!(device = %id, error = %e, "{id} has not been heard over MQTT, and reading it from homeCore's API failed: {e}. Trying again in {} s", RECHECK.as_secs())
            }
        }
    }
    true
}

async fn read(
    http: &reqwest::Client,
    access: &ApiAccess,
    id: &str,
) -> Result<Option<(Value, Option<DateTime<Utc>>)>, String> {
    let url = device_url(&access.url, id)?;
    let res = http
        .get(url)
        .bearer_auth(&access.key)
        .send()
        .await
        .map_err(|e| format!("couldn't reach homeCore: {e}"))?;
    let status = res.status();
    if status.as_u16() == 404 {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("homeCore answered {}", status.as_u16()));
    }
    let body: Value = res.json().await.map_err(|e| e.to_string())?;
    Ok(parse_device(&body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_url_keeps_the_id_one_segment() {
        assert_eq!(
            device_url("http://127.0.0.1:8080/api/v1/", "yolink.d88b4c01000ce0b6")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8080/api/v1/devices/yolink.d88b4c01000ce0b6"
        );
        assert_eq!(
            device_url("http://h/api/v1", "odd id/x").unwrap().path(),
            "/api/v1/devices/odd%20id%2Fx"
        );
    }

    #[test]
    fn a_device_gives_its_attributes_and_when_it_last_spoke() {
        let body = json!({
            "device_id": "yolink.d88b4c01000ce0b6",
            "attributes": {"temperature": 12.0, "humidity": 53.7},
            "last_seen": "2026-12-10T20:43:38.048234524Z",
            "available": true
        });
        let (attrs, at) = parse_device(&body).unwrap();
        assert_eq!(attrs["temperature"], json!(12.0));
        assert_eq!(
            at.unwrap().to_rfc3339(),
            "2026-12-10T20:43:38.048234524+00:00"
        );
        assert!(parse_device(&json!({"device_id": "x"})).is_none());
    }

    #[test]
    fn reading_takes_devices_read() {
        let a = |scopes: &[&str]| ApiAccess {
            url: "http://h".into(),
            key: "k".into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
        };
        assert!(may_read(&a(&["devices:command", "devices:read"])));
        assert!(!may_read(&a(&["devices:command"])));
        assert!(may_read(&a(&[])));
    }
}
