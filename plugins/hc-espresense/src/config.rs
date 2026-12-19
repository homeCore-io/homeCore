use anyhow::Result;
use serde::Deserialize;

pub const PACKAGE: &str = "plugin.espresense";

/// Operator-config JSON Schema, published on the capability manifest so the
/// web app's editor renders a typed form. `None` without the `schema` feature.
#[cfg(feature = "schema")]
pub fn config_schema() -> Option<serde_json::Value> {
    serde_json::to_value(schemars::schema_for!(Config)).ok()
}

#[cfg(not(feature = "schema"))]
pub fn config_schema() -> Option<serde_json::Value> {
    None
}

/// The form the app shows for this config. Authoritative: a key left out
/// here can't be edited from the app (`descriptor_covers_every_schema_field`).
pub fn config_descriptor() -> serde_json::Value {
    use plugin_sdk_rs::config_descriptor::{Descriptor, Field, Section};

    Descriptor::new(PACKAGE)
        .title("ESPresense")
        .section(
            Section::new("rooms", "Rooms")
                .help(
                    "Who is in which room comes from the nearest node that heard \
                     them. These keep a person from flickering between two rooms \
                     when they sit near the wall between them.",
                )
                .field(
                    Field::duration("espresense.timeout_secs")
                        .label("Out of a room after")
                        .unit("secs")
                        .default(30)
                        .min(5)
                        .help("How long a room's node may not hear someone before they are no longer in it."),
                )
                .field(
                    Field::duration("espresense.stay_secs")
                        .label("When no node hears them, kept in their room for")
                        .unit("secs")
                        .default(120)
                        .min(0)
                        .help(
                            "A phone lying still can go quiet for a minute or more. Until this runs out \
                             they stay in the room they were last in, unless another room's node hears \
                             them. 0 takes them out of the room at once.",
                        ),
                )
                .field(
                    Field::duration("espresense.edge_timeout_secs")
                        .label("Left a node's reach after")
                        .unit("secs")
                        .default(5)
                        .min(0)
                        .help(
                            "A node stops reporting someone beyond its reach. When its last reading was \
                             near that reach, they walked out of it: it counts this long, not the full \
                             time above, so the room they walk into takes them sooner. 0 treats it \
                             like any other reading.",
                        ),
                )
                .field(
                    Field::duration("espresense.away_secs")
                        .label("Away after")
                        .unit("secs")
                        .default(300)
                        .min(30)
                        .help("How long no node may hear someone before they are not home."),
                )
                .field(
                    Field::number("espresense.switch_margin_m")
                        .label("Nearer by at least")
                        .unit("m")
                        .default(0.5)
                        .min(0.0)
                        .help("Another room's node must be this much nearer than the current one to move someone."),
                )
                .field(
                    Field::duration("espresense.switch_hold_secs")
                        .label("For at least")
                        .unit("secs")
                        .default(5)
                        .min(0)
                        .help("And stay nearer this long."),
                )
                .field(
                    Field::duration("espresense.smoothing_secs")
                        .label("Smooth distances over")
                        .unit("secs")
                        .default(6)
                        .min(0)
                        .max(60)
                        .help(
                            "Rooms are compared by each node's middle reading over this long, so one \
                             reading a metre off doesn't move someone sitting where two nodes hear \
                             them. 0 compares the latest reading alone.",
                        ),
                )
                .field(
                    Field::number("espresense.distance_step_m")
                        .label("Report distance changes of")
                        .unit("m")
                        .default(0.5)
                        .min(0.1)
                        .help("Smaller changes in distance aren't sent to homeCore, which keeps its history small."),
                ),
        )
        .section(
            Section::new("logging", "Logging")
                .field(
                    Field::text("logging.level")
                        .label("Level")
                        .default("info")
                        .placeholder("info | debug | hc_espresense=debug"),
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

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Config {
    #[serde(default)]
    pub homecore: HomecoreConfig,
    #[serde(default)]
    pub espresense: Settings,
    #[serde(default)]
    pub logging: plugin_sdk_rs::logging::LoggingConfig,
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Cannot read config file {path}: {e}"))?;
        toml::from_str(&text).map_err(|e| anyhow::anyhow!("Config parse error in {path}: {e}"))
    }
}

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

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Settings {
    /// Out of a room when its node hasn't heard someone for this long.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// When no node hears someone, kept in their last room this much longer.
    #[serde(default = "default_stay")]
    pub stay_secs: u64,
    /// Not home when no node has heard someone for this long.
    #[serde(default = "default_away")]
    pub away_secs: u64,
    /// Another room's node must be nearer by this much to move someone.
    #[serde(default = "default_margin")]
    pub switch_margin_m: f64,
    /// A last reading near a node's reach counts this long, not the
    /// timeout: they walked out of it. 0: like any other reading.
    #[serde(default = "default_edge")]
    pub edge_timeout_secs: u64,
    /// And stay nearer for this long.
    #[serde(default = "default_hold")]
    pub switch_hold_secs: u64,
    /// Distances compared are each node's median over this long. 0: the
    /// latest reading alone.
    #[serde(default = "default_smoothing")]
    pub smoothing_secs: u64,
    /// Distance changes smaller than this aren't published.
    #[serde(default = "default_step")]
    pub distance_step_m: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            timeout_secs: default_timeout(),
            stay_secs: default_stay(),
            away_secs: default_away(),
            switch_margin_m: default_margin(),
            switch_hold_secs: default_hold(),
            edge_timeout_secs: default_edge(),
            smoothing_secs: default_smoothing(),
            distance_step_m: default_step(),
        }
    }
}

fn default_timeout() -> u64 {
    30
}
fn default_stay() -> u64 {
    120
}
fn default_away() -> u64 {
    300
}
fn default_margin() -> f64 {
    0.5
}
fn default_hold() -> u64 {
    5
}
fn default_edge() -> u64 {
    5
}
fn default_smoothing() -> u64 {
    crate::locate::SMOOTH_SECS as u64
}
fn default_step() -> f64 {
    0.5
}

impl Settings {
    pub fn tuning(&self) -> crate::locate::Tuning {
        use chrono::Duration;
        // A week at most: far past any use, and well inside what a Duration
        // holds (a huge value in the file would otherwise panic at start).
        const WEEK: u64 = 7 * 24 * 3600;
        let secs = |s: u64| Duration::seconds(s.min(WEEK) as i64);
        let timeout = self.timeout_secs.clamp(5, WEEK);
        crate::locate::Tuning {
            timeout: secs(timeout),
            stay: secs(self.stay_secs),
            away: secs(self.away_secs.max(30).max(timeout)),
            margin_m: if self.switch_margin_m.is_finite() {
                self.switch_margin_m.max(0.0)
            } else {
                0.5
            },
            hold: secs(self.switch_hold_secs),
            edge: secs(self.edge_timeout_secs),
            smooth: secs(self.smoothing_secs.min(60)),
        }
    }

    pub fn step(&self) -> f64 {
        self.distance_step_m.max(0.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "schema")]
    fn descriptor_covers_every_schema_field() {
        let missing = plugin_sdk_rs::config_descriptor::missing_schema_coverage(
            &config_schema().expect("schema feature is on"),
            &config_descriptor(),
            &["homecore.plugin_id"],
        );
        assert!(
            missing.is_empty(),
            "config fields missing from the descriptor: {missing:?}"
        );
    }

    #[test]
    fn an_empty_config_loads_with_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.homecore.plugin_id, "plugin.espresense");
        let t = cfg.espresense.tuning();
        assert_eq!(t.timeout.num_seconds(), 30);
        assert_eq!(t.away.num_seconds(), 300);
        assert_eq!(t.hold.num_seconds(), 5);
    }
}
