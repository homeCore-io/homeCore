//! Ecosystem profile deserialization.
//!
//! Mirrors the TOML structure of `config/profiles/examples/*.toml`.
//! Each profile file contains one `[ecosystem]` block with nested
//! `[[ecosystem.state_topics]]`, `[[ecosystem.availability_topics]]`,
//! and `[[ecosystem.cmd_topics]]` arrays.

use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Top-level file wrapper
// ---------------------------------------------------------------------------

/// Root of a profile TOML file.
#[derive(Debug, Deserialize)]
pub struct ProfileFile {
    pub ecosystem: EcosystemProfile,
}

// ---------------------------------------------------------------------------
// Ecosystem profile
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct EcosystemProfile {
    /// Unique name, e.g. "zigbee2mqtt".
    pub name: String,
    pub description: Option<String>,
    /// The instance its devices are in: a device is `<instance>.<local id>`
    /// and its topics `homecore/devices/<instance>/<local id>/…`, like a
    /// plugin's. `a-z 0-9 -`, starting with a letter; not `core`. Defaults to
    /// `name`. See [`EcosystemProfile::instance`].
    #[serde(default)]
    pub instance: Option<String>,
    /// Gone: device ids carry the profile's instance now. A profile that still
    /// sets it is refused, saying what to change (see
    /// [`crate::loader::load_profile_str`]).
    #[serde(default)]
    pub prefix: Option<String>,

    #[serde(default)]
    pub state_topics: Vec<StateTopicConfig>,
    #[serde(default)]
    pub availability_topics: Vec<AvailabilityTopicConfig>,
    #[serde(default)]
    pub cmd_topics: Vec<CmdTopicConfig>,
    /// What individual devices are, keyed by local id (`hall_dimmer` for
    /// `tasmota.hall_dimmer`). Overrides a state topic's `device_type` and
    /// `name` for that one device.
    #[serde(default)]
    pub devices: HashMap<String, DeviceConfig>,
}

// ---------------------------------------------------------------------------
// One device
// ---------------------------------------------------------------------------

/// What one device is: its type, which gives it a schema from the device type
/// catalog, and the name homeCore shows for it.
#[derive(Debug, Deserialize, serde::Serialize, Clone, Default, PartialEq, Eq)]
pub struct DeviceConfig {
    pub device_type: Option<String>,
    pub name: Option<String>,
}

// ---------------------------------------------------------------------------
// State topic
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct StateTopicConfig {
    /// MQTT topic pattern with `{var}` captures.
    pub pattern: String,
    /// The device's local id, as a template with `{var}` substitution from the
    /// topic captures (`{device}_relay{relay}`); the device is
    /// `<instance>.<local id>`. Defaults to the `device` capture (else
    /// `nodeId`, else the first).
    pub device_id: Option<String>,
    /// For scalar payloads: wrap the value under this attribute name.
    /// e.g. `attribute = "on"` turns `"1"` into `{"on": "1"}` before coercion.
    pub attribute: Option<String>,
    /// Rename ecosystem attribute keys → homeCore canonical names.
    /// Also supports dot-notation source keys for nested JSON fields:
    /// `"aenergy.total" = "energy_kwh"`.
    #[serde(default)]
    pub field_map: HashMap<String, String>,
    /// Coercions keyed by homeCore attribute name (after renaming).
    #[serde(default)]
    pub coerce: HashMap<String, String>,
    /// Auto-detect scalar type (string → bool/int/float).
    #[serde(default)]
    pub coerce_scalar: bool,
    /// Whether a reading merges into what the device already reports (the
    /// default) or, `false`, replaces it whole: for a JSON topic that carries
    /// the device's entire state, so keys it leaves out are dropped.
    pub partial: Option<bool>,
    /// Map raw scalar string → typed output value. Applied when `attribute` is set,
    /// after `coerce_scalar` and `coerce`. The lookup key is the stringified coerced
    /// value (e.g. integer 1 → key "1").
    #[serde(default)]
    pub value_map: HashMap<String, Value>,
    /// Optional Rhai function name for fully custom payload transformation.
    pub transform: Option<String>,
    /// What the devices on this topic are, e.g. `"switch"`. A device with a
    /// type is registered with it and gets that type's schema from the
    /// device type catalog, so the app can show its controls.
    pub device_type: Option<String>,
    /// The name homeCore shows for a new device, with `{var}` substitution
    /// from the topic captures. Defaults to the device ID.
    pub name: Option<String>,
}

// ---------------------------------------------------------------------------
// Availability topic
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Clone)]
pub struct AvailabilityTopicConfig {
    /// MQTT topic pattern.
    pub pattern: String,
    /// If set, extract this key from a JSON payload before value_map lookup.
    pub json_field: Option<String>,
    /// Payload format hint: "raw_bool" | "raw_string".
    /// raw_bool  — payload bytes are literally `true` or `false`.
    /// raw_string — payload is a plain string matched against value_map.
    pub payload: Option<String>,
    /// Map raw string/bool values to homeCore `available: bool`.
    #[serde(default)]
    pub value_map: HashMap<String, bool>,
}

// ---------------------------------------------------------------------------
// Command topic
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CmdTopicConfig {
    /// homeCore cmd topic pattern to match (source side), in the profile's
    /// branch: `homecore/devices/<instance>/{device}/cmd`.
    pub source: String,
    /// Native device command topic template (target side).
    pub target: Option<String>,
    /// Extract only this attribute from the homeCore JSON cmd payload,
    /// publishing just its scalar value (rather than the full JSON object).
    pub attribute: Option<String>,
    /// Rename homeCore canonical attribute names → ecosystem keys.
    #[serde(default)]
    pub field_map: HashMap<String, String>,
    /// Coercions applied after renaming, keyed by ecosystem key.
    #[serde(default)]
    pub coerce: HashMap<String, String>,
    /// For Shelly Gen2 RPC: the JSON-RPC method name.
    pub rpc_method: Option<String>,
    /// For Shelly Gen2 RPC: the component `id` parameter.
    pub rpc_id: Option<u32>,
    /// Optional Rhai function for custom cmd payload transformation.
    pub transform: Option<String>,
}

impl EcosystemProfile {
    /// The instance its devices are in: `instance`, else `name`.
    pub fn instance(&self) -> &str {
        self.instance.as_deref().unwrap_or(&self.name)
    }
}
