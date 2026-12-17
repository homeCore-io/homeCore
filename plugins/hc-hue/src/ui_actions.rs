//! The plugin's quick actions, for its own page: rooms and zones to list,
//! bridges to find, and pairing that runs on its own while the page watches.
//!
//! Pairing here is not the streaming `pair_bridge` action. A screen can start
//! an action but not follow one's stream, so `pair_start` returns at once,
//! the waiting for the link button happens in the background, and the page
//! asks `pair_status` once a second. The generic action list keeps the
//! streaming one.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tracing::{debug, info, warn};

use crate::hue::api::HueApiClient;
use crate::hue::discovery;
use crate::hue::models::BridgeTarget;
use crate::pairing::{PairingHandle, TargetResolution};

/// How long a pairing waits for the link button.
const PAIR_WINDOW: Duration = Duration::from_secs(90);

/// Every bridge's rooms and zones, as of its last refresh.
static ROOMS: LazyLock<Mutex<Vec<Value>>> = LazyLock::new(|| Mutex::new(Vec::new()));

struct Pairing {
    state: &'static str,
    target: Option<BridgeTarget>,
    /// When the wait for the link button began: the start of its
    /// [`PAIR_WINDOW`], set once the bridge is found, not when asked.
    started: Option<Instant>,
    error: Option<String>,
    /// Bumped by each start and by cancel; a worker that finds it changed stops.
    run: u64,
    /// The bridge gave its key and it is being saved: too late to cancel.
    saving: bool,
}

static PAIRING: LazyLock<Mutex<Pairing>> = LazyLock::new(|| Mutex::new(Pairing::new()));

/// A bridge was removed: a pairing of it from the plugin page stops too
/// (pressed after, its key brought the bridge back). Too late once its key
/// is being saved.
pub(crate) fn cancel_pairing_of(bridge_id: &str) {
    let mut p = PAIRING.lock().unwrap_or_else(|e| e.into_inner());
    if p.target
        .as_ref()
        .is_some_and(|t| t.bridge_id.eq_ignore_ascii_case(bridge_id))
    {
        p.cancel();
    }
}

impl Pairing {
    const fn new() -> Self {
        Pairing {
            state: "idle",
            target: None,
            started: None,
            error: None,
            run: 0,
            saving: false,
        }
    }

    /// Stop the pairing under way, unless its key is already being saved:
    /// then it finishes, and says so.
    fn cancel(&mut self) {
        if self.saving {
            return;
        }
        self.run += 1;
        if self.state == "waiting" || self.state == "looking" {
            self.state = "canceled";
        }
    }

    /// The bridge has given run `run` its key: keep it only if that run was
    /// not canceled (or replaced) while the request was out, and from here
    /// on it cannot be.
    fn claim_key(&mut self, run: u64) -> bool {
        if self.run != run {
            return false;
        }
        self.saving = true;
        true
    }

    /// Whole seconds of the link-button window left at `now`.
    fn seconds_left(&self, now: Instant) -> u64 {
        if self.state != "waiting" {
            return 0;
        }
        self.started
            .map(|s| {
                PAIR_WINDOW
                    .saturating_sub(now.saturating_duration_since(s))
                    .as_secs()
            })
            .unwrap_or(0)
    }
}

pub fn set_rooms(rooms: Vec<Value>) {
    if let Ok(mut r) = ROOMS.lock() {
        *r = rooms;
    }
}

/// Answer one of these actions, or `None` when `action` is not one of them.
pub async fn run(
    action: &str,
    params: &Value,
    handle: &PairingHandle,
    rt: &tokio::runtime::Handle,
) -> Option<Value> {
    Some(match action {
        "rooms" => json!({ "rooms": ROOMS.lock().map(|r| r.clone()).unwrap_or_default() }),
        "find_bridges" => find_bridges(handle).await,
        "pair_start" => pair_start(params, handle, rt),
        "pair_status" => status(),
        "set_bridge_address" => set_address(params, handle).await,
        "pair_cancel" => {
            if let Ok(mut p) = PAIRING.lock() {
                p.cancel();
            }
            status()
        }
        _ => return None,
    })
}

/// Said when the page looks for bridges with looking turned off: an empty
/// list read as "none here".
const LOOKING_OFF: &str = "Looking for bridges is turned off in the plugin's settings (discovery_enabled). Add the bridge by its address instead.";

async fn find_bridges(handle: &PairingHandle) -> Value {
    let cfg = handle.config().await;
    if !cfg.hue.discovery_enabled {
        return json!({ "status": "error", "error": LOOKING_OFF });
    }
    match discovery::discover_bridges(&cfg.hue).await {
        Ok(found) => {
            let learned = handle.learned();
            json!({ "bridges": found.iter().map(|b| json!({
                "bridge_id": b.bridge_id,
                "host": b.host,
                "name": b.name,
                "paired": crate::pairing::is_already_configured(&cfg, &learned, b),
            })).collect::<Vec<_>>() })
        }
        Err(e) => json!({ "status": "error", "error": format!("Could not look for bridges: {e}") }),
    }
}

fn pair_start(params: &Value, handle: &PairingHandle, rt: &tokio::runtime::Handle) -> Value {
    let text = |k: &str| {
        params
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (host, bridge_id, name) = (text("host"), text("bridge_id"), text("name"));
    if host.is_none() && bridge_id.is_none() {
        return json!({ "status": "error", "error": "Say which bridge: its bridge_id or its host." });
    }
    let run = {
        let Ok(mut p) = PAIRING.lock() else {
            return json!({ "status": "error", "error": "pairing state unavailable" });
        };
        if p.saving {
            return json!({ "status": "error", "error": "A bridge is being added; try again in a moment." });
        }
        p.run += 1;
        p.state = "looking";
        p.target = None;
        p.started = None;
        p.error = None;
        p.run
    };
    let handle = handle.clone();
    rt.spawn(async move {
        let outcome = pair(&handle, host, bridge_id, name, run).await;
        if let Ok(mut p) = PAIRING.lock() {
            if p.run != run {
                return;
            }
            p.saving = false;
            match outcome {
                Ok(()) => p.state = "paired",
                Err(e) => {
                    p.state = "failed";
                    p.error = Some(e);
                }
            }
        }
    });
    status()
}

async fn pair(
    handle: &PairingHandle,
    host: Option<String>,
    bridge_id: Option<String>,
    name: Option<String>,
    run: u64,
) -> Result<(), String> {
    let target = match (host, bridge_id) {
        (Some(host), _) => {
            match crate::pairing::resolve_target(handle, Some(host), name.clone()).await {
                Ok(TargetResolution::Found(t)) => t,
                Ok(_) => return Err("No Hue bridge answered at that address.".into()),
                Err(e) => return Err(format!("No Hue bridge answered at that address ({e}).")),
            }
        }
        (None, Some(id)) => {
            let cfg = handle.config().await;
            if !cfg.hue.discovery_enabled {
                return Err(LOOKING_OFF.into());
            }
            let found = discovery::discover_bridges(&cfg.hue)
                .await
                .map_err(|e| format!("Could not look for bridges: {e}"))?;
            let b = found
                .into_iter()
                .find(|b| b.bridge_id.eq_ignore_ascii_case(&id))
                .ok_or_else(|| "That bridge is no longer on the network.".to_string())?;
            BridgeTarget {
                name: name.unwrap_or(b.name),
                bridge_id: b.bridge_id,
                host: b.host,
                app_key: None,
                verify_tls: true,
                allow_self_signed: true,
            }
        }
        (None, None) => unreachable!("checked by pair_start"),
    };
    if let Ok(mut p) = PAIRING.lock() {
        if p.run != run {
            return Err("canceled".into());
        }
        p.state = "waiting";
        p.target = Some(target.clone());
        // The window starts now, after the looking, so what the page counts
        // down is the time actually left to press the button.
        p.started = Some(Instant::now());
    }
    info!(bridge_id = %target.bridge_id, host = %target.host, "Pairing with Hue bridge {} at {}: waiting up to {} s for its link button to be pressed", target.bridge_id, target.host, PAIR_WINDOW.as_secs());

    let api = HueApiClient::new(target.clone());
    let deadline = PAIRING
        .lock()
        .ok()
        .and_then(|p| p.started)
        .unwrap_or_else(Instant::now)
        + PAIR_WINDOW;
    let app_key = loop {
        if PAIRING.lock().map(|p| p.run != run).unwrap_or(true) {
            return Err("canceled".into());
        }
        match api.pair_bridge("homecore#hc_hue").await {
            Ok(key) => break key,
            Err(e) if e.to_string().contains("link button not pressed") => {}
            // A request that got no answer (a dropped packet, a busy bridge)
            // is asked again until the window ends, not taken as a no.
            Err(e) if e.to_string().contains("request failed") => {
                debug!(error = %e, "A pairing request got no answer; asking again");
            }
            Err(e) => return Err(format!("The bridge said no: {e}")),
        }
        if Instant::now() >= deadline {
            return Err("Nobody pressed the button in time.".into());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };

    // A cancel can land while the request that brought the key was out.
    // The key is then dropped, not saved: the page already says canceled.
    if !PAIRING.lock().is_ok_and(|mut p| p.claim_key(run)) {
        info!(bridge_id = %target.bridge_id, "Pairing with Hue bridge {} was canceled on the plugin's page as the key arrived; the key is not kept", target.bridge_id);
        return Err("canceled".into());
    }

    let mut paired = target.clone();
    paired.app_key = Some(app_key.clone());
    let saved = crate::pairing::persist_app_key(handle, &target, &app_key).await;
    // Used now either way; a key not saved is said, not shown as "paired":
    // the bridge came back unpaired after a restart with nothing to say why.
    handle.add_bridge(paired).await;
    if let Err(e) = saved {
        warn!(bridge_id = %target.bridge_id, host = %target.host, error = %e, "Paired Hue bridge {} at {}, but homeCore could not save its key: {e:#}. It runs now, but needs pairing again after the plugin restarts", target.bridge_id, target.host);
        return Err(format!(
            "Paired, but homeCore could not save the bridge's key ({e:#}), so it needs pairing again after the plugin restarts."
        ));
    }
    Ok(())
}

/// Move a bridge to a new address — after checking the address answers as
/// that same bridge, so a typo cannot point it at a stranger. The plugin
/// connects there when it restarts, which the page asks for next.
async fn set_address(params: &Value, handle: &PairingHandle) -> Value {
    let get = |k: &str| {
        params
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
    };
    let (bridge_id, host) = (get("bridge_id"), get("host"));
    if bridge_id.is_empty() || host.is_empty() {
        return json!({ "status": "error", "error": "Say which bridge and its new address." });
    }
    let probe = HueApiClient::new(BridgeTarget {
        name: String::new(),
        bridge_id: String::new(),
        host: host.to_string(),
        app_key: None,
        verify_tls: false,
        allow_self_signed: true,
    });
    // Within the page's wait: an address where nothing answers (nor refuses)
    // took two 8 s tries, and the page gave up before it heard why.
    let answered = match tokio::time::timeout(Duration::from_secs(6), probe.fetch_bridge_summary())
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer")))
    {
        Ok(summary) => summary
            .get("bridge_config")
            .and_then(|c| c.get("bridgeid"))
            .and_then(Value::as_str)
            .map(str::to_string),
        Err(_) => None,
    };
    match answered {
        None => json!({ "status": "error", "error": format!("No Hue bridge answered at {host}.") }),
        Some(id) if !id.eq_ignore_ascii_case(bridge_id) => json!({
            "status": "error",
            "error": format!("{host} answers as a different bridge ({id})."),
        }),
        Some(_) => match handle.set_address(bridge_id, host).await {
            Ok(()) => json!({ "status": "ok", "restart": true }),
            Err(e) => json!({ "status": "error", "error": format!("{e:#}") }),
        },
    }
}

fn status() -> Value {
    let Ok(p) = PAIRING.lock() else {
        return json!({ "state": "idle" });
    };
    json!({
        "state": p.state,
        "bridge_id": p.target.as_ref().map(|t| t.bridge_id.clone()),
        "host": p.target.as_ref().map(|t| t.host.clone()),
        "name": p.target.as_ref().map(|t| t.name.clone()),
        "seconds_left": p.seconds_left(Instant::now()),
        "error": p.error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The page's bar counts the link-button window from when the wait
    /// began, not from when pairing was asked for.
    #[test]
    fn seconds_left_counts_from_the_wait_not_the_ask() {
        let mut p = Pairing::new();
        let t0 = Instant::now();
        p.state = "looking";
        assert_eq!(p.seconds_left(t0 + Duration::from_secs(20)), 0);
        // Discovery took 20 s; the window starts when waiting does.
        p.state = "waiting";
        p.started = Some(t0 + Duration::from_secs(20));
        assert_eq!(p.seconds_left(t0 + Duration::from_secs(20)), 90);
        assert_eq!(p.seconds_left(t0 + Duration::from_secs(50)), 60);
        assert_eq!(p.seconds_left(t0 + Duration::from_secs(200)), 0);
    }

    /// A cancel while the key request is out wins: the key is not kept. One
    /// that lands after the key is claimed is too late and changes nothing.
    #[test]
    fn a_cancel_during_the_key_request_drops_the_key() {
        let mut p = Pairing::new();
        p.run = 7;
        p.state = "waiting";
        p.cancel();
        assert_eq!(p.state, "canceled");
        assert!(!p.claim_key(7), "a canceled run kept its key");
        assert!(!p.saving);

        let mut p = Pairing::new();
        p.run = 7;
        p.state = "waiting";
        assert!(p.claim_key(7));
        p.cancel();
        assert_eq!((p.run, p.state), (7, "waiting"));
    }
}
