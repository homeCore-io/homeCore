use anyhow::{bail, Result};
use serde::Deserialize;

/// Operator-config JSON Schema, published on the capability manifest so the
/// hc-web editor renders a typed form. `None` without the `schema` feature.
#[cfg(feature = "schema")]
pub fn config_schema() -> Option<serde_json::Value> {
    serde_json::to_value(schemars::schema_for!(Config)).ok()
}

#[cfg(not(feature = "schema"))]
pub fn config_schema() -> Option<serde_json::Value> {
    None
}

/// The plugin-authored config descriptor, published on the capability manifest.
///
/// The editor renders this *instead of* deriving a form from the JSON Schema,
/// so it is authoritative: a key omitted here cannot be edited from the UI at
/// all. `descriptor_covers_every_schema_field` below holds that line.
pub fn config_descriptor() -> serde_json::Value {
    use plugin_sdk_rs::config_descriptor::{Cond, Descriptor, Field, Section, Source};

    Descriptor::new(PACKAGE)
        .title("YoLink")
        .section(
            Section::new("mode", "Connection")
                .help(
                    "YoLink hubs come in two flavours. Cloud works with every hub \
                     but routes through YoLink's servers, so it needs internet. \
                     Local talks straight to a YS1606 on your LAN and keeps \
                     working when the internet does not, so it is the better choice \
                     if you have that hub.",
                )
                .field(
                    Field::enumeration("yolink.mode")
                        .label("Talk to the hub via")
                        .render("segmented")
                        .default("cloud")
                        .option("cloud", "YoLink cloud")
                        .option("local", "Local hub"),
                ),
        )
        .section(
            Section::new("cloud", "YoLink cloud account")
                .help(
                    "From the YoLink app: Account → Advanced Settings → Personal \
                     Access Credentials. With a local hub this is optional: fill \
                     it in and device names and models come from your YoLink \
                     account. The hub's own list has no models and misses a \
                     rename made in the app.",
                )
                .field(
                    Field::text("yolink.cloud.uaid")
                        .label("UAID")
                        .required_when(Cond::eq("yolink.mode", "cloud"))
                        .help("The User Access Credential ID, not your account email."),
                )
                .field(
                    Field::secret("yolink.cloud.secret_key")
                        .label("Secret key")
                        .required_when(Cond::eq("yolink.mode", "cloud")),
                )
                .field(
                    Field::url("yolink.cloud.api_url")
                        .visible_when(Cond::eq("yolink.mode", "cloud"))
                        .label("API URL")
                        .default("https://api.yosmart.com")
                        .help("Only change this if YoLink moves their endpoint."),
                )
                .field(
                    Field::host("yolink.cloud.mqtt_host")
                        .visible_when(Cond::eq("yolink.mode", "cloud"))
                        .label("MQTT host")
                        .default("mqtt.api.yosmart.com"),
                )
                .field(
                    Field::port("yolink.cloud.mqtt_port")
                        .visible_when(Cond::eq("yolink.mode", "cloud"))
                        .label("MQTT port")
                        .default(8003),
                ),
        )
        .section(
            Section::new("local", "Local hub")
                .visible_when(Cond::eq("yolink.mode", "local"))
                .help(
                    "From the YoLink app: Local Hub → Local Network → Integrations \
                     → Local API. All three credentials come from that one screen.",
                )
                .field(
                    Field::host("yolink.local.hub_ip")
                        .label("Hub address")
                        .placeholder("192.168.1.60")
                        .required_when(Cond::eq("yolink.mode", "local"))
                        .help(
                            "Give the hub a static DHCP lease: if its address \
                             moves, the plugin cannot find it.",
                        ),
                )
                .field(
                    Field::text("yolink.local.client_id")
                        .label("Client ID")
                        .required_when(Cond::eq("yolink.mode", "local")),
                )
                .field(
                    Field::secret("yolink.local.client_secret")
                        .label("Client secret")
                        .required_when(Cond::eq("yolink.mode", "local")),
                )
                .field(
                    Field::text("yolink.local.net_id")
                        .label("Network ID")
                        .required_when(Cond::eq("yolink.mode", "local"))
                        .help("On the same credentials screen; local access fails without it."),
                )
                .field(
                    Field::port("yolink.local.api_port")
                        .label("API port")
                        .default(1080),
                )
                .field(
                    Field::port("yolink.local.mqtt_port")
                        .label("MQTT port")
                        .default(18080),
                ),
        )
        .section(
            Section::new("polling", "Polling")
                .help(
                    "Devices push their state over MQTT as it changes. Polling is \
                     only a safety net for reports that went missing, so these \
                     intervals are deliberately slow: polling hard mostly \
                     re-reads what you already know and irritates the hub.",
                )
                .field(
                    Field::duration("yolink.poll_interval_secs")
                        .label("Full refresh every")
                        .unit("secs")
                        .default(3600)
                        // The plugin holds it to a minute at least.
                        .min(60),
                )
                .field(
                    Field::duration("yolink.inventory_interval_secs")
                        .label("Re-scan for new devices every")
                        .unit("secs")
                        .min(60)
                        .placeholder("Same as full refresh")
                        .help(
                            "How often to read the device list again. A newly \
                             paired device is also picked up at its first report, \
                             so this rarely needs lowering.",
                        ),
                )
                .field(
                    Field::duration("yolink.poll_device_delay_ms")
                        .label("Wait between devices")
                        .unit("ms")
                        .default(1000)
                        .min(0)
                        .help(
                            "Paced on purpose. Polling a hub too fast returns \
                             `000201 Cannot connect to device`: that is rate \
                             limiting, not a broken device.",
                        ),
                )
                .field(
                    Field::duration("yolink.initial_fetch_delay_secs")
                        .label("Settle before first fetch")
                        .unit("secs")
                        .default(10)
                        .min(0)
                        .help(
                            "Lets the MQTT connection stabilise before adding HTTP \
                             load at startup. 0 skips the initial fetch and relies \
                             on reports plus the periodic refresh.",
                        ),
                )
                .field(
                    Field::duration("yolink.silent_after_mins")
                        .label("Not reporting after")
                        .unit("mins")
                        .default(540)
                        .min(5)
                        .help(
                            "A battery sensor silent for this long shows as offline, \
                             never as its last reading. YoLink sensors check in every \
                             few hours; the default allows two missed check-ins.",
                        ),
                ),
        )
        .section(
            Section::new("devices", "Devices").field(
                Field::table("devices")
                    .label("YoLink devices")
                    .render("list")
                    .key_by("device_id")
                    .help(
                        "Everything paired to the hub. Names arrive from YoLink. \
                             Edit one here to override what this house calls it, \
                             and assign it a room.",
                    )
                    .source(
                        Source::core_resource("devices")
                            .item_key("device_id")
                            .labels("name", "device_id"),
                    )
                    .columns([
                        Field::text("name").label("Name"),
                        Field::select("area")
                            .label("Room")
                            .placeholder("Unassigned")
                            .allow_create()
                            .source(Source::core_resource("areas")),
                    ]),
            ),
        )
        .section(
            Section::new("logging", "Logging")
                .field(
                    Field::text("logging.level")
                        .label("Level")
                        .default("info")
                        .placeholder("info | debug | hc_yolink=debug"),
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
                        .help(
                            "Whichever comes first, this or the schedule. 0 disables \
                             size-based rotation.",
                        ),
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

// ---------------------------------------------------------------------------
// Top-level
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Config {
    /// Optional, like every field inside it.
    ///
    /// It was mandatory while every field it holds already had a default, so
    /// the only thing a config could be missing was the section header — and
    /// missing it was fatal: "missing field `homecore`", exit 1, before the
    /// plugin could log or attempt anything.
    ///
    /// That took hc-zwave down on a real house for the better part of an hour
    /// after an editor wrote a config containing only the fields its form
    /// covered. A plugin with a working default for every value in a section
    /// should not be one dropped section away from a restart loop.
    #[serde(default)]
    pub homecore: HomecoreConfig,
    #[serde(default)]
    pub yolink: YolinkConfig,
    #[serde(default)]
    pub logging: plugin_sdk_rs::logging::LoggingConfig,
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Cannot read config file {path}: {e}"))?;
        let cfg: Config = toml::from_str(&text)
            .map_err(|e| anyhow::anyhow!("Config parse error in {path}: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        // Minimal/unconfigured bootstrap (e.g. the sandbox writes just a
        // `[homecore]` block): with neither a cloud nor a local section the
        // operator hasn't entered credentials yet. Allow startup so the plugin
        // can publish its operator-config schema before creds are filled in.
        if self.yolink.cloud.is_none() && self.yolink.local.is_none() {
            return Ok(());
        }
        match self.yolink.mode() {
            Mode::Cloud if self.yolink.cloud.is_none() => {
                bail!("[yolink.cloud] section is required when mode = \"cloud\"");
            }
            Mode::Local if self.yolink.local.is_none() => {
                bail!("[yolink.local] section is required when mode = \"local\"");
            }
            _ => {}
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// homeCore broker connection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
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

fn default_broker_host() -> String {
    "127.0.0.1".into()
}
fn default_broker_port() -> u16 {
    1883
}
fn default_plugin_id() -> String {
    PACKAGE.into()
}

// ---------------------------------------------------------------------------
// YoLink settings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Cloud,
    Local,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct YolinkConfig {
    /// `local` or `cloud`. Optional: left out, it is whichever credentials
    /// section is present (local when only `[yolink.local]` is there). It
    /// used to be required, and a config without it failed to parse — the
    /// plugin exited before it could say why.
    #[serde(default)]
    pub mode: Option<Mode>,

    /// How often to poll all devices for a full state refresh (seconds).
    /// MQTT events are the primary delivery mechanism; this is a safety true-up.
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,

    /// How often to re-scan the hub's device inventory (seconds).
    /// Lower this (e.g. 300) so newly-paired devices appear without a restart.
    /// Defaults to `poll_interval_secs` when unset.
    #[serde(default)]
    pub inventory_interval_secs: Option<u64>,

    /// Delay between individual device polls (milliseconds).
    /// Prevents 000201 "Cannot connect to device" rate-limit errors from the hub.
    #[serde(default = "default_poll_device_delay_ms")]
    pub poll_device_delay_ms: u64,

    /// Delay before starting the initial background state fetch (seconds).
    /// Gives the YoLink MQTT connection time to stabilize before adding HTTP
    /// load to the hub.  Set to 0 to disable (rely on MQTT reports + periodic poll).
    #[serde(default = "default_initial_fetch_delay_secs")]
    pub initial_fetch_delay_secs: u64,

    /// A battery sensor that has not reported for this long is shown offline
    /// ("not reporting"), so a leak sensor with flat batteries is never shown
    /// as dry. YoLink sensors check in every few hours even when nothing
    /// happens; the default allows for two missed check-ins.
    #[serde(default = "default_silent_after_mins")]
    pub silent_after_mins: u64,

    pub cloud: Option<CloudConfig>,
    pub local: Option<LocalConfig>,
}

impl Default for YolinkConfig {
    fn default() -> Self {
        Self {
            // No credentials configured yet — the operator picks a mode and
            // fills in cloud/local before the plugin can talk to a hub. This
            // default just lets the config parse from a `[homecore]`-only file
            // so the operator-config schema can be published first.
            mode: None,
            poll_interval_secs: default_poll_interval(),
            inventory_interval_secs: None,
            poll_device_delay_ms: default_poll_device_delay_ms(),
            initial_fetch_delay_secs: default_initial_fetch_delay_secs(),
            silent_after_mins: default_silent_after_mins(),
            cloud: None,
            local: None,
        }
    }
}

fn default_poll_interval() -> u64 {
    3600
}
fn default_poll_device_delay_ms() -> u64 {
    1000
}
fn default_initial_fetch_delay_secs() -> u64 {
    10
}
fn default_silent_after_mins() -> u64 {
    9 * 60
}

impl YolinkConfig {
    /// The mode in force: the one set, else the one the credentials say.
    pub fn mode(&self) -> Mode {
        match &self.mode {
            Some(m) => m.clone(),
            None if self.local.is_some() && self.cloud.is_none() => Mode::Local,
            None => Mode::Cloud,
        }
    }
}

// ---------------------------------------------------------------------------
// Cloud mode (YS1603 / YS1605)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CloudConfig {
    /// User Access Credential ID (from YoLink App → Account → Personal Access Credentials)
    pub uaid: String,
    /// UAC secret key
    pub secret_key: String,

    #[serde(default = "default_cloud_api_url")]
    pub api_url: String,
    #[serde(default = "default_cloud_mqtt_host")]
    pub mqtt_host: String,
    #[serde(default = "default_cloud_mqtt_port")]
    pub mqtt_port: u16,
}

fn default_cloud_api_url() -> String {
    "https://api.yosmart.com".into()
}
fn default_cloud_mqtt_host() -> String {
    "mqtt.api.yosmart.com".into()
}
fn default_cloud_mqtt_port() -> u16 {
    8003
}

// ---------------------------------------------------------------------------
// Local mode (YS1606 Local Hub only)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LocalConfig {
    /// Local IP address (or hostname) of the YS1606 hub on the LAN
    pub hub_ip: String,

    /// Client ID from YoLink App → Local Hub → Local Network → Integrations → Local API
    pub client_id: String,
    /// Client secret from the same screen
    pub client_secret: String,
    /// Network ID from the same credentials screen — required for local hub access
    pub net_id: String,

    /// HTTP port of the local hub's API server
    #[serde(default = "default_local_api_port")]
    pub api_port: u16,

    /// MQTT port of the local hub's broker
    #[serde(default = "default_local_mqtt_port")]
    pub mqtt_port: u16,
}

fn default_local_api_port() -> u16 {
    1080
}
fn default_local_mqtt_port() -> u16 {
    18080
}

// ---------------------------------------------------------------------------
// Resolved endpoint bundle (computed once in main, passed around)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Endpoints {
    pub token_url: String,
    pub api_base_url: String,
    pub mqtt_host: String,
    pub mqtt_port: u16,
    pub client_id: String,
    pub client_secret: String,
    /// Local hub Net ID (local mode only; empty string for cloud mode).
    /// Used to build the MQTT topic prefix: `ylsubnet/{net_id}/+/report`
    pub net_id: String,
    pub mode: Mode,
}

impl Endpoints {
    pub fn from_config(cfg: &YolinkConfig) -> Result<Self> {
        match cfg.mode() {
            Mode::Cloud => {
                let c = cfg.cloud.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("[yolink.cloud] section is required when mode = \"cloud\"")
                })?;
                Ok(Self {
                    token_url: format!("{}/open/yolink/token", c.api_url),
                    api_base_url: c.api_url.clone(),
                    mqtt_host: c.mqtt_host.clone(),
                    mqtt_port: c.mqtt_port,
                    client_id: c.uaid.clone(),
                    client_secret: c.secret_key.clone(),
                    net_id: String::new(),
                    mode: Mode::Cloud,
                })
            }
            Mode::Local => {
                let l = cfg.local.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("[yolink.local] section is required when mode = \"local\"")
                })?;
                let base = format!("http://{}:{}", l.hub_ip, l.api_port);
                Ok(Self {
                    token_url: format!("{}/open/yolink/token", base),
                    api_base_url: base,
                    mqtt_host: l.hub_ip.clone(),
                    mqtt_port: l.mqtt_port,
                    client_id: l.client_id.clone(),
                    client_secret: l.client_secret.clone(),
                    net_id: l.net_id.clone(),
                    mode: Mode::Local,
                })
            }
        }
    }
}

/// This plugin's own id as published. A copy of it runs as another id
/// (`plugin.yolink-2`), read from `[homecore] plugin_id`.
pub const PACKAGE: &str = "plugin.yolink";

#[cfg(test)]
mod descriptor_tests {
    use super::*;

    /// The descriptor is authoritative — the editor renders it instead of
    /// deriving a form from the schema — so anything it omits becomes
    /// uneditable from the UI. That is a silent regression, not a compile
    /// error, which is why this test exists rather than a code-review habit.
    #[test]
    #[cfg(feature = "schema")]
    fn descriptor_covers_every_schema_field() {
        let missing = plugin_sdk_rs::config_descriptor::missing_schema_coverage(
            &config_schema().expect("schema feature is on"),
            &config_descriptor(),
            &[
                // Bootstrap identity, fixed at install time. Editing it would
                // rename the plugin out from under core's records.
                "homecore.plugin_id",
            ],
        );
        assert!(
            missing.is_empty(),
            "config fields missing from the descriptor: {missing:?}"
        );
    }
}

#[cfg(test)]
mod tests {

    /// A config with no `[homecore]` section must still load.
    ///
    /// It used to be fatal — "missing field `homecore`", exit 1, before the
    /// plugin could log or attempt anything — while every value in the section
    /// already had a working default. hc-zwave spent the better part of an hour
    /// in a 60-second restart loop over exactly this, after an editor wrote a
    /// config containing only the fields its form covered.
    #[test]
    fn a_config_without_the_homecore_section_still_loads() {
        let cfg: Config = toml::from_str("").expect("[homecore] must be optional");
        assert_eq!(cfg.homecore.broker_host, "127.0.0.1");
        assert_eq!(cfg.homecore.broker_port, 1883);
        assert_eq!(cfg.homecore.plugin_id, "plugin.yolink");
    }

    /// ...and an explicit section still wins, which is how this kind of fix
    /// usually goes wrong.
    #[test]
    fn an_explicit_homecore_section_beats_the_defaults() {
        let cfg: Config = toml::from_str("[homecore]\nbroker_host = \"10.0.0.5\"\n").unwrap();
        assert_eq!(cfg.homecore.broker_host, "10.0.0.5");
        assert_eq!(cfg.homecore.plugin_id, "plugin.yolink");
    }
    use super::*;

    /// `mode` may be left out: the credentials say which.
    #[test]
    fn mode_is_inferred_when_left_out() {
        let local: Config = toml::from_str(
            "[yolink.local]\nhub_ip = \"127.0.0.1\"\nclient_id = \"a\"\nclient_secret = \"b\"\nnet_id = \"c\"\n",
        )
        .expect("a config without `mode` parses");
        assert_eq!(local.yolink.mode(), Mode::Local);
        local.validate().unwrap();
        let cloud: Config =
            toml::from_str("[yolink.cloud]\nuaid = \"u\"\nsecret_key = \"s\"\n").unwrap();
        assert_eq!(cloud.yolink.mode(), Mode::Cloud);
        let set: Config = toml::from_str("[yolink]\nmode = \"local\"\n").unwrap();
        assert_eq!(set.yolink.mode(), Mode::Local);
        assert_eq!(set.yolink.silent_after_mins, 540);
    }

    /// The cloud defaults are YoLink's documented US endpoints.
    #[test]
    fn cloud_defaults_are_yolinks_own() {
        let cfg: Config =
            toml::from_str("[yolink.cloud]\nuaid = \"u\"\nsecret_key = \"s\"\n").unwrap();
        let ep = Endpoints::from_config(&cfg.yolink).unwrap();
        assert_eq!(ep.token_url, "https://api.yosmart.com/open/yolink/token");
        assert_eq!(ep.mqtt_host, "mqtt.api.yosmart.com");
        assert_eq!(ep.mqtt_port, 8003);
    }
}
