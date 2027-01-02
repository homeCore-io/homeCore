use anyhow::{Context, Result};
use serde::Deserialize;

#[cfg(feature = "schema")]
pub fn config_schema() -> Option<serde_json::Value> {
    serde_json::to_value(schemars::schema_for!(Config)).ok()
}

#[cfg(not(feature = "schema"))]
pub fn config_schema() -> Option<serde_json::Value> {
    None
}

pub fn config_descriptor() -> serde_json::Value {
    use plugin_sdk_rs::config_descriptor::{Descriptor, Field, Section};

    Descriptor::new(PACKAGE)
        .title("Shelly")
        .section(
            Section::new("devices", "Devices")
                .help("Each row becomes one Shelly Dimmer Gen3 in homeCore.")
                .field(
                    Field::table("shelly.devices")
                        .label("Devices")
                        .key_by("id")
                        .columns([
                            Field::text("name").label("Name"),
                            Field::host("host").label("Device host"),
                            Field::secret("password").label("Admin password"),
                            Field::enumeration("transport")
                                .label("Transport")
                                .default("websocket")
                                .option("websocket", "WebSocket")
                                .option("http", "HTTP")
                                .option("mqtt", "MQTT")
                                .option("udp", "UDP"),
                            Field::port("udp_port").label("UDP listen port"),
                            Field::text("mqtt_topic").label("MQTT topic prefix"),
                        ])
                        .help(
                            "Use a unique row ID. The dimmer’s MAC identifies its rules and history. For homeCore MQTT use a prefix such as shelly/hall.",
                        ),
                ),
        )
        .section(
            Section::new("mqtt", "Shelly MQTT broker")
                .field(Field::host("shelly.mqtt.broker_host").label("External broker host (blank for homeCore)"))
                .field(Field::port("shelly.mqtt.broker_port").label("Broker port"))
                .field(Field::text("shelly.mqtt.username").label("Username"))
                .field(Field::secret("shelly.mqtt.password").label("Password")),
        )
        .section(
            Section::new("logging", "Logging").field(
                Field::enumeration("logging.forward_level")
                    .label("Forward to core")
                    .render("segmented")
                    .default("info")
                    .help(
                        "Minimum level forwarded to homeCore's live log stream; \
                         anything below is written to stderr only.",
                    )
                    .option("trace", "Trace")
                    .option("debug", "Debug")
                    .option("info", "Info")
                    .option("warn", "Warn")
                    .option("error", "Error"),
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

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Config {
    #[serde(default)]
    pub homecore: HomeCoreSection,
    #[serde(default)]
    pub logging: LoggingSection,
    #[serde(default)]
    pub shelly: ShellySection,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LoggingSection {
    #[serde(default = "default_forward_level")]
    pub forward_level: String,
}

fn default_forward_level() -> String {
    "info".into()
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            forward_level: default_forward_level(),
        }
    }
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HomeCoreSection {
    #[serde(default = "default_broker_host")]
    pub broker_host: String,
    #[serde(default = "default_broker_port")]
    pub broker_port: u16,
    #[serde(default = "default_plugin_id")]
    pub plugin_id: String,
    #[serde(default)]
    pub password: String,
}

fn default_plugin_id() -> String {
    PACKAGE.into()
}

impl Default for HomeCoreSection {
    fn default() -> Self {
        Self {
            broker_host: default_broker_host(),
            broker_port: default_broker_port(),
            plugin_id: default_plugin_id(),
            password: String::new(),
        }
    }
}

impl std::fmt::Debug for HomeCoreSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HomeCoreSection")
            .field("broker_host", &self.broker_host)
            .field("broker_port", &self.broker_port)
            .field("plugin_id", &self.plugin_id)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Default, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ShellySection {
    #[serde(default)]
    pub devices: Vec<DeviceEntry>,
    #[serde(default)]
    pub mqtt: Mqtt,
}

#[derive(Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Mqtt {
    #[serde(skip)]
    pub embedded: Option<crate::transport::Embedded>,
    pub broker_host: String,
    pub broker_port: u16,
    pub username: String,
    pub password: String,
}
impl Default for Mqtt {
    fn default() -> Self {
        Self {
            embedded: None,
            broker_host: String::new(),
            broker_port: default_broker_port(),
            username: String::new(),
            password: String::new(),
        }
    }
}

impl std::fmt::Debug for Mqtt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mqtt")
            .field("broker_host", &self.broker_host)
            .field("broker_port", &self.broker_port)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Websocket,
    Http,
    Mqtt,
    Udp,
}

#[derive(Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DeviceEntry {
    #[serde(skip)]
    pub expected_mac: Option<String>,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub transport: Transport,
    #[serde(default)]
    pub mqtt_topic: String,
    #[serde(default)]
    pub udp_port: Option<u16>,
}

impl std::fmt::Debug for DeviceEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceEntry")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("host", &self.host)
            .field("password", &"[REDACTED]")
            .field("transport", &self.transport)
            .field("mqtt_topic", &self.mqtt_topic)
            .field("udp_port", &self.udp_port)
            .finish()
    }
}

fn default_broker_host() -> String {
    "127.0.0.1".into()
}
fn default_broker_port() -> u16 {
    1883
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read config at {path}"))?;
        let cfg: Self = toml::from_str::<Self>(&text)
            .map_err(|e| anyhow::anyhow!("invalid configuration at {path}: {}", e.message()))?;
        cfg.validate()?;
        Ok(cfg)
    }
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.homecore.plugin_id.trim().is_empty(),
            "homecore.plugin_id must not be blank"
        );
        anyhow::ensure!(
            !self
                .shelly
                .mqtt
                .broker_host
                .chars()
                .any(char::is_whitespace),
            "shelly.mqtt.broker_host cannot contain whitespace"
        );
        anyhow::ensure!(
            self.shelly.mqtt.broker_port > 0,
            "shelly.mqtt.broker_port must be greater than 0"
        );
        anyhow::ensure!(
            self.shelly.mqtt.password.is_empty() || !self.shelly.mqtt.username.trim().is_empty(),
            "shelly.mqtt.password requires a non-blank shelly.mqtt.username"
        );

        anyhow::ensure!(
            !self.shelly.mqtt.broker_host.is_empty()
                || (self.shelly.mqtt.username.is_empty() && self.shelly.mqtt.password.is_empty()),
            "Specify an external broker for separate MQTT credentials"
        );
        let mut ids = std::collections::HashSet::new();
        let mut mqtt_topics = std::collections::HashSet::new();
        for d in &self.shelly.devices {
            anyhow::ensure!(!d.id.trim().is_empty(), "row id cannot be empty");
            anyhow::ensure!(ids.insert(&d.id), "duplicate device id {}", d.id);
            anyhow::ensure!(
                !d.name.trim().is_empty(),
                "device {} requires a non-blank name",
                d.id
            );
            match d.transport {
                Transport::Mqtt => {
                    anyhow::ensure!(
                        !self.shelly.mqtt.broker_host.is_empty()
                            || d.mqtt_topic.starts_with("shelly/"),
                        "homeCore MQTT requires a shelly/ topic prefix"
                    );
                    anyhow::ensure!(
                        !d.mqtt_topic.trim().is_empty()
                            && d.mqtt_topic == d.mqtt_topic.trim()
                            && !d.mqtt_topic.contains(['+', '#', '\0'])
                            && !d.mqtt_topic.ends_with('/'),
                        "{} needs a literal MQTT topic prefix",
                        d.id
                    );
                    anyhow::ensure!(
                        mqtt_topics.insert(d.mqtt_topic.as_str()),
                        "duplicate mqtt_topic {}",
                        d.mqtt_topic
                    );
                }
                Transport::Udp => {
                    anyhow::ensure!(
                        d.udp_port.unwrap_or(0) > 0
                            && crate::rpc::base_url(&d.host)?.port().is_none(),
                        "{} needs a host and udp_port",
                        d.id
                    );
                }
                _ => {
                    crate::rpc::base_url(&d.host)?;
                }
            }
        }
        Ok(())
    }
}

pub const PACKAGE: &str = "plugin.shelly";

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "schema")]
    #[test]
    fn descriptor_covers_every_schema_field() {
        let missing = plugin_sdk_rs::config_descriptor::missing_schema_coverage(
            &config_schema().expect("the schema feature is on in this build"),
            &config_descriptor(),
            &["homecore.plugin_id"],
        );
        assert!(
            missing.is_empty(),
            "config fields missing from the descriptor: {missing:?}"
        );
    }

    #[test]
    fn defaults_missing_homecore_and_plugin_id_and_preserves_instance_ids() {
        let empty: Config = toml::from_str("").expect("empty config should load with defaults");
        empty.validate().unwrap();
        assert_eq!(empty.homecore.plugin_id, PACKAGE);
        assert_eq!(empty.homecore.broker_host, "127.0.0.1");
        assert_eq!(empty.homecore.broker_port, 1883);
        assert_eq!(empty.logging.forward_level, "info");
        assert!(empty.shelly.devices.is_empty());

        let missing_id: Config =
            toml::from_str("[homecore]\nbroker_host = \"10.0.0.5\"\n").expect("should load");
        missing_id.validate().unwrap();
        assert_eq!(missing_id.homecore.plugin_id, PACKAGE);
        assert_eq!(missing_id.homecore.broker_host, "10.0.0.5");

        let explicit: Config =
            toml::from_str("[homecore]\nplugin_id = \"plugin.shelly-2\"\n").expect("should load");
        explicit.validate().unwrap();
        assert_eq!(explicit.homecore.plugin_id, "plugin.shelly-2");

        let blank_id: Config = toml::from_str("[homecore]\nplugin_id = \"   \"\n").unwrap();
        assert!(blank_id.validate().is_err());
    }

    #[test]
    fn validates_mqtt_broker_duplicate_topics_and_blank_names() {
        let mut cfg: Config =
            toml::from_str(include_str!("../config/config.toml.example")).unwrap();
        cfg.validate().unwrap();

        // Blank device name rejected
        cfg.shelly.devices[0].name = "   ".into();
        assert!(cfg.validate().is_err());
        cfg.shelly.devices[0].name = "Hall dimmer".into();

        // Blank MQTT broker host rejected
        cfg.shelly.mqtt.broker_host = "  ".into();
        assert!(cfg.validate().is_err());
        cfg.shelly.mqtt.broker_host = "127.0.0.1".into();

        // Zero MQTT broker port rejected
        cfg.shelly.mqtt.broker_port = 0;
        assert!(cfg.validate().is_err());
        cfg.shelly.mqtt.broker_port = 1883;

        // MQTT password requires non-blank username
        cfg.shelly.mqtt.password = "mqtt-secret".into();
        cfg.shelly.mqtt.username.clear();
        assert!(cfg.validate().is_err());
        cfg.shelly.mqtt.username = "   ".into();
        assert!(cfg.validate().is_err());
        cfg.shelly.mqtt.username = "shelly-user".into();
        cfg.validate().unwrap();

        // Duplicate mqtt_topic rejected
        let mut second = cfg.shelly.devices[0].clone();
        second.id = "office".into();
        second.name = "Office dimmer".into();
        cfg.shelly.devices[0].transport = Transport::Mqtt;
        cfg.shelly.devices[0].mqtt_topic = "shelly/hall".into();
        second.transport = Transport::Mqtt;
        second.mqtt_topic = "shelly/hall".into();
        cfg.shelly.devices.push(second);
        assert!(cfg.validate().is_err());
        cfg.shelly.devices[1].mqtt_topic = "shelly/office".into();
        cfg.validate().unwrap();
    }

    #[test]
    fn rejects_ambiguous_routes_and_missing_endpoints() {
        let mut cfg: Config =
            toml::from_str(include_str!("../config/config.toml.example")).unwrap();
        cfg.validate().unwrap();
        cfg.shelly.devices.push(cfg.shelly.devices[0].clone());
        assert!(cfg.validate().is_err());
        cfg.shelly.devices.pop();
        cfg.shelly.devices[0].transport = Transport::Udp;
        assert!(cfg.validate().is_err());
        cfg.shelly.devices[0].udp_port = Some(1010);
        cfg.validate().unwrap();
        cfg.shelly.devices[0].transport = Transport::Mqtt;
        for invalid in [
            "",
            "   ",
            " lights/hall ",
            "lights/+",
            "lights/#",
            "lights/",
        ] {
            cfg.shelly.devices[0].mqtt_topic = invalid.into();
            assert!(cfg.validate().is_err(), "accepted {invalid:?}");
        }
        cfg.shelly.devices[0].mqtt_topic = "shelly/hall".into();
        cfg.shelly.devices[0].host.clear();
        cfg.validate().unwrap();
    }

    #[test]
    fn debug_redacts_all_credential_fields() {
        let cfg: Config = toml::from_str(
            r#"
[homecore]
plugin_id = "plugin.shelly"
password = "hc-super-secret-password"

[shelly.mqtt]
broker_host = "127.0.0.1"
broker_port = 1883
username = "mqtt-user"
password = "mqtt-super-secret-password"

[[shelly.devices]]
id = "hall"
name = "Hall dimmer"
host = "192.168.1.42"
password = "device-super-secret-password"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let rendered = format!("{cfg:?}");
        for secret in [
            "hc-super-secret-password",
            "mqtt-super-secret-password",
            "device-super-secret-password",
        ] {
            assert!(
                !rendered.contains(secret),
                "Debug leaked secret: {rendered}"
            );
        }
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn embedded_mqtt_stays_in_its_declared_topic_branch() {
        let mut cfg: Config =
            toml::from_str(include_str!("../config/config.toml.example")).unwrap();
        cfg.validate().unwrap();
        cfg.shelly.devices[0].transport = Transport::Mqtt;
        cfg.shelly.devices[0].mqtt_topic = "other/hall".into();
        assert!(cfg.validate().is_err());
        cfg.shelly.devices[0].mqtt_topic = "shelly/hall".into();
        cfg.validate().unwrap();
    }
}
