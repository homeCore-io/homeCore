use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::hue::models::{BridgeTarget, DiscoveredBridge};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HuePluginConfig {
    #[serde(default)]
    pub homecore: HomecoreConfig,
    #[serde(default)]
    pub hue: HueConfig,
    #[serde(default)]
    pub logging: plugin_sdk_rs::logging::LoggingConfig,
    #[serde(default)]
    pub bridges: Vec<BridgeConfig>,
}

/// JSON Schema of the operator config, published to core on the capability
/// manifest so the config editor can render a typed form. `None` when built
/// without the `schema` feature.
#[cfg(feature = "schema")]
pub fn config_schema() -> Option<serde_json::Value> {
    serde_json::to_value(schemars::schema_for!(HuePluginConfig)).ok()
}

#[cfg(not(feature = "schema"))]
pub fn config_schema() -> Option<serde_json::Value> {
    None
}

/// The plugin's own **config descriptor** — how this configuration should be
/// presented, which a JSON Schema cannot express: units, conditionals, enums as
/// segmented pickers, and prose.
///
/// Published on the capability manifest; core serves it at
/// `GET /plugins/{id}/config/descriptor` and the editor renders it directly.
///
/// Coverage note (phase 6): every `HuePluginConfig` key is represented here.
/// Bridges are *paired* through the `pair_bridge` action and their learned
/// app_keys live in core's learned state, not this file — so the Bridges
/// section is a manual/static escape hatch plus a pointer to the action, not
/// the primary path. `homecore.plugin_id` is deliberately omitted: it is
/// bootstrap identity fixed at install, not an operator setting.
pub fn config_descriptor() -> serde_json::Value {
    use plugin_sdk_rs::config_descriptor::{Cond, Descriptor, Field, Section};

    let discovery_on = || Cond::truthy("hue.discovery_enabled");
    let eventstream_on = || Cond::truthy("hue.eventstream_enabled");

    Descriptor::new(PACKAGE)
        .title("Hue")
        .section(
            Section::new("discovery", "Discovery")
                .field(
                    Field::toggle("hue.discovery_enabled")
                        .label("Discover bridges")
                        .default(true)
                        .help("Find Hue bridges on the LAN automatically. Turn off to use only the bridges listed below."),
                )
                .field(
                    Field::toggle("hue.discovery_cloud_fallback")
                        .label("Cloud fallback")
                        .default(true)
                        .visible_when(discovery_on())
                        .help("If looking on the network finds nothing, ask Philips' discovery endpoint. The lookup returns only your bridge's LAN IP; no control traffic leaves the network."),
                )
                .field(
                    Field::duration("hue.discovery_timeout_secs")
                        .label("Discovery timeout")
                        .unit("secs")
                        .default(5)
                        .min(1)
                        .visible_when(discovery_on())
                        .help("How long to wait for bridges to answer a discovery scan."),
                ),
        )
        .section(
            Section::new("bridges", "Bridges")
                .field(Field::note(
                    "Bridges are normally added with the Pair Hue bridge action \
                     (Actions tab) — press the link button and homeCore stores \
                     the key securely. Add an entry below only to target a bridge \
                     discovery can't reach, e.g. on another subnet.",
                ))
                .field(
                    Field::table("bridges")
                        .label("Static bridges")
                        .render("cards")
                        .help("Manually configured bridges. Most installs leave this empty and pair from Actions.")
                        .columns([
                            Field::text("name").label("Name"),
                            Field::host("host").label("Host / IP"),
                            Field::secret("app_key").label("App key"),
                            // Written by pairing, but editable: `to_target`
                            // resolves a blank host *or* id against discovery,
                            // so pinning the id targets one bridge by identity
                            // rather than by a DHCP-mutable address.
                            Field::text("bridge_id")
                                .label("Bridge ID")
                                .placeholder("From discovery")
                                .help(
                                    "Leave empty to match on host alone. Set it to pin \
                                     this entry to one bridge even if its IP changes.",
                                ),
                            // Hue bridges ship a self-signed cert, hence both
                            // default true — surfaced so an operator fronting a
                            // bridge with a real cert can tighten them.
                            Field::toggle("verify_tls").label("Verify TLS").default(true),
                            Field::toggle("allow_self_signed")
                                .label("Allow self-signed")
                                .default(true),
                        ]),
                ),
        )
        .section(
            Section::new("live", "Live updates")
                .field(
                    Field::toggle("hue.eventstream_enabled")
                        .label("Event stream")
                        .default(true)
                        .help("Subscribe to the bridge's push stream so state changes arrive instantly instead of only on the next resync."),
                )
                .field(
                    Field::duration("hue.eventstream_reconnect_secs")
                        .label("Reconnect delay")
                        .unit("secs")
                        .default(3)
                        .min(1)
                        .visible_when(eventstream_on())
                        .help("How long to wait before reconnecting a dropped event stream."),
                )
                .field(
                    Field::duration("hue.resync_interval_secs")
                        .label("Resync interval")
                        .unit("secs")
                        .default(60)
                        .min(5)
                        .help("Full re-read of every bridge, as a backstop for anything the event stream missed."),
                )
                .field(
                    Field::duration("hue.heartbeat_secs")
                        .label("Heartbeat")
                        .unit("secs")
                        .default(30)
                        .min(5)
                        .help("How often the plugin reports health to homeCore."),
                ),
        )
        .section(
            Section::new("publishing", "Publishing")
                .field(
                    Field::toggle("hue.compact_motion_facets")
                        .label("Compact motion sensors")
                        .default(true)
                        .help("Fold a motion sensor's temperature and light-level readings onto the one device instead of publishing them as separate devices."),
                )
                .field(
                    Field::toggle("hue.publish_grouped_lights")
                        .label("Publish room/zone groups")
                        .help("Also expose each Hue room and zone as a single grouped light you can control as one."),
                )
                .field(
                    Field::list("hue.publish_grouped_lights_for", "text")
                        .label("Only these groups")
                        .default(Vec::<String>::new())
                        .help("When set, publish grouped lights for just these room/zone names — instead of all of them."),
                )
                .field(
                    Field::list("hue.skip_grouped_lights_for", "text")
                        .label("Never these groups")
                        .default(Vec::<String>::new())
                        .help("Room/zone names to never publish as a grouped light."),
                )
                .field(
                    Field::toggle("hue.publish_bridge_home")
                        .label("Publish “All lights” group")
                        .help("Expose the bridge-wide group that controls every light at once."),
                )
                .field(
                    Field::toggle("hue.publish_entertainment_configurations")
                        .label("Publish entertainment areas")
                        .help("Expose Hue entertainment configurations (sync zones) as devices."),
                ),
        )
        .section(
            Section::new("logging", "Logging")
                .field(
                    Field::text("logging.level")
                        .label("Level")
                        .default("info")
                        .placeholder("info | debug | hc_hue=debug"),
                )
                .field(
                    Field::enumeration("logging.log_forward_level")
                        .label("Forward to core")
                        .render("segmented")
                        .default("info")
                        .help(
                            "Minimum level forwarded to homeCore over MQTT; \
                             anything below is written locally only.",
                        )
                        .option("off", "Off")
                        .option("error", "Error")
                        .option("warn", "Warn")
                        .option("info", "Info")
                        .option("debug", "Debug"),
                )
                .field(
                    Field::enumeration("logging.rotation")
                        .label("Rotate")
                        .render("segmented")
                        .default("daily")
                        .option("hourly", "Hourly")
                        .option("daily", "Daily")
                        .option("weekly", "Weekly")
                        .option("never", "Never"),
                )
                .field(
                    Field::int("logging.max_size_mb")
                        .label("Rotate at size")
                        .unit("MB")
                        .default(100)
                        .min(0)
                        .help("Whichever comes first, this or the schedule. 0 disables size-based rotation."),
                )
                .field(
                    Field::int("logging.prune_after_days")
                        .label("Prune after")
                        .unit("days")
                        .default(0)
                        .min(0)
                        .help("Delete rotated files older than this. 0 = never prune."),
                )
                .field(
                    Field::toggle("logging.compress")
                        .label("Compress rotated files")
                        .default(true),
                ),
        )
        .section(
            Section::new("connection", "Connection")
                .hidden()
                .field(Field::host("homecore.broker_host").label("Broker host"))
                .field(Field::port("homecore.broker_port").label("Broker port"))
                .field(Field::secret("homecore.password").label("Broker password")),
        )
        .build()
}

impl HuePluginConfig {
    pub fn load(path: &str) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading config from {path}"))?;
        toml::from_str(&text).context("parsing config TOML")
    }

    // Paired-bridge app_keys are no longer written back to the config file
    // (D8): they're plugin-learned secrets that live in core's learned state.
    // See `build_bridge_state_delta` + `pairing::persist_app_key`.

    /// True when every configured bridge names both its host and its id, so
    /// `to_target` will never consult the discovered list.
    ///
    /// Discovery is a fixed cost paid before the plugin can register — an SSDP
    /// sweep plus an HTTP probe of everything that answers — and when this is
    /// true, every byte of it is discarded by `effective_bridges` below. A
    /// fully-specified config should start immediately.
    ///
    /// Deliberately all-or-nothing: one entry given by IP alone still needs
    /// discovery to learn its bridge id, and a partial skip would resolve some
    /// bridges and silently drop others.
    pub fn discovery_would_be_discarded(&self) -> bool {
        !self.bridges.is_empty()
            && self
                .bridges
                .iter()
                .all(|b| !b.host.is_empty() && !b.bridge_id.is_empty())
    }

    pub fn effective_bridges(&self, discovered: &[DiscoveredBridge]) -> Vec<BridgeTarget> {
        if !self.bridges.is_empty() {
            let resolved = self
                .bridges
                .iter()
                .filter_map(|cfg| cfg.to_target(discovered))
                .collect::<Vec<_>>();

            // If explicit bridge entries were provided but none could be resolved,
            // fall back to discovered bridges so startup can proceed.
            if !resolved.is_empty() {
                return resolved;
            }
        }

        discovered
            .iter()
            .map(|d| BridgeTarget {
                name: d.name.clone(),
                bridge_id: d.bridge_id.clone(),
                host: d.host.clone(),
                app_key: None,
                verify_tls: true,
                allow_self_signed: true,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HomecoreConfig {
    #[serde(default = "default_broker_host")]
    pub broker_host: String,
    #[serde(default = "default_broker_port")]
    pub broker_port: u16,
    #[serde(default = "default_plugin_id")]
    pub plugin_id: String,
    #[serde(default)]
    pub password: String,
}

impl Default for HomecoreConfig {
    fn default() -> Self {
        Self {
            broker_host: default_broker_host(),
            broker_port: default_broker_port(),
            plugin_id: default_plugin_id(),
            password: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HueConfig {
    #[serde(default = "default_true")]
    pub discovery_enabled: bool,
    #[serde(default = "default_true")]
    pub discovery_cloud_fallback: bool,
    #[serde(default = "default_discovery_timeout_secs")]
    pub discovery_timeout_secs: u64,
    #[serde(default = "default_true")]
    pub eventstream_enabled: bool,
    #[serde(default = "default_eventstream_reconnect_secs")]
    pub eventstream_reconnect_secs: u64,
    #[serde(default = "default_resync_interval_secs")]
    pub resync_interval_secs: u64,
    #[serde(default = "default_heartbeat_secs")]
    pub heartbeat_secs: u64,
    #[serde(default = "default_true")]
    pub compact_motion_facets: bool,
    #[serde(default)]
    pub publish_grouped_lights: bool,
    #[serde(default)]
    pub publish_grouped_lights_for: Vec<String>,
    #[serde(default)]
    pub skip_grouped_lights_for: Vec<String>,
    #[serde(default)]
    pub publish_bridge_home: bool,
    #[serde(default)]
    pub publish_entertainment_configurations: bool,
    // `[hue.display]` (temperature_unit, illuminance_display) is gone:
    // temperatures publish in °C and light levels in lux, always, and showing
    // °F is the app's job. An old table is ignored, not rejected.
}

impl Default for HueConfig {
    fn default() -> Self {
        Self {
            discovery_enabled: default_true(),
            discovery_cloud_fallback: default_true(),
            discovery_timeout_secs: default_discovery_timeout_secs(),
            eventstream_enabled: default_true(),
            eventstream_reconnect_secs: default_eventstream_reconnect_secs(),
            resync_interval_secs: default_resync_interval_secs(),
            heartbeat_secs: default_heartbeat_secs(),
            compact_motion_facets: default_true(),
            publish_grouped_lights: false,
            publish_grouped_lights_for: Vec::new(),
            skip_grouped_lights_for: Vec::new(),
            publish_bridge_home: false,
            publish_entertainment_configurations: false,
        }
    }
}

/// Merge learned-state bridge records (`{ "bridges": { "<id>": {app_key, host,
/// name} } }`, owned by core) into the effective target list: fill/override
/// `app_key` for bridges already targeted, and append learned bridges not present
/// (paired in a prior session). A config-provided `app_key` remains the fallback
/// when learned state has none. This is the D8 read side — learned secrets live in
/// core, operator inventory in the config file.
pub fn apply_learned_bridges(targets: &mut Vec<BridgeTarget>, learned: &serde_json::Value) {
    let Some(bridges) = learned.get("bridges").and_then(|b| b.as_object()) else {
        return;
    };
    // Hue reports bridge_id in a different case than config often stores it
    // (uppercase from the API vs lowercase in config.toml), so match
    // case-insensitively — same as `pairing::is_already_configured`.
    for t in targets.iter_mut() {
        // An address learned at pairing or set on the plugin's page wins
        // over the settings file's: it is the newer word. Unless the file
        // changed since (its host is not the one the address was learned
        // against): then the file is the newer word. A record from before
        // this was kept says nothing, and keeps its address.
        let record = bridges
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(&t.bridge_id))
            .map(|(_, r)| r);
        if let Some(address) = record
            .and_then(|r| r.get("address"))
            .and_then(|v| v.as_str())
            .filter(|a| !a.is_empty())
        {
            let learned_against = record
                .and_then(|r| r.get("settings_host"))
                .and_then(|v| v.as_str());
            // Learned against no host (not in the file then, or listed by
            // id alone): the file says nothing to set against it.
            let file_changed =
                learned_against.is_some_and(|h| !h.is_empty() && !t.host.is_empty() && h != t.host);
            if !file_changed {
                t.host = address.to_string();
            }
        }
        if let Some(key) = bridges
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(&t.bridge_id))
            .and_then(|(_, r)| r.get("app_key"))
            .and_then(|v| v.as_str())
            .filter(|k| !k.is_empty())
        {
            t.app_key = Some(key.to_string());
        }
    }
    for (bridge_id, rec) in bridges {
        if targets
            .iter()
            .any(|t| t.bridge_id.eq_ignore_ascii_case(bridge_id))
        {
            continue;
        }
        let host = rec
            .get("address")
            .and_then(|v| v.as_str())
            .filter(|a| !a.is_empty())
            .or_else(|| rec.get("host").and_then(|v| v.as_str()))
            .unwrap_or("");
        if host.is_empty() {
            continue;
        }
        // The same bridge under another id: a settings entry discovery could
        // not name gets its address for an id, and its learned record has
        // the real one. One bridge, so one target, which takes the real id
        // and the key; added again, it ran twice under two ids.
        if let Some(t) = targets.iter_mut().find(|t| t.host == host) {
            if t.bridge_id == host.replace('.', "_") {
                t.bridge_id = bridge_id.clone();
            }
            if t.app_key.is_none() {
                t.app_key = rec
                    .get("app_key")
                    .and_then(|v| v.as_str())
                    .filter(|k| !k.is_empty())
                    .map(String::from);
            }
            continue;
        }
        targets.push(BridgeTarget {
            name: rec
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(bridge_id)
                .to_string(),
            bridge_id: bridge_id.clone(),
            host: host.to_string(),
            app_key: rec
                .get("app_key")
                .and_then(|v| v.as_str())
                .filter(|k| !k.is_empty())
                .map(String::from),
            verify_tls: true,
            allow_self_signed: true,
        });
    }
}

/// Whether two bridge identities refer to the same physical bridge: same
/// `bridge_id` (case-insensitive — Hue's API reports uppercase, config stores
/// lowercase) or the same non-empty host. Used to dedup a re-paired bridge
/// against the ones already running, without collapsing distinct bridges (which
/// differ in both id and host), so multiple bridges stay supported.
pub fn same_bridge(id_a: &str, host_a: &str, id_b: &str, host_b: &str) -> bool {
    (!id_a.is_empty() && id_a.eq_ignore_ascii_case(id_b))
        || (!host_a.is_empty() && host_a == host_b)
}

/// Build the learned-state write for a newly-paired bridge. Returns the full
/// `{ "bridges": { ... } }` document (core's merge is shallow at the top level,
/// so we send the whole `bridges` map to avoid dropping sibling bridges).
pub fn build_bridge_state_delta(
    current: &serde_json::Value,
    target: &BridgeTarget,
    app_key: &str,
    settings_host: &str,
) -> serde_json::Value {
    let mut bridges = current
        .get("bridges")
        .and_then(|b| b.as_object().cloned())
        .unwrap_or_default();
    // The bridge's record under any spelling of its id: Hue's own is upper
    // case, settings are often lower. Kept as one record, under the id this
    // pairing used; written beside it, a restart could take the old key.
    let same: Vec<String> = bridges
        .keys()
        .filter(|id| id.eq_ignore_ascii_case(&target.bridge_id))
        .cloned()
        .collect();
    let mut record = serde_json::Map::new();
    for id in same {
        if let Some(serde_json::Value::Object(old)) = bridges.remove(&id) {
            record.extend(old);
        }
    }
    // What else it said stays. Paired here, this is where the bridge is: its
    // address, which wins over the settings file's host at a restart (a
    // bridge listed there and re-paired after a move went back to the old
    // address otherwise).
    record.insert("app_key".into(), serde_json::json!(app_key));
    record.insert("host".into(), serde_json::json!(target.host));
    record.insert("name".into(), serde_json::json!(target.name));
    record.insert("address".into(), serde_json::json!(target.host));
    // What the settings file said then: changed there later, the file wins.
    record.insert("settings_host".into(), serde_json::json!(settings_host));
    bridges.insert(target.bridge_id.clone(), serde_json::Value::Object(record));
    serde_json::json!({ "bridges": bridges })
}

/// The learned-state write that moves a bridge to a new address, keeping
/// everything else it has (its key, its name).
/// The host the settings file gives a bridge, or "" when it is not listed
/// there: its entry by id, else an entry listed by address alone at the
/// address it is at (`host`).
pub fn settings_host(bridges: &[BridgeConfig], bridge_id: &str, host: &str) -> String {
    bridges
        .iter()
        .find(|b| !b.bridge_id.is_empty() && b.bridge_id.eq_ignore_ascii_case(bridge_id))
        .or_else(|| {
            bridges
                .iter()
                .find(|b| b.bridge_id.is_empty() && !host.is_empty() && b.host == host)
        })
        .map(|b| b.host.clone())
        .unwrap_or_default()
}

pub fn build_bridge_address_delta(
    current: &serde_json::Value,
    bridge_id: &str,
    address: &str,
    settings_host: &str,
) -> serde_json::Value {
    let mut bridges = current
        .get("bridges")
        .and_then(|b| b.as_object().cloned())
        .unwrap_or_default();
    let key = bridges
        .keys()
        .find(|k| k.eq_ignore_ascii_case(bridge_id))
        .cloned()
        .unwrap_or_else(|| bridge_id.to_string());
    let mut rec = bridges
        .get(&key)
        .and_then(|r| r.as_object().cloned())
        .unwrap_or_default();
    rec.insert("address".into(), serde_json::json!(address));
    rec.insert("settings_host".into(), serde_json::json!(settings_host));
    bridges.insert(key, serde_json::Value::Object(rec));
    serde_json::json!({ "bridges": bridges })
}

/// Build the learned-state write that FORGETS a bridge: the full `bridges`
/// map minus `bridge_id` (matched case-insensitively — Hue reports uppercase,
/// config stores lowercase). Core's top-level merge replaces the `bridges` key,
/// so sending the whole (smaller) map drops just this bridge without disturbing
/// its siblings. The mirror of [`build_bridge_state_delta`], used by unpair to
/// clear a removed bridge's stored `app_key` so a restart can't resurrect it.
pub fn build_bridge_state_removal(
    current: &serde_json::Value,
    bridge_id: &str,
) -> serde_json::Value {
    let mut bridges = current
        .get("bridges")
        .and_then(|b| b.as_object().cloned())
        .unwrap_or_default();
    bridges.retain(|id, _| !id.eq_ignore_ascii_case(bridge_id));
    serde_json::json!({ "bridges": bridges })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BridgeConfig {
    pub name: String,
    #[serde(default)]
    pub bridge_id: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub app_key: String,
    #[serde(default = "default_true")]
    pub verify_tls: bool,
    #[serde(default = "default_true")]
    pub allow_self_signed: bool,
}

impl BridgeConfig {
    fn to_target(&self, discovered: &[DiscoveredBridge]) -> Option<BridgeTarget> {
        let mut host = self.host.clone();
        let mut bridge_id = self.bridge_id.clone();

        if host.is_empty() || bridge_id.is_empty() {
            // By what the entry says, most certain first, and by name only
            // when it says neither and the name is one bridge's alone: every
            // Hue bridge is called "Hue Bridge" until renamed, so a name
            // match took another bridge's id or address.
            let by_name: Vec<&DiscoveredBridge> = discovered
                .iter()
                .filter(|d| d.name.eq_ignore_ascii_case(&self.name))
                .collect();
            let found = if !self.bridge_id.is_empty() {
                discovered
                    .iter()
                    .find(|d| d.bridge_id.eq_ignore_ascii_case(&self.bridge_id))
            } else if !self.host.is_empty() {
                discovered.iter().find(|d| d.host == self.host)
            } else if by_name.len() == 1 {
                Some(by_name[0])
            } else {
                None
            };
            if let Some(found) = found {
                if host.is_empty() {
                    host = found.host.clone();
                }
                if bridge_id.is_empty() {
                    bridge_id = found.bridge_id.clone();
                }
            }
        }

        if host.is_empty() {
            return None;
        }

        if bridge_id.is_empty() {
            bridge_id = host.replace('.', "_");
        }

        Some(BridgeTarget {
            name: self.name.clone(),
            bridge_id,
            host,
            app_key: if self.app_key.trim().is_empty() {
                None
            } else {
                Some(self.app_key.clone())
            },
            verify_tls: self.verify_tls,
            allow_self_signed: self.allow_self_signed,
        })
    }
}

fn default_broker_host() -> String {
    "127.0.0.1".into()
}

fn default_broker_port() -> u16 {
    1883
}

fn default_plugin_id() -> String {
    PACKAGE.into()
}

fn default_true() -> bool {
    true
}

fn default_resync_interval_secs() -> u64 {
    60
}

fn default_heartbeat_secs() -> u64 {
    30
}

fn default_discovery_timeout_secs() -> u64 {
    5
}

fn default_eventstream_reconnect_secs() -> u64 {
    3
}

/// This plugin's own id as published. A copy of it runs as another id
/// (`plugin.hue-2`), read from `[homecore] plugin_id`.
pub const PACKAGE: &str = "plugin.hue";

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge(name: &str, host: &str, id: &str) -> BridgeConfig {
        BridgeConfig {
            name: name.into(),
            bridge_id: id.into(),
            host: host.into(),
            app_key: String::new(),
            verify_tls: true,
            allow_self_signed: true,
        }
    }

    fn cfg_with(bridges: Vec<BridgeConfig>) -> HuePluginConfig {
        HuePluginConfig {
            bridges,
            ..Default::default()
        }
    }

    /// Discovery is a fixed cost paid before the plugin can register, and its
    /// results are discarded whenever every configured bridge resolves without
    /// them. Skipping it is worth well over a minute on a network with a lot of
    /// UPnP devices, so these cases decide whether that startup wait happens.
    #[test]
    fn a_fully_specified_config_needs_no_discovery() {
        let c = cfg_with(vec![
            bridge("upstairs", "192.168.1.21", "001788FFFE1A2B3C"),
            bridge("downstairs", "192.168.1.22", "001788FFFE4D5E6F"),
        ]);
        assert!(c.discovery_would_be_discarded());
    }

    #[test]
    fn a_bridge_given_by_host_alone_still_needs_discovery() {
        // to_target() consults the discovered list to learn the bridge id.
        let c = cfg_with(vec![bridge("upstairs", "192.168.1.21", "")]);
        assert!(!c.discovery_would_be_discarded());
    }

    #[test]
    fn a_bridge_given_by_id_alone_still_needs_discovery() {
        let c = cfg_with(vec![bridge("upstairs", "", "001788FFFE1A2B3C")]);
        assert!(!c.discovery_would_be_discarded());
    }

    #[test]
    fn one_incomplete_entry_makes_the_whole_run_necessary() {
        // All-or-nothing on purpose: skipping for the complete entries would
        // resolve those and silently drop the incomplete one.
        let c = cfg_with(vec![
            bridge("upstairs", "192.168.1.21", "001788FFFE1A2B3C"),
            bridge("downstairs", "192.168.1.22", ""),
        ]);
        assert!(!c.discovery_would_be_discarded());
    }

    #[test]
    fn no_configured_bridges_means_discovery_is_the_only_source() {
        assert!(!cfg_with(Vec::new()).discovery_would_be_discarded());
    }

    /// The skip must never change which bridges are used — only how long it
    /// takes to decide. With a complete config, resolving against an empty
    /// discovery list gives the same answer as resolving against a populated
    /// one.
    #[test]
    fn skipping_discovery_resolves_the_same_bridges() {
        let c = cfg_with(vec![bridge("upstairs", "192.168.1.21", "001788FFFE1A2B3C")]);
        let discovered = vec![DiscoveredBridge {
            name: "upstairs".into(),
            bridge_id: "001788FFFE1A2B3C".into(),
            host: "192.168.1.21".into(),
        }];

        let with = c.effective_bridges(&discovered);
        let without = c.effective_bridges(&[]);

        assert_eq!(with.len(), 1);
        assert_eq!(with.len(), without.len());
        assert_eq!(with[0].host, without[0].host);
        assert_eq!(with[0].bridge_id, without[0].bridge_id);
    }

    /// A published descriptor is *authoritative* — the editor renders it
    /// instead of deriving from the schema — so any config field it omits
    /// becomes uneditable (the class of bug that dropped four hc-sonos logging
    /// settings, `5bccebf`). The check lives in the SDK; every leaf must be in
    /// the descriptor or a justified omission.
    #[cfg(feature = "schema")]
    #[test]
    fn descriptor_covers_every_schema_field() {
        let missing = plugin_sdk_rs::config_descriptor::missing_schema_coverage(
            &config_schema().expect("schema feature is on"),
            &config_descriptor(),
            // Bootstrap identity fixed at install, not an operator setting.
            &["homecore.plugin_id"],
        );
        assert!(
            missing.is_empty(),
            "config fields missing from the descriptor: {missing:?}"
        );
    }

    #[test]
    fn build_bridge_state_removal_drops_only_the_named_bridge() {
        let current = serde_json::json!({
            "bridges": {
                // Stored uppercase as the Hue API reports it.
                "001788FFFE6841B3": { "app_key": "k1", "host": "10.0.0.1", "name": "a" },
                "ecb5fafe112233": { "app_key": "k2", "host": "10.0.0.2", "name": "b" },
            }
        });

        // Request lowercase — must still match and remove the uppercase entry.
        let out = build_bridge_state_removal(&current, "001788fffe6841b3");
        let bridges = out.get("bridges").unwrap().as_object().unwrap();

        assert_eq!(bridges.len(), 1);
        assert!(bridges.contains_key("ecb5fafe112233"));
        assert!(!bridges
            .keys()
            .any(|k| k.eq_ignore_ascii_case("001788fffe6841b3")));
    }

    /// Discovery says a bridge's id in upper case (SSDP, `/api/config`); an
    /// id typed into the settings, or copied from a device id, is often in
    /// lower case. The entry must still find its bridge — not fall through to
    /// "unresolved", which ran every discovered bridge instead.
    #[test]
    fn a_configured_id_finds_its_bridge_whatever_the_case() {
        let c = cfg_with(vec![bridge("office", "", "001788fffe1a2b3c")]);
        let discovered = vec![
            DiscoveredBridge {
                name: "Upstairs".into(),
                bridge_id: "001788FFFE1A2B3C".into(),
                host: "192.168.1.21".into(),
            },
            DiscoveredBridge {
                name: "Neighbour".into(),
                bridge_id: "001788FFFE999999".into(),
                host: "192.168.1.99".into(),
            },
        ];
        let effective = c.effective_bridges(&discovered);
        assert_eq!(effective.len(), 1, "{effective:?}");
        assert_eq!(effective[0].host, "192.168.1.21");
        assert_eq!(effective[0].name, "office");
    }

    #[test]
    fn falls_back_to_discovered_when_configured_bridges_unresolved() {
        let cfg = HuePluginConfig {
            bridges: vec![BridgeConfig {
                name: "main".to_string(),
                bridge_id: String::new(),
                host: String::new(),
                app_key: String::new(),
                verify_tls: true,
                allow_self_signed: true,
            }],
            ..Default::default()
        };

        let discovered = vec![DiscoveredBridge {
            name: "Hue Bridge".to_string(),
            bridge_id: "bridge-1".to_string(),
            host: "10.0.0.10".to_string(),
        }];

        let effective = cfg.effective_bridges(&discovered);
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].host, "10.0.0.10");
        assert_eq!(effective[0].bridge_id, "bridge-1");
    }

    #[test]
    fn apply_learned_bridges_fills_key_and_appends_missing() {
        use crate::hue::models::BridgeTarget;
        let mut targets = vec![BridgeTarget {
            name: "main".into(),
            bridge_id: "bridge-1".into(),
            host: "10.0.0.10".into(),
            app_key: None, // no config key
            verify_tls: true,
            allow_self_signed: true,
        }];
        let learned = serde_json::json!({
            "bridges": {
                // Uppercase id (as the Hue API reports it) vs lowercase target —
                // must still match and fill the key, not append a duplicate.
                "BRIDGE-1": { "app_key": "K1", "host": "10.0.0.10", "name": "main" },
                "bridge-2": { "app_key": "K2", "host": "10.0.0.20", "name": "spare" }
            }
        });
        apply_learned_bridges(&mut targets, &learned);
        // Existing target gets its learned key (case-insensitive match).
        assert_eq!(targets[0].app_key.as_deref(), Some("K1"));
        // A prior-session bridge is appended from learned state.
        assert_eq!(targets.len(), 2);
        let spare = targets.iter().find(|t| t.bridge_id == "bridge-2").unwrap();
        assert_eq!(spare.host, "10.0.0.20");
        assert_eq!(spare.app_key.as_deref(), Some("K2"));
    }

    /// A settings entry named by its address only, with its real id and key
    /// learned: one bridge, not two.
    #[test]
    fn a_learned_bridge_at_a_known_address_is_the_same_bridge() {
        use crate::hue::models::BridgeTarget;
        let mut targets = vec![BridgeTarget {
            name: "main".into(),
            bridge_id: "10_0_0_10".into(),
            host: "10.0.0.10".into(),
            app_key: None,
            verify_tls: true,
            allow_self_signed: true,
        }];
        let learned = serde_json::json!({
            "bridges": { "001788fffe6841b3": { "app_key": "K1", "host": "10.0.0.10" } }
        });
        apply_learned_bridges(&mut targets, &learned);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].bridge_id, "001788fffe6841b3");
        assert_eq!(targets[0].app_key.as_deref(), Some("K1"));
    }

    /// Every bridge is "Hue Bridge" until renamed: an entry giving an
    /// address takes that bridge's id, never another's of the same name, and
    /// a name alone names nothing when two bridges share it.
    #[test]
    fn an_entry_takes_its_own_bridges_id_not_one_of_the_same_name() {
        let found = vec![
            DiscoveredBridge {
                name: "Hue Bridge".into(),
                bridge_id: "aaaa".into(),
                host: "10.0.0.5".into(),
            },
            DiscoveredBridge {
                name: "Hue Bridge".into(),
                bridge_id: "bbbb".into(),
                host: "10.0.0.6".into(),
            },
        ];
        let entry = |host: &str| BridgeConfig {
            name: "Hue Bridge".into(),
            bridge_id: String::new(),
            host: host.into(),
            app_key: String::new(),
            verify_tls: true,
            allow_self_signed: true,
        };
        assert_eq!(
            entry("10.0.0.6").to_target(&found).unwrap().bridge_id,
            "bbbb"
        );
        assert!(
            entry("").to_target(&found).is_none(),
            "which one is unknowable"
        );
    }

    #[test]
    fn same_bridge_matches_case_insensitive_id_or_host_but_not_distinct() {
        // Re-pair: same physical bridge, id differs only in case.
        assert!(same_bridge(
            "001788FFFE6841B3",
            "192.168.1.23",
            "001788fffe6841b3",
            "192.168.1.23"
        ));
        // Same host, empty/unknown id on one side.
        assert!(same_bridge("", "192.168.1.23", "abc", "192.168.1.23"));
        // Distinct bridges (different id AND host) must NOT collapse —
        // multi-bridge support depends on this.
        assert!(!same_bridge(
            "bridge-a",
            "192.168.1.23",
            "bridge-b",
            "192.168.1.99"
        ));
        // Empty on both sides for a field never matches on that field alone.
        assert!(!same_bridge("", "", "x", "y"));
    }

    #[test]
    fn build_bridge_state_delta_preserves_sibling_bridges() {
        use crate::hue::models::BridgeTarget;
        let current = serde_json::json!({ "bridges": { "b1": { "app_key": "K1" } } });
        let target = BridgeTarget {
            name: "two".into(),
            bridge_id: "b2".into(),
            host: "10.0.0.20".into(),
            app_key: None,
            verify_tls: true,
            allow_self_signed: true,
        };
        let delta = build_bridge_state_delta(&current, &target, "K2", "");
        // Full bridges map (core merges shallow) — b1 kept, b2 added.
        assert_eq!(delta["bridges"]["b1"]["app_key"], "K1");
        assert_eq!(delta["bridges"]["b2"]["app_key"], "K2");
        assert_eq!(delta["bridges"]["b2"]["host"], "10.0.0.20");
    }

    /// Re-paired: one record for the bridge whatever the case of its id,
    /// with what else it said kept, and an address set on the page following
    /// where it was paired.
    #[test]
    fn a_re_pair_keeps_one_whole_record() {
        use crate::hue::models::BridgeTarget;
        let current = serde_json::json!({ "bridges": {
            "001788FFFE6841B3": { "app_key": "K1", "host": "10.0.0.10", "address": "10.0.0.50", "note": 1 }
        }});
        let target = BridgeTarget {
            name: "main".into(),
            bridge_id: "001788fffe6841b3".into(),
            host: "10.0.0.60".into(),
            app_key: None,
            verify_tls: true,
            allow_self_signed: true,
        };
        let delta = build_bridge_state_delta(&current, &target, "K2", "");
        let bridges = delta["bridges"].as_object().unwrap();
        assert_eq!(bridges.len(), 1);
        let record = &bridges["001788fffe6841b3"];
        assert_eq!(record["app_key"], "K2");
        assert_eq!(record["address"], "10.0.0.60");
        assert_eq!(record["note"], 1);
    }

    #[cfg(feature = "schema")]
    #[test]
    fn config_schema_describes_operator_fields() {
        let schema = config_schema().expect("schema built with the schema feature");
        // A JSON Schema object with the top-level config sections as properties.
        let props = &schema["properties"];
        assert!(props.get("hue").is_some());
        assert!(props.get("bridges").is_some());
        assert!(props.get("homecore").is_some());
    }

    /// The old `[hue.display]` table still parses — it is ignored, so a
    /// config written before temperatures were always °C keeps loading.
    #[test]
    fn an_old_display_table_is_ignored() {
        let text = r#"
[hue]
[hue.display]
temperature_unit = "f"
illuminance_display = "raw"
"#;
        let _cfg: HuePluginConfig = toml::from_str(text).expect("old display table still parses");
    }

    #[test]
    fn parses_group_publish_selectors() {
        let text = r#"
[hue]
publish_grouped_lights = false
publish_grouped_lights_for = ["Kitchen", "zone:downstairs"]
skip_grouped_lights_for = ["room:garage"]
"#;

        let cfg: HuePluginConfig = toml::from_str(text).expect("parse grouped-light config");
        assert_eq!(
            cfg.hue.publish_grouped_lights_for,
            vec!["Kitchen".to_string(), "zone:downstairs".to_string()]
        );
        assert_eq!(
            cfg.hue.skip_grouped_lights_for,
            vec!["room:garage".to_string()]
        );
    }
}

#[cfg(test)]
mod address_tests {
    use super::*;
    use serde_json::json;

    fn target(id: &str, host: &str) -> BridgeTarget {
        BridgeTarget {
            name: "Upstairs".into(),
            bridge_id: id.into(),
            host: host.into(),
            app_key: None,
            verify_tls: true,
            allow_self_signed: true,
        }
    }

    #[test]
    fn a_new_address_keeps_the_key_and_wins_over_the_file() {
        let learned = json!({"bridges": {"001788FFFE6A14C2": {"app_key": "k", "host": "10.0.0.5", "name": "Upstairs"}}});
        let moved =
            build_bridge_address_delta(&learned, "001788fffe6a14c2", "10.0.0.9", "10.0.0.5");
        assert_eq!(moved["bridges"]["001788FFFE6A14C2"]["app_key"], "k");
        let mut targets = vec![target("001788fffe6a14c2", "10.0.0.5")];
        apply_learned_bridges(&mut targets, &moved);
        assert_eq!(targets[0].host, "10.0.0.9");
        assert_eq!(targets[0].app_key.as_deref(), Some("k"));
    }

    /// The settings file's host changed after the address was learned: the
    /// file is the newer word. A record from before kept no host: its
    /// address still wins.
    /// An entry listed by address alone is found by the address it is at.
    #[test]
    fn a_settings_entry_without_an_id_is_found_by_its_address() {
        let bridges = vec![
            BridgeConfig {
                name: "Upstairs".into(),
                bridge_id: "".into(),
                host: "10.0.0.5".into(),
                app_key: String::new(),
                verify_tls: true,
                allow_self_signed: true,
            },
            BridgeConfig {
                name: "Down".into(),
                bridge_id: "abc".into(),
                host: "10.0.0.6".into(),
                app_key: String::new(),
                verify_tls: true,
                allow_self_signed: true,
            },
        ];
        assert_eq!(
            settings_host(&bridges, "001788fffe6a14c2", "10.0.0.5"),
            "10.0.0.5"
        );
        assert_eq!(settings_host(&bridges, "ABC", "10.0.0.9"), "10.0.0.6");
        assert_eq!(settings_host(&bridges, "other", "10.0.0.9"), "");
    }

    #[test]
    fn a_settings_host_changed_later_wins_over_the_learned_address() {
        let learned = json!({"bridges": {"001788FFFE6A14C2": {"app_key": "k"}}});
        let moved =
            build_bridge_address_delta(&learned, "001788fffe6a14c2", "10.0.0.9", "10.0.0.5");
        let mut targets = vec![target("001788fffe6a14c2", "10.0.0.7")];
        apply_learned_bridges(&mut targets, &moved);
        assert_eq!(targets[0].host, "10.0.0.7");

        let old = json!({"bridges": {"001788FFFE6A14C2": {"app_key": "k", "address": "10.0.0.9"}}});
        let mut targets = vec![target("001788fffe6a14c2", "10.0.0.7")];
        apply_learned_bridges(&mut targets, &old);
        assert_eq!(targets[0].host, "10.0.0.9");
    }
}
