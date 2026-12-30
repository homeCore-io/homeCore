//! Device registry types.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use uuid::Uuid;

fn now_utc() -> DateTime<Utc> {
    Utc::now()
}

/// High-level origin classification for the most recent device change.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeviceChangeKind {
    Homecore,
    Physical,
    External,
    #[default]
    Unknown,
}

/// Provenance metadata for a device change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceChange {
    /// Timestamp when homeCore observed or issued the change.
    #[serde(default = "now_utc")]
    pub changed_at: DateTime<Utc>,
    /// Broad classification used by rules and UI.
    #[serde(default)]
    pub kind: DeviceChangeKind,
    /// Specific source label such as `api`, `rule`, `scene`, `script`,
    /// `timer_manager`, or plugin-reported values like `matter_controller`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Optional stable actor identifier when known (user id, rule id, scene id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    /// Optional human-readable actor label when known (username, rule name, scene name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    /// Optional correlation id linking a command to a later echoed state update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
}

impl Default for DeviceChange {
    fn default() -> Self {
        Self::unknown()
    }
}

impl DeviceChange {
    pub fn unknown() -> Self {
        Self {
            changed_at: Utc::now(),
            kind: DeviceChangeKind::Unknown,
            source: None,
            actor_id: None,
            actor_name: None,
            correlation_id: None,
        }
    }

    pub fn homecore(source: impl Into<String>) -> Self {
        Self {
            changed_at: Utc::now(),
            kind: DeviceChangeKind::Homecore,
            source: Some(source.into()),
            actor_id: None,
            actor_name: None,
            correlation_id: None,
        }
    }

    pub fn physical(source: Option<String>) -> Self {
        Self {
            changed_at: Utc::now(),
            kind: DeviceChangeKind::Physical,
            source,
            actor_id: None,
            actor_name: None,
            correlation_id: None,
        }
    }

    pub fn external(source: impl Into<String>) -> Self {
        Self {
            changed_at: Utc::now(),
            kind: DeviceChangeKind::External,
            source: Some(source.into()),
            actor_id: None,
            actor_name: None,
            correlation_id: None,
        }
    }

    pub fn with_actor(mut self, actor_id: Option<String>, actor_name: Option<String>) -> Self {
        self.actor_id = actor_id;
        self.actor_name = actor_name;
        self
    }

    pub fn with_correlation_id(mut self, correlation_id: Option<String>) -> Self {
        self.correlation_id = correlation_id;
        self
    }
}

fn parse_changed_at(value: Option<&JsonValue>) -> DateTime<Utc> {
    value
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}

fn classify_legacy_source(source: &str) -> DeviceChangeKind {
    match source {
        "physical" | "manual" => DeviceChangeKind::Physical,
        "api" | "rule" | "scene" | "script" | "builtin" => DeviceChangeKind::Homecore,
        _ if source.starts_with("homecore") => DeviceChangeKind::Homecore,
        _ => DeviceChangeKind::External,
    }
}

/// Add reserved homeCore command metadata to a command payload.
///
/// Existing command shapes remain intact. Metadata is nested under `_hc.command`
/// and the top-level `correlation_id` is populated when absent for ecosystem
/// integrations that already understand that field.
///
/// Each command also gets its own id, `_hc.command_id` (kept when the payload
/// already has one). A rule run's commands share one correlation id; the
/// command id names one command, so a plugin's `cmd/result` carrying it
/// settles that command and no other ([`command_id`]).
pub fn with_command_change_metadata(payload: JsonValue, change: &DeviceChange) -> JsonValue {
    let mut payload = match payload {
        JsonValue::Object(map) => map,
        other => return other,
    };

    let mut hc = payload
        .remove("_hc")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    hc.insert(
        "command".to_string(),
        serde_json::to_value(change).unwrap_or(JsonValue::Null),
    );
    if !hc.get(COMMAND_ID).is_some_and(JsonValue::is_string) {
        hc.insert(
            COMMAND_ID.to_string(),
            JsonValue::String(Uuid::new_v4().to_string()),
        );
    }
    payload.insert("_hc".to_string(), JsonValue::Object(hc));

    if !payload.contains_key("correlation_id") {
        if let Some(correlation_id) = &change.correlation_id {
            payload.insert(
                "correlation_id".to_string(),
                JsonValue::String(correlation_id.clone()),
            );
        }
    }

    JsonValue::Object(payload)
}

/// The key, inside `_hc`, of a command's own id: in the command core sends,
/// in the `cmd/result` that answers it (top level there), and in state
/// published for it.
pub const COMMAND_ID: &str = "command_id";

/// A command's own id, `_hc.command_id`, as core stamped it
/// ([`with_command_change_metadata`]). `None` for a command from a core that
/// didn't stamp one, or one not sent by core.
pub fn command_id(payload: &JsonValue) -> Option<&str> {
    payload
        .get("_hc")
        .and_then(|h| h.get(COMMAND_ID))
        .and_then(JsonValue::as_str)
}

/// The keys core adds to every command for its own bookkeeping
/// ([`with_command_change_metadata`]): `_hc` and `correlation_id`. They are
/// not device attributes.
pub const COMMAND_METADATA_KEYS: [&str; 2] = ["_hc", "correlation_id"];

/// What a command asks of the device: the payload without core's own keys
/// ([`COMMAND_METADATA_KEYS`]). A plugin that reports or refuses keys it does
/// not know, or passes a command on to a device, works from this; otherwise it
/// complains about every command. Read [`command_id`] from the raw payload
/// first. Empty for a payload that is not an object.
pub fn command_fields(payload: &JsonValue) -> serde_json::Map<String, JsonValue> {
    payload
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(k, _)| !COMMAND_METADATA_KEYS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Add reserved homeCore state-change metadata to a state payload.
///
/// Plugins should use this when they know the provenance of the state update,
/// especially when echoing a homeCore command back as a resulting state change.
pub fn with_state_change_metadata(payload: JsonValue, change: &DeviceChange) -> JsonValue {
    let mut payload = match payload {
        JsonValue::Object(map) => map,
        other => return other,
    };

    let mut hc = payload
        .remove("_hc")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    hc.insert(
        "change".to_string(),
        serde_json::to_value(change).unwrap_or(JsonValue::Null),
    );
    payload.insert("_hc".to_string(), JsonValue::Object(hc));

    if !payload.contains_key("correlation_id") {
        if let Some(correlation_id) = &change.correlation_id {
            payload.insert(
                "correlation_id".to_string(),
                JsonValue::String(correlation_id.clone()),
            );
        }
    }

    JsonValue::Object(payload)
}

/// Extract homeCore command provenance metadata from an inbound command payload.
pub fn extract_change_from_command_payload(payload: &JsonValue) -> Option<DeviceChange> {
    if let Some(change) = payload
        .get("_hc")
        .and_then(|v| v.get("command"))
        .cloned()
        .and_then(|v| serde_json::from_value::<DeviceChange>(v).ok())
    {
        return Some(change);
    }

    let source = payload.get("source").and_then(|v| v.as_str())?;
    Some(DeviceChange {
        changed_at: parse_changed_at(payload.get("timestamp")),
        kind: classify_legacy_source(source),
        source: Some(source.to_string()),
        actor_id: None,
        actor_name: None,
        correlation_id: payload
            .get("correlation_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

/// Resolve a command payload into a concrete change record.
///
/// If the payload already contains homeCore command metadata, it is preserved.
/// Otherwise the command is still treated as homeCore-originated with the
/// provided fallback source label.
pub fn change_from_command_payload(payload: &JsonValue, fallback_source: &str) -> DeviceChange {
    extract_change_from_command_payload(payload)
        .unwrap_or_else(|| DeviceChange::homecore(fallback_source.to_string()))
}

/// Extract homeCore state provenance metadata from an inbound state payload.
///
/// Reserved `_hc.change` metadata is preferred. Legacy top-level `origin`,
/// `correlation_id`, and `timestamp` fields are also recognized.
pub fn extract_change_from_state_payload(payload: &JsonValue) -> Option<DeviceChange> {
    if let Some(change) = payload
        .get("_hc")
        .and_then(|v| v.get("change"))
        .cloned()
        .and_then(|v| serde_json::from_value::<DeviceChange>(v).ok())
    {
        return Some(change);
    }

    let source = payload.get("origin").and_then(|v| v.as_str())?;
    Some(DeviceChange {
        changed_at: parse_changed_at(payload.get("timestamp")),
        kind: classify_legacy_source(source),
        source: Some(source.to_string()),
        actor_id: None,
        actor_name: None,
        correlation_id: payload
            .get("correlation_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

/// Canonical state snapshot for a single device.
///
/// The `attributes` map holds all device-specific key/value pairs described
/// by the device's capability schema (e.g. `"on"`, `"brightness"`, `"color_temp"`).
///
/// On the wire it also carries `room`, the slug [`DeviceState::effective_area`]
/// returns, so a client can group devices without knowing which of `area` and
/// `area_override` wins. It is worked out on every write and ignored on read:
/// a stored record that carries it loads the same as one that does not.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct DeviceState {
    /// Stable, unique identifier assigned at plugin registration time.
    pub device_id: String,
    /// Stable, rule-facing canonical name assigned by homeCore.
    ///
    /// Unlike `name`, this is intended to stay stable even if the display
    /// label changes. Rules may use this value instead of the plugin-owned
    /// `device_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_name: Option<String>,
    /// Optional UI-facing status icon override selected by the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_icon: Option<String>,
    /// Human-readable label **as delivered by the plugin**.
    ///
    /// The bridge owns the device, so it owns this label: re-registration
    /// overwrites it, which is what makes a rename in the vendor's own app
    /// (the Sonos app, the Hue app) flow through to homeCore. To pin a label
    /// against that sync, set [`name_override`] — never write here.
    pub name: String,
    /// Optional user-set label that wins over the plugin-delivered [`name`].
    ///
    /// Absent by default: overriding is a deliberate choice, not the default.
    /// Registration never touches this field, so an override survives plugin
    /// restarts; clearing it reverts the device to whatever the bridge calls it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_override: Option<String>,
    /// The plugin that owns this device.
    pub plugin_id: String,
    /// Optional area/room assignment, normalized to a slug (`living_room`).
    ///
    /// Plugin-delivered where the bridge has a room concept (Hue rooms, Lutron
    /// areas, Z-Wave locations); it keeps syncing, so moving a device to another
    /// room on the bridge moves it here too. Absent delivery leaves it alone.
    ///
    /// **Absent, not null, when there is none** — the same spelling
    /// [`area_override`] uses. The pair used to disagree: a device with no
    /// area sent `"area": null` beside an omitted `area_override`, so every
    /// client handled two spellings of one absence, for this field alone. 73
    /// of 184 devices in a real house carried the null. A bare `Option` field
    /// still deserialises a missing key as `None`, so a client reading either
    /// spelling is unaffected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    /// Optional user-set area that wins over the plugin-delivered [`area`].
    /// Same contract as [`name_override`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area_override: Option<String>,
    /// Canonical device type tag from plugin registration
    /// (e.g. "switch", "light", "motion_sensor", "virtual_switch").
    /// `None` for devices registered before this field was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<String>,
    /// User-set UI presentation hint that overrides automatic device type
    /// classification.  For example, a switch that controls a light can be
    /// hinted as `"light"`, or a contact sensor can be hinted as `"door"`,
    /// `"window"`, `"garage"`, or `"gate"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_hint: Option<String>,
    /// User-set choice of whether this device counts toward the house's
    /// security — the doors, locks and windows a "secure?" glance checks.
    ///
    /// * `None` (absent, the default) — follow the device's type. UIs count
    ///   locks, door/window/garage/gate contact sensors and covers that open
    ///   as security by default.
    /// * `Some(true)` — counts for security even if its type does not.
    /// * `Some(false)` — never counts, e.g. an interior door.
    ///
    /// Stored in core rather than in any one client so that every UI agrees.
    /// **The same contract as [`name_override`]:** registration and state
    /// updates never touch this field, so the choice survives plugin
    /// restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<bool>,
    /// When each attribute last held a *different* value, by attribute name.
    ///
    /// **`last_change.changed_at` cannot answer this and never could.** That
    /// field is provenance — what caused an update, and when homeCore saw it —
    /// so it advances on every report whether or not anything moved. An
    /// occupancy sensor clear since breakfast, reporting every few seconds,
    /// looked through that field like it had just changed. Every device in one
    /// real house carried a `changed_at` equal to its `last_seen` to the
    /// microsecond.
    ///
    /// Per attribute rather than per device, because the question is always
    /// about one: a presence widget asking "clear for how long?" is undone by
    /// the same sensor's battery reading ticking over.
    ///
    /// Persisted, so it survives a restart — a wall panel that rebooted at
    /// 3am must not report every sensor in the house as having just changed.
    /// Absent for a device that has not reported since this field existed.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub attributes_changed_at: HashMap<String, DateTime<Utc>>,
    /// Optional user-set names for this device's buttons, by button number.
    ///
    /// **The same contract as [`name_override`], for the same reason.** A
    /// keypad's engravings arrive from the bridge — Lutron reads them out of
    /// DbXML — and they arrive again on every re-registration, so a rename
    /// written where the plugin publishes would be wiped the next time it
    /// reconnected. This is the field registration never touches.
    ///
    /// Keyed by the button's component number as a string, because that is
    /// what a JSON object key is. An entry that is absent means *whatever the
    /// bridge calls it*; clearing the map reverts every button at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button_names: Option<std::collections::HashMap<String, String>>,
    /// What the thing actually is, as its own system reports it.
    ///
    /// Nothing in homeCore reads these — they exist for the operator staring
    /// at a device that has stopped working and needing to know which one it
    /// is, which firmware it is on, and whether the other three like it are
    /// the same model. Every Home Assistant integration supplies them because
    /// the device registry asks for them; ours dropped them on the floor.
    ///
    /// All optional and all defaulted: `hc-types` is a plugin ABI, and a
    /// required field here would fail every plugin's build at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Firmware version, as the device reports it. Not homeCore's version of
    /// anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sw_version: Option<String>,
    /// The device this one sits behind, when its plugin knows.
    ///
    /// A Hue bulb's bridge, a Z-Wave node's controller, one outlet of a strip.
    /// **Advisory: nothing routes through it.** Core does not mark children
    /// unavailable when a parent goes down — that is a UI affordance and a
    /// diagnosis aid, and making it load-bearing has failure modes of its own.
    ///
    /// It exists so twenty bulbs going unavailable at once can be shown as one
    /// bridge being unreachable rather than twenty independent failures, and so
    /// a four-outlet strip's outlets can be separate devices without scattering.
    ///
    /// Named for a dependency rather than a route — Home Assistant's
    /// `via_device` describes how you reach a thing; this says what it needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_device_id: Option<String>,
    /// Whether the device is currently reachable.
    pub available: bool,
    /// All reported attributes and their current values.
    pub attributes: HashMap<String, serde_json::Value>,
    /// Timestamp of the most recent state update.
    pub last_seen: DateTime<Utc>,
    /// Provenance of the most recent meaningful state update, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_change: Option<DeviceChange>,
}

impl DeviceState {
    /// Create a minimal `DeviceState` with empty attributes.
    pub fn new(
        device_id: impl Into<String>,
        name: impl Into<String>,
        plugin_id: impl Into<String>,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            canonical_name: None,
            attributes_changed_at: HashMap::new(),
            status_icon: None,
            name: name.into(),
            name_override: None,
            button_names: None,
            plugin_id: plugin_id.into(),
            area: None,
            area_override: None,
            device_type: None,
            ui_hint: None,
            security: None,
            manufacturer: None,
            model: None,
            sw_version: None,
            parent_device_id: None,
            available: false,
            attributes: HashMap::new(),
            last_seen: Utc::now(),
            last_change: None,
        }
    }

    /// The label to show a person: the user's override when set, otherwise
    /// whatever the owning plugin currently calls the device.
    pub fn effective_name(&self) -> &str {
        self.name_override.as_deref().unwrap_or(&self.name)
    }

    /// The room the device belongs to: the user's override when set, otherwise
    /// the plugin-delivered area.
    pub fn effective_area(&self) -> Option<&str> {
        self.area_override.as_deref().or(self.area.as_deref())
    }

    /// Whether two records describe the same device apart from what it is
    /// reporting — its name, room, type, icon and the rest that a person or
    /// a registration sets, as opposed to the attributes, availability and
    /// timestamps that every state report moves.
    ///
    /// Compared field by field through serde so that a metadata field added
    /// later is counted without anybody remembering to list it here; only
    /// the fields that change with state are named, and they are few.
    pub fn same_metadata(&self, other: &DeviceState) -> bool {
        fn metadata(device: &DeviceState) -> serde_json::Value {
            let mut value = serde_json::to_value(device).unwrap_or_default();
            if let Some(fields) = value.as_object_mut() {
                for key in STATE_FIELDS {
                    fields.remove(*key);
                }
            }
            value
        }
        metadata(self) == metadata(other)
    }

    /// This record with `report`'s state laid over it: what it reports
    /// (attributes, availability, when it was heard and changed) from
    /// `report`, everything a person or a registration set from `self`.
    pub fn with_state_of(&self, report: &DeviceState) -> DeviceState {
        let mut out = self.clone();
        out.available = report.available;
        out.attributes.clone_from(&report.attributes);
        out.attributes_changed_at
            .clone_from(&report.attributes_changed_at);
        out.last_seen = report.last_seen;
        out.last_change.clone_from(&report.last_change);
        out
    }
}

/// The derived fields plus `room`. The derive above is `remote = "Self"`, so
/// it writes inherent `DeviceState::serialize` and `DeviceState::deserialize`
/// functions; these trait impls wrap them, which keeps every field's serde
/// attributes in one place.
impl Serialize for DeviceState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Fields<'a>(&'a DeviceState);
        impl Serialize for Fields<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                DeviceState::serialize(self.0, serializer)
            }
        }

        #[derive(Serialize)]
        struct Wire<'a> {
            #[serde(flatten)]
            fields: Fields<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            room: Option<&'a str>,
        }

        Wire {
            fields: Fields(self),
            room: self.effective_area(),
        }
        .serialize(serializer)
    }
}

/// Reads the derived fields. An incoming `room` is dropped like any other
/// unknown key, so it can never disagree with `area` and `area_override`.
impl<'de> Deserialize<'de> for DeviceState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        DeviceState::deserialize(deserializer)
    }
}

/// The [`DeviceState`] fields a state report moves. Everything else is
/// metadata — see [`DeviceState::same_metadata`].
const STATE_FIELDS: &[&str] = &[
    "available",
    "attributes",
    "attributes_changed_at",
    "last_seen",
    "last_change",
];

/// Registration payload a plugin sends on first connect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRegistration {
    pub device_id: String,
    pub plugin_id: String,
    pub name: String,
    pub area: Option<String>,
    /// JSON Schema object describing the device's capabilities.
    pub capabilities: serde_json::Value,
    /// Hardware identity, if the plugin's upstream system knows it. See
    /// [`DeviceState::manufacturer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sw_version: Option<String>,
    /// What this device sits behind. See [`DeviceState::parent_device_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_device_id: Option<String>,
}

/// A room.
///
/// **The id is the room; the name and slug are only what it is called.** A
/// room used to be nothing but its slug, with an id derived from it, so a
/// rename made a different room: anything that remembered the old id — a
/// pinned room, a personal order, a display scoped to the kitchen — lost it.
/// Now the id is assigned once and never recomputed.
///
/// Devices still name their room by slug (`area`, `area_override`), because
/// plugins do and rules' canonical names were built from it. A device's slug
/// belongs to the room whose `slug` or `aliases` contain it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Area {
    pub id: Uuid,
    /// The name as typed — "TV Room", "Kid's Room".
    pub name: String,
    /// Derived from the name (`tv_room`): what devices in this room carry.
    /// Empty only in a record written before rooms had one, which the
    /// startup migration fills in.
    #[serde(default)]
    pub slug: String,
    /// Other slugs that mean this room: what it was called before a rename,
    /// rooms merged into it, and so what a plugin still calls it. A bridge
    /// goes on reporting "Tv room" after the room is renamed "Den", and its
    /// devices must land in the Den rather than bring the old room back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Where the name came from, which decides whether a bridge's spelling
    /// may replace it.
    #[serde(default)]
    pub named_by: RoomNamedBy,
    /// The devices in the room, worked out when the room is read — never
    /// stored, since a device's own `area` is what places it.
    #[serde(default)]
    pub device_ids: Vec<String>,
}

impl Area {
    /// Whether a device's (normalized) room slug places it in this room.
    pub fn answers_to(&self, slug: &str) -> bool {
        !slug.is_empty() && (self.slug == slug || self.aliases.iter().any(|a| a == slug))
    }
}

/// How a room's lights were when Room off last turned them off, so Room on
/// can bring them back.
///
/// Kept apart from [`Area`] because an `Area` goes out whole in every room
/// event and in `GET /areas`, and this is nobody's business but Room on's.
/// Stored by the room's id; one per room, replaced by the next Room off that
/// finds a light on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomLightsSnapshot {
    pub room_id: Uuid,
    pub saved_at: DateTime<Utc>,
    /// Every light the room had, on or off.
    pub lights: Vec<SavedLight>,
    /// Scene devices in the room that were showing when it was saved. Room on
    /// activates them before it restores any light.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenes: Vec<String>,
}

/// One light in a [`RoomLightsSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedLight {
    pub device_id: String,
    pub on: bool,
    /// What to send back with `on`: `brightness_pct` and one of `color_temp`
    /// or `color_xy`, each only when the light reported it and its schema
    /// lets it be written.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub settings: serde_json::Map<String, JsonValue>,
}

/// Where a room's name came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomNamedBy {
    /// Typed by a person. Nothing else ever replaces it.
    #[default]
    Person,
    /// Spelled by a bridge when it reported a room nobody had made.
    Bridge,
    /// Guessed from the slug when rooms were first given names ("Tv Room").
    /// The first bridge to spell the room its own way replaces the guess.
    Guessed,
}

#[cfg(test)]
mod tests {

    /// What core stamps on a command is exactly what `command_fields` takes
    /// back off: a key added to one and not the other shows up here.
    #[test]
    fn command_fields_is_the_command_without_what_core_added() {
        let asked = serde_json::json!({"on": true, "brightness_pct": 40});
        let change = DeviceChange::default().with_correlation_id(Some("r-1".into()));
        let sent = with_command_change_metadata(asked.clone(), &change);
        assert!(sent.get("_hc").is_some() && sent.get("correlation_id").is_some());
        assert_eq!(JsonValue::Object(command_fields(&sent)), asked);
        assert!(command_fields(&serde_json::json!([1])).is_empty());
    }

    /// What a state report moves is not metadata; anything a person or a
    /// registration sets is — including a field added after this was written.
    #[test]
    fn metadata_is_everything_a_state_report_does_not_move() {
        let before = DeviceState::new("lamp", "Lamp", "plugin.test");
        let mut reported = before.clone();
        reported
            .attributes
            .insert("on".into(), serde_json::json!(true));
        reported.available = !before.available;
        reported.last_seen = Utc::now();
        reported
            .attributes_changed_at
            .insert("on".into(), Utc::now());
        assert!(before.same_metadata(&reported));

        let mut moved = before.clone();
        moved.area_override = Some("den".into());
        assert!(!before.same_metadata(&moved));
        let mut hinted = before.clone();
        hinted.status_icon = Some("lamp".into());
        assert!(!before.same_metadata(&hinted));
    }

    /// **The question `last_change` invites and cannot answer.** Provenance
    /// advances on every report, so an occupancy sensor clear since breakfast
    /// looked through it like it had just changed.
    #[test]
    fn attribute_change_times_survive_the_wire() {
        let mut d = DeviceState::new("sensor_1", "Hall", "plugin.test");
        let when = Utc::now();
        d.attributes_changed_at.insert("motion".into(), when);

        let wire = serde_json::to_value(&d).unwrap();
        let back: DeviceState = serde_json::from_value(wire).unwrap();
        assert_eq!(back.attributes_changed_at.get("motion"), Some(&when));
    }

    /// A device that has never reported carries nothing rather than an empty
    /// object, and a record written before the field existed still loads.
    #[test]
    fn nothing_recorded_is_absent_rather_than_empty() {
        let d = DeviceState::new("sensor_1", "Hall", "plugin.test");
        let wire = serde_json::to_value(&d).unwrap();
        assert!(!wire
            .as_object()
            .unwrap()
            .contains_key("attributes_changed_at"));

        let older: DeviceState = serde_json::from_value(wire).expect("older record loads");
        assert!(older.attributes_changed_at.is_empty());
    }

    /// The security choice is absent until someone makes it, a record stored
    /// before it existed loads as "follow the type", and making it is a
    /// metadata change, so it is announced.
    #[test]
    fn the_security_choice_is_absent_until_made() {
        let d = DeviceState::new("door_1", "Back Door", "plugin.test");
        let wire = serde_json::to_value(&d).unwrap();
        assert!(!wire.as_object().unwrap().contains_key("security"));
        let older: DeviceState = serde_json::from_value(wire).expect("older record loads");
        assert_eq!(older.security, None);

        for choice in [true, false] {
            let mut chosen = d.clone();
            chosen.security = Some(choice);
            let wire = serde_json::to_value(&chosen).unwrap();
            assert_eq!(wire["security"], json!(choice));
            let back: DeviceState = serde_json::from_value(wire).unwrap();
            assert_eq!(back.security, Some(choice));
            assert!(!d.same_metadata(&chosen));
        }
    }

    /// One absence, spelled one way. `area` used to serialise as `null` while
    /// `area_override` was omitted — two spellings of the same thing, on the
    /// same object, for the same logical field.
    #[test]
    fn an_area_that_is_not_set_is_absent_like_its_override() {
        let d = DeviceState::new("dev_1", "Lamp", "plugin.test");
        let wire = serde_json::to_value(&d).unwrap();
        let obj = wire.as_object().unwrap();
        assert!(!obj.contains_key("area"), "area should be absent, not null");
        assert!(!obj.contains_key("area_override"));
    }

    /// `room` is the slug a client should group by: the override when there
    /// is one, otherwise the plugin's area, and absent when neither is set.
    #[test]
    fn room_is_the_effective_area() {
        let mut d = DeviceState::new("dev_1", "Lamp", "plugin.test");
        let wire = serde_json::to_value(&d).unwrap();
        assert!(!wire.as_object().unwrap().contains_key("room"));

        d.area = Some("kitchen".into());
        let wire = serde_json::to_value(&d).unwrap();
        assert_eq!(wire["room"], json!("kitchen"));
        assert_eq!(wire["area"], json!("kitchen"));

        d.area_override = Some("den".into());
        let wire = serde_json::to_value(&d).unwrap();
        assert_eq!(wire["room"], json!("den"));
        assert_eq!(wire["area"], json!("kitchen"));
        assert_eq!(wire["area_override"], json!("den"));
    }

    /// `room` is worked out, never read. A stored record carrying a stale one
    /// loads by its `area` alone.
    #[test]
    fn a_stored_room_is_ignored_on_read() {
        let mut d = DeviceState::new("dev_1", "Lamp", "plugin.test");
        d.area = Some("kitchen".into());
        let mut wire = serde_json::to_value(&d).unwrap();
        wire["room"] = json!("garage");

        let back: DeviceState = serde_json::from_value(wire).expect("loads");
        assert_eq!(back.effective_area(), Some("kitchen"));
        let text = serde_json::to_string(&back).unwrap();
        let again: DeviceState = serde_json::from_str(&text).unwrap();
        assert_eq!(again.area.as_deref(), Some("kitchen"));
        assert_eq!(
            serde_json::to_value(&again).unwrap()["room"],
            json!("kitchen")
        );
    }

    /// Both spellings still read back the same, so a client written against
    /// the old shape is unaffected.
    #[test]
    fn a_null_area_still_reads_as_no_area() {
        let mut wire =
            serde_json::to_value(DeviceState::new("dev_1", "Lamp", "plugin.test")).unwrap();

        // The shape a client stored or replayed from before this change.
        wire["area"] = serde_json::Value::Null;
        let with_null: DeviceState = serde_json::from_value(wire.clone()).expect("null parses");
        assert_eq!(with_null.area, None);

        wire.as_object_mut().unwrap().remove("area");
        let without: DeviceState = serde_json::from_value(wire).expect("absent parses");
        assert_eq!(without.area, None);
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn command_metadata_round_trips() {
        let change = DeviceChange::homecore("api")
            .with_actor(Some("user-1".into()), Some("john".into()))
            .with_correlation_id(Some("corr-123".into()));
        let payload = with_command_change_metadata(json!({ "on": true }), &change);

        assert_eq!(
            extract_change_from_command_payload(&payload),
            Some(change.clone())
        );
        assert_eq!(payload.get("on"), Some(&json!(true)));
        assert_eq!(payload.get("correlation_id"), Some(&json!("corr-123")));
    }

    /// Every command gets an id of its own, even two in one rule run (one
    /// correlation id), and stamping again keeps the first.
    #[test]
    fn each_command_gets_its_own_id() {
        let change = DeviceChange::homecore("rule").with_correlation_id(Some("run-1".into()));
        let a = with_command_change_metadata(json!({ "on": true }), &change);
        let b = with_command_change_metadata(json!({ "on": true }), &change);
        let (ia, ib) = (command_id(&a).unwrap(), command_id(&b).unwrap());
        assert_ne!(ia, ib);
        assert!(Uuid::parse_str(ia).is_ok());
        let again = with_command_change_metadata(a.clone(), &change);
        assert_eq!(command_id(&again), Some(ia));
        assert_eq!(command_id(&json!({ "on": true })), None);
    }

    #[test]
    fn state_change_extracts_legacy_origin_metadata() {
        let payload = json!({
            "on": true,
            "origin": "physical",
            "correlation_id": "corr-456",
            "timestamp": "2026-04-01T12:00:00Z"
        });

        let change = extract_change_from_state_payload(&payload).expect("change metadata");
        assert_eq!(change.kind, DeviceChangeKind::Physical);
        assert_eq!(change.source.as_deref(), Some("physical"));
        assert_eq!(change.correlation_id.as_deref(), Some("corr-456"));
    }
}
