//! Device capability schema — describes the meaning, range, and writability
//! of each attribute on a device so UIs can render appropriate controls.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Full schema for one device — what can be *written* (`attributes`) and what
/// can be *done* (`actions`).
///
/// The two halves are complementary, not alternatives. An attribute write is
/// `{"source": "Netflix"}`; an action is `{"action": "launch_app", "app":
/// "Netflix"}`. Both reach the plugin through the same `devices/{id}/cmd`
/// topic, so declaring them costs no new transport.
///
/// **A plugin that declares an attribute `writable` is promising it accepts an
/// attribute-style write of it.** Not every plugin does — a plugin whose
/// command handler dispatches only on `action` must declare its attributes
/// read-only and expose everything through [`DeviceAction`], or clients will
/// render controls that the plugin rejects.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceSchema {
    pub attributes: HashMap<String, AttributeSchema>,
    /// Action-style commands this device accepts. Absent on every device that
    /// predates the descriptor, which is why it defaults to empty and is
    /// omitted from the wire form when it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<DeviceAction>,
    /// The readings this device is *for*, most important first.
    ///
    /// [`AttributeCategory`] demotes what is not the point of the device; this
    /// ranks what is left. A temperature/humidity sensor leads with
    /// temperature, and a multi-sensor that reports motion leads with motion —
    /// a client that has to pick one row cannot work either out from an
    /// unordered map, and `attributes` is a `HashMap`, so "the first one" is
    /// not even stable between reads.
    ///
    /// Usually derived rather than declared: [`DeviceSchema::fill_primary`]
    /// works it out from the device's type, so a plugin says nothing and still
    /// ranks correctly. A plugin that knows better sets it and keeps it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub primary: Vec<String>,
}

/// The readings a device of this type exists to report, in the order a person
/// reads them.
///
/// Keyed on the `device_type` a plugin registers, which is the thing that
/// already says what a device *is* — so a temperature sensor leads with
/// temperature without any plugin declaring it.
fn readings_for_type(device_type: &str) -> &'static [&'static str] {
    match device_type {
        "light" => &["on", "brightness_pct", "color_temp", "color_xy"],
        "switch" | "virtual_switch" => &["on"],
        "fan" => &["on", "speed", "speed_pct"],
        "cover" => &["position"],
        "lock" => &["locked"],
        "contact_sensor" => &["open", "contact"],
        "motion_sensor" | "occupancy_sensor" => &["motion", "occupied", "occupancy"],
        "water_sensor" => &["water_detected"],
        "temperature_sensor" => &["temperature", "humidity"],
        "sensor" => &["value"],
        "binary_sensor" => &["on", "state"],
        "thermostat" => &["current_temperature", "setpoint", "mode"],
        "media_player" => &["state"],
        "scene" => &["active", "on"],
        "timer" => &["state", "remaining_secs"],
        "counter" => &["count"],
        // A mode is on or off, and reports what drove it.
        "mode" => &["on"],
        "group" | "schedule" => &["active"],
        "threshold" => &["above"],
        _ => &[],
    }
}

/// How much a reading matters when its device's type does not say — a Z-Wave
/// node is `zwave` and nothing more, whatever it reports.
///
/// **A multi-sensor that reports motion is a motion sensor.** Presence and
/// safety come before measurement, and measurement before everything else.
const READING_RANK: [&str; 23] = [
    "motion",
    "occupancy",
    "occupied",
    "open",
    "contact",
    "water_detected",
    "smoke",
    "co_detected",
    "tampered",
    "locked",
    "on",
    "active",
    "state",
    "position",
    "speed",
    "brightness_pct",
    "current_temperature",
    "temperature",
    "humidity",
    "illuminance",
    "lux",
    "power_w",
    "value",
];

impl DeviceSchema {
    /// Work out [`primary`](Self::primary) from the device's type, unless the
    /// plugin already said.
    ///
    /// Deterministic by construction: the type's own readings first, then
    /// anything else that is not housekeeping by [`READING_RANK`], then the
    /// remainder alphabetically. Sorting the tail matters — `attributes` is a
    /// `HashMap`, so an unsorted tail would reorder itself between reads and a
    /// client would show a different headline each refresh.
    pub fn fill_primary(&mut self, device_type: Option<&str>) {
        if !self.primary.is_empty() {
            return;
        }

        let mut candidates: Vec<String> = self
            .attributes
            .iter()
            .filter(|(_, a)| a.category.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        candidates.sort();

        let mut ordered: Vec<String> = Vec::with_capacity(candidates.len());
        let take = |name: &str, out: &mut Vec<String>, left: &mut Vec<String>| {
            if let Some(i) = left.iter().position(|c| c == name) {
                out.push(left.remove(i));
            }
        };

        for name in readings_for_type(device_type.unwrap_or("")) {
            take(name, &mut ordered, &mut candidates);
        }
        for name in READING_RANK {
            take(name, &mut ordered, &mut candidates);
        }
        ordered.append(&mut candidates);
        self.primary = ordered;
    }
}

/// One declared command: what it is called on the wire, how to label it, and
/// the parameters it takes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceAction {
    /// The `action` value sent on the wire — `launch_app`, `volume_up`.
    pub id: String,
    /// Imperative and complete: "Launch a channel", not "launch".
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Grouping hint for pickers — "Transport", "Navigation", "Power". Free
    /// form; a client that does not recognise it lists it last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Semantic icon name, not a font codepoint — each client maps it to its
    /// own set, and an unknown name falls back to a generic glyph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ParamSpec>,
    /// The attribute this action supersedes, if any. Without it a Roku offers
    /// both a writable `source` and a `select_source` action for the same
    /// thing; a client must suppress the attribute when an action claims it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<String>,
    /// Prose template for rule sentences and previews. `{param}` and the
    /// reserved `{device}` interpolate: "launch {app} on {device}".
    ///
    /// Load-bearing, not decoration: a client that cannot phrase a payload
    /// shows the user raw JSON in their rule list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence: Option<String>,
    /// Prompt shown before running it — unlocking a door, opening a garage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
    /// `admin` keeps the action for admins: core refuses it to anyone else
    /// who sends it (a device command, a scene, an alert's button) and to
    /// anyone else saving a rule or scene that holds it. Every other level
    /// asks only for what commanding the device always has.
    #[serde(default)]
    pub requires_role: crate::plugin_capabilities::RequiresRole,
}

/// One parameter of a [`DeviceAction`].
///
/// Deliberately not the frozen v1 `plugin_capabilities::Action::params`
/// JSON-Schema-lite blob. That subset is enough for a management drawer form
/// and is frozen; device commands render as controls inside a rule sentence and
/// need units, steps, live option sources and labels. Two types, no version
/// bump on a shipped spec.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ParamSpec {
    /// Key this parameter occupies in the payload object.
    pub name: String,
    pub kind: ParamKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// A fixed option set. Mutually exclusive with `options_from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<ParamOption>>,
    /// Where a live option set comes from.
    ///
    /// Decoded leniently: a source shape this build does not understand
    /// becomes `None` — the parameter loses its picker, not the device its
    /// whole schema.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_option_source"
    )]
    pub options_from: Option<OptionSource>,
}

/// An `options_from` this build cannot parse degrades to `None` rather than
/// failing the enclosing `DeviceSchema`. One unrecognised source must not cost
/// a device every control it has.
fn lenient_option_source<'de, D>(d: D) -> Result<Option<OptionSource>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<serde_json::Value>::deserialize(d)?;
    Ok(raw.and_then(|v| serde_json::from_value(v).ok()))
}

/// One fixed option. `label` falls back to `value` when absent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ParamOption {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The data kind of a parameter — this is what picks the control.
///
/// A closed set. An unknown kind from a newer core degrades to [`ParamKind::Json`]
/// rather than failing the whole schema, so one unrecognised action never
/// blanks a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamKind {
    Bool,
    Int,
    Float,
    String,
    /// One of a fixed or live option set — see `options` / `options_from`.
    Enum,
    /// Seconds. Rendered as a duration, not a bare number.
    Duration,
    /// Another device's id — grouping a speaker, targeting a remote.
    DeviceRef,
    ColorTemp,
    ColorXy,
    ColorRgb,
    /// Opaque. A raw-JSON box is the control a typed picker exists to abolish,
    /// so this is a last resort and clients may decline to render it.
    Json,
}

/// Hand-written so an unrecognised kind lands on [`ParamKind::Json`] instead of
/// failing the whole schema. Deriving `Deserialize` would reject it, and the
/// blast radius of a newer core adding a kind would be every control on the
/// device rather than the one parameter.
impl<'de> Deserialize<'de> for ParamKind {
    fn deserialize<D>(d: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(d)?;
        Ok(match s.as_str() {
            "bool" => Self::Bool,
            "int" => Self::Int,
            "float" => Self::Float,
            "string" => Self::String,
            "enum" => Self::Enum,
            "duration" => Self::Duration,
            "device_ref" => Self::DeviceRef,
            "color_temp" => Self::ColorTemp,
            "color_xy" => Self::ColorXy,
            "color_rgb" => Self::ColorRgb,
            _ => Self::Json,
        })
    }
}

/// Where a parameter's live option set comes from.
///
/// The reason a client can offer "Netflix" without knowing what a Roku channel
/// is: the plugin says which of its own published attributes holds the list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum OptionSource {
    /// A state attribute on *this* device holding a list. Entries may be plain
    /// strings, or objects from which `label_key` / `value_key` select.
    Attribute {
        attribute: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_key: Option<String>,
    },
    /// Other devices. What grouping needs, and what an attribute can never
    /// express because the answer does not live on this device.
    Devices {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        facet: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_id: Option<String>,
        #[serde(default)]
        exclude_self: bool,
    },
    /// Hub collections.
    Modes,
    Scenes,
}

/// Why an attribute exists, borrowed from Home Assistant's `entity_category`
/// because a porter arrives with it already decided.
///
/// This is a *presentation* distinction, not a permission one: a diagnostic
/// attribute is as readable as any other, it simply is not what the device is
/// for. Clients are expected to group or fold these rather than hide them —
/// battery level matters exactly when it is low.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributeCategory {
    /// Health and connectivity: battery, RSSI, firmware version, uptime.
    Diagnostic,
    /// Settings that shape how the device behaves rather than reporting what
    /// it is doing — a sensitivity threshold, a reporting interval.
    Config,
}

impl AttributeCategory {
    /// The category a conventionally-named attribute belongs to, or `None`
    /// when the name says nothing — which means primary.
    ///
    /// **One lexicon, in the crate that defines the field.** Every plugin
    /// publishes a battery under the same name, so each one deciding for
    /// itself is three chances to disagree; and while nobody decides, clients
    /// keep the list instead. hc-web-lit carries exactly this set as
    /// `UNDECLARED_HOUSEKEEPING`, described in its own comment as a stopgap
    /// for a gap that is filed — a client hardcoding plugin semantics, which
    /// is what [`DeviceAction`] and [`BoolStates`] exist to stop.
    ///
    /// Only names whose meaning is fixed across every integration belong here.
    /// A plugin that knows something this cannot — that its `unit` is metadata
    /// about a reading rather than a setting — still sets the category itself.
    pub fn for_name(name: &str) -> Option<Self> {
        // The `_unit` sibling is homeCore convention: `temperature` carries
        // `temperature_unit`, and the sibling is never the reading.
        if name.ends_with("_unit") {
            return Some(Self::Diagnostic);
        }
        // **A capability advertisement is not a reading.** `supports_dimming`,
        // `supports_find_remote`, `supports_tv_power_control` — these say what
        // the integration can do, not what the house is telling you, and they
        // do not change while you watch. 69 of them across 184 devices read as
        // ordinary boolean state, so a client listing a light's attributes
        // offered "Not supports_color_xy" beside whether the light was on.
        //
        // Only the `supports_` prefix, which can mean nothing else. `is_tv`
        // and its neighbours are the same kind of fact, but that prefix is not
        // reserved — a plugin may one day publish an `is_open` that really is
        // the reading — so those are marked by the plugin that knows.
        if name.starts_with("supports_") {
            return Some(Self::Diagnostic);
        }
        match name {
            // Health and connectivity.
            "battery" | "battery_pct" | "battery_low" | "battery_kind" | "battery_state"
            | "rssi" | "lqi" | "signal_strength" | "link_quality" | "firmware" | "sw_version"
            | "hw_version" | "uptime" | "last_seen" => Some(Self::Diagnostic),
            // What the thing is and where it lives, as opposed to what it is
            // doing. A device's own record already carries these; republished
            // as attributes they are never the reading anyone came for.
            "ip" | "mac" | "model" | "manufacturer" | "serial" | "serial_number" | "name"
            | "area" | "location" | "kind" | "bridge_id" | "resource_id" | "node_id" => {
                Some(Self::Diagnostic)
            }
            _ => None,
        }
    }
}

/// One value an `Enum` attribute can take: what to send, what to call it, and
/// what to draw for it.
///
/// **Attributes were behind action parameters here.** `ParamSpec.options` has
/// carried `value` + `label` since actions existed, while an attribute's
/// options were bare strings — so a thermostat's `medium-high` reached every
/// client as `medium-high` and each one prettified it alone. Booleans were
/// better served than enums: [`BoolStates`] names both states of a `bool` and
/// enums had no equivalent.
///
/// Both forms are accepted, so nothing that already ships has to change:
/// `"cool"` and `{"value": "cool", "label": "Cooling", "icon": "snowflake"}`
/// are both valid, and one that carries neither extra is written back out as
/// the bare string it came in as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeOption {
    /// The value on the wire — what a write actually sends.
    pub value: String,
    /// What to call it. Absent means the client humanises `value` itself, as
    /// every client does today.
    pub label: Option<String>,
    /// Semantic icon name, not a font codepoint — the same convention
    /// [`DeviceAction::icon`] already uses, so a client maps it through its own
    /// set and falls back visibly on a name it does not know.
    pub icon: Option<String>,
}

impl AttributeOption {
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: None,
            icon: None,
        }
    }

    pub fn labelled(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    /// Whether this option says anything a bare string could not.
    fn is_bare(&self) -> bool {
        self.label.is_none() && self.icon.is_none()
    }
}

impl From<&str> for AttributeOption {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for AttributeOption {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl Serialize for AttributeOption {
    /// A bare option goes back on the wire as the string it was, so adding
    /// this type changed no payload that existed before it.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.is_bare() {
            return serializer.serialize_str(&self.value);
        }
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("value", &self.value)?;
        if let Some(label) = &self.label {
            map.serialize_entry("label", label)?;
        }
        if let Some(icon) = &self.icon {
            map.serialize_entry("icon", icon)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for AttributeOption {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Bare(String),
            Rich {
                value: String,
                #[serde(default)]
                label: Option<String>,
                #[serde(default)]
                icon: Option<String>,
            },
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Bare(value) => Self::new(value),
            Wire::Rich { value, label, icon } => Self { value, label, icon },
        })
    }
}

/// Describes a single attribute.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttributeSchema {
    /// Data kind — determines which UI control to render.
    pub kind: AttributeKind,
    /// Whether this attribute accepts write commands.
    #[serde(default = "default_true")]
    pub writable: bool,
    /// Human-readable label (falls back to attribute name if absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Physical unit label shown next to controls (e.g. "%", "K", "°C").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Minimum value for numeric kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// Maximum value for numeric kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Step size for sliders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// Fixed option list for `Enum` kind.
    ///
    /// Each option is a bare value, or a value with a label and an icon. The
    /// two forms are the same field: a plain string decodes with both extras
    /// absent and **serialises back as a plain string**, so a declaration that
    /// says nothing new puts nothing new on the wire.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<AttributeOption>>,
    /// What kind of thing this reading is *for*, when it is not the point of
    /// the device.
    ///
    /// A door lock reports whether it is locked; it also reports battery,
    /// signal strength and firmware. Rendering all four the same way buries
    /// the one an operator came for. Home Assistant solved this with
    /// `entity_category`, and a faithful port of any integration arrives with
    /// the distinction already made — without somewhere to put it, the porter
    /// either loses it or drops the data.
    ///
    /// Absent means primary: the ordinary case stays untouched, and every
    /// attribute declared before this existed keeps its meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<AttributeCategory>,
    /// What this attribute's two states are *called*, for `Bool` kind.
    ///
    /// Absent on every attribute that predates this field, and meaningless on
    /// the non-boolean kinds, which is why it is optional rather than defaulted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub states: Option<BoolStates>,
}

/// The names of a boolean attribute's two states, in the device's own words.
///
/// **A boolean attribute is two events, not one.** A contact sensor has a single
/// `open` attribute, so a client that lists *attributes* offers one row — and
/// closing the door becomes "open, but Not", a logic gate standing in for a word
/// the device already knows. Closed is not the absence of open; it is the other
/// half of the same attribute, and it needs its own name to get its own row.
///
/// Clients used to carry a hard-coded lexicon for this (`open`/`closed`,
/// `locked`/`unlocked`, and the fact that `contact` is *inverted* — contact
/// CLOSED means the door is shut). That is the client guessing at plugin
/// semantics, which is exactly what [`DeviceAction`] was introduced to stop.
/// The plugin knows; let it say so.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoolStates {
    /// What the device is when the attribute reads `true`.
    pub when_true: StateLabel,
    /// What it is when the attribute reads `false`.
    pub when_false: StateLabel,
}

/// One state of a boolean attribute: what it *is*, and what it does to get there.
///
/// Two forms because English will not derive one from the other — `open` →
/// "opens", but `locked` → "locks" and `motion` → "detects motion". A condition
/// reads the adjective ("while the door is open") and a trigger reads the verb
/// ("when the door opens").
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateLabel {
    /// The adjective: `open`, `closed`, `locked`, `unlocked`.
    pub label: String,
    /// The transition verb: `opens`, `closes`, `locks`, `detects motion`.
    ///
    /// Optional because it is the one a plugin is most likely to get wrong in a
    /// second language, and because `becomes {label}` is a serviceable fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verb: Option<String>,
}

impl StateLabel {
    /// A state named only by its adjective; the verb falls back to `becomes …`.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            verb: None,
        }
    }

    /// A state with both forms — `StateLabel::verbed("open", "opens")`.
    pub fn verbed(label: impl Into<String>, verb: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            verb: Some(verb.into()),
        }
    }

    /// What a trigger should say. Never empty, so a client always has a row
    /// label without needing a lexicon of its own.
    pub fn transition(&self) -> String {
        self.verb
            .clone()
            .unwrap_or_else(|| format!("becomes {}", self.label))
    }
}

impl BoolStates {
    /// The common case: two adjectives, verbs left to the fallback.
    pub fn new(when_true: impl Into<String>, when_false: impl Into<String>) -> Self {
        Self {
            when_true: StateLabel::new(when_true),
            when_false: StateLabel::new(when_false),
        }
    }

    /// The state matching a reading.
    pub fn get(&self, value: bool) -> &StateLabel {
        if value {
            &self.when_true
        } else {
            &self.when_false
        }
    }
}

/// Mirrors the *serde* defaults exactly, so a schema built in Rust and one
/// parsed from an absent-field wire form describe the same device.
///
/// Written by hand rather than derived for that reason: `#[derive(Default)]`
/// would make `writable` false while [`default_true`] makes it true, and two
/// different defaults for one field is the sort of thing that is only ever
/// found from the outside, by a control that will not work.
impl Default for AttributeSchema {
    fn default() -> Self {
        Self {
            kind: AttributeKind::Json,
            writable: true,
            display_name: None,
            unit: None,
            min: None,
            max: None,
            step: None,
            options: None,
            category: None,
            states: None,
        }
    }
}

impl AttributeSchema {
    /// An attribute of [`kind`](AttributeKind) with everything else defaulted.
    ///
    /// Prefer this and `..Default::default()` over a full struct literal:
    /// adding a field to this struct has now twice broken every plugin that
    /// spelled all of them out.
    pub fn new(kind: AttributeKind) -> Self {
        Self {
            kind,
            ..Default::default()
        }
    }

    /// A read-only attribute — the common case for a sensor.
    pub fn read_only(kind: AttributeKind) -> Self {
        Self {
            kind,
            writable: false,
            ..Default::default()
        }
    }

    /// Name this attribute's two boolean states. See [`BoolStates`].
    pub fn with_states(mut self, states: BoolStates) -> Self {
        self.states = Some(states);
        self
    }

    /// Give the attribute a display label.
    pub fn labelled(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributeKind {
    /// Boolean on/off.
    Bool,
    /// Whole number.
    Integer,
    /// Floating-point number.
    Float,
    /// Free-form text.
    String,
    /// One of a fixed set of string values (use `options` field).
    Enum,
    /// CIE 1931 xy colour point: `{ "x": f64, "y": f64 }`.
    ColorXy,
    /// sRGB colour: `{ "r": u8, "g": u8, "b": u8 }`.
    ColorRgb,
    /// Colour temperature in Kelvin (integer; use `min`/`max` for range).
    ColorTemp,
    /// Opaque — display as raw JSON, no dedicated control.
    Json,
}

#[cfg(test)]
mod tests {

    /// **The compatibility promise.** A declaration that says nothing new puts
    /// nothing new on the wire — a bare option goes back out as the string it
    /// came in as, so a client that hard-casts `options` to a list of strings
    /// keeps working until the plugin actually declares a label.
    #[test]
    fn a_bare_option_is_unchanged_by_the_round_trip() {
        let attr = AttributeSchema {
            options: Some(vec!["off".into(), "low".into(), "high".into()]),
            ..AttributeSchema::new(AttributeKind::Enum)
        };
        let wire = serde_json::to_value(&attr).unwrap();
        assert_eq!(wire["options"], serde_json::json!(["off", "low", "high"]));
    }

    /// Both spellings decode to the same shape, so a plugin can label one
    /// option and leave the rest bare.
    #[test]
    fn a_label_and_an_icon_survive_but_only_when_given() {
        let parsed: Vec<AttributeOption> = serde_json::from_value(serde_json::json!([
            "off",
            { "value": "medium-high", "label": "Medium High", "icon": "fan" },
            { "value": "high" },
        ]))
        .unwrap();

        assert_eq!(parsed[0], AttributeOption::new("off"));
        assert_eq!(parsed[1].label.as_deref(), Some("Medium High"));
        assert_eq!(parsed[1].icon.as_deref(), Some("fan"));
        assert_eq!(parsed[2], AttributeOption::new("high"));

        // Only the one carrying something extra is written as an object.
        let wire = serde_json::to_value(&parsed).unwrap();
        assert_eq!(wire[0], serde_json::json!("off"));
        assert_eq!(
            wire[1],
            serde_json::json!({ "value": "medium-high", "label": "Medium High", "icon": "fan" })
        );
        assert_eq!(wire[2], serde_json::json!("high"));
    }

    /// An attribute enum can now say what an action parameter always could.
    #[test]
    fn attributes_have_caught_up_with_action_parameters() {
        let o = AttributeOption::new("cool")
            .labelled("Cooling")
            .icon("snowflake");
        assert_eq!(o.value, "cool");
        assert_eq!(o.label.as_deref(), Some("Cooling"));
        assert_eq!(o.icon.as_deref(), Some("snowflake"));
    }

    fn schema(names: &[(&str, Option<AttributeCategory>)]) -> DeviceSchema {
        let mut attributes = HashMap::new();
        for (name, category) in names {
            attributes.insert(
                (*name).to_string(),
                AttributeSchema {
                    category: *category,
                    ..AttributeSchema::read_only(AttributeKind::Float)
                },
            );
        }
        DeviceSchema {
            attributes,
            ..Default::default()
        }
    }

    /// The type says what the device is for: a temperature/humidity sensor
    /// leads with temperature, and the battery does not appear at all.
    #[test]
    fn a_temperature_sensor_leads_with_temperature() {
        let mut s = schema(&[
            ("humidity", None),
            ("temperature", None),
            ("battery", Some(AttributeCategory::Diagnostic)),
        ]);
        s.fill_primary(Some("temperature_sensor"));
        assert_eq!(s.primary, ["temperature", "humidity"]);
    }

    /// A Z-Wave node's type is `zwave` whatever it reports, so the type table
    /// says nothing and the reading rank decides: a multi-sensor that reports
    /// motion is a motion sensor.
    #[test]
    fn a_multi_sensor_that_reports_motion_leads_with_motion() {
        let mut s = schema(&[
            ("temperature", None),
            ("illuminance", None),
            ("motion", None),
            ("humidity", None),
            ("battery", Some(AttributeCategory::Diagnostic)),
        ]);
        s.fill_primary(Some("zwave"));
        assert_eq!(
            s.primary,
            ["motion", "temperature", "humidity", "illuminance"]
        );
    }

    /// `attributes` is a `HashMap`, so an unsorted tail would reorder itself
    /// between reads and a client would show a different headline each
    /// refresh. Everything the tables do not name is sorted.
    #[test]
    fn what_no_table_names_is_still_in_a_stable_order() {
        let mut a = schema(&[("zeta", None), ("alpha", None), ("mu", None)]);
        let mut b = schema(&[("mu", None), ("zeta", None), ("alpha", None)]);
        a.fill_primary(Some("something_unknown"));
        b.fill_primary(None);
        assert_eq!(a.primary, ["alpha", "mu", "zeta"]);
        assert_eq!(a.primary, b.primary);
    }

    /// A plugin that knows better than the tables keeps what it said.
    #[test]
    fn a_declared_order_is_never_overwritten() {
        let mut s = schema(&[("temperature", None), ("humidity", None)]);
        s.primary = vec!["humidity".to_string()];
        s.fill_primary(Some("temperature_sensor"));
        assert_eq!(s.primary, ["humidity"]);
    }

    /// Housekeeping is not a headline, whatever else the device has.
    #[test]
    fn a_device_that_only_reports_housekeeping_has_no_primary() {
        let mut s = schema(&[
            ("battery", Some(AttributeCategory::Diagnostic)),
            ("ip", Some(AttributeCategory::Diagnostic)),
        ]);
        s.fill_primary(Some("gateway"));
        assert!(s.primary.is_empty());
    }

    /// A lock reports whether it is locked; it also reports battery. Only one
    /// of those is the point of the device, and until this said so every
    /// client kept the list itself.
    #[test]
    fn housekeeping_is_named_and_readings_are_left_alone() {
        use AttributeCategory as C;
        for name in [
            "battery",
            "rssi",
            "firmware",
            "ip",
            "model",
            "temperature_unit",
            // A capability advertisement: what the integration can do, not
            // what the house is telling you.
            "supports_dimming",
            "supports_tv_power_control",
        ] {
            assert_eq!(C::for_name(name), Some(C::Diagnostic), "{name}");
        }
        for name in [
            "temperature",
            "humidity",
            "on",
            "locked",
            "position",
            "speed",
        ] {
            assert_eq!(C::for_name(name), None, "{name} is the reading");
        }
    }
    use super::*;
    use serde_json::json;

    /// A device that predates the descriptor must serialise byte-identically to
    /// what it did before `actions` existed.
    #[test]
    fn actions_are_absent_from_the_wire_when_empty() {
        let s = DeviceSchema::default();
        let wire = serde_json::to_string(&s).unwrap();
        assert!(!wire.contains("actions"), "{wire}");
    }

    #[test]
    fn a_schema_without_actions_still_parses() {
        let s: DeviceSchema = serde_json::from_value(json!({
            "attributes": { "on": { "kind": "bool", "writable": true } }
        }))
        .unwrap();
        assert!(s.actions.is_empty());
    }

    #[test]
    fn an_action_round_trips() {
        let s: DeviceSchema = serde_json::from_value(json!({
            "attributes": {},
            "actions": [{
                "id": "launch_app",
                "label": "Launch a channel",
                "category": "Apps",
                "writes": "source",
                "sentence": "launch {app} on {device}",
                "params": [{
                    "name": "app",
                    "kind": "enum",
                    "required": true,
                    "options_from": {
                        "attribute": {
                            "attribute": "available_apps",
                            "label_key": "name",
                            "value_key": "id"
                        }
                    }
                }]
            }]
        }))
        .unwrap();

        let a = &s.actions[0];
        assert_eq!(a.id, "launch_app");
        assert_eq!(a.writes.as_deref(), Some("source"));
        assert_eq!(a.params[0].kind, ParamKind::Enum);
        assert!(a.params[0].required);
        assert!(matches!(
            a.params[0].options_from,
            Some(OptionSource::Attribute { .. })
        ));

        let back: DeviceSchema = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.actions, s.actions);
    }

    /// The degradation promise. A kind this build has never heard of must cost
    /// the parameter its control, not the device its whole schema.
    #[test]
    fn an_unknown_param_kind_degrades_to_json() {
        let s: DeviceSchema = serde_json::from_value(json!({
            "attributes": { "on": { "kind": "bool" } },
            "actions": [{
                "id": "beam",
                "label": "Beam",
                "params": [{ "name": "target", "kind": "hologram" }]
            }]
        }))
        .unwrap();
        assert_eq!(s.actions[0].params[0].kind, ParamKind::Json);
        assert_eq!(s.attributes.len(), 1, "the rest of the schema survived");
    }

    #[test]
    fn an_unknown_option_source_degrades_to_none() {
        let s: DeviceSchema = serde_json::from_value(json!({
            "attributes": {},
            "actions": [{
                "id": "beam",
                "label": "Beam",
                "params": [{
                    "name": "target",
                    "kind": "enum",
                    "options_from": { "constellation": { "name": "orion" } }
                }]
            }]
        }))
        .unwrap();
        assert!(s.actions[0].params[0].options_from.is_none());
        assert_eq!(s.actions[0].params[0].kind, ParamKind::Enum);
    }

    /// The Rust default and the wire default must agree. They disagreed once
    /// already, on `writable`, which is why this is pinned rather than trusted.
    #[test]
    fn the_rust_default_matches_the_wire_default() {
        let parsed: AttributeSchema = serde_json::from_value(json!({ "kind": "json" })).unwrap();
        let built = AttributeSchema::default();
        assert_eq!(parsed.writable, built.writable);
        assert_eq!(parsed.states, built.states);
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            serde_json::to_value(&built).unwrap()
        );
    }

    /// An attribute written before `states` existed must serialise exactly as it
    /// did, or every device on the bus churns its retained schema for nothing.
    #[test]
    fn states_are_absent_from_the_wire_when_unset() {
        let s: DeviceSchema = serde_json::from_value(json!({
            "attributes": { "on": { "kind": "bool", "writable": true } }
        }))
        .unwrap();
        let wire = serde_json::to_string(&s).unwrap();
        assert!(!wire.contains("states"), "{wire}");
        assert!(s.attributes["on"].states.is_none());
    }

    #[test]
    fn a_declared_pair_round_trips_with_both_forms() {
        let s: DeviceSchema = serde_json::from_value(json!({
            "attributes": {
                "open": {
                    "kind": "bool",
                    "writable": false,
                    "states": {
                        "when_true":  { "label": "open",   "verb": "opens" },
                        "when_false": { "label": "closed", "verb": "closes" }
                    }
                }
            }
        }))
        .unwrap();

        let states = s.attributes["open"].states.as_ref().unwrap();
        assert_eq!(states.get(true).label, "open");
        assert_eq!(states.get(false).transition(), "closes");

        let back: DeviceSchema = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.attributes["open"].states.as_ref(), Some(states));
    }

    /// The verb is the optional half, and its absence must still yield a usable
    /// row label — a client that has to invent one is back to a lexicon.
    #[test]
    fn a_pair_without_verbs_still_names_both_transitions() {
        let p = BoolStates::new("tampered", "untampered");
        assert_eq!(p.get(true).transition(), "becomes tampered");
        assert_eq!(p.get(false).transition(), "becomes untampered");
    }

    /// The case the client lexicon got right and no client should have to know:
    /// on a `contact` sensor, TRUE means the circuit is closed — the door is
    /// shut. Declaring the pair is what lets the plugin own that inversion.
    #[test]
    fn an_inverted_attribute_is_expressible() {
        let p = BoolStates {
            when_true: StateLabel::verbed("closed", "closes"),
            when_false: StateLabel::verbed("open", "opens"),
        };
        assert_eq!(p.get(true).label, "closed");
        assert_eq!(p.get(false).label, "open");
    }

    /// `requires_role` is shared with the frozen v1 manifest rather than
    /// reinvented, and defaults to the same thing.
    #[test]
    fn requires_role_defaults_to_user() {
        let a: DeviceAction = serde_json::from_value(json!({ "id": "x", "label": "X" })).unwrap();
        assert_eq!(
            a.requires_role,
            crate::plugin_capabilities::RequiresRole::User
        );
    }
}
