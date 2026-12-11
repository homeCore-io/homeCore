use anyhow::Result;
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

/// The plugin's own **config descriptor** — how this configuration should be
/// presented, which a JSON Schema cannot express: the repeater login as a
/// connection block, three hand-entered tables with typed pickers, units, and
/// prose. Published on the capability manifest; core serves it at
/// `GET /plugins/{id}/config/descriptor`.
///
/// Coverage note (phase 6): a published descriptor is authoritative, so an
/// omitted key is uneditable. Every key is represented except
/// `homecore.plugin_id`, which is bootstrap identity fixed at install;
/// `descriptor_covers_every_schema_field` pins that.
///
/// `devices[].buttons` and `devices[].ccis` are `Vec<u32>` *inside* a table
/// row, which needed a list control in `_columnControl` (hc-web) — a cell
/// takes them comma-separated and parses back to a JSON array. Both are read
/// by the plugin (keypad LED state on connect, VCRX contact inputs), so
/// leaving them TOML-only would have been a real gap.
///
/// RA2 has no queryable device list over LIP, so all three tables are entered
/// by hand from the integration report.
pub fn config_descriptor() -> serde_json::Value {
    use plugin_sdk_rs::config_descriptor::{Descriptor, Field, Section, Source};

    // Every table assigns a room the same way: the house's areas, with
    // free-text entry so a room can be named before it exists in core.
    let area_column = || {
        Field::select("area")
            .label("Room")
            .placeholder("Unassigned")
            .allow_create()
            .source(Source::core_resource("areas"))
    };

    Descriptor::new(PACKAGE)
        .title("Lutron RadioRA 2")
        .section(
            Section::new("repeater", "Main Repeater")
                .field(Field::note(
                    "Connects to the RA2 Main Repeater over the Lutron Integration \
                     Protocol (telnet). Enable Telnet Support in RadioRA 2 Essentials \
                     or Inclusive under the repeater's integration settings.",
                ))
                .field(
                    Field::host("lutron.host")
                        .label("Repeater host")
                        .placeholder("10.0.0.x")
                        .help("IP address of the RA2 Main Repeater."),
                )
                .field(Field::port("lutron.port").label("Port").default(23))
                .field(
                    Field::text("lutron.username")
                        .label("Username")
                        .default("lutron"),
                )
                .field(
                    Field::secret("lutron.password")
                        .label("Password")
                        .help("Telnet login set in RadioRA 2 programming."),
                )
                .field(
                    Field::number("lutron.default_fade_secs")
                        .label("Default fade")
                        .unit("secs")
                        .default(1.0)
                        .min(0)
                        .help(
                            "Fade time for dimmers, also sent with fan speed changes. \
                             Shades and switches change without a fade. Override per \
                             device in the table below.",
                        ),
                )
                .field(
                    Field::duration("lutron.hold_threshold_ms")
                        .label("Hold threshold")
                        .unit("ms")
                        .default(500)
                        .min(1)
                        .help(
                            "How long a keypad or Pico button must stay down before it \
                             reports a hold instead of a press.",
                        ),
                )
                .field(
                    Field::duration("lutron.reconnect_delay_secs")
                        .label("Reconnect delay")
                        .unit("secs")
                        .default(5)
                        .min(1)
                        .help("Backoff before retrying a dropped repeater connection."),
                ),
        )
        .section(
            Section::new("devices", "Devices")
                .field(Field::note(
                    "The Main Repeater serves its whole design at \
                     http://{repeater}/DbXmlInfo.xml, so devices can be discovered \
                     rather than typed. RadioRA 2 declares each load's type, so \
                     imported rows arrive already classified.",
                ))
                .field(
                    Field::import("import_design")
                        .label("Discover from the repeater")
                        .targets(["devices", "scenes", "time_clocks"])
                        .placeholder(
                            "Leave empty to fetch from the repeater, or paste a \
                             DbXmlInfo.xml here",
                        )
                        .help(
                            "Press Import to read the design straight from the \
                             repeater. Paste a DbXmlInfo.xml instead if this machine \
                             cannot reach it. Rows are added below for review and are \
                             not saved until you save.",
                        ),
                )
                .field(
                    Field::table("devices")
                        .label("Devices")
                        // A real RA2 project is dozens of devices — this one
                        // discovers 46 — which a card apiece makes unreadable.
                        .render("list")
                        .group_by("area")
                        // Identity for discovery: re-running it updates nothing
                        // and duplicates nothing.
                        .key_by("integration_id")
                        .help("Each row maps an RA2 integration ID to a homeCore device.")
                        .columns([
                            Field::int("integration_id").label("Integration ID"),
                            Field::text("name").label("Name"),
                            // Discovery fills this from `OutputType`, so it is
                            // rarely blank — but a hand-added row still needs
                            // answering, and a device without a kind is one the
                            // plugin will skip.
                            Field::select("kind")
                                .label("Kind")
                                .prompt_when_empty()
                                .option("dimmer", "Dimmer")
                                .option("switch", "Switch")
                                .option("shade", "Shade")
                                .option("fan_control", "Fan")
                                .option("cco_pulsed", "Contact closure (pulsed)")
                                .option("keypad", "Keypad")
                                .option("pico", "Pico remote")
                                .option("occupancy_group", "Occupancy group")
                                .option("vcrx", "Visor control receiver"),
                            area_column(),
                            // Optional in `DeviceConfig` — empty inherits
                            // `lutron.default_fade_secs`, so no `.default()`.
                            Field::number("fade_secs")
                                .label("Fade")
                                .unit("secs")
                                .min(0)
                                .placeholder("Default"),
                            // Shades only, but the renderer evaluates
                            // `visible_when` against the whole config, never a
                            // table row, so the column is always shown.
                            Field::toggle("invert_position")
                                .label("Invert position")
                                .default(false),
                            // Keypad/Pico only. The LED component is derived
                            // (+80 per the Integration Guide), so only the
                            // button numbers are entered here.
                            Field::list("buttons", "int")
                                .label("Buttons")
                                .placeholder("1, 2, 3, 4, 5, 6")
                                .help(
                                    "Button component numbers, used to read each LED's \
                                     state on connect. Pico buttons start at 2.",
                                ),
                            Field::list("all_buttons", "int")
                                .label("All buttons")
                                .placeholder("2, 3, 4, 5, 6")
                                .help(
                                    "Every pressable button, LED or not — published as \
                                     available_buttons so a rule editor can name them. \
                                     Filled in by DbXML discovery; a Pico has no LEDs, so \
                                     this is the only list that ever contains its buttons.",
                                ),
                            Field::list("button_names", "string")
                                .label("Button engravings")
                                .placeholder("Overhead On, Overhead Off")
                                .help(
                                    "What is printed on each button, in the same order as \
                                     All buttons. Filled in by DbXML discovery; leave an \
                                     entry blank where a button has no engraving.",
                                ),
                            // VCRX only.
                            Field::list("ccis", "int")
                                .label("Contact inputs")
                                .placeholder("30, 31, 32, 33")
                                .help(
                                    "CCI component numbers that report open/closed. On a \
                                     VCRX: 30 Full/Security, 31 Flash, 32 Input 1, 33 Input 2.",
                                ),
                        ]),
                ),
        )
        .section(
            Section::new("scenes", "Scenes")
                .field(Field::note(
                    "Each scene is a phantom button on the Main Repeater, published as \
                     a homeCore scene that can be activated from a rule or the app.",
                ))
                .field(
                    Field::table("scenes")
                        .label("Scenes")
                        .render("list")
                        // No `group_by`: a scene is a phantom button on the
                        // repeater and belongs to no room, so `SceneConfig` has
                        // no area to group on.
                        .key_by("button_component")
                        .columns([
                            Field::text("name").label("Name"),
                            Field::int("main_repeater_id")
                                .label("Repeater ID")
                                .default(1)
                                .help("Integration ID of the Main Repeater. Almost always 1."),
                            Field::int("button_component")
                                .label("Phantom button")
                                .help("Component number assigned to this scene in RadioRA 2 programming."),
                        ]),
                ),
        )
        .section(
            Section::new("timeclocks", "Timeclock events")
                .field(Field::note(
                    "Timeclock events can be enabled, disabled, or fired for testing. \
                     The Main Repeater has a single timeclock, so the ID is almost \
                     always 1 and events are addressed by their index within it.",
                ))
                .field(
                    Field::table("time_clocks")
                        .label("Timeclock events")
                        .render("list")
                        .group_by("area")
                        // No `key_by`: an event's identity is the pair
                        // (timeclock_id, event_index), which a single column
                        // cannot express — and the index is positional, so
                        // reordering events in RadioRA 2 silently repoints
                        // them. Better to have no identity than a wrong one
                        // that would let discovery overwrite the wrong row.
                        .columns([
                            Field::int("timeclock_id").label("Timeclock ID").default(1),
                            Field::int("event_index").label("Event index"),
                            Field::text("name").label("Name"),
                            area_column(),
                        ]),
                ),
        )
        .section(
            Section::new("logging", "Logging")
                .field(
                    Field::text("logging.level")
                        .label("Level")
                        .default("info")
                        .placeholder("info | debug | hc_lutron=debug"),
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
    pub lutron: LutronConfig,
    #[serde(default)]
    pub logging: plugin_sdk_rs::logging::LoggingConfig,
    #[serde(default)]
    pub devices: Vec<DeviceConfig>,
    #[serde(default)]
    pub scenes: Vec<SceneConfig>,
    #[serde(default)]
    pub time_clocks: Vec<TimeclockConfig>,
    /// `[[devices]]` rows left out because their kind was blank or not one
    /// this plugin knows. Filled by [`Config::parse`], never read from the
    /// file.
    #[serde(skip)]
    pub skipped_devices: Vec<SkippedDevice>,
}

/// A `[[devices]]` row that was skipped rather than failing the whole load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedDevice {
    /// Position in the `devices` table, counting from 1.
    pub row: usize,
    pub integration_id: Option<i64>,
    pub name: Option<String>,
    /// The kind as written; empty when blank or missing.
    pub kind: String,
}

impl std::fmt::Display for SkippedDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "row {}", self.row)?;
        match (&self.name, self.integration_id) {
            (Some(name), Some(id)) => write!(f, " (\"{name}\", integration ID {id})")?,
            (Some(name), None) => write!(f, " (\"{name}\")")?,
            (None, Some(id)) => write!(f, " (integration ID {id})")?,
            (None, None) => {}
        }
        if self.kind.is_empty() {
            write!(f, ": no kind")
        } else {
            write!(f, ": unknown kind \"{}\"", self.kind)
        }
    }
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Cannot read config {path}: {e}"))?;
        Self::parse(&text).map_err(|e| anyhow::anyhow!("Config parse error in {path}: {e}"))
    }

    /// Parse a config, skipping (and listing in `skipped_devices`) any
    /// `[[devices]]` row whose kind is blank, missing or unknown, as the
    /// descriptor promises. One such row must not stop every other device
    /// from loading. Any other error still fails the load.
    pub fn parse(text: &str) -> Result<Self> {
        let mut table: toml::Table = toml::from_str(text)?;
        let mut skipped = Vec::new();
        if let Some(toml::Value::Array(rows)) = table.get_mut("devices") {
            let mut kept = Vec::with_capacity(rows.len());
            for (i, row) in std::mem::take(rows).into_iter().enumerate() {
                match unusable_kind(&row) {
                    Some(kind) => skipped.push(SkippedDevice {
                        row: i + 1,
                        integration_id: row.get("integration_id").and_then(toml::Value::as_integer),
                        name: row
                            .get("name")
                            .and_then(toml::Value::as_str)
                            .map(str::trim)
                            .filter(|n| !n.is_empty())
                            .map(String::from),
                        kind,
                    }),
                    None => kept.push(row),
                }
            }
            *rows = kept;
        }
        let mut cfg: Config = toml::Value::Table(table).try_into()?;
        cfg.skipped_devices = skipped;
        Ok(cfg)
    }
}

/// The kind as written when a device row's kind is blank, missing or not one
/// this plugin knows (empty for blank or missing); `None` when it is usable.
fn unusable_kind(row: &toml::Value) -> Option<String> {
    let Some(kind) = row.get("kind") else {
        return Some(String::new());
    };
    match kind.as_str() {
        Some(s) if s.trim().is_empty() => Some(String::new()),
        Some(s) => {
            if toml::Value::String(s.to_string())
                .try_into::<DeviceKind>()
                .is_ok()
            {
                None
            } else {
                Some(s.to_string())
            }
        }
        None => Some(kind.to_string()),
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
// Lutron RA2 connection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LutronConfig {
    pub host: String,
    #[serde(default = "default_lip_port")]
    pub port: u16,
    #[serde(default = "default_username")]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_fade_secs")]
    pub default_fade_secs: f64,
    #[serde(default = "default_hold_threshold_ms")]
    pub hold_threshold_ms: u64,
    #[serde(default = "default_reconnect_delay_secs")]
    pub reconnect_delay_secs: u64,
}

impl Default for LutronConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: default_lip_port(),
            username: default_username(),
            password: String::new(),
            default_fade_secs: default_fade_secs(),
            hold_threshold_ms: default_hold_threshold_ms(),
            reconnect_delay_secs: default_reconnect_delay_secs(),
        }
    }
}

fn default_lip_port() -> u16 {
    23
}
fn default_username() -> String {
    "lutron".into()
}
fn default_fade_secs() -> f64 {
    1.0
}
fn default_hold_threshold_ms() -> u64 {
    500
}
fn default_reconnect_delay_secs() -> u64 {
    5
}

// ---------------------------------------------------------------------------
// Device config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Dimmer,
    Switch,
    /// Motorized shade — published as homeCore `cover`, stubbed for phase 2.
    Shade,
    /// Ceiling fan controller — discrete speeds over the same `#OUTPUT` levels
    /// a dimmer uses. RA2 calls it `CEILING_FAN_TYPE`.
    FanControl,
    /// A *pulsed* contact-closure output (`CCO_PULSED`) — a momentary relay,
    /// typically a garage door or gate trigger.
    ///
    /// Published as a `scene` rather than a switch, because that is what it
    /// behaves like: it accepts `{"activate": true}` and does not latch. A
    /// switch would give the UI a toggle that never stays on. *Maintained*
    /// CCOs are not a kind of their own — they latch, so `Switch` is already
    /// the correct model.
    CcoPulsed,
    /// Wall keypad — publishes button press/release/hold/double_click events and
    /// LED state; accepts set_led and press_button commands.
    Keypad,
    /// Pico wireless remote — publishes button events only; truly read-only
    /// (no LEDs, no outbound commands).  Pico button component numbers start at 2:
    ///   Button 1 = component 2, Button 2 = component 3,
    ///   Raise = component 5,    Lower = component 6.
    Pico,
    /// Occupancy sensor group — publishes occupied/vacant, read-only.
    OccupancyGroup,
    /// Visor Control Receiver (RR-VCRX) — 6 buttons with LEDs (like Keypad)
    /// plus Contact Closure Inputs (CCIs) that report open/closed state.
    /// Button LEDs use standard +80 offset (component 81-86).
    /// CCI components are typically 31-34.
    Vcrx,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DeviceConfig {
    pub integration_id: u32,
    pub name: String,
    pub kind: DeviceKind,
    pub area: Option<String>,
    /// Per-device fade time override (seconds).  Falls back to lutron.default_fade_secs.
    pub fade_secs: Option<f64>,
    /// Invert cover position: false = Lutron native (0=open, 100=closed),
    /// true = inverted (0=closed, 100=open).
    #[serde(default)]
    pub invert_position: bool,
    /// Button component numbers on this keypad (e.g. [1, 2, 3, 4, 5, 6] for a
    /// 6-button seeTouch keypad).  Used to query each button's LED state on
    /// connect.  Ignored for non-keypad kinds.  Per the Lutron Integration Guide,
    /// LED component = button component + 80; this offset is applied automatically.
    #[serde(default)]
    pub buttons: Vec<u32>,
    /// Every button a person can press on this device, LED or not.
    ///
    /// Distinct from `buttons`, which is the LED-query list and is empty on a
    /// Pico. This is what gets published as `available_buttons` so a UI can
    /// name the buttons rather than asking for a component number. Populated
    /// by DbXML discovery; empty on a config written before that existed, in
    /// which case the device simply reports no catalogue.
    #[serde(default)]
    pub all_buttons: Vec<u32>,
    /// What Lutron engraved on each button, positionally matching
    /// `all_buttons`, empty where a button carries no engraving.
    ///
    /// Parallel rather than a map because that is what a config file can show
    /// legibly and a descriptor can render. Published alongside the numbers so
    /// a UI can offer "Overhead On" instead of "button 3".
    #[serde(default)]
    pub button_names: Vec<String>,
    /// CCI (Contact Closure Input) component numbers on a VCRX device.
    /// These report open/closed state via ~DEVICE press/release events.
    /// VCRX components are 30 (Full/Security), 31 (Flash), 32 (Input 1) and
    /// 33 (Input 2), per the Integration Guide.  Ignored for non-VCRX kinds.
    #[serde(default)]
    pub ccis: Vec<u32>,
}

impl DeviceConfig {
    /// Local device id: the integration ID (`lutron.12`). One instance talks
    /// to one main repeater, so no hub part; a second repeater is a second
    /// instance (`lutron-2.12`).
    pub fn local_id(&self) -> String {
        numeric_local_id(&[&self.integration_id.to_string()])
    }

    /// TRANSITION(plugin-identity): the id this device had before ids carried
    /// their instance, `lutron_{integration_id}`, sent as `previous_id` so
    /// core renames it. Goes with the transition layer.
    pub fn previous_id(&self) -> String {
        format!("lutron_{}", self.integration_id)
    }
}

/// A local id made of a word and numbers, which [`plugin_sdk_rs::local_id`]
/// always accepts.
fn numeric_local_id(parts: &[&str]) -> String {
    plugin_sdk_rs::local_id(parts).expect("words and numbers are a valid local id")
}

// ---------------------------------------------------------------------------
// Timeclock config
// ---------------------------------------------------------------------------

/// A single schedulable event on a Lutron RadioRA2 timeclock.
///
/// The RA2 main repeater supports one timeclock (ID 1).  Events are addressed
/// by index within that timeclock.  Two operations are supported:
///   - Enable/Disable: `#TIMECLOCK,{id},6,{event_index},{1=Enable|2=Disable}`
///   - Execute (test trigger): `#TIMECLOCK,{id},5,{event_index}`
///
/// homeCore device ID: `<instance>.tc_{timeclock_id}_{event_index}`
/// State published:    `{ "enabled": true|false }`
/// Commands accepted:  `{ "enable": true|false }`, `{ "execute": true }`
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TimeclockConfig {
    /// Lutron timeclock integration ID (almost always 1 for the Main Repeater).
    pub timeclock_id: u32,
    /// Event index within the timeclock (as assigned in RadioStar programming).
    pub event_index: u32,
    /// Human-readable name for this timeclock event.
    pub name: String,
    /// Optional homeCore area tag.
    pub area: Option<String>,
}

impl TimeclockConfig {
    /// Local device id: `tc_{timeclock_id}_{event_index}` (`lutron.tc_1_3`).
    pub fn local_id(&self) -> String {
        numeric_local_id(&[
            "tc",
            &self.timeclock_id.to_string(),
            &self.event_index.to_string(),
        ])
    }

    /// TRANSITION(plugin-identity): the id this event had before ids carried
    /// their instance, sent as `previous_id` so core renames it. Goes with the
    /// transition layer.
    pub fn previous_id(&self) -> String {
        format!("lutron_tc_{}_{}", self.timeclock_id, self.event_index)
    }
}

// ---------------------------------------------------------------------------
// Scene config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SceneConfig {
    pub name: String,
    /// Integration ID of the Main Repeater, almost always 1. Optional, and 1
    /// when left out, as the descriptor shows.
    #[serde(default = "default_main_repeater_id")]
    pub main_repeater_id: u32,
    /// Phantom button component number assigned in RadioStar.
    pub button_component: u32,
}

fn default_main_repeater_id() -> u32 {
    1
}

impl SceneConfig {
    /// Local device id: `scene_{main_repeater_id}_{button_component}`, the
    /// phantom button the scene lives on (`lutron.scene_1_5`), so renaming
    /// the scene in RadioStar keeps its id.
    pub fn local_id(&self) -> String {
        numeric_local_id(&[
            "scene",
            &self.main_repeater_id.to_string(),
            &self.button_component.to_string(),
        ])
    }

    /// TRANSITION(plugin-identity): the id this scene had before ids carried
    /// their instance, `lutron_scene_{slug of its name}` from the name it has
    /// now, sent as `previous_id` so core renames it. Goes with the transition
    /// layer.
    pub fn previous_id(&self) -> String {
        let slug = self
            .name
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect::<String>();
        format!("lutron_scene_{slug}")
    }
}

#[cfg(all(test, feature = "schema"))]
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
        assert_eq!(cfg.homecore.plugin_id, "plugin.lutron");
    }

    /// ...and an explicit section still wins, which is how this kind of fix
    /// usually goes wrong.
    #[test]
    fn an_explicit_homecore_section_beats_the_defaults() {
        let cfg: Config = toml::from_str("[homecore]\nbroker_host = \"10.0.0.5\"\n").unwrap();
        assert_eq!(cfg.homecore.broker_host, "10.0.0.5");
        assert_eq!(cfg.homecore.plugin_id, "plugin.lutron");
    }
    use super::*;

    /// A published descriptor is *authoritative* — the editor renders it
    /// instead of deriving from the schema — so any omitted config field
    /// becomes uneditable (the class of bug that dropped four hc-sonos logging
    /// settings, `5bccebf`). The check lives in the SDK; every leaf must be in
    /// the descriptor or a justified omission. It descends into arrays of
    /// objects, so the three tables are checked column by column too.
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
}

/// This plugin's own id as published. A copy of it runs as another id
/// (`plugin.lutron-2`), read from `[homecore] plugin_id`.
pub const PACKAGE: &str = "plugin.lutron";

#[cfg(test)]
mod load_tests {
    use super::*;

    /// The descriptor says a device without a kind is skipped. It used to
    /// fail the whole load instead: one hand-added row left blank and no
    /// device loaded at all.
    #[test]
    fn a_blank_kind_row_is_skipped_and_the_rest_load() {
        let cfg = Config::parse(
            r#"
            [[devices]]
            integration_id = 10
            name = "Kitchen"
            kind = "dimmer"

            [[devices]]
            integration_id = 11
            name = "Hall"
            kind = ""

            [[devices]]
            integration_id = 12
            name = "Porch"
            kind = "switch"
            "#,
        )
        .expect("one blank kind must not fail the load");
        let ids: Vec<u32> = cfg.devices.iter().map(|d| d.integration_id).collect();
        assert_eq!(ids, vec![10, 12]);
        assert_eq!(
            cfg.skipped_devices,
            vec![SkippedDevice {
                row: 2,
                integration_id: Some(11),
                name: Some("Hall".into()),
                kind: String::new(),
            }]
        );
        assert_eq!(
            cfg.skipped_devices[0].to_string(),
            "row 2 (\"Hall\", integration ID 11): no kind"
        );
    }

    #[test]
    fn missing_and_unknown_kinds_are_skipped_too() {
        let cfg = Config::parse(
            r#"
            [[devices]]
            integration_id = 20
            name = "No kind"

            [[devices]]
            integration_id = 21
            name = "Typo"
            kind = "dimer"

            [[devices]]
            integration_id = 22
            name = "Blank"
            kind = "   "

            [[devices]]
            integration_id = 23
            name = "Shade"
            kind = "shade"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.devices.len(), 1);
        assert_eq!(cfg.devices[0].kind, DeviceKind::Shade);
        let rows: Vec<(usize, &str)> = cfg
            .skipped_devices
            .iter()
            .map(|s| (s.row, s.kind.as_str()))
            .collect();
        assert_eq!(rows, vec![(1, ""), (2, "dimer"), (3, "")]);
        assert_eq!(
            cfg.skipped_devices[1].to_string(),
            "row 2 (\"Typo\", integration ID 21): unknown kind \"dimer\""
        );
    }

    /// Only the kind is forgiven: a row broken some other way still fails,
    /// rather than vanishing without a word.
    #[test]
    fn other_row_errors_still_fail_the_load() {
        let err = Config::parse(
            r#"
            [[devices]]
            name = "No ID"
            kind = "dimmer"
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("integration_id"), "{err}");
    }

    #[test]
    fn a_config_with_every_kind_set_skips_nothing() {
        let cfg = Config::parse(
            r#"
            [[devices]]
            integration_id = 1
            name = "Fan"
            kind = "fan_control"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.devices.len(), 1);
        assert!(cfg.skipped_devices.is_empty());
    }

    /// Local ids from the repeater's numbers: a device by its integration ID,
    /// a timeclock event by clock and event, a scene by the phantom button it
    /// lives on (not its name, so a rename keeps it). Each is valid as it is,
    /// and the previous ids are exactly the old formulas (TRANSITION).
    #[test]
    fn ids_new_and_previous() {
        let cfg = Config::parse(
            r#"
            [[devices]]
            integration_id = 72
            name = "Hallway 6 Button"
            kind = "keypad"

            [[time_clocks]]
            timeclock_id = 1
            event_index = 3
            name = "Sunset"

            [[scenes]]
            name = "Ext. Flash"
            button_component = 5

            [[scenes]]
            name = "Deck On"
            main_repeater_id = 2
            button_component = 17
            "#,
        )
        .unwrap();
        let d = &cfg.devices[0];
        assert_eq!(d.local_id(), "72");
        assert_eq!(d.previous_id(), "lutron_72");
        let tc = &cfg.time_clocks[0];
        assert_eq!(tc.local_id(), "tc_1_3");
        assert_eq!(tc.previous_id(), "lutron_tc_1_3");
        assert_eq!(cfg.scenes[0].local_id(), "scene_1_5");
        assert_eq!(cfg.scenes[0].previous_id(), "lutron_scene_ext__flash");
        assert_eq!(cfg.scenes[1].local_id(), "scene_2_17");
        assert_eq!(cfg.scenes[1].previous_id(), "lutron_scene_deck_on");
        for local in [
            d.local_id(),
            tc.local_id(),
            cfg.scenes[0].local_id(),
            cfg.scenes[1].local_id(),
        ] {
            // Already as the SDK would build it: nothing for it to change.
            assert_eq!(plugin_sdk_rs::local_id(&[&local]).as_deref(), Some(&*local));
        }
    }

    /// The descriptor shows 1 for the repeater ID, so a scene that leaves it
    /// out must load with 1, not fail as a missing field.
    #[test]
    fn a_scene_without_main_repeater_id_gets_1() {
        let cfg = Config::parse(
            r#"
            [[scenes]]
            name = "Evening"
            button_component = 3

            [[scenes]]
            name = "Away"
            main_repeater_id = 2
            button_component = 4
            "#,
        )
        .expect("main_repeater_id is optional");
        assert_eq!(cfg.scenes[0].main_repeater_id, 1);
        assert_eq!(cfg.scenes[1].main_repeater_id, 2);
    }
}
