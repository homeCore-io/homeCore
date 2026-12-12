//! Virtual "gateway" device — the Ecowitt console itself, modeled as a
//! single homeCore device whose attributes mirror the gateway's settings
//! and metadata pages.
//!
//! There is one gateway device per plugin instance (and one plugin
//! instance per console). A background task periodically polls the
//! gateway's `/get_*` cgi-bin endpoints and republishes the merged
//! state under a stable, MAC-derived hc_id so the homeCore device
//! page renders gateway info as attributes the same way it does for
//! sensors.

use anyhow::Result;
use plugin_sdk_rs::DevicePublisher;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::{fetch_custom_server, http_get_json, GwDialect};

/// Registration record for the virtual gateway. Cached so the poller
/// doesn't re-register on every cycle, and so the hc_id (which is
/// MAC-derived) survives even if the gateway's IP changes.
#[allow(dead_code)] // fields are diagnostic; reserved for future refresh-trigger wiring
#[derive(Debug, Clone)]
pub struct GatewayDevice {
    pub hc_id: String,
    pub mac: String,
    /// The attribute names the published schema covers, so it is republished
    /// when the set changes and not on every poll. Same rule the sensor
    /// registry follows.
    pub published_attrs: Vec<String>,
    /// Said offline after a refresh failed; said online again at the next
    /// that works.
    pub offline: bool,
}

pub type GatewayDeviceState = Arc<Mutex<Option<GatewayDevice>>>;

/// Build the empty cell the poller writes its registration into.
pub fn new_state() -> GatewayDeviceState {
    Arc::new(Mutex::new(None))
}

/// The MAC of this plugin's gateway, once it has been seen.
pub async fn known_mac(state: &GatewayDeviceState) -> Option<String> {
    state.lock().await.as_ref().map(|d| d.mac.clone())
}

/// A different console answers at the address this plugin's gateway had —
/// a DHCP lease that moved, or an address another console now holds. It
/// used to be taken as this plugin's gateway: a second gateway device
/// appeared and the first went stale, still shown online.
#[derive(Debug)]
pub struct OtherGateway {
    pub ip: String,
    pub found: String,
    pub known: String,
}

impl std::fmt::Display for OtherGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a different gateway (MAC {}) answers at {}; this plugin's gateway is {}",
            self.found, self.ip, self.known
        )
    }
}

impl std::error::Error for OtherGateway {}

/// The gateway's MAC at `ip`: `/get_device_info`'s `sta_mac` (GW2000),
/// else `/get_network_info`'s `mac` (GW1100), else `/get_device_info`'s
/// `mac`. With `/get_network_info`'s answer, for reuse.
async fn mac_and_info(ip: &str) -> Result<(String, Value, Option<Value>)> {
    let device_info = http_get_json(&format!("http://{ip}/get_device_info")).await?;
    let network_info = match http_get_json(&format!("http://{ip}/get_network_info")).await {
        Ok(v) => Some(v),
        Err(e) => {
            debug!(ip, error = %e, "No /get_network_info");
            None
        }
    };
    let mac = device_info
        .get("sta_mac")
        .and_then(Value::as_str)
        .or_else(|| {
            network_info
                .as_ref()
                .and_then(|v| v.get("mac"))
                .and_then(Value::as_str)
        })
        .or_else(|| device_info.get("mac").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_default();
    if mac.is_empty() {
        anyhow::bail!("no MAC in /get_device_info or /get_network_info; cannot key gateway device");
    }
    Ok((mac, device_info, network_info))
}

/// The gateway's MAC at `ip`, normalised (`7c87cebe93c4`).
pub async fn mac_at(ip: &str) -> Result<String> {
    Ok(normalize_mac(&mac_and_info(ip).await?.0))
}

/// Whether two MACs, written any way, are the same.
pub fn same_mac(a: &str, b: &str) -> bool {
    let (a, b) = (normalize_mac(a), normalize_mac(b));
    !a.is_empty() && a == b
}

/// Say the gateway offline after a refresh failed, once.
pub async fn mark_offline(publisher: &DevicePublisher, state: &GatewayDeviceState) {
    let hc_id = {
        let mut g = state.lock().await;
        match g.as_mut() {
            Some(dev) if !dev.offline => {
                dev.offline = true;
                dev.hc_id.clone()
            }
            _ => return,
        }
    };
    if let Err(e) = publisher.publish_availability(&hc_id, false).await {
        warn!(hc_id, error = %e, "Failed to say the gateway is offline");
        if let Some(dev) = state.lock().await.as_mut() {
            dev.offline = false;
        }
    }
}

/// Drive one refresh cycle: pull /get_device_info, /get_version,
/// /get_units_info, /get_network_info, and the customserver settings;
/// flatten them into a single attributes-friendly state map; register
/// the virtual device on first sight; publish state.
///
/// Errors from individual endpoints are logged and the cycle continues
/// with whatever data did come back — partial gateways (older firmware
/// missing some endpoints) still get a meaningful device record.
pub async fn refresh(
    publisher: &DevicePublisher,
    old_prefix: &str,
    plugin_id: &str,
    ip: &str,
    password: &str,
    state: &GatewayDeviceState,
) -> Result<()> {
    // /get_device_info is the cheapest "is this even a gateway" probe.
    // GW2000 firmware embeds `sta_mac` here; GW1100 doesn't, so we
    // fall back to `/get_network_info` which exposes `mac` on every
    // firmware rev we've seen. If both fail we abandon the cycle —
    // the rest of the endpoints would just pile up errors against
    // an unreachable host.
    // Network info is fetched up front — both for the MAC fallback and for
    // the network.* attributes below.
    let (mac, device_info, network_info) = mac_and_info(ip).await?;
    // This plugin's gateway is the one it first saw, by MAC: a different
    // console at the same address is not it.
    if let Some(known) = known_mac(state).await {
        if !same_mac(&known, &mac) {
            return Err(OtherGateway {
                ip: ip.to_string(),
                found: mac,
                known,
            }
            .into());
        }
    }
    let local = gateway_local_id(&mac)
        .ok_or_else(|| anyhow::anyhow!("gateway MAC {mac:?} makes no device id"))?;
    let hc_id = publisher.device_id(&local)?;
    // TRANSITION(plugin-identity): the id the gateway had before ids carried
    // the instance (`{device_prefix}_gw_<mac>`); core moves it to this one.
    let previous = crate::registry::previous_id(old_prefix, &local);

    // First-cycle: register the device. We use device_type "gateway"
    // — same string the wider homeCore catalog uses for hubs/bridges.
    // The friendly name comes from the firmware's curr_msg / version
    // string when available, falling back to "Ecowitt Gateway".
    {
        let mut g = state.lock().await;
        if g.is_none() {
            let name = derive_gateway_name(&device_info);
            if let Err(e) = publisher
                .register_device_detailed(
                    &hc_id,
                    &name,
                    Some("gateway"),
                    None,
                    None,
                    Some(&plugin_sdk_rs::DeviceHardware::new().previously(&previous)),
                )
                .await
            {
                warn!(hc_id = %hc_id, error = %e, "register gateway device failed");
                return Err(e);
            }
            info!(plugin_id = %plugin_id, hc_id = %hc_id, mac = %mac, "Registered virtual gateway device");
            *g = Some(GatewayDevice {
                hc_id: hc_id.clone(),
                mac: mac.clone(),
                published_attrs: Vec::new(),
                // Said online below, with the first state.
                offline: true,
            });
        }
    }

    // Build the attributes map. Order is fixed so the device page
    // renders predictably across refreshes.
    let mut attrs: Map<String, Value> = Map::new();
    // Filled from /get_version below, then sent with the registration rather
    // than only as attributes — a model and a firmware are what the thing is,
    // not something it is currently doing.
    // TRANSITION(plugin-identity): previously(), as on the first registration.
    let mut hardware = plugin_sdk_rs::DeviceHardware::new().previously(&previous);
    attrs.insert("ip".into(), json!(ip));
    attrs.insert("mac".into(), json!(mac));
    if let Some(v) = device_info.get("date").and_then(Value::as_str) {
        attrs.insert("gateway_time".into(), json!(v));
    }
    if let Some(v) = device_info.get("tz_name").and_then(Value::as_str) {
        attrs.insert("timezone".into(), json!(v));
    }
    if let Some(v) = device_info
        .get("ntp_server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        attrs.insert("ntp_server".into(), json!(v));
    }

    // /get_version: model + firmware, plus an "update available" flag.
    //
    // This is where the gateway's identity lives — **not** /get_device_info,
    // which despite the name returns timezone, RF and upgrade settings and no
    // model at all. Verified against a GW1100B on 2026-08-10:
    //
    //     /get_version     {"version":"Version: GW1100B_V2.4.5","platform":"ecowitt",…}
    //     /get_device_info {"sensorType":"1","tz_name":"America/New_York",…}
    //
    // `derive_gateway_name` reads `model` from /get_device_info and therefore
    // never finds one; the gateway is always named "Ecowitt Gateway".
    let version_url = format!("http://{ip}/get_version");
    if let Ok(v) = http_get_json(&version_url).await {
        if let Some(s) = v.get("version").and_then(Value::as_str) {
            let full = s.replace("Version: ", "");
            // "GW1100B_V2.4.5" is model and firmware in one string. The
            // attribute used to carry the whole thing under the name
            // `firmware`, which made every gateway's firmware look unique to
            // its model.
            match full.split_once('_') {
                Some((model, firmware)) => {
                    attrs.insert("model".into(), json!(model));
                    attrs.insert("firmware".into(), json!(firmware));
                    hardware = hardware.model(model).sw_version(firmware);
                }
                None => {
                    attrs.insert("firmware".into(), json!(full.clone()));
                    hardware = hardware.sw_version(full);
                }
            }
        }
        if let Some(s) = v.get("platform").and_then(Value::as_str) {
            attrs.insert("platform".into(), json!(s));
            // "ecowitt" — the vendor, in the vendor's own lowercase.
            if !s.trim().is_empty() {
                hardware = hardware.manufacturer("Ecowitt");
            }
        }
        if let Some(s) = v.get("newVersion").and_then(Value::as_str) {
            attrs.insert("update_available".into(), json!(s == "1"));
        }
    }

    // /get_units_info: numeric codes for the gateway's display units.
    // The codes are firmware-defined; we publish the raw numbers under
    // `units.*` and let the UI present them as-is. Mapping to friendly
    // labels is a follow-up — guessing wrong would be worse than
    // leaving them numeric.
    let units_url = format!("http://{ip}/get_units_info");
    if let Ok(v) = http_get_json(&units_url).await {
        for k in ["temperature", "pressure", "wind", "rain", "light"] {
            if let Some(s) = v.get(k).and_then(Value::as_str) {
                attrs.insert(format!("units.{k}"), json!(s));
            }
        }
    }

    // /get_network_info: WiFi station info (already fetched above for
    // MAC fallback; reuse it). wifi_pwd is base64-encoded on this
    // firmware and would leak the user's WiFi password into homeCore
    // state — drop it. Everything else is safe to surface.
    if let Some(v) = network_info.as_ref() {
        for (src, dst) in [
            ("ssid", "network.ssid"),
            ("wifi_ip", "network.ip"),
            ("wifi_mask", "network.netmask"),
            ("wifi_gateway", "network.gateway"),
            ("wifi_DNS", "network.dns"),
        ] {
            if let Some(s) = v.get(src).and_then(Value::as_str) {
                attrs.insert(dst.into(), json!(s));
            }
        }
    }

    // Customserver settings — dialect-aware fetch already normalizes
    // GW1100 vs GW2000 schema differences, so we get the same field
    // names regardless of firmware.
    if let Ok((dialect, normalized, _raw)) = fetch_custom_server(ip, password).await {
        attrs.insert(
            "customserver.dialect".into(),
            json!(match dialect {
                GwDialect::Modern => "customserver",
                GwDialect::Ws => "ws_settings",
            }),
        );
        for k in ["protocol", "enable", "server", "path", "port", "interval"] {
            if let Some(val) = normalized.get(k) {
                attrs.insert(format!("customserver.{k}"), val.clone());
            }
        }
    }

    // Re-register with what /get_version said the gateway is. The first
    // registration above happens before that fetch, so this is the earliest
    // the model exists; absent fields leave what core holds alone, which makes
    // repeating it every cycle idempotent rather than chatty.
    if let Err(e) = publisher
        .register_device_detailed(
            &hc_id,
            &derive_gateway_name(&device_info),
            Some("gateway"),
            None,
            None,
            Some(&hardware),
        )
        .await
    {
        warn!(hc_id = %hc_id, error = %e, "gateway identity re-register failed");
    }

    // The sensors have described themselves since the registry was written;
    // the gateway never did, so its ip, model, firmware and timezone arrived
    // as attributes no client could label or categorise.
    let mut names: Vec<String> = attrs.keys().cloned().collect();
    names.sort();
    let describe_now = {
        let mut g = state.lock().await;
        match g.as_mut() {
            Some(dev) if dev.published_attrs != names => {
                dev.published_attrs = names;
                true
            }
            _ => false,
        }
    };
    if describe_now {
        let value = Value::Object(attrs.clone());
        if let Err(e) = crate::schema::publish(publisher, &hc_id, &value).await {
            warn!(hc_id = %hc_id, error = %e, "Failed to publish gateway schema");
        }
    }

    publisher
        .publish_state(&hc_id, &Value::Object(attrs))
        .await?;
    // Online at the first refresh, and again after one that failed.
    let back = state.lock().await.as_ref().is_some_and(|d| d.offline);
    if back {
        publisher.publish_availability(&hc_id, true).await?;
        if let Some(dev) = state.lock().await.as_mut() {
            dev.offline = false;
        }
    }
    debug!(hc_id = %hc_id, "gateway state refreshed");
    Ok(())
}

/// The gateway's local id: `gw_` and its MAC, lower-case hex without
/// separators (`gw_7c87cebe93c4`).
pub fn gateway_local_id(mac: &str) -> Option<String> {
    let mac = normalize_mac(mac);
    if mac.is_empty() {
        return None;
    }
    plugin_sdk_rs::local_id(&["gw", &mac])
}

fn normalize_mac(mac: &str) -> String {
    mac.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn derive_gateway_name(device_info: &Value) -> String {
    // curr_msg looks like "Current version:V2.4.5\r\n- ...". We don't
    // get the model from /get_device_info directly, so fall back to a
    // generic name; /get_version refines it on the next attribute push.
    if let Some(s) = device_info.get("model").and_then(Value::as_str) {
        return s.to_string();
    }
    "Ecowitt Gateway".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The house's gateway: `ecowitt_gw_7c87cebe93c4` becomes
    /// `ecowitt.gw_7c87cebe93c4`, whichever way the firmware writes the MAC.
    #[test]
    fn gateway_ids_from_the_mac() {
        let publisher = DevicePublisher::test_instance("plugin.ecowitt");
        for mac in ["7C:87:CE:BE:93:C4", "7c87cebe93c4", "7c-87-ce-be-93-c4"] {
            let local = gateway_local_id(mac).unwrap();
            assert_eq!(local, "gw_7c87cebe93c4");
            assert_eq!(
                publisher.device_id(&local).unwrap(),
                "ecowitt.gw_7c87cebe93c4"
            );
            assert_eq!(
                crate::registry::previous_id("ecowitt", &local),
                "ecowitt_gw_7c87cebe93c4"
            );
        }
        assert_eq!(gateway_local_id(""), None);
    }
}
