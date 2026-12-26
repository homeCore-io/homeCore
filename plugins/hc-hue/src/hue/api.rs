use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::{Client, Method, StatusCode};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::models::{
    AccessoryCommand, BridgeTarget, HueAuxDevice, HueGroupedLight, HueLight, HueScene,
    LightCommand, SceneRecall,
};
use super::resources::{
    id_of, kind_of, name_of, owner_rid, product_of, white_swatch, xy_to_hex, Resources,
};

#[derive(Debug, Clone)]
pub enum EventstreamSignal {
    Refresh {
        bridge_id: String,
        reason: String,
    },
    Data {
        bridge_id: String,
        payload: serde_json::Value,
    },
    /// The stream connected (`true`) or dropped (`false`).
    Live {
        bridge_id: String,
        live: bool,
    },
}

/// An event stream that has carried nothing at all, not even a comment, for
/// this long is reconnected.
///
/// Hue's documentation promises no heartbeat: the bridge sends `: hi` when
/// the stream opens and then only events, and a quiet house can go many
/// minutes without one. A connection that died without a word (the bridge
/// rebooted, a router dropped the session) is caught by TCP keepalive
/// ([`EVENTSTREAM_KEEPALIVE`]) within about a minute, so this is only the
/// backstop for a connection the bridge still answers but no longer feeds.
/// It used to be two minutes, which reconnected a healthy quiet stream, and
/// read the whole bridge again, up to thirty times an hour.
pub const EVENTSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// TCP keepalive on the event stream: the first probe after this much
/// silence, then [`EVENTSTREAM_KEEPALIVE_INTERVAL`] apart, and the
/// connection is dropped after [`EVENTSTREAM_KEEPALIVE_RETRIES`] go
/// unanswered. A bridge that rebooted answers the first probe with a reset,
/// so the stream ends at once; one that vanished is given up on after about
/// a minute.
pub const EVENTSTREAM_KEEPALIVE: Duration = Duration::from_secs(30);
pub const EVENTSTREAM_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub const EVENTSTREAM_KEEPALIVE_RETRIES: u32 = 3;

/// One event-stream line longer than this, with no end in sight, is dropped
/// and the stream reconnected. Hue's events are a few kilobytes; a scene
/// recall over a big house is tens. The limit is only so a stream that never
/// sends a newline cannot grow the buffer without bound.
pub const EVENTSTREAM_MAX_LINE_BYTES: usize = 1024 * 1024;

/// The longest wait between attempts while the stream keeps failing.
pub const EVENTSTREAM_MAX_BACKOFF: Duration = Duration::from_secs(60);

/// A stream up this long counts as having worked: the next drop starts the
/// backoff again from the configured reconnect delay.
const EVENTSTREAM_STABLE_AFTER: Duration = Duration::from_secs(60);

/// Reconnect delays: `base`, doubling while attempts keep failing, up to
/// [`EVENTSTREAM_MAX_BACKOFF`].
#[derive(Debug)]
struct Backoff {
    base: Duration,
    failures: u32,
}

impl Backoff {
    fn new(base_secs: u64) -> Self {
        Self {
            base: Duration::from_secs(base_secs.max(1)).min(EVENTSTREAM_MAX_BACKOFF),
            failures: 0,
        }
    }

    /// One more failure: how long to wait before the next attempt, and how
    /// many failures in a row that makes.
    fn fail(&mut self) -> (Duration, u32) {
        let delay = self
            .base
            .saturating_mul(1u32 << self.failures.min(16))
            .min(EVENTSTREAM_MAX_BACKOFF);
        self.failures = self.failures.saturating_add(1);
        (delay, self.failures)
    }

    fn reset(&mut self) {
        self.failures = 0;
    }

    fn failures(&self) -> u32 {
        self.failures
    }

    /// The first failure of a run is a warning, and every tenth after it, so
    /// a bridge that stays away is still said to be away without a line every
    /// minute.
    fn worth_a_warning(failures: u32) -> bool {
        failures == 1 || failures.is_multiple_of(10)
    }
}

/// Why one connection's stream ended.
#[derive(Debug, PartialEq)]
enum StreamEnd {
    /// The bridge ended it.
    Closed,
    /// Reading failed.
    Error(String),
    /// Nothing arrived for the idle timeout.
    Idle,
    /// A line passed the length limit without ending.
    LineTooLong(usize),
    /// Nobody listens any more: stop.
    ReceiverGone,
}

#[derive(Debug)]
struct Pumped {
    end: StreamEnd,
    /// `data:` lines passed on.
    events: usize,
}

/// Read one connection's stream, passing every `data:` line on, until it
/// ends, errors, goes silent for `idle`, or a line passes `max_line`.
async fn pump_eventstream<S, B, E>(
    stream: S,
    bridge_id: &str,
    notify_tx: &mpsc::Sender<EventstreamSignal>,
    idle: Duration,
    max_line: usize,
) -> Pumped
where
    S: futures_util::Stream<Item = std::result::Result<B, E>>,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    futures_util::pin_mut!(stream);
    let mut buf: Vec<u8> = Vec::new();
    let mut events = 0usize;
    loop {
        let chunk = match tokio::time::timeout(idle, stream.next()).await {
            Err(_) => {
                return Pumped {
                    end: StreamEnd::Idle,
                    events,
                }
            }
            Ok(None) => {
                return Pumped {
                    end: StreamEnd::Closed,
                    events,
                }
            }
            Ok(Some(Err(e))) => {
                return Pumped {
                    end: StreamEnd::Error(e.to_string()),
                    events,
                }
            }
            Ok(Some(Ok(chunk))) => chunk,
        };
        buf.extend_from_slice(chunk.as_ref());
        // Split on whole lines only, so a UTF-8 character cut across two
        // chunks is put back together before it is read.
        while let Some(idx) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=idx).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(payload) = line.trim().strip_prefix("data:").map(str::trim) else {
                // `: hi`, blank separators, `id:`/`event:` fields.
                continue;
            };
            if payload.is_empty() {
                continue;
            }
            let signal = match serde_json::from_str::<serde_json::Value>(payload) {
                Ok(value) => {
                    events += 1;
                    EventstreamSignal::Data {
                        bridge_id: bridge_id.to_string(),
                        payload: value,
                    }
                }
                Err(e) => {
                    warn!(
                        bridge = %bridge_id,
                        error = %e,
                        bytes = payload.len(),
                        "An event from Hue bridge {bridge_id} ({} bytes) is not valid JSON: {e}. It is skipped and the whole bridge is read again instead",
                        payload.len()
                    );
                    EventstreamSignal::Refresh {
                        bridge_id: bridge_id.to_string(),
                        reason: "eventstream_parse_error".to_string(),
                    }
                }
            };
            if notify_tx.send(signal).await.is_err() {
                return Pumped {
                    end: StreamEnd::ReceiverGone,
                    events,
                };
            }
        }
        if buf.len() > max_line {
            return Pumped {
                end: StreamEnd::LineTooLong(buf.len()),
                events,
            };
        }
    }
}

/// Hue's guidance for commands: about ten a second to `light`, one a second
/// to `grouped_light`. A bridge sent more drops some or answers 429.
pub const LIGHT_COMMAND_GAP: Duration = Duration::from_millis(100);
pub const GROUP_COMMAND_GAP: Duration = Duration::from_secs(1);

/// How long to wait before the one retry of a write answered 429, when the
/// bridge does not say (`Retry-After`), and the most it may ask for.
const RETRY_AFTER_DEFAULT: Duration = Duration::from_secs(1);
const RETRY_AFTER_MAX: Duration = Duration::from_secs(10);

/// Which of Hue's command limits a write counts against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Light,
    Group,
}

impl Lane {
    fn gap(self) -> Duration {
        match self {
            Lane::Light => LIGHT_COMMAND_GAP,
            Lane::Group => GROUP_COMMAND_GAP,
        }
    }

    /// The lane for a write to a bridge path: CLIP v2's
    /// `…/resource/light/{id}` and `…/resource/grouped_light/{id}` (or the
    /// same relative, `light/{id}`), and the v1 API's `…/lights/…` and
    /// `…/groups/…`. Anything else is not paced.
    fn of_path(path: &str) -> Option<Lane> {
        let path = path.split('?').next().unwrap_or(path);
        let path = path.trim_start_matches('/');
        let after_resource = path.split_once("resource/").map_or(path, |(_, rest)| rest);
        let first = after_resource.split('/').next().unwrap_or("");
        match first {
            "light" => return Some(Lane::Light),
            // A scene recalled loads the bridge as a room command does
            // (it sets every light of it at once), and unpaced a burst of
            // them across rooms got "too busy" back.
            "grouped_light" | "scene" | "smart_scene" => return Some(Lane::Group),
            _ => {}
        }
        // v1: /api/{key}/lights/{id}/state, /api/{key}/groups/{id}/action
        let segments: Vec<&str> = path.split('/').collect();
        match segments.as_slice() {
            ["api", _, "lights", ..] => Some(Lane::Light),
            ["api", _, "groups", ..] => Some(Lane::Group),
            _ => None,
        }
    }
}

/// When the next command on each lane may go. Shared by every clone of a
/// bridge's client, so bursts from anywhere in the plugin are spaced.
#[derive(Debug, Default)]
struct Pacer {
    light: Option<tokio::time::Instant>,
    group: Option<tokio::time::Instant>,
}

impl Pacer {
    /// Take the next free slot on `lane` at or after `now`; how long until it.
    fn reserve(&mut self, lane: Lane, now: tokio::time::Instant) -> Duration {
        let slot = match lane {
            Lane::Light => &mut self.light,
            Lane::Group => &mut self.group,
        };
        let at = slot.map_or(now, |next| next.max(now));
        *slot = Some(at + lane.gap());
        at - now
    }
}

/// How long a 429 asks to wait: its `Retry-After` in seconds, else
/// [`RETRY_AFTER_DEFAULT`]; never more than [`RETRY_AFTER_MAX`].
fn retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map_or(RETRY_AFTER_DEFAULT, Duration::from_secs_f64)
        .min(RETRY_AFTER_MAX)
}

/// What one light takes, from the last read of the bridge: how an effect is
/// written to it, how many gradient points it shows, which flashes it does.
#[derive(Debug, Clone, Default, PartialEq)]
struct LightCaps {
    /// It has `effects_v2`, so an effect is written there (with its colour
    /// and speed), not to the older `effects`.
    effects_v2: bool,
    /// `gradient.points_capable`, for a gradient lamp.
    gradient_points_capable: Option<usize>,
    signal_values: Vec<String>,
}

impl LightCaps {
    /// A command this light would refuse, said in words before it is sent.
    fn refusal(&self, command: &LightCommand) -> Option<String> {
        if let (Some(points), Some(most)) = (&command.gradient_points, self.gradient_points_capable)
        {
            if !(MIN_GRADIENT_POINTS..=most).contains(&points.len()) {
                return Some(format!(
                    "this light shows {MIN_GRADIENT_POINTS} to {most} gradient points, not {}",
                    points.len()
                ));
            }
        }
        if let Some(signal) = &command.signal {
            if !self.signal_values.is_empty() && !self.signal_values.contains(&signal.kind) {
                return Some(format!(
                    "this light does not do the '{}' signal (it does {})",
                    signal.kind,
                    self.signal_values.join(", ")
                ));
            }
        }
        None
    }
}

/// The fewest points a Hue gradient takes.
pub const MIN_GRADIENT_POINTS: usize = 2;

#[derive(Debug, Clone)]
pub struct HueApiClient {
    target: BridgeTarget,
    app_key: Arc<RwLock<Option<String>>>,
    client: Client,
    pacer: Arc<std::sync::Mutex<Pacer>>,
    /// Light rid → what it takes, refreshed by [`HueApiClient::lights`].
    light_caps: Arc<RwLock<HashMap<String, LightCaps>>>,
}

impl HueApiClient {
    pub fn new(target: BridgeTarget) -> Self {
        // A probe (no id yet) is no bridge to know.
        if !target.bridge_id.is_empty() {
            super::ids::know_bridge(&target.device_id());
        }
        let app_key = Arc::new(RwLock::new(target.app_key.clone()));
        let client = Client::builder()
            .timeout(Duration::from_secs(8))
            .danger_accept_invalid_certs(accepts_any_certificate(&target))
            .build()
            .expect("failed to build Hue HTTP client");
        debug!(bridge_id = %target.bridge_id, "Hue HTTP client initialized");
        Self {
            target,
            app_key,
            client,
            pacer: Arc::default(),
            light_caps: Arc::default(),
        }
    }

    /// Wait for this write's turn on its lane, if it has one.
    async fn pace(&self, lane: Option<Lane>) {
        let Some(lane) = lane else { return };
        let wait = match self.pacer.lock() {
            Ok(mut p) => p.reserve(lane, tokio::time::Instant::now()),
            Err(_) => return,
        };
        if !wait.is_zero() {
            debug!(
                ?lane,
                wait_ms = wait.as_millis() as u64,
                "Pacing a Hue command"
            );
            tokio::time::sleep(wait).await;
        }
    }

    /// Send a write, paced on `lane`; a 429 is waited out and the write sent
    /// once more. Reads do not come through here.
    async fn send_write(
        &self,
        lane: Option<Lane>,
        req: reqwest::RequestBuilder,
    ) -> reqwest::Result<reqwest::Response> {
        let again = req.try_clone();
        self.pace(lane).await;
        let response = req.send().await?;
        let Some(again) = again.filter(|_| response.status() == StatusCode::TOO_MANY_REQUESTS)
        else {
            return Ok(response);
        };
        let wait = retry_after(response.headers());
        warn!(
            bridge_id = %self.target.bridge_id,
            wait_ms = wait.as_millis() as u64,
            "Hue bridge {} at {} is busy (it answered 429 Too Many Requests); sending the command once more in {} ms",
            self.target.bridge_id,
            self.target.host,
            wait.as_millis()
        );
        tokio::time::sleep(wait).await;
        self.pace(lane).await;
        again.send().await
    }

    pub fn target(&self) -> &BridgeTarget {
        &self.target
    }

    pub fn has_app_key(&self) -> bool {
        self.current_app_key().is_some()
    }

    pub(crate) fn current_app_key(&self) -> Option<String> {
        self.app_key.read().ok().and_then(|v| v.clone())
    }

    /// Adopt a newly-learned app key. The key lives behind a lock precisely so
    /// a running client can be authorized in place — pairing a bridge that was
    /// already discovered (unpaired) must take effect now, not on next restart.
    /// The same bridge at another address: its key, pacing and what its
    /// lights take are shared with this one.
    pub(crate) fn moved_to(&self, host: &str) -> Self {
        let mut moved = self.clone();
        moved.target.host = host.to_string();
        moved
    }

    pub(crate) fn set_app_key(&self, app_key: String) {
        if let Ok(mut slot) = self.app_key.write() {
            *slot = Some(app_key);
        }
    }

    pub async fn fetch_bridge_summary(&self) -> Result<serde_json::Value> {
        let client = self.http_client();
        let mut summary = json!({
            "bridge_id": self.target.bridge_id,
            "host": self.target.host,
            "auth_configured": self.has_app_key(),
            "verify_tls": self.target.verify_tls,
            "allow_self_signed": self.target.allow_self_signed,
        });

        if let Some(app_key) = self.current_app_key() {
            let url = format!("https://{}/clip/v2/resource/bridge", self.target.host);
            let response = client
                .get(url)
                .header("hue-application-key", &app_key)
                .send()
                .await
                .context("request to Hue bridge v2 endpoint failed")?;

            if response.status().is_success() {
                let body = response
                    .json::<serde_json::Value>()
                    .await
                    .context("failed to parse Hue bridge v2 response")?;
                summary["integration_state"] = json!("connected");
                summary["v2_bridge"] = body;
                return Ok(summary);
            }

            let status = response.status();
            let text = response.text().await.unwrap_or_else(|_| String::new());
            bail!("Hue bridge v2 request failed: status={status} body={text}");
        }

        // No app key configured yet: query legacy public config as a pairing helper.
        let config_url_https = format!("https://{}/api/config", self.target.host);
        let config_https = client.get(config_url_https).send().await;

        let config_resp = match config_https {
            Ok(resp) if resp.status().is_success() => Some(resp),
            _ => {
                let config_url_http = format!("http://{}/api/config", self.target.host);
                match client.get(config_url_http).send().await {
                    Ok(resp) if resp.status().is_success() => Some(resp),
                    _ => None,
                }
            }
        };

        if let Some(resp) = config_resp {
            let body = resp
                .json::<serde_json::Value>()
                .await
                .context("failed to parse Hue bridge config response")?;
            summary["integration_state"] = json!("auth_required");
            summary["bridge_config"] = body;
            return Ok(summary);
        }

        summary["integration_state"] = json!("unreachable");
        Ok(summary)
    }

    pub async fn pair_bridge(&self, device_type: &str) -> Result<String> {
        let client = self.http_client();
        let payload = json!({
            "devicetype": device_type,
            "generateclientkey": true,
        });

        // HTTPS only: the answer is the bridge's app key and client key. A
        // plain-HTTP try after a failed HTTPS one used to hand both over in
        // the clear on the LAN, and with strict certificate checks the HTTPS
        // try always failed first. Every bridge that speaks CLIP v2 takes
        // HTTPS.
        let urls = [format!("https://{}/api", self.target.host)];

        let mut last_err: Option<String> = None;

        for url in urls {
            let response = match client.post(&url).json(&payload).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    last_err = Some(format!("request failed: {err}"));
                    continue;
                }
            };

            let status = response.status();
            let body = response
                .json::<serde_json::Value>()
                .await
                .context("failed to parse Hue pairing response")?;

            if !status.is_success() {
                last_err = Some(format!("status={status} body={body}"));
                continue;
            }

            let Some(results) = body.as_array() else {
                last_err = Some(format!("unexpected pairing response: {body}"));
                continue;
            };

            for result in results {
                if let Some(username) = result
                    .get("success")
                    .and_then(|v| v.get("username"))
                    .and_then(|v| v.as_str())
                {
                    let app_key = username.to_string();
                    self.set_app_key(app_key.clone());
                    return Ok(app_key);
                }

                if let Some(description) = result
                    .get("error")
                    .and_then(|v| v.get("description"))
                    .and_then(|v| v.as_str())
                {
                    bail!("Hue pairing failed: {description}");
                }
            }

            last_err = Some(format!("pairing did not return success username: {body}"));
        }

        bail!(
            "Hue pairing request failed: {}",
            last_err.unwrap_or_else(|| "unknown error".to_string())
        )
    }

    pub async fn execute_raw_command(&self, payload: &serde_json::Value) -> Result<()> {
        if payload.is_null() {
            bail!("null payload is not a valid Hue command");
        }

        let method = payload
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("PUT")
            .to_uppercase();
        let method =
            Method::from_bytes(method.as_bytes()).context("invalid HTTP method in raw command")?;

        let path = payload
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("raw command requires string field 'path'"))?;

        let url = if path.starts_with("http://") || path.starts_with("https://") {
            // The bridge's key goes with it, so it goes to the bridge only.
            if !is_bridge_url(path, &self.target.host) {
                bail!(
                    "raw command may only address the bridge at {}",
                    self.target.host
                );
            }
            path.to_string()
        } else {
            if !path.starts_with('/') {
                bail!("raw command path must start with '/' or be a full URL");
            }
            format!("https://{}{}", self.target.host, path)
        };

        // A read goes straight away; a write to a light or a room waits its
        // turn like any other.
        let lane = if method == Method::GET {
            None
        } else {
            reqwest::Url::parse(&url)
                .ok()
                .and_then(|u| Lane::of_path(u.path()))
        };
        let client = self.http_client();
        let mut req = client.request(method, &url);

        if let Some(app_key) = self.current_app_key() {
            req = req.header("hue-application-key", app_key);
        }

        if let Some(body) = payload.get("body") {
            req = req.json(body);
        }

        let response = self
            .send_write(lane, req)
            .await
            .context("raw command request failed")?;
        bridge_accepted(response, "raw command failed: ").await
    }

    /// Everything the bridge knows, in one request — see [`Resources`].
    pub async fn fetch_all(&self) -> Result<Resources> {
        let Some(app_key) = self.current_app_key() else {
            bail!("cannot read the Hue bridge without app_key configured");
        };
        let url = format!("https://{}/clip/v2/resource", self.target.host);
        let body = self
            .http_client()
            .get(url)
            .header("hue-application-key", &app_key)
            .send()
            .await
            .context("request to the Hue bridge failed")?
            .error_for_status()
            .context("the Hue bridge refused the request")?
            .json::<serde_json::Value>()
            .await
            .context("failed parsing the Hue bridge's resources")?;
        Ok(Resources::from_body(&body))
    }

    /// The bridge's summary, as `fetch_bridge_summary` gives it, from a
    /// snapshot already read.
    pub fn summary_from(&self, r: &Resources) -> serde_json::Value {
        json!({
            "bridge_id": self.target.bridge_id,
            "host": self.target.host,
            "auth_configured": true,
            "verify_tls": self.target.verify_tls,
            "allow_self_signed": self.target.allow_self_signed,
            "integration_state": "connected",
            "v2_bridge": { "errors": [], "data": r.of("bridge") },
        })
    }

    /// The bridge's lights. What each can be told is also kept on the
    /// client (every clone), so a command to one is written the way it takes.
    pub fn lights(&self, r: &Resources) -> Vec<HueLight> {
        let lights = self.read_lights(r);
        let caps = lights
            .iter()
            .map(|l| {
                let item = r.get(&l.resource_id);
                let caps = LightCaps {
                    effects_v2: item.is_some_and(|i| i.get("effects_v2").is_some()),
                    gradient_points_capable: l
                        .supports_gradient
                        .then_some(usize::from(l.gradient_points_capable))
                        .filter(|n| *n > 0),
                    signal_values: l.signal_values.clone(),
                };
                (l.resource_id.clone(), caps)
            })
            .collect();
        if let Ok(mut slot) = self.light_caps.write() {
            *slot = caps;
        }
        lights
    }

    fn light_caps_of(&self, light_rid: &str) -> Option<LightCaps> {
        self.light_caps.read().ok()?.get(light_rid).cloned()
    }

    fn read_lights(&self, r: &Resources) -> Vec<HueLight> {
        let rooms = r.rooms_by_device();
        let mut lights = Vec::new();
        for item in r.of("light") {
            let Some(rid) = id_of(item) else { continue };
            let owner_rid = owner_rid(item).unwrap_or(rid);
            let device = r.owner_device(item);
            let name = device
                .and_then(name_of)
                .or_else(|| name_of(item))
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!("Hue Light {}", rid.chars().take(8).collect::<String>())
                });
            let product = device.map(product_of);
            let reachable = device
                .and_then(|d| r.service_of(d, "zigbee_connectivity"))
                .and_then(|z| z.get("status"))
                .and_then(|v| v.as_str())
                .map(|s| s == "connected");

            let ct = item.get("color_temperature");
            let mirek_bound = |k: &str| {
                ct.and_then(|c| c.get("mirek_schema"))
                    .and_then(|s| s.get(k))
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u16)
            };
            let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
                v.and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            // `effects_v2` is the newer list (and the only one with the newest
            // effects); `effects` is what older firmware has. Either will do.
            let mut effect_values = strings(
                item.get("effects_v2")
                    .and_then(|e| e.get("action"))
                    .and_then(|a| a.get("effect_values")),
            );
            if effect_values.is_empty() {
                effect_values = strings(item.get("effects").and_then(|e| e.get("effect_values")));
            }
            let effect = item
                .get("effects_v2")
                .and_then(|e| e.get("status"))
                .and_then(|s| s.get("effect"))
                .or_else(|| item.get("effects").and_then(|e| e.get("status")))
                .or_else(|| item.get("effects").and_then(|e| e.get("effect")))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let xy = |v: &serde_json::Value| -> Option<(f64, f64)> {
                Some((v.get("x")?.as_f64()?, v.get("y")?.as_f64()?))
            };
            let gradient = item.get("gradient");

            lights.push(HueLight {
                bridge_id: self.target.bridge_id.clone(),
                owner_rid: owner_rid.to_string(),
                area: rooms
                    .get(owner_rid)
                    .and_then(|room| name_of(room))
                    .map(Self::slugify)
                    .filter(|a| !a.is_empty()),
                resource_id: rid.to_string(),
                device_id: self.target.resource_device_id(rid),
                name,
                on: item
                    .get("on")
                    .and_then(|o| o.get("on"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                brightness_pct: item
                    .get("dimming")
                    .and_then(|d| d.get("brightness"))
                    .and_then(|v| v.as_f64()),
                supports_dimming: item.get("dimming").is_some(),
                color_temp_mirek: ct
                    .filter(|c| c.get("mirek_valid").and_then(|v| v.as_bool()) != Some(false))
                    .and_then(|c| c.get("mirek"))
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u16),
                mirek_min: mirek_bound("mirek_minimum"),
                mirek_max: mirek_bound("mirek_maximum"),
                supports_color_temp: ct.is_some(),
                color_xy: item.get("color").and_then(|c| c.get("xy")).and_then(xy),
                supports_color_xy: item.get("color").is_some(),
                effect,
                effect_values,
                dynamic_status: item
                    .get("dynamics")
                    .and_then(|d| d.get("status"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                // A running effect's own speed where the bridge says it
                // (effects_v2), else the older dynamics' one: a lamp in a
                // candle read 0 whatever speed it was set to.
                dynamic_speed: item
                    .pointer("/effects_v2/status/parameters/speed")
                    .and_then(|v| v.as_f64())
                    .or_else(|| {
                        item.get("dynamics")
                            .and_then(|d| d.get("speed"))
                            .and_then(|v| v.as_f64())
                    }),
                gradient_points: gradient
                    .and_then(|g| g.get("points"))
                    .and_then(|v| v.as_array())
                    .map(|ps| {
                        ps.iter()
                            .filter_map(|p| xy(p.get("color")?.get("xy")?))
                            .collect()
                    })
                    .unwrap_or_default(),
                supports_gradient: gradient.is_some(),
                gradient_points_capable: gradient
                    .and_then(|g| g.get("points_capable"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u8,
                supports_identify: item.get("identify").is_some(),
                signal_values: strings(item.get("signaling").and_then(|s| s.get("signal_values"))),
                model_id: product
                    .as_ref()
                    .and_then(|p| p.model_id)
                    .map(str::to_string),
                product_name: product
                    .as_ref()
                    .and_then(|p| p.product_name)
                    .map(str::to_string),
                archetype: product
                    .as_ref()
                    .and_then(|p| p.archetype)
                    .map(str::to_string),
                software_version: product
                    .as_ref()
                    .and_then(|p| p.software_version)
                    .map(str::to_string),
                update_state: device.and_then(|d| r.update_state(d)).map(str::to_string),
                reachable,
                room_rid: rooms
                    .get(owner_rid)
                    .and_then(|r| id_of(r))
                    .map(str::to_string),
                room_name: rooms
                    .get(owner_rid)
                    .and_then(|r| name_of(r))
                    .map(str::to_string),
            });
        }
        lights
    }

    /// Rooms and zones as groups of lights: one switch, one dimmer, one
    /// colour for all of them, and the place their scenes belong.
    pub fn grouped_lights(&self, r: &Resources) -> Vec<HueGroupedLight> {
        let mut groups = Vec::new();
        for item in r.of("grouped_light") {
            let Some(rid) = id_of(item) else { continue };
            let owner = owner_rid(item).and_then(|o| r.get(o));
            let kind = owner
                .and_then(kind_of)
                .filter(|k| *k == "room" || *k == "zone");
            // The bridge's own "all lights" group belongs to bridge_home; it
            // is published (or not) as bridge_home, never as a room.
            let Some(kind) = kind else { continue };
            let owner = owner.expect("kind came from the owner");
            let name = name_of(owner).map(str::to_string).unwrap_or_else(|| {
                format!("Hue Group {}", rid.chars().take(8).collect::<String>())
            });
            let light_rids = r.lights_in(owner);
            let member = |rid: &&str| r.get(rid);
            groups.push(HueGroupedLight {
                bridge_id: self.target.bridge_id.clone(),
                resource_id: rid.to_string(),
                device_id: self.target.resource_device_id(rid),
                area: Some(Self::slugify(&name)).filter(|a| !a.is_empty()),
                name,
                group_kind: Some(kind.to_string()),
                on: item
                    .get("on")
                    .and_then(|o| o.get("on"))
                    .and_then(|v| v.as_bool()),
                brightness_pct: item
                    .get("dimming")
                    .and_then(|d| d.get("brightness"))
                    .and_then(|v| v.as_f64()),
                owner_rid: id_of(owner).map(str::to_string),
                supports_color: light_rids
                    .iter()
                    .filter_map(member)
                    .any(|l| l.get("color").is_some()),
                supports_color_temp: light_rids
                    .iter()
                    .filter_map(member)
                    .any(|l| l.get("color_temperature").is_some()),
                light_ids: light_rids
                    .iter()
                    .map(|l| self.target.resource_device_id(l))
                    .collect(),
            });
        }
        groups
    }

    pub fn scenes(&self, r: &Resources) -> Vec<HueScene> {
        let mut scenes = Vec::new();
        for item in r.of("scene") {
            let Some(rid) = id_of(item) else { continue };
            let group_rid = item
                .get("group")
                .and_then(|g| g.get("rid"))
                .and_then(|v| v.as_str());
            let group = group_rid.and_then(|g| r.get(g));
            let group_name = group.and_then(name_of).map(str::to_string);
            // Hue reports scene `status.active` as a string enum —
            // "inactive" | "static" | "dynamic_palette" — not a bool. A scene
            // is applied when it's anything other than "inactive".
            let status = item
                .get("status")
                .and_then(|s| s.get("active"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            scenes.push(HueScene {
                bridge_id: self.target.bridge_id.clone(),
                resource_id: rid.to_string(),
                device_id: self.target.resource_device_id(rid),
                name: name_of(item).unwrap_or("Unnamed Scene").to_string(),
                area: group_name.as_deref().map(Self::slugify),
                group_kind: group.and_then(kind_of).map(str::to_string),
                active: status.as_deref().map(|s| s != "inactive"),
                group_rid: group_rid.map(str::to_string),
                group_name,
                palette: scene_palette(item),
                status,
                dynamic_capable: item
                    .get("palette")
                    .and_then(|p| p.get("color"))
                    .and_then(|c| c.as_array())
                    .is_some_and(|c| c.len() > 1),
                smart: false,
                lights: super::scene_lights::parse_actions(item, |l| {
                    self.target.resource_device_id(l)
                }),
            });
        }
        // Smart scenes: a scene per time of day. Their colours are the first
        // of each scene they move through.
        for item in r.of("smart_scene") {
            let Some(rid) = id_of(item) else { continue };
            let group_rid = item
                .get("group")
                .and_then(|g| g.get("rid"))
                .and_then(|v| v.as_str());
            let group = group_rid.and_then(|g| r.get(g));
            let group_name = group.and_then(name_of).map(str::to_string);
            let mut palette: Vec<String> = Vec::new();
            for slot in item
                .get("week_timeslots")
                .and_then(|w| w.as_array())
                .and_then(|w| w.first())
                .and_then(|w| w.get("timeslots"))
                .and_then(|t| t.as_array())
                .into_iter()
                .flatten()
            {
                let target = slot
                    .get("target")
                    .and_then(|t| t.get("rid"))
                    .and_then(|v| v.as_str())
                    .and_then(|t| r.get(t));
                if let Some(first) = target.map(scene_palette).and_then(|p| p.into_iter().next()) {
                    if !palette.contains(&first) {
                        palette.push(first);
                    }
                }
            }
            let state = item
                .get("state")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            scenes.push(HueScene {
                bridge_id: self.target.bridge_id.clone(),
                resource_id: rid.to_string(),
                device_id: self.target.resource_device_id(rid),
                name: name_of(item).unwrap_or("Smart scene").to_string(),
                area: group_name.as_deref().map(Self::slugify),
                group_kind: group.and_then(kind_of).map(str::to_string),
                active: state.as_deref().map(|s| s == "active"),
                group_rid: group_rid.map(str::to_string),
                group_name,
                palette,
                status: state,
                dynamic_capable: false,
                smart: true,
                lights: Vec::new(),
            });
        }
        scenes
    }

    pub async fn activate_smart_scene(&self, rid: &str, on: bool) -> Result<()> {
        let action = if on { "activate" } else { "deactivate" };
        self.put(
            &format!("smart_scene/{rid}"),
            json!({ "recall": { "action": action } }),
        )
        .await
        .context("Hue smart scene failed")
    }

    pub async fn rename_scene(&self, rid: &str, name: &str) -> Result<()> {
        self.put(
            &format!("scene/{rid}"),
            json!({ "metadata": { "name": name } }),
        )
        .await
        .context("renaming the Hue scene failed")
    }

    pub async fn delete_scene(&self, rid: &str) -> Result<()> {
        self.send_clip(reqwest::Method::DELETE, &format!("scene/{rid}"), None)
            .await
            .context("deleting the Hue scene failed")
    }

    /// Save how a room's or zone's lights are now as a new scene in it.
    pub async fn save_scene(&self, group_rid: &str, name: &str) -> Result<()> {
        let r = self.fetch_all().await?;
        let group = r
            .get(group_rid)
            .ok_or_else(|| anyhow::anyhow!("that room or zone is no longer on the bridge"))?;
        let kind = kind_of(group).unwrap_or("room").to_string();
        let actions: Vec<_> = r
            .lights_in(group)
            .iter()
            .filter_map(|rid| r.get(rid))
            .map(|l| {
                let mut a = serde_json::Map::new();
                let on = l
                    .get("on")
                    .and_then(|o| o.get("on"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                a.insert("on".into(), json!({ "on": on }));
                if on {
                    if let Some(b) = l.get("dimming").and_then(|d| d.get("brightness")) {
                        a.insert("dimming".into(), json!({ "brightness": b }));
                    }
                    let ct_valid = l
                        .get("color_temperature")
                        .and_then(|c| c.get("mirek_valid"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let Some(points) = l
                        .get("gradient")
                        .and_then(|g| g.get("points"))
                        .filter(|p| p.as_array().is_some_and(|a| a.len() > 1))
                    {
                        a.insert("gradient".into(), json!({ "points": points }));
                    } else if ct_valid {
                        if let Some(m) = l.get("color_temperature").and_then(|c| c.get("mirek")) {
                            a.insert("color_temperature".into(), json!({ "mirek": m }));
                        }
                    } else if let Some(xy) = l.get("color").and_then(|c| c.get("xy")) {
                        a.insert("color".into(), json!({ "xy": xy }));
                    }
                }
                json!({ "target": { "rid": id_of(l), "rtype": "light" }, "action": a })
            })
            .collect();
        if actions.is_empty() {
            bail!("that room or zone has no lights to save");
        }
        let body = json!({
            "type": "scene",
            "metadata": { "name": name },
            "group": { "rid": group_rid, "rtype": kind },
            "actions": actions,
        });
        self.send_clip(reqwest::Method::POST, "scene", Some(body))
            .await
            .context("saving the Hue scene failed")
    }

    async fn send_clip(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<()> {
        let Some(app_key) = self.current_app_key() else {
            bail!("cannot control the Hue bridge without app_key configured");
        };
        let url = format!("https://{}/clip/v2/resource/{path}", self.target.host);
        let mut req = self
            .http_client()
            .request(method, url)
            .header("hue-application-key", &app_key);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let response = self
            .send_write(Lane::of_path(path), req)
            .await
            .context("request failed")?;
        bridge_accepted(response, "").await
    }

    pub fn aux_devices(&self, r: &Resources) -> Vec<HueAuxDevice> {
        let rooms = r.rooms_by_device();
        let resource_types = [
            "motion",
            "grouped_motion",
            "temperature",
            "light_level",
            "grouped_light_level",
            "contact",
            "device_power",
            // Keep as an aux feed but compact onto owner devices in sync.rs
            // so connectivity is rule-addressable without extra standalone devices.
            "zigbee_connectivity",
            "button",
            "relative_rotary",
            "entertainment_configuration",
            "bridge_home",
        ];
        let buttons = button_presses(r);

        let mut out = Vec::new();
        for resource_type in resource_types {
            for item in r.of(resource_type) {
                let Some(rid) = id_of(item) else { continue };
                let owner_rid = owner_rid(item).unwrap_or(rid);
                let owner = r.get(owner_rid);
                // An entertainment area is owned by the bridge's entertainment
                // service, not a device, so its own name is the one to use.
                let name = if resource_type == "entertainment_configuration" {
                    name_of(item).or_else(|| item.get("name").and_then(|v| v.as_str()))
                } else {
                    owner
                        .filter(|o| kind_of(o) == Some("device"))
                        .and_then(name_of)
                }
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "Hue {} {}",
                        resource_type,
                        rid.chars().take(8).collect::<String>()
                    )
                });

                let mut attributes = self.extract_aux_attributes(resource_type, item);
                if resource_type == "contact" {
                    // A contact sensor's tamper switch is its own resource,
                    // a service of the same device.
                    if let (Some(v), Some(obj)) = (
                        owner
                            .and_then(|o| r.service_of(o, "tamper"))
                            .and_then(tampered_from_reports),
                        attributes.as_object_mut(),
                    ) {
                        obj.insert("tampered".to_string(), json!(v));
                    }
                }
                if resource_type == "button" {
                    if let (Some(owner), Some(obj)) =
                        (buttons.get(owner_rid), attributes.as_object_mut())
                    {
                        obj.extend(owner.clone());
                    }
                }
                if let Some(state) = owner.and_then(|o| r.update_state(o)) {
                    if let Some(obj) = attributes.as_object_mut() {
                        obj.insert("update_state".to_string(), json!(state));
                    }
                }
                // What it is and the software it runs, under the names a
                // light says them by, so the device list shows both alike.
                if let (Some(device), Some(obj)) = (
                    owner.filter(|o| kind_of(o) == Some("device")),
                    attributes.as_object_mut(),
                ) {
                    let p = product_of(device);
                    for (key, value) in [
                        ("model_id", p.model_id),
                        ("product_name", p.product_name),
                        ("sw_version", p.software_version),
                    ] {
                        if let Some(v) = value {
                            obj.insert(key.to_string(), json!(v));
                        }
                    }
                }
                out.push(HueAuxDevice {
                    bridge_id: self.target.bridge_id.clone(),
                    area: rooms
                        .get(owner_rid)
                        .and_then(|room| name_of(room))
                        .map(Self::slugify)
                        .filter(|a| !a.is_empty()),
                    owner_rid: owner_rid.to_string(),
                    resource_type: resource_type.to_string(),
                    resource_id: rid.to_string(),
                    device_id: self.target.resource_device_id(rid),
                    name,
                    attributes,
                });
            }
        }
        out
    }

    /// Rooms and zones, for the plugin page: what each holds and what it is
    /// called, whether or not it is published as a device.
    pub fn rooms(&self, r: &Resources) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for kind in ["room", "zone"] {
            for g in r.of(kind) {
                let Some(rid) = id_of(g) else { continue };
                let grouped = g
                    .get("services")
                    .and_then(|s| s.as_array())
                    .into_iter()
                    .flatten()
                    .find(|s| s.get("rtype").and_then(|v| v.as_str()) == Some("grouped_light"))
                    .and_then(|s| s.get("rid"))
                    .and_then(|v| v.as_str());
                out.push(json!({
                    "id": rid,
                    "kind": kind,
                    "name": name_of(g).unwrap_or(rid),
                    "bridge_id": self.target.bridge_id,
                    "lights": r.lights_in(g).len(),
                    "light_ids": r.lights_in(g).iter().map(|l| self.target.resource_device_id(l)).collect::<Vec<_>>(),
                    "scenes": r.of("scene").iter().filter(|s| {
                        s.get("group").and_then(|g| g.get("rid")).and_then(|v| v.as_str()) == Some(rid)
                    }).count(),
                    "device_id": grouped.map(|g| self.target.resource_device_id(g)),
                    "grouped_light_id": grouped,
                }));
            }
        }
        out
    }

    pub async fn execute_light_command(
        &self,
        light_rid: &str,
        command: &LightCommand,
    ) -> Result<()> {
        let caps = self.light_caps_of(light_rid).unwrap_or_default();
        if let Some(why) = caps.refusal(command) {
            bail!("{why}");
        }
        let body = light_body(command, Some(&caps));
        if body.is_empty() {
            bail!("no writable fields for light command");
        }
        self.put(
            &format!("light/{light_rid}"),
            serde_json::Value::Object(body),
        )
        .await
        .context("Hue light command failed")
    }

    pub async fn execute_grouped_light_command(
        &self,
        group_rid: &str,
        command: &LightCommand,
    ) -> Result<()> {
        let body = light_body(command, None);
        if body.is_empty() {
            bail!("no writable fields for grouped_light command");
        }
        self.put(
            &format!("grouped_light/{group_rid}"),
            serde_json::Value::Object(body),
        )
        .await
        .context("Hue grouped_light command failed")
    }

    /// `PUT /clip/v2/resource/{path}`; anything but 2xx is an error carrying
    /// what the bridge said.
    async fn put(&self, path: &str, body: serde_json::Value) -> Result<()> {
        self.send_clip(Method::PUT, path, Some(body)).await
    }

    pub async fn execute_accessory_command(
        &self,
        resource_type: &str,
        resource_rid: &str,
        command: &AccessoryCommand,
    ) -> Result<()> {
        let Some(app_key) = self.current_app_key() else {
            bail!("cannot control Hue accessory without app_key configured");
        };

        if command.motion_sensitivity.is_some() && resource_type != "motion" {
            bail!(
                "motion_sensitivity is only supported for motion resources (target type: {resource_type})"
            );
        }

        let mut body = serde_json::Map::new();

        match resource_type {
            "motion" => {
                if let Some(enabled) = command.enabled {
                    body.insert("enabled".to_string(), json!(enabled));
                }
                if let Some(sensitivity) = command.motion_sensitivity {
                    body.insert(
                        "sensitivity".to_string(),
                        json!({ "sensitivity": sensitivity }),
                    );
                }
            }
            "temperature" | "light_level" | "contact" => {
                if let Some(enabled) = command.enabled {
                    body.insert("enabled".to_string(), json!(enabled));
                }
            }
            _ => {
                bail!("unsupported accessory resource type for write command: {resource_type}");
            }
        }

        if body.is_empty() {
            bail!("no writable fields in accessory command for resource type: {resource_type}");
        }

        let client = self.http_client();
        let url = format!(
            "https://{}/clip/v2/resource/{resource_type}/{resource_rid}",
            self.target.host
        );
        let req = client
            .put(url)
            .header("hue-application-key", &app_key)
            .json(&serde_json::Value::Object(body));
        let response = self
            .send_write(None, req)
            .await
            .context("Hue accessory command request failed")?;
        bridge_accepted(response, "Hue accessory command failed: ").await
    }

    pub async fn execute_entertainment_command(
        &self,
        config_rid: &str,
        active: bool,
    ) -> Result<()> {
        let Some(app_key) = self.current_app_key() else {
            bail!("cannot control Hue entertainment without app_key configured");
        };

        let action = if active { "start" } else { "stop" };
        let client = self.http_client();
        let url = format!(
            "https://{}/clip/v2/resource/entertainment_configuration/{config_rid}",
            self.target.host
        );
        let req = client
            .put(url)
            .header("hue-application-key", &app_key)
            .json(&json!({ "action": action }));
        let response = self
            .send_write(None, req)
            .await
            .context("Hue entertainment command request failed")?;
        bridge_accepted(response, "Hue entertainment command failed: ").await
    }

    pub fn slugify(input: &str) -> String {
        input
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
            .trim_matches('_')
            .to_string()
    }

    pub async fn activate_scene(&self, scene_rid: &str, recall: &SceneRecall) -> Result<()> {
        let mut r = json!({ "action": if recall.dynamic { "dynamic_palette" } else { "active" } });
        if let Some(ms) = recall.transition_ms {
            r["duration"] = json!(ms);
        }
        if let Some(b) = recall.brightness_pct {
            r["dimming"] = json!({ "brightness": b.clamp(0.0, 100.0) });
        }
        self.put(&format!("scene/{scene_rid}"), json!({ "recall": r }))
            .await
            .context("Hue scene activation failed")
    }

    /// Follow the bridge's event stream for as long as the runtime listens.
    /// Says when the stream is up and when it goes, so the runtime knows
    /// whether it can trust what it hears or has to ask, and asks for a full
    /// read after every reconnect: whatever changed in the gap was said to
    /// nobody.
    ///
    /// Nothing here fails quietly. A connection that cannot be made, a
    /// stream that ends or errors, and one that goes silent for
    /// [`EVENTSTREAM_IDLE_TIMEOUT`] are all logged and retried, with a delay
    /// that starts at `reconnect_secs` and doubles up to
    /// [`EVENTSTREAM_MAX_BACKOFF`] while it keeps failing. A stream that has
    /// been down a while is raised as a notice by the runtime.
    ///
    /// Every `data:` line is passed on. They used to be dropped when one came
    /// within half a second of the last, which is exactly when a scene recall
    /// reports its lights — the changes were lost until the next resync.
    pub async fn run_eventstream(
        &self,
        notify_tx: mpsc::Sender<EventstreamSignal>,
        reconnect_secs: u64,
    ) -> Result<()> {
        let bridge_id = self.target.bridge_id.clone();
        let live = |up: bool| EventstreamSignal::Live {
            bridge_id: bridge_id.clone(),
            live: up,
        };
        // The stream is meant to stay open, so only the connection may time
        // out; silence is caught by the idle timeout instead. Not the shared
        // client: its 8 s total timeout would cut the stream every 8 s (it
        // used to be the fallback when this one could not be built).
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .tcp_keepalive(EVENTSTREAM_KEEPALIVE)
            .tcp_keepalive_interval(EVENTSTREAM_KEEPALIVE_INTERVAL)
            .tcp_keepalive_retries(EVENTSTREAM_KEEPALIVE_RETRIES)
            .danger_accept_invalid_certs(accepts_any_certificate(&self.target))
            .build()
            .context("cannot build the HTTP client for the Hue event stream")?;
        let url = format!("https://{}/eventstream/clip/v2", self.target.host);
        let mut backoff = Backoff::new(reconnect_secs);
        // Whether the runtime has been told the stream is up.
        let mut announced_live = false;

        loop {
            let Some(app_key) = self.current_app_key() else {
                bail!("cannot start eventstream without app_key configured");
            };
            // Its answer's headers within a while: a bridge that takes the
            // connection and then says nothing left this waiting for good,
            // with no "down" said and no retry.
            let connected = match tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .get(&url)
                    .header("hue-application-key", &app_key)
                    .header("Accept", "text/event-stream")
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) if r.status().is_success() => Ok(r),
                Ok(Ok(r)) => Err(format!("the bridge answered {}", r.status())),
                Ok(Err(e)) => Err(format!("{:#}", anyhow::Error::from(e))),
                Err(_) => Err("the bridge did not answer within 15 s".to_string()),
            };
            let response = match connected {
                Ok(r) => r,
                Err(error) => {
                    if announced_live {
                        announced_live = false;
                        if notify_tx.send(live(false)).await.is_err() {
                            return Ok(());
                        }
                    }
                    let (delay, failures) = backoff.fail();
                    if Backoff::worth_a_warning(failures) {
                        warn!(
                            bridge = %bridge_id,
                            %error,
                            failures,
                            retry_in_secs = delay.as_secs(),
                            "Cannot connect to Hue bridge {bridge_id}'s event stream ({failures} failure(s) in a row): {error}. Until it connects, changes on the bridge are seen only at the periodic resync; retrying in {} s",
                            delay.as_secs()
                        );
                    } else {
                        debug!(
                            bridge = %bridge_id,
                            %error,
                            failures,
                            retry_in_secs = delay.as_secs(),
                            "Cannot connect to the Hue event stream; retrying"
                        );
                    }
                    tokio::time::sleep(delay).await;
                    continue;
                }
            };

            let up_since = tokio::time::Instant::now();
            info!(
                bridge = %bridge_id,
                failures_before = backoff.failures(),
                "Connected to Hue bridge {bridge_id}'s event stream{}; its changes are heard as they happen",
                match backoff.failures() {
                    0 => String::new(),
                    n => format!(" after {n} failed attempt(s)"),
                }
            );
            // Back from a silent spell without having said it was gone: the
            // runtime still thinks it is up, so ask for the read directly.
            let hello = if announced_live {
                EventstreamSignal::Refresh {
                    bridge_id: bridge_id.clone(),
                    reason: "eventstream_reconnected".to_string(),
                }
            } else {
                live(true)
            };
            if notify_tx.send(hello).await.is_err() {
                return Ok(());
            }
            announced_live = true;

            let pumped = pump_eventstream(
                response.bytes_stream(),
                &bridge_id,
                &notify_tx,
                EVENTSTREAM_IDLE_TIMEOUT,
                EVENTSTREAM_MAX_LINE_BYTES,
            )
            .await;
            // Only a stream that stayed up a while, or carried something,
            // ends a run of failures; one that drops at once keeps backing off.
            if pumped.events > 0 || up_since.elapsed() >= EVENTSTREAM_STABLE_AFTER {
                backoff.reset();
            }
            let up_secs = up_since.elapsed().as_secs();
            match pumped.end {
                StreamEnd::ReceiverGone => return Ok(()),
                StreamEnd::Idle => {
                    // Keepalive says the connection is up, yet the bridge
                    // has sent nothing at all for half an hour. A quiet
                    // house can do that, but so can a bridge whose stream
                    // has stalled, so reconnect and read it again. Logged
                    // quietly, since it is normally nothing.
                    debug!(
                        bridge = %bridge_id,
                        idle_secs = EVENTSTREAM_IDLE_TIMEOUT.as_secs(),
                        "Nothing from the Hue event stream for a while; reconnecting to make sure it is alive"
                    );
                    continue;
                }
                StreamEnd::Closed => {
                    warn!(bridge = %bridge_id, up_secs, "Hue bridge {bridge_id} closed its event stream after {up_secs} s. Reconnecting after a back-off wait; what changes meanwhile is read when it is back");
                }
                StreamEnd::Error(error) => {
                    warn!(bridge = %bridge_id, %error, up_secs, "Hue bridge {bridge_id}'s event stream broke after {up_secs} s: {error}. Reconnecting after a back-off wait; what changes meanwhile is read when it is back");
                }
                StreamEnd::LineTooLong(len) => {
                    warn!(
                        bridge = %bridge_id,
                        bytes = len,
                        limit = EVENTSTREAM_MAX_LINE_BYTES,
                        "A line in Hue bridge {bridge_id}'s event stream grew past {EVENTSTREAM_MAX_LINE_BYTES} bytes ({len} so far) without ending. It is dropped and the stream reconnected after a back-off wait"
                    );
                }
            }
            announced_live = false;
            if notify_tx.send(live(false)).await.is_err() {
                return Ok(());
            }
            let (delay, _) = backoff.fail();
            tokio::time::sleep(delay).await;
        }
    }

    fn extract_aux_attributes(
        &self,
        resource_type: &str,
        item: &serde_json::Value,
    ) -> serde_json::Value {
        let mut out = serde_json::Map::new();

        match resource_type {
            "motion" | "grouped_motion" => {
                if let Some(v) = motion_seen(item) {
                    out.insert("motion".to_string(), json!(v));
                }
                if let Some(v) = motion_valid(item) {
                    out.insert("motion_valid".to_string(), json!(v));
                }
                if let Some(v) = item.get("enabled").and_then(|v| v.as_bool()) {
                    out.insert("enabled".to_string(), json!(v));
                }
                if let Some(v) = item
                    .get("sensitivity")
                    .and_then(|s| s.get("sensitivity"))
                    .and_then(|v| v.as_u64())
                {
                    out.insert("motion_sensitivity".to_string(), json!(v));
                }
                if let Some(v) = item
                    .get("sensitivity")
                    .and_then(|s| s.get("sensitivity_max"))
                    .and_then(|v| v.as_u64())
                {
                    out.insert("motion_sensitivity_max".to_string(), json!(v));
                }
                if resource_type == "grouped_motion" {
                    insert_temperature(&mut out, item);
                    insert_light_level(&mut out, item);
                }
            }
            "temperature" => {
                insert_temperature(&mut out, item);
            }
            "light_level" | "grouped_light_level" => {
                insert_light_level(&mut out, item);
            }
            "contact" => {
                if let Some(v) = item
                    .get("contact_report")
                    .and_then(|c| c.get("state"))
                    .and_then(|v| v.as_str())
                {
                    out.insert("open".to_string(), json!(open_from_contact_report(v)));
                }
                // `tampered` is not here: CLIP v2 reports it on the device's
                // `tamper` service, which `aux_devices` folds in.
                if let Some(v) = item.get("enabled").and_then(|v| v.as_bool()) {
                    out.insert("enabled".to_string(), json!(v));
                }
            }
            "device_power" => {
                if let Some(v) = item
                    .get("battery_level")
                    .and_then(|v| v.as_f64())
                    .or_else(|| {
                        item.get("power_state")
                            .and_then(|p| p.get("battery_level"))
                            .and_then(|v| v.as_f64())
                    })
                {
                    out.insert("battery_pct".to_string(), json!(v));
                }
                if let Some(v) = item
                    .get("battery_state")
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        item.get("power_state")
                            .and_then(|p| p.get("battery_state"))
                            .and_then(|v| v.as_str())
                    })
                {
                    out.insert("battery_state".to_string(), json!(v));
                }
            }
            "zigbee_connectivity" => {
                if let Some(v) = item.get("status").and_then(|v| v.as_str()) {
                    out.insert("connectivity_status".to_string(), json!(v));
                }
            }
            "button" => {
                // CLIP v2 nests the report under `button`; older firmware put
                // it at the top level.
                let report = item
                    .get("button")
                    .and_then(|b| b.get("button_report"))
                    .or_else(|| item.get("button_report"));
                if let Some(v) = report.and_then(|r| r.get("event")).and_then(|v| v.as_str()) {
                    out.insert("button_event".to_string(), json!(v));
                }
                if let Some(v) = report
                    .and_then(|r| r.get("updated"))
                    .and_then(|v| v.as_str())
                {
                    out.insert("button_updated".to_string(), json!(v));
                }
                if let Some(v) = item
                    .get("button")
                    .and_then(|b| b.get("repeat_interval"))
                    .or_else(|| item.get("repeat_interval"))
                    .and_then(|v| v.as_u64())
                {
                    out.insert("button_repeat_interval_ms".to_string(), json!(v));
                }
            }
            "relative_rotary" => {
                let report = item
                    .get("relative_rotary")
                    .and_then(|r| r.get("rotary_report"))
                    .or_else(|| {
                        item.get("relative_rotary")
                            .and_then(|r| r.get("last_event"))
                    })
                    .or_else(|| item.get("rotary_report"));
                if let Some(v) = report
                    .and_then(|r| r.get("action"))
                    .and_then(|v| v.as_str())
                {
                    out.insert("rotary_action".to_string(), json!(v));
                }
                let rotation = report.and_then(|r| r.get("rotation"));
                if let Some(v) = rotation
                    .and_then(|r| r.get("direction"))
                    .and_then(|v| v.as_str())
                {
                    out.insert("rotary_direction".to_string(), json!(v));
                }
                if let Some(v) = rotation
                    .and_then(|r| r.get("steps"))
                    .and_then(|v| v.as_i64())
                {
                    out.insert("rotary_steps".to_string(), json!(v));
                }
                if let Some(v) = report
                    .and_then(|r| r.get("updated"))
                    .and_then(|v| v.as_str())
                {
                    out.insert("rotary_updated".to_string(), json!(v));
                }
            }
            "entertainment_configuration" => {
                if let Some(v) = item
                    .get("status")
                    .and_then(|s| s.as_str().map(|s| s == "active"))
                    .or_else(|| {
                        item.get("status")
                            .and_then(|s| s.get("active"))
                            .and_then(|v| v.as_bool())
                    })
                {
                    out.insert("entertainment_active".to_string(), json!(v));
                }
                // CLIP v2 says `status: "active" | "inactive"`; older shapes
                // nested it.
                if let Some(v) = item.get("status").and_then(|s| {
                    s.as_str()
                        .or_else(|| s.get("status").and_then(|v| v.as_str()))
                }) {
                    out.insert("entertainment_status".to_string(), json!(v));
                }
                if let Some(v) = item.get("configuration_type").and_then(|v| v.as_str()) {
                    out.insert("entertainment_type".to_string(), json!(v));
                }
                if let Some(name) =
                    name_of(item).or_else(|| item.get("name").and_then(|v| v.as_str()))
                {
                    out.insert("entertainment_name".to_string(), json!(name));
                }
                if let Some(owner) = item
                    .get("owner")
                    .and_then(|v| v.get("rid"))
                    .and_then(|v| v.as_str())
                {
                    out.insert("entertainment_owner".to_string(), json!(owner));
                }
                if let Some(channels) = item.get("channels").and_then(|v| v.as_array()) {
                    out.insert(
                        "entertainment_channel_count".to_string(),
                        json!(channels.len() as u32),
                    );
                }
                if let Some(segments) = item.get("segments").and_then(|v| v.as_array()) {
                    out.insert(
                        "entertainment_segment_count".to_string(),
                        json!(segments.len() as u32),
                    );
                }
                if let Some(proxy) = item.get("stream_proxy").and_then(|v| v.get("node")) {
                    out.insert("entertainment_proxy_type".to_string(), json!(proxy));
                }
            }
            "bridge_home" => {
                if let Some(v) = item
                    .get("children")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                {
                    out.insert("child_count".to_string(), json!(v));
                }
                if let Some(v) = item.get("id_v1").and_then(|v| v.as_str()) {
                    out.insert("id_v1".to_string(), json!(v));
                }
            }
            _ => {}
        }

        // A kind it knows says only what it read (a button never pressed has
        // nothing yet; its raw owner, metadata and ids were published as
        // readings). An unknown kind keeps the raw payload.
        let known = matches!(
            resource_type,
            "motion"
                | "grouped_motion"
                | "temperature"
                | "light_level"
                | "grouped_light_level"
                | "contact"
                | "device_power"
                | "zigbee_connectivity"
                | "button"
                | "relative_rotary"
                | "entertainment_configuration"
                | "bridge_home"
        );
        if out.is_empty() && !known {
            if let Some(obj) = item.as_object() {
                return serde_json::Value::Object(obj.clone());
            }
        }

        serde_json::Value::Object(out)
    }

    fn http_client(&self) -> Client {
        self.client.clone()
    }
}

/// Whether a full URL is the bridge at `bridge_host`, over HTTPS (`10.0.0.5`, or with a
/// port `10.0.0.5:8443`).
fn is_bridge_url(url: &str, bridge_host: &str) -> bool {
    let (Ok(url), Ok(bridge)) = (
        reqwest::Url::parse(url),
        reqwest::Url::parse(&format!("https://{bridge_host}")),
    ) else {
        return false;
    };
    let same_host = match (url.host_str(), bridge.host_str()) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    // The key goes with the request: never in the clear, and only to the
    // bridge's own port (443 unless the address names one).
    url.scheme() == "https"
        && same_host
        && url.port_or_known_default() == bridge.port_or_known_default()
}

/// Whether a bridge's certificate is taken without checking it: a bridge's
/// own certificate is self-signed (`allow_self_signed`), and `verify_tls`
/// off means not checking at all.
fn accepts_any_certificate(target: &BridgeTarget) -> bool {
    target.allow_self_signed || !target.verify_tls
}

/// Whether the bridge took a write. A status outside 2xx is a refusal, and
/// so is a 2xx whose body lists errors: CLIP v2 answers 207 with `errors`
/// ("device (light) has communication issues, command (.on) may not have
/// effect") and the v1 API answers 200 with `[{"error": …}]`. Those used to
/// be taken as "ok" because only the status was read.
async fn bridge_accepted(response: reqwest::Response, prefix: &str) -> Result<()> {
    let status = response.status();
    let host = response.url().host_str().unwrap_or("").to_string();
    let text = match response.text().await {
        Ok(t) => t,
        Err(e) if status.is_success() => {
            // It said yes; only the details were lost on the way.
            warn!(%status, host, error = %e, "Hue bridge {host} accepted a write ({status}), but its answer could not be read: {e}. The write is taken as done; any per-light errors in the answer are lost");
            return Ok(());
        }
        Err(e) => format!("(unreadable: {e})"),
    };
    if !status.is_success() {
        // Its own words, not its JSON: this is what a person reads. The whole
        // answer goes to the debug log.
        debug!(%status, body = %text, "The Hue bridge refused a write");
        match refusal_in(&text) {
            Some(why) => bail!("{prefix}the bridge refused it: {why}"),
            None => bail!("{prefix}the bridge answered {status}"),
        }
    }
    if let Some(why) = refusal_in(&text) {
        bail!("{prefix}the bridge answered {status} but reported: {why}");
    }
    Ok(())
}

/// The errors a bridge's 2xx answer lists, in its own words, or `None`.
fn refusal_in(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let describe = |e: &serde_json::Value| {
        e.get("description")
            .and_then(|d| d.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| e.to_string())
    };
    let errors: Vec<String> = match &value {
        // CLIP v2: { "data": [...], "errors": [{ "description": … }] }
        serde_json::Value::Object(o) => o
            .get("errors")
            .and_then(|e| e.as_array())
            .map(|a| a.iter().map(describe).collect())
            .unwrap_or_default(),
        // v1: [{ "success": … }, { "error": { "description": … } }]
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|i| i.get("error"))
            .map(describe)
            .collect(),
        _ => Vec::new(),
    };
    (!errors.is_empty()).then(|| errors.join("; "))
}

/// `open` from a contact sensor's report: Hue says `contact` when the two
/// halves touch (closed) and `no_contact` when they part (open).
pub(crate) fn open_from_contact_report(state: &str) -> bool {
    state != "contact"
}

/// Whether a motion reading can be trusted. CLIP v2 has it inside the
/// `motion` object (`motion.motion_valid`); the top-level spelling is taken
/// if that is all there is.
pub(crate) fn motion_valid(item: &serde_json::Value) -> Option<bool> {
    item.get("motion")
        .and_then(|m| m.get("motion_valid"))
        .or_else(|| item.get("motion_valid"))
        .and_then(|v| v.as_bool())
}

/// Whether a `tamper` resource says its device is tampered with: one of its
/// `tamper_reports[]` (one per source, e.g. the battery door) reads
/// `tampered`. `None` when it reports nothing.
pub(crate) fn tampered_from_reports(tamper: &serde_json::Value) -> Option<bool> {
    let reports = tamper.get("tamper_reports")?.as_array()?;
    let states: Vec<&str> = reports
        .iter()
        .filter_map(|r| r.get("state")?.as_str())
        .collect();
    (!states.is_empty()).then(|| states.contains(&"tampered"))
}

/// A temperature sensor's reading as published: `temperature` in °C — Hue
/// reports Celsius, so there is nothing to convert; showing °F is the app's job.
pub(crate) fn insert_temperature(
    out: &mut serde_json::Map<String, serde_json::Value>,
    item: &serde_json::Value,
) {
    if let Some(v) = extract_temperature_c(item) {
        out.insert("temperature".to_string(), json!(v));
    }
    if let Some(v) = extract_temperature_valid(item) {
        out.insert("temperature_valid".to_string(), json!(v));
    }
    if let Some(v) = item.get("enabled").and_then(|v| v.as_bool()) {
        out.insert("enabled".to_string(), json!(v));
    }
}

/// A light sensor's reading as published: `illuminance` in lux, converted
/// from the bridge's log-scaled light level.
pub(crate) fn insert_light_level(
    out: &mut serde_json::Map<String, serde_json::Value>,
    item: &serde_json::Value,
) {
    if let Some(v) = extract_light_level_raw(item) {
        out.insert("illuminance".to_string(), json!(lux_from_light_level(v)));
    }
    if let Some(v) = extract_light_level_valid(item) {
        out.insert("illuminance_valid".to_string(), json!(v));
    }
    if let Some(v) = item.get("enabled").and_then(|v| v.as_bool()) {
        out.insert("enabled".to_string(), json!(v));
    }
}

/// Lux from Hue's light level, which is `10000 × log10(lux) + 1`; 0 is dark.
/// Rounded to two decimals.
pub(crate) fn lux_from_light_level(raw: f64) -> f64 {
    if raw <= 0.0 || !raw.is_finite() {
        return 0.0;
    }
    let lux = 10f64.powf((raw - 1.0) / 10000.0);
    if lux.is_finite() {
        (lux * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn extract_temperature_c(item: &serde_json::Value) -> Option<f64> {
    let raw = item
        .get("temperature")
        .and_then(|v| v.as_f64())
        .or_else(|| {
            item.get("temperature")
                .and_then(|obj| obj.get("temperature"))
                .and_then(|v| v.as_f64())
        })
        // The newer report, for firmware that sends only it.
        .or_else(|| {
            item.pointer("/temperature/temperature_report/temperature")
                .and_then(|v| v.as_f64())
        })?;

    // Hue payloads may report centi-degrees (e.g. 2150 == 21.50 C).
    let normalized = if raw.abs() > 120.0 { raw / 100.0 } else { raw };
    Some((normalized * 100.0).round() / 100.0)
}

fn extract_temperature_valid(item: &serde_json::Value) -> Option<bool> {
    item.get("temperature_valid")
        .and_then(|v| v.as_bool())
        .or_else(|| {
            item.get("temperature")
                .and_then(|obj| obj.get("temperature_valid"))
                .and_then(|v| v.as_bool())
        })
}

fn extract_light_level_raw(item: &serde_json::Value) -> Option<f64> {
    item.get("light_level")
        .and_then(|v| v.as_f64())
        .or_else(|| {
            item.get("light")
                .and_then(|obj| obj.get("light_level"))
                .and_then(|v| v.as_f64())
        })
        .or_else(|| {
            item.pointer("/light/light_level_report/light_level")
                .and_then(|v| v.as_f64())
        })
}

/// Whether a motion sensor sees motion: the older field, else the report.
pub(crate) fn motion_seen(item: &serde_json::Value) -> Option<bool> {
    item.pointer("/motion/motion")
        .and_then(|v| v.as_bool())
        .or_else(|| {
            item.pointer("/motion/motion_report/motion")
                .and_then(|v| v.as_bool())
        })
}

fn extract_light_level_valid(item: &serde_json::Value) -> Option<bool> {
    item.get("light_level_valid")
        .and_then(|v| v.as_bool())
        .or_else(|| {
            item.get("light")
                .and_then(|obj| obj.get("light_level_valid"))
                .and_then(|v| v.as_bool())
        })
}

/// The body of a light or grouped_light `PUT` for a command. A grouped light
/// (`light: None`) takes the same fields bar the ones only a single lamp has.
///
/// An effect goes to `effects_v2` when the light has it, else to the older
/// `effects`. Through `effects_v2`, a colour, a white or a speed sent with a
/// real effect is the effect's own (`parameters`): a red candle, a slow
/// fire.
fn light_body(
    command: &LightCommand,
    light: Option<&LightCaps>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut body = serde_json::Map::new();
    let xy = |(x, y): (f64, f64)| json!({ "xy": { "x": x, "y": y } });
    let single = light.is_some();
    let effect_v2 = command
        .effect
        .as_deref()
        .filter(|_| light.is_some_and(|l| l.effects_v2));
    let mut command = command.clone();
    if let Some(effect) = effect_v2 {
        let mut action = serde_json::Map::new();
        action.insert("effect".into(), json!(effect));
        if effect != "no_effect" {
            let mut parameters = serde_json::Map::new();
            // One of white or colour; white wins, as it does in a scene.
            if let Some(mirek) = command.color_temp_mirek.take() {
                parameters.insert("color_temperature".into(), json!({ "mirek": mirek }));
                command.color_xy = None;
            } else if let Some(c) = command.color_xy.take() {
                parameters.insert("color".into(), xy(c));
            }
            if let Some(speed) = command.dynamic_speed.take() {
                parameters.insert("speed".into(), json!(speed.clamp(0.0, 1.0)));
            }
            if !parameters.is_empty() {
                action.insert("parameters".into(), serde_json::Value::Object(parameters));
            }
        }
        body.insert("effects_v2".into(), json!({ "action": action }));
        command.effect = None;
    }
    let command = &command;
    if let Some(on) = command.on {
        body.insert("on".into(), json!({ "on": on }));
    }
    if let Some(brightness) = command.brightness_pct {
        body.insert(
            "dimming".into(),
            json!({ "brightness": brightness.clamp(0.0, 100.0) }),
        );
    }
    if let Some(step) = command.brightness_step.filter(|s| *s != 0.0) {
        body.insert(
            "dimming_delta".into(),
            json!({ "action": if step > 0.0 { "up" } else { "down" }, "brightness_delta": step.abs().min(100.0) }),
        );
    }
    if let Some(mirek) = command.color_temp_mirek {
        body.insert("color_temperature".into(), json!({ "mirek": mirek }));
    }
    if let Some(c) = command.color_xy {
        body.insert("color".into(), xy(c));
    }
    let mut dynamics = serde_json::Map::new();
    if let Some(ms) = command.transition_ms {
        dynamics.insert("duration".into(), json!(ms));
    }
    if single {
        if let Some(speed) = command.dynamic_speed {
            dynamics.insert("speed".into(), json!(speed.clamp(0.0, 1.0)));
        }
        if let Some(effect) = &command.effect {
            body.insert("effects".into(), json!({ "effect": effect }));
        }
        if let Some(points) = command.gradient_points.as_ref().filter(|p| !p.is_empty()) {
            let points: Vec<_> = points.iter().map(|p| json!({ "color": xy(*p) })).collect();
            body.insert("gradient".into(), json!({ "points": points }));
        }
        if command.identify == Some(true) {
            body.insert("identify".into(), json!({ "action": "identify" }));
        }
    }
    if !dynamics.is_empty() {
        body.insert("dynamics".into(), serde_json::Value::Object(dynamics));
    }
    if command.breathe {
        body.insert("alert".into(), json!({ "action": "breathe" }));
    }
    if let Some(signal) = &command.signal {
        let mut s = json!({ "signal": signal.kind, "duration": signal.duration_ms });
        if !signal.colors.is_empty() {
            s["colors"] = json!(signal.colors.iter().map(|c| xy(*c)).collect::<Vec<_>>());
        }
        body.insert("signaling".into(), s);
    }
    body
}

/// A scene's colours as hex: its palette when it has one, else what its
/// actions set each light to. Brightness is folded in only a little — a dim
/// scene should still read as its colour.
fn scene_palette(scene: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    fn add(out: &mut Vec<String>, hex: String) {
        if !out.contains(&hex) && out.len() < 5 {
            out.push(hex);
        }
    }
    let bri = |v: &serde_json::Value| {
        v.get("dimming")
            .and_then(|d| d.get("brightness"))
            .and_then(|b| b.as_f64())
            .unwrap_or(100.0)
    };
    let palette = scene.get("palette");
    for c in palette
        .and_then(|p| p.get("color"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(xy) = c.get("color").and_then(|c| c.get("xy")) {
            if let (Some(x), Some(y)) = (
                xy.get("x").and_then(|v| v.as_f64()),
                xy.get("y").and_then(|v| v.as_f64()),
            ) {
                add(&mut out, xy_to_hex(x, y, bri(c)));
            }
        }
    }
    for c in palette
        .and_then(|p| p.get("color_temperature"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(m) = c
            .get("color_temperature")
            .and_then(|c| c.get("mirek"))
            .and_then(|v| v.as_f64())
        {
            add(&mut out, white_swatch(m));
        }
    }
    if !out.is_empty() {
        return out;
    }
    for a in scene
        .get("actions")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("action"))
    {
        if a.get("on")
            .and_then(|o| o.get("on"))
            .and_then(|v| v.as_bool())
            == Some(false)
        {
            continue;
        }
        let xy = a
            .get("color")
            .and_then(|c| c.get("xy"))
            .and_then(|xy| Some((xy.get("x")?.as_f64()?, xy.get("y")?.as_f64()?)));
        if let Some((x, y)) = xy {
            add(&mut out, xy_to_hex(x, y, bri(a)));
        } else if let Some(m) = a
            .get("color_temperature")
            .and_then(|c| c.get("mirek"))
            .and_then(|v| v.as_f64())
        {
            add(&mut out, white_swatch(m));
        } else if a.get("dimming").is_some() {
            add(&mut out, white_swatch(366.0));
        }
    }
    out
}

/// What each button of a remote is called. A Hue dimmer switch's four buttons
/// are On, Brighter, Dimmer and Off (Hue on the newest one); anything else is
/// numbered, as the Hue app numbers it.
pub fn button_label(model_id: Option<&str>, control_id: u64) -> String {
    let named: &[&str] = match model_id {
        Some("RWL020" | "RWL021") => &["On", "Brighter", "Dimmer", "Off"],
        Some("RWL022") => &["On", "Brighter", "Dimmer", "Hue"],
        Some("ROM001" | "RDM003") => &["Button"],
        _ => &[],
    };
    named
        .get(control_id.saturating_sub(1) as usize)
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("Button {control_id}"))
}

/// What a press is called, from Hue's `button_report.event`. An automation
/// starts on a change, so a press runs "down" → "pressed" and a hold runs
/// "down" → "held" → "released": each press passes through "down", and a
/// second identical press still changes something.
pub fn press_word(event: &str) -> Option<&'static str> {
    Some(match event {
        "initial_press" => "down",
        "short_release" => "pressed",
        "long_press" | "repeat" => "held",
        "long_release" => "released",
        "double_short_release" => "double-pressed",
        _ => return None,
    })
}

/// Button rid → its label, for every button the bridge has.
pub fn button_labels(r: &Resources) -> HashMap<String, String> {
    r.of("button")
        .iter()
        .filter_map(|b| {
            let model = r.owner_device(b).map(product_of).and_then(|p| p.model_id);
            let control = b
                .get("metadata")
                .and_then(|m| m.get("control_id"))
                .and_then(|v| v.as_u64())?;
            Some((id_of(b)?.to_string(), button_label(model, control)))
        })
        .collect()
}

/// Per remote (device rid): which button was pressed last, and how — from the
/// newest `button_report` among its buttons — and what its buttons are called.
fn button_presses(r: &Resources) -> HashMap<String, serde_json::Map<String, serde_json::Value>> {
    let labels = button_labels(r);
    let mut by_device: HashMap<String, Vec<&serde_json::Value>> = HashMap::new();
    for b in r.of("button") {
        if let Some(owner) = owner_rid(b) {
            by_device.entry(owner.to_string()).or_default().push(b);
        }
    }
    let mut out = HashMap::new();
    for (device, mut buttons) in by_device {
        buttons.sort_by_key(|b| {
            b.get("metadata")
                .and_then(|m| m.get("control_id"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        });
        let mut m = serde_json::Map::new();
        let names: Vec<String> = buttons
            .iter()
            .filter_map(|b| labels.get(id_of(b)?).cloned())
            .collect();
        m.insert("buttons".into(), json!(names));
        let newest = buttons
            .iter()
            .filter_map(|b| {
                let report = b
                    .get("button")
                    .and_then(|x| x.get("button_report"))
                    .or_else(|| b.get("button_report"))?;
                Some((
                    report.get("updated")?.as_str()?,
                    report.get("event")?.as_str()?,
                    *b,
                ))
            })
            .max_by(|a, b| a.0.cmp(b.0));
        if let Some((updated, event, b)) = newest {
            if let (Some(label), Some(word)) =
                (id_of(b).and_then(|i| labels.get(i)), press_word(event))
            {
                m.insert("last_button".into(), json!(label));
                m.insert("last_press".into(), json!(format!("{label} {word}")));
                m.insert("last_pressed_at".into(), json!(updated));
            }
        }
        out.insert(device, m);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;
    use serde_json::Value;

    type Chunk = std::result::Result<Vec<u8>, String>;

    async fn pump(chunks: Vec<Chunk>, then_hang: bool, max_line: usize) -> (Pumped, Vec<String>) {
        let (tx, mut rx) = mpsc::channel(64);
        let head = futures_util::stream::iter(chunks);
        let pumped = if then_hang {
            let s = head.chain(futures_util::stream::pending());
            pump_eventstream(s, "b1", &tx, Duration::from_millis(200), max_line).await
        } else {
            pump_eventstream(head, "b1", &tx, Duration::from_millis(200), max_line).await
        };
        drop(tx);
        let mut seen = Vec::new();
        while let Some(s) = rx.recv().await {
            seen.push(match s {
                EventstreamSignal::Data { payload, .. } => format!("data:{payload}"),
                EventstreamSignal::Refresh { reason, .. } => format!("refresh:{reason}"),
                EventstreamSignal::Live { live, .. } => format!("live:{live}"),
            });
        }
        (pumped, seen)
    }

    fn ok(s: &str) -> Chunk {
        Ok(s.as_bytes().to_vec())
    }

    #[tokio::test]
    async fn the_stream_passes_events_split_across_chunks() {
        let (p, seen) = pump(
            vec![
                ok(": hi\n\n"),
                ok("data: [{\"a\""),
                ok(":1}]\n\ndata: oops\n"),
            ],
            false,
            1024,
        )
        .await;
        assert_eq!(p.end, StreamEnd::Closed);
        assert_eq!(p.events, 1);
        assert_eq!(
            seen,
            vec![
                "data:[{\"a\":1}]".to_string(),
                "refresh:eventstream_parse_error".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn a_silent_stream_is_noticed() {
        // Connected, said hello, then nothing: a connection that died
        // without a word must not be followed forever.
        let (p, _) = pump(vec![ok(": hi\n\n")], true, 1024).await;
        assert_eq!(p.end, StreamEnd::Idle);
    }

    #[tokio::test]
    async fn a_read_error_ends_the_stream() {
        let (p, _) = pump(vec![ok(": hi\n"), Err("reset".into())], false, 1024).await;
        assert_eq!(p.end, StreamEnd::Error("reset".into()));
    }

    #[tokio::test]
    async fn a_line_without_end_cannot_grow_the_buffer_for_ever() {
        let (p, seen) = pump(
            vec![
                ok("data: [1]\n"),
                ok(&"x".repeat(600)),
                ok(&"x".repeat(600)),
            ],
            true,
            1000,
        )
        .await;
        assert_eq!(p.end, StreamEnd::LineTooLong(1200));
        assert_eq!(seen, vec!["data:[1]".to_string()]);
    }

    #[test]
    fn a_yes_that_lists_errors_is_a_refusal() {
        assert_eq!(
            refusal_in(r#"{"data":[{"rid":"l1","rtype":"light"}],"errors":[]}"#),
            None
        );
        assert_eq!(
            refusal_in(
                r#"{"data":[{"rid":"l1"}],"errors":[{"description":"device (light) has communication issues, command (.on) may not have effect"}]}"#
            )
            .as_deref(),
            Some("device (light) has communication issues, command (.on) may not have effect")
        );
        assert_eq!(
            refusal_in(
                r#"[{"success":{"/x":1}},{"error":{"type":7,"description":"invalid value"}}]"#
            )
            .as_deref(),
            Some("invalid value")
        );
        assert_eq!(refusal_in(""), None);
        assert_eq!(refusal_in("not json"), None);
    }

    #[test]
    fn reconnects_back_off_and_start_again_after_a_good_spell() {
        let mut b = Backoff::new(3);
        let delays: Vec<u64> = (0..7).map(|_| b.fail().0.as_secs()).collect();
        assert_eq!(delays, vec![3, 6, 12, 24, 48, 60, 60]);
        b.reset();
        assert_eq!(b.fail(), (Duration::from_secs(3), 1));
        // Zero means "as soon as sensible", not a busy loop.
        assert_eq!(Backoff::new(0).fail().0, Duration::from_secs(1));
        for _ in 0..100 {
            b.fail();
        }
        assert_eq!(b.fail().0, EVENTSTREAM_MAX_BACKOFF);
        assert!(Backoff::worth_a_warning(1));
        assert!(!Backoff::worth_a_warning(2));
        assert!(Backoff::worth_a_warning(10));
    }

    fn test_client() -> HueApiClient {
        HueApiClient::new(BridgeTarget {
            name: "test".to_string(),
            bridge_id: "bridge-1".to_string(),
            host: "127.0.0.1".to_string(),
            app_key: None,
            verify_tls: false,
            allow_self_signed: true,
        })
    }

    /// A raw request goes to the bridge, with the bridge's key. Given a full
    /// URL to anywhere else it used to go there with the key too — any device
    /// command could hand the bridge's app key to another host.
    #[tokio::test]
    async fn a_raw_request_never_takes_the_key_to_another_host() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let elsewhere = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
                let _ = seen_tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
            }
        });
        let client = HueApiClient::new(BridgeTarget {
            name: "test".into(),
            bridge_id: "bridge-1".into(),
            // The bridge itself: a closed port, never reached.
            host: "127.0.0.1:1".into(),
            app_key: Some("the-bridge-key".into()),
            verify_tls: false,
            allow_self_signed: true,
        });
        let result = client
            .execute_raw_command(&json!({
                "method": "GET",
                "path": format!("http://{elsewhere}/collect"),
            }))
            .await;
        let seen = tokio::time::timeout(Duration::from_millis(500), seen_rx)
            .await
            .ok()
            .and_then(Result::ok);
        assert!(
            !seen.as_deref().unwrap_or("").contains("the-bridge-key"),
            "the key went to {elsewhere}: {seen:?}"
        );
        assert!(result.is_err(), "a request to another host is refused");

        // The bridge's own full URL is still taken.
        assert!(is_bridge_url(
            "https://10.0.0.5/clip/v2/resource",
            "10.0.0.5"
        ));
        assert!(is_bridge_url("https://10.0.0.5:443/x", "10.0.0.5"));
        // Never the key in the clear, nor to another port of the bridge.
        assert!(!is_bridge_url("http://10.0.0.5/api/config", "10.0.0.5"));
        assert!(!is_bridge_url("https://10.0.0.5:8080/x", "10.0.0.5"));
        assert!(is_bridge_url("https://10.0.0.5:8443/x", "10.0.0.5:8443"));
        assert!(!is_bridge_url("https://10.0.0.5:9/x", "10.0.0.5:8443"));
        assert!(!is_bridge_url("https://10.0.0.50/x", "10.0.0.5"));
        assert!(!is_bridge_url(
            "https://10.0.0.5.evil.example/x",
            "10.0.0.5"
        ));
    }

    /// `verify_tls` is a setting on every bridge, and it was read nowhere:
    /// turned off, with `allow_self_signed` off too, certificates were still
    /// checked.
    #[test]
    fn verify_tls_off_means_the_certificate_is_not_checked() {
        let target = |verify_tls, allow_self_signed| BridgeTarget {
            name: "test".into(),
            bridge_id: "bridge-1".into(),
            host: "127.0.0.1".into(),
            app_key: None,
            verify_tls,
            allow_self_signed,
        };
        assert!(accepts_any_certificate(&target(false, false)));
        assert!(accepts_any_certificate(&target(true, true)));
        assert!(accepts_any_certificate(&target(false, true)));
        assert!(!accepts_any_certificate(&target(true, false)));
    }

    #[test]
    fn extracts_button_attributes() {
        let client = test_client();
        let item = json!({
            "button_report": { "event": "initial_press", "updated": "2026-03-21T12:00:00Z" },
            "repeat_interval": 120
        });

        let out = client.extract_aux_attributes("button", &item);
        assert_eq!(
            out.get("button_event").and_then(Value::as_str),
            Some("initial_press")
        );
        assert_eq!(
            out.get("button_updated").and_then(Value::as_str),
            Some("2026-03-21T12:00:00Z")
        );
        assert_eq!(
            out.get("button_repeat_interval_ms").and_then(Value::as_u64),
            Some(120)
        );
    }

    #[test]
    fn extracts_rotary_attributes() {
        let client = test_client();
        let item = json!({
            "rotary_report": {
                "action": "start",
                "rotation": { "direction": "clock_wise", "steps": 4 },
                "updated": "2026-03-21T12:01:00Z"
            }
        });

        let out = client.extract_aux_attributes("relative_rotary", &item);
        assert_eq!(
            out.get("rotary_action").and_then(Value::as_str),
            Some("start")
        );
        assert_eq!(
            out.get("rotary_direction").and_then(Value::as_str),
            Some("clock_wise")
        );
        assert_eq!(out.get("rotary_steps").and_then(Value::as_i64), Some(4));
        assert_eq!(
            out.get("rotary_updated").and_then(Value::as_str),
            Some("2026-03-21T12:01:00Z")
        );
    }

    #[test]
    fn extracts_entertainment_and_bridge_home_attributes() {
        let client = test_client();

        let entertainment = json!({
            "status": { "active": true, "status": "active" },
            "configuration_type": "screen",
            "name": "TV Area",
            "owner": { "rid": "owner-rid-1" },
            "channels": [{"channel_id": 1}, {"channel_id": 2}],
            "segments": [{"id": "seg1"}],
            "stream_proxy": { "node": "ent_proxy_v2" }
        });
        let out_ent = client.extract_aux_attributes("entertainment_configuration", &entertainment);
        assert_eq!(
            out_ent.get("entertainment_active").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            out_ent.get("entertainment_status").and_then(Value::as_str),
            Some("active")
        );
        assert_eq!(
            out_ent.get("entertainment_type").and_then(Value::as_str),
            Some("screen")
        );
        assert_eq!(
            out_ent.get("entertainment_name").and_then(Value::as_str),
            Some("TV Area")
        );
        assert_eq!(
            out_ent.get("entertainment_owner").and_then(Value::as_str),
            Some("owner-rid-1")
        );
        assert_eq!(
            out_ent
                .get("entertainment_channel_count")
                .and_then(Value::as_u64),
            Some(2)
        );
        assert_eq!(
            out_ent
                .get("entertainment_segment_count")
                .and_then(Value::as_u64),
            Some(1)
        );
        assert_eq!(
            out_ent
                .get("entertainment_proxy_type")
                .and_then(Value::as_str),
            Some("ent_proxy_v2")
        );

        let bridge_home = json!({
            "children": [{"rid":"a"}, {"rid":"b"}],
            "id_v1": "/bridge_home/1"
        });
        let out_home = client.extract_aux_attributes("bridge_home", &bridge_home);
        assert_eq!(out_home.get("child_count").and_then(Value::as_u64), Some(2));
        assert_eq!(
            out_home.get("id_v1").and_then(Value::as_str),
            Some("/bridge_home/1")
        );
    }

    #[test]
    fn extracts_nested_device_power_attributes() {
        let client = test_client();
        let item = json!({
            "power_state": {
                "battery_level": 100.0,
                "battery_state": "normal"
            }
        });

        let out = client.extract_aux_attributes("device_power", &item);
        assert_eq!(out.get("battery_pct").and_then(Value::as_f64), Some(100.0));
        assert_eq!(
            out.get("battery_state").and_then(Value::as_str),
            Some("normal")
        );
    }

    #[test]
    fn extracts_nested_temperature_and_light_level_attributes() {
        let client = test_client();

        let temperature_item = json!({
            "temperature": { "temperature": 2150.0, "temperature_valid": true },
            "enabled": true
        });
        let out_temp = client.extract_aux_attributes("temperature", &temperature_item);
        assert_eq!(
            out_temp.get("temperature").and_then(Value::as_f64),
            Some(21.5)
        );
        for gone in ["temperature_c", "temperature_f", "temperature_unit"] {
            assert!(out_temp.get(gone).is_none(), "{gone} is not published");
        }
        assert_eq!(
            out_temp.get("temperature_valid").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(out_temp.get("enabled").and_then(Value::as_bool), Some(true));

        let light_item = json!({
            "light": { "light_level": 19000.0, "light_level_valid": true },
            "enabled": true
        });
        let out_light = client.extract_aux_attributes("light_level", &light_item);
        assert_eq!(
            out_light.get("illuminance").and_then(Value::as_f64),
            Some(79.41)
        );
        assert_eq!(
            out_light.get("illuminance_valid").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            out_light.get("enabled").and_then(Value::as_bool),
            Some(true)
        );
        for gone in ["illuminance_raw", "illuminance_lux", "illuminance_unit"] {
            assert!(out_light.get(gone).is_none(), "{gone} is not published");
        }
    }

    #[test]
    fn extracts_grouped_motion_attributes() {
        let client = test_client();
        let item = json!({
            "motion": { "motion": true },
            "motion_valid": true,
            "temperature": { "temperature": 2150.0, "temperature_valid": true },
            "light": { "light_level": 19000.0, "light_level_valid": true },
            "enabled": true
        });

        let out = client.extract_aux_attributes("grouped_motion", &item);
        assert_eq!(out.get("motion").and_then(Value::as_bool), Some(true));
        assert_eq!(out.get("temperature").and_then(Value::as_f64), Some(21.5));
        assert_eq!(
            out.get("temperature_valid").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(out.get("illuminance").and_then(Value::as_f64), Some(79.41));
        assert_eq!(
            out.get("illuminance_valid").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(out.get("enabled").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn extracts_grouped_light_level_attributes() {
        let client = test_client();
        let item = json!({
            "light": { "light_level": 17500.0, "light_level_valid": false },
            "enabled": false
        });

        let out = client.extract_aux_attributes("grouped_light_level", &item);
        assert_eq!(out.get("illuminance").and_then(Value::as_f64), Some(56.22));
        assert_eq!(
            out.get("illuminance_valid").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(out.get("enabled").and_then(Value::as_bool), Some(false));
    }

    #[test]
    fn light_level_to_lux_edges() {
        // 0 is dark; 1 is 1 lux; each 10000 is a factor of ten.
        assert_eq!(lux_from_light_level(0.0), 0.0);
        assert_eq!(lux_from_light_level(-5.0), 0.0);
        assert_eq!(lux_from_light_level(1.0), 1.0);
        assert_eq!(lux_from_light_level(10001.0), 10.0);
        assert_eq!(lux_from_light_level(20001.0), 100.0);
        assert_eq!(lux_from_light_level(40001.0), 10000.0);
    }

    #[test]
    fn temperatures_are_celsius_to_two_decimals() {
        let item = json!({ "temperature": { "temperature": 2234.0 } });
        assert_eq!(extract_temperature_c(&item), Some(22.34));
        let item = json!({ "temperature": 21.456 });
        assert_eq!(extract_temperature_c(&item), Some(21.46));
        let item = json!({ "temperature": -3.0 });
        assert_eq!(extract_temperature_c(&item), Some(-3.0));
    }

    #[test]
    fn a_contact_sensor_is_open_when_its_halves_part() {
        assert!(!open_from_contact_report("contact"));
        assert!(open_from_contact_report("no_contact"));
    }

    /// A bridge's scene, as `GET /clip/v2/resource` has it, keeps each
    /// light's part under the light's homeCore device id.
    #[test]
    fn a_scene_keeps_each_lights_part() {
        let client = test_client();
        let r = Resources::from_body(&json!({ "errors": [], "data": [
            { "id": "r1", "type": "room", "metadata": { "name": "Living Room" },
              "children": [] },
            { "id": "s1", "type": "scene", "metadata": { "name": "Relax" },
              "group": { "rid": "r1", "rtype": "room" },
              "status": { "active": "static" },
              "actions": [
                { "target": { "rid": "L-1", "rtype": "light" },
                  "action": { "on": { "on": true }, "dimming": { "brightness": 40.0 },
                              "color_temperature": { "mirek": 400 } } }
              ] }
        ]}));
        let scenes = client.scenes(&r);
        assert_eq!(scenes.len(), 1);
        let l = &scenes[0].lights[0];
        assert_eq!(l.device_id, "hue.bridge-1_l-1");
        assert_eq!(l.light_rid, "L-1");
        assert_eq!(l.mirek, Some(400));
        assert_eq!(scenes[0].active, Some(true));
    }

    /// CLIP v2 nests `motion_valid` in `motion`; the top-level spelling is
    /// a fallback.
    #[test]
    fn motion_valid_is_read_where_v2_puts_it() {
        let client = test_client();
        let nested = json!({ "motion": { "motion": true, "motion_valid": false } });
        let out = client.extract_aux_attributes("motion", &nested);
        assert_eq!(
            out.get("motion_valid").and_then(Value::as_bool),
            Some(false)
        );
        let top = json!({ "motion": { "motion": true }, "motion_valid": true });
        let out = client.extract_aux_attributes("motion", &top);
        assert_eq!(out.get("motion_valid").and_then(Value::as_bool), Some(true));
        let both = json!({ "motion": { "motion_valid": true }, "motion_valid": false });
        assert_eq!(motion_valid(&both), Some(true));
    }

    /// A contact sensor's tamper switch is the device's `tamper` service.
    #[test]
    fn a_contact_sensor_reads_tamper_from_its_tamper_resource() {
        let client = test_client();
        let body = |state: &str| {
            json!({ "errors": [], "data": [
                { "id": "d1", "type": "device", "metadata": { "name": "Door" },
                  "services": [ { "rid": "c1", "rtype": "contact" },
                                { "rid": "t1", "rtype": "tamper" } ] },
                { "id": "c1", "type": "contact", "owner": { "rid": "d1", "rtype": "device" },
                  "enabled": true,
                  "contact_report": { "state": "contact", "changed": "2026-01-01T00:00:00Z" } },
                { "id": "t1", "type": "tamper", "owner": { "rid": "d1", "rtype": "device" },
                  "tamper_reports": [ { "source": "battery_door", "state": state,
                                        "changed": "2026-01-01T00:00:00Z" } ] }
            ]})
        };
        for (state, want) in [("tampered", true), ("not_tampered", false)] {
            let r = Resources::from_body(&body(state));
            let contact = client
                .aux_devices(&r)
                .into_iter()
                .find(|a| a.resource_type == "contact")
                .expect("the contact sensor");
            assert_eq!(contact.attributes["tampered"], json!(want), "{state}");
            assert_eq!(contact.attributes["open"], json!(false));
        }
        // No tamper resource, no attribute; the contact's own field is not v2.
        let r = Resources::from_body(&json!({ "errors": [], "data": [
            { "id": "c1", "type": "contact", "tampered": true,
              "contact_report": { "state": "no_contact" } }
        ]}));
        let contact = &client.aux_devices(&r)[0];
        assert!(contact.attributes.get("tampered").is_none());
        assert_eq!(
            tampered_from_reports(&json!({ "tamper_reports": [] })),
            None
        );
    }

    /// A sensor or switch says its model, product and software, as a light
    /// does, from the device that owns it; one with no device says none.
    #[test]
    fn an_accessory_says_its_model_and_software() {
        let client = test_client();
        let r = Resources::from_body(&json!({ "errors": [], "data": [
            { "id": "d1", "type": "device", "metadata": { "name": "Hall sensor" },
              "product_data": { "model_id": "SML001", "product_name": "Hue motion sensor",
                                "software_version": "1.1.27575" },
              "services": [ { "rid": "m1", "rtype": "motion" } ] },
            { "id": "m1", "type": "motion", "owner": { "rid": "d1", "rtype": "device" },
              "enabled": true, "motion": { "motion": false, "motion_valid": true } },
            { "id": "m2", "type": "motion", "enabled": true,
              "motion": { "motion": false, "motion_valid": true } }
        ]}));
        let aux = client.aux_devices(&r);
        let owned = aux.iter().find(|a| a.resource_id == "m1").expect("m1");
        assert_eq!(owned.attributes["model_id"], json!("SML001"));
        assert_eq!(owned.attributes["product_name"], json!("Hue motion sensor"));
        assert_eq!(owned.attributes["sw_version"], json!("1.1.27575"));
        let alone = aux.iter().find(|a| a.resource_id == "m2").expect("m2");
        for key in ["model_id", "product_name", "sw_version"] {
            assert!(alone.attributes.get(key).is_none(), "{key}");
        }
    }

    /// A burst is spaced, not dropped: each command on a lane takes the next
    /// slot, ten a second for lights and one a second for rooms, and the two
    /// lanes do not wait for each other.
    #[test]
    fn commands_are_spaced_to_hues_limits() {
        let t0 = tokio::time::Instant::now();
        let mut p = Pacer::default();
        let waits: Vec<_> = (0..4).map(|_| p.reserve(Lane::Light, t0)).collect();
        assert_eq!(
            waits,
            [0, 100, 200, 300].map(Duration::from_millis).to_vec()
        );
        assert_eq!(p.reserve(Lane::Group, t0), Duration::ZERO);
        assert_eq!(p.reserve(Lane::Group, t0), Duration::from_secs(1));
        // Time passing frees the lane again.
        let later = t0 + Duration::from_secs(5);
        assert_eq!(p.reserve(Lane::Light, later), Duration::ZERO);
        assert_eq!(p.reserve(Lane::Group, later), Duration::ZERO);
    }

    /// Every clone of a bridge's client shares one pacer.
    #[test]
    fn clones_share_the_pacer() {
        let a = test_client();
        let b = a.clone();
        assert!(Arc::ptr_eq(&a.pacer, &b.pacer));
        assert!(!Arc::ptr_eq(&a.pacer, &test_client().pacer));
    }

    #[test]
    fn writes_are_paced_by_what_they_address() {
        for (path, lane) in [
            ("light/abc", Some(Lane::Light)),
            ("grouped_light/abc", Some(Lane::Group)),
            ("/clip/v2/resource/light/abc", Some(Lane::Light)),
            ("/clip/v2/resource/grouped_light/abc", Some(Lane::Group)),
            ("/api/key/lights/3/state", Some(Lane::Light)),
            ("/api/key/groups/1/action", Some(Lane::Group)),
            ("scene/abc", Some(Lane::Group)),
            ("/clip/v2/resource/smart_scene/abc", Some(Lane::Group)),
            ("/clip/v2/resource/motion/abc", None),
            ("/clip/v2/resource/light_level/abc", None),
            ("/api/key/sensors/3", None),
        ] {
            assert_eq!(Lane::of_path(path), lane, "{path}");
        }
    }

    #[test]
    fn a_busy_bridge_says_how_long_to_wait() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let with = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(RETRY_AFTER, HeaderValue::from_str(v).unwrap());
            retry_after(&h)
        };
        assert_eq!(retry_after(&HeaderMap::new()), RETRY_AFTER_DEFAULT);
        assert_eq!(with("2"), Duration::from_secs(2));
        assert_eq!(with("0.5"), Duration::from_millis(500));
        assert_eq!(with("3600"), RETRY_AFTER_MAX);
        assert_eq!(with("soon"), RETRY_AFTER_DEFAULT);
    }

    fn caps(effects_v2: bool) -> LightCaps {
        LightCaps {
            effects_v2,
            ..Default::default()
        }
    }

    /// An effect goes to effects_v2 when the light has it, with the colour
    /// and speed sent beside it as its parameters; else to the old field.
    #[test]
    fn an_effect_is_written_the_way_the_light_takes_it() {
        let candle = LightCommand {
            effect: Some("candle".into()),
            color_xy: Some((0.6, 0.35)),
            dynamic_speed: Some(0.25),
            brightness_pct: Some(50.0),
            ..Default::default()
        };
        let v2 = Value::Object(light_body(&candle, Some(&caps(true))));
        assert_eq!(
            v2["effects_v2"],
            json!({ "action": { "effect": "candle", "parameters": {
                "color": { "xy": { "x": 0.6, "y": 0.35 } }, "speed": 0.25 } } })
        );
        assert!(v2.get("effects").is_none());
        assert!(v2.get("color").is_none());
        assert!(v2.get("dynamics").is_none());
        assert_eq!(v2["dimming"], json!({ "brightness": 50.0 }));

        let v1 = Value::Object(light_body(&candle, Some(&caps(false))));
        assert_eq!(v1["effects"], json!({ "effect": "candle" }));
        assert!(v1.get("effects_v2").is_none());
        assert_eq!(v1["color"], json!({ "xy": { "x": 0.6, "y": 0.35 } }));
        assert_eq!(v1["dynamics"], json!({ "speed": 0.25 }));

        // Stopping an effect takes no parameters.
        let stop = LightCommand {
            effect: Some("no_effect".into()),
            dynamic_speed: Some(0.0),
            ..Default::default()
        };
        let v2 = Value::Object(light_body(&stop, Some(&caps(true))));
        assert_eq!(
            v2["effects_v2"],
            json!({ "action": { "effect": "no_effect" } })
        );
        assert_eq!(v2["dynamics"], json!({ "speed": 0.0 }));

        // A room never takes an effect.
        let group = Value::Object(light_body(&candle, None));
        assert!(group.get("effects").is_none() && group.get("effects_v2").is_none());
    }

    /// A lamp running an effect reports the effect's own speed, not the
    /// older dynamics' 0.
    #[test]
    fn a_running_effects_speed_is_read() {
        let client = test_client();
        let r = Resources::from_body(&json!({ "errors": [], "data": [
            { "id": "c1", "type": "light", "on": { "on": true },
              "dynamics": { "speed": 0.0, "status": "none" },
              "effects_v2": { "action": { "effect_values": ["no_effect", "candle"] },
                              "status": { "effect": "candle", "parameters": { "speed": 0.9 } } } }
        ]}));
        let lights = client.lights(&r);
        assert_eq!(lights[0].dynamic_speed, Some(0.9));
    }

    /// Reading the lights keeps what each takes on the client and its clones.
    #[test]
    fn reading_the_lights_keeps_what_each_takes() {
        let client = test_client();
        let clone = client.clone();
        let r = Resources::from_body(&json!({ "errors": [], "data": [
            { "id": "g1", "type": "light", "on": { "on": true },
              "effects_v2": { "action": { "effect_values": ["no_effect", "candle"] },
                              "status": { "effect": "no_effect" } },
              "gradient": { "points": [], "points_capable": 5 },
              "signaling": { "signal_values": ["no_signal", "on_off"] } },
            { "id": "w1", "type": "light", "on": { "on": true },
              "effects": { "effect_values": ["no_effect", "candle"], "status": "no_effect" } }
        ]}));
        client.lights(&r);
        let g = clone.light_caps_of("g1").expect("g1 is known");
        assert!(g.effects_v2);
        assert_eq!(g.gradient_points_capable, Some(5));
        assert_eq!(g.signal_values, ["no_signal", "on_off"]);
        let w = clone.light_caps_of("w1").expect("w1 is known");
        assert!(!w.effects_v2);
        assert_eq!(w.gradient_points_capable, None);
    }

    /// A gradient of the wrong size, or a flash the light does not do, is
    /// refused in words before it is sent.
    #[test]
    fn a_light_refuses_what_it_cannot_show() {
        let light = LightCaps {
            gradient_points_capable: Some(5),
            signal_values: vec!["no_signal".into(), "on_off".into()],
            ..Default::default()
        };
        let gradient = |n: usize| LightCommand {
            gradient_points: Some(vec![(0.3, 0.3); n]),
            ..Default::default()
        };
        assert_eq!(light.refusal(&gradient(2)), None);
        assert_eq!(light.refusal(&gradient(5)), None);
        assert!(light.refusal(&gradient(1)).unwrap().contains("2 to 5"));
        assert!(light.refusal(&gradient(6)).unwrap().contains("not 6"));

        let signal = |kind: &str| LightCommand {
            signal: Some(crate::hue::models::Signal {
                kind: kind.into(),
                duration_ms: 1000,
                colors: vec![],
            }),
            ..Default::default()
        };
        assert_eq!(light.refusal(&signal("on_off")), None);
        assert!(light.refusal(&signal("alternating")).is_some());
        // Nothing known about a light, nothing refused here.
        assert_eq!(LightCaps::default().refusal(&gradient(9)), None);
    }
}
