//! What names a device, and how those places follow it to another device or
//! let go of it when it is removed.
//!
//! A device is named in more places than automations: scenes, alert rules,
//! alert ignores, helper groups and thresholds, rotations. Replacing a sensor
//! used to mean remembering each of them; removing one left its id behind in
//! all but the automations. This module is the one list of those places:
//!
//! * [`uses_of`] finds them, for a device that exists or one that is gone
//!   (what it left behind).
//! * [`needs_of`] and [`compatibility`] say what those places ask of the
//!   device (attributes read, attributes set, actions called) and what
//!   another device lacks of that.
//! * `replace_in_*` and `remove_from_*` rewrite one scene, alert rule, ignore
//!   or helper. Each is safe to run again: a second run changes nothing.
//!
//! Everything here is pure: the callers (`hc_api::device_replace`) read and
//! write the stores. Automations are rewritten by `hc_api::rule_file_store`,
//! which owns their files.
//!
//! **Not followed anywhere:** Rhai scripts and expressions, MQTT topics and
//! other free text. They are found ([`ByHand`]) and listed for a person to
//! change, never rewritten: a script is code, and a topic may be another
//! system's. A plugin's own settings are not read at all: they name devices
//! by the plugin's ids, not homeCore's, and may hold secrets.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use hc_types::alert::{AlertIgnore, AlertKind, AlertRule, DELETED_DEVICE};
use hc_types::device::DeviceState;
use hc_types::rotation::Rotation;
use hc_types::rule::{Rule, Scene};
use hc_types::schema::DeviceSchema;
use serde::Serialize;
use serde_json::Value;

use crate::glue::{group::GROUP_ID_PREFIX, threshold::THRESHOLD_ID_PREFIX};
use crate::rule_resolver::{reference_points_to_device, refs_by_part, RulePart};
use crate::vocabulary_check::{asked, kinds_carry, units_agree, walk_touches, Asked, Touch};

/// What an automation's `error` starts with once a device it names is
/// removed; the device's id follows.
pub const RULE_DELETED_DEVICE_ERROR: &str = "references deleted device: ";

/// `DELETED:<id>`: what is left where a removed device was named.
pub fn placeholder(device_id: &str) -> String {
    format!("{DELETED_DEVICE}{device_id}")
}

/// Everything [`uses_of`] reads.
pub struct House<'a> {
    pub devices: &'a [DeviceState],
    pub schemas: &'a HashMap<String, DeviceSchema>,
    /// As written (names not yet resolved to ids).
    pub rules: &'a [Rule],
    pub scenes: &'a [Scene],
    pub alert_rules: &'a [AlertRule],
    pub alert_ignores: &'a [AlertIgnore],
    pub rotations: &'a [Rotation],
}

/// Where a mention a person must change by hand sits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ByHand {
    /// `trigger`, `condition`, `action`, or `rule` for the rule's own
    /// expressions and variables.
    pub part: &'static str,
    /// `script`, `expression`, `mqtt_topic` or `text`.
    pub kind: &'static str,
    /// The field holding it (`script`, `topic_pattern`, `payload`, …).
    pub field: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutomationUse {
    pub id: uuid::Uuid,
    pub name: String,
    pub enabled: bool,
    /// The parts naming it as a device (or a mode): what replacing rewrites.
    pub parts: Vec<RulePart>,
    /// It holds the `DELETED:<id>` placeholder the device's removal left.
    pub deleted: bool,
    /// Off only because the device was removed: pointing it at another
    /// device turns it on again.
    pub turns_on: bool,
    /// Scripts, expressions, topics and other text containing the id.
    pub by_hand: Vec<ByHand>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SceneUse {
    pub id: uuid::Uuid,
    pub name: String,
    /// With a device to replace it by: the scene already sets that one too.
    /// It keeps what it says for that device; the old device's entry goes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_both: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertRuleUse {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub attribute: String,
    /// `device`: one of the devices it watches. `mode`: the mode it is
    /// limited to.
    #[serde(rename = "as")]
    pub role: &'static str,
    pub deleted: bool,
    pub turns_on: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertIgnoreUse {
    pub id: String,
    pub kind: Option<AlertKind>,
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HelperUse {
    pub id: String,
    pub name: String,
    /// `group_member` or `threshold_source`.
    pub role: &'static str,
    /// The attribute the helper reads from it.
    pub attribute: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RotationUse {
    pub id: uuid::Uuid,
    pub name: String,
}

/// Every place homeCore holds that names one device.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Uses {
    pub automations: Vec<AutomationUse>,
    pub scenes: Vec<SceneUse>,
    pub alert_rules: Vec<AlertRuleUse>,
    pub alert_ignores: Vec<AlertIgnoreUse>,
    pub helpers: Vec<HelperUse>,
    pub rotations: Vec<RotationUse>,
}

impl Uses {
    /// The places naming it as a device: what replacing it rewrites.
    pub fn count(&self) -> usize {
        self.automations
            .iter()
            .filter(|a| !a.parts.is_empty())
            .count()
            + self.scenes.len()
            + self.alert_rules.len()
            + self.alert_ignores.len()
            + self.helpers.len()
            + self.rotations.len()
    }

    /// The mentions a person changes by hand.
    pub fn by_hand_count(&self) -> usize {
        self.automations.iter().map(|a| a.by_hand.len()).sum()
    }
}

/// `devices`, with stand-ins for `id` and its placeholder when they are not
/// there: references resolve against the house's devices, and a removed one
/// is in neither form.
fn known(devices: &[DeviceState], id: &str) -> Vec<DeviceState> {
    let mut known = devices.to_vec();
    for stand_in in [placeholder(id), id.to_string()] {
        if !known.iter().any(|d| d.device_id == stand_in) {
            known.push(DeviceState::new(&stand_in, &stand_in, "core.stand_in"));
        }
    }
    known
}

fn is_group(d: &DeviceState) -> bool {
    crate::core_ids::is_core_kind(&d.device_id, GROUP_ID_PREFIX)
}

fn is_threshold(d: &DeviceState) -> bool {
    crate::core_ids::is_core_kind(&d.device_id, THRESHOLD_ID_PREFIX)
}

fn members(d: &DeviceState) -> Vec<&str> {
    d.attributes
        .get("member_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn attr<'a>(d: &'a DeviceState, key: &str, default: &'a str) -> &'a str {
    d.attributes
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
}

/// Every place that names `id`. With `to`, a device it is to be replaced by,
/// scenes say whether they already set that one ([`SceneUse::has_both`]).
pub fn uses_of(id: &str, to: Option<&str>, house: &House) -> Uses {
    let known = known(house.devices, id);
    let gone = placeholder(id);
    let canonical = house
        .devices
        .iter()
        .find(|d| d.device_id == id)
        .and_then(|d| d.canonical_name.as_deref());
    let mut uses = Uses::default();

    for rule in house.rules {
        let mut parts = BTreeSet::new();
        let mut deleted = false;
        for (part, reference) in refs_by_part(rule) {
            if reference == gone {
                deleted = true;
                parts.insert(part);
            } else if reference == id || reference_points_to_device(&reference, id, &known) {
                parts.insert(part);
            }
        }
        let by_hand = mentions(rule, id);
        if parts.is_empty() && by_hand.is_empty() {
            continue;
        }
        uses.automations.push(AutomationUse {
            id: rule.id,
            name: rule.name.clone(),
            enabled: rule.enabled,
            parts: parts.into_iter().collect(),
            deleted,
            turns_on: rule.error.as_deref()
                == Some(format!("{RULE_DELETED_DEVICE_ERROR}{id}").as_str()),
            by_hand,
        });
    }
    uses.automations.sort_by(|a, b| a.name.cmp(&b.name));

    for scene in house.scenes {
        if scene.states.contains_key(id) {
            uses.scenes.push(SceneUse {
                id: scene.id,
                name: scene.name.clone(),
                has_both: to.map(|to| scene.states.contains_key(to)),
            });
        }
    }
    uses.scenes.sort_by(|a, b| a.name.cmp(&b.name));

    for rule in house.alert_rules {
        let deleted = rule.device_ids.contains(&gone);
        let watches = deleted || rule.device_ids.iter().any(|d| d == id);
        let mode = rule.mode.as_deref() == Some(id);
        if !watches && !mode {
            continue;
        }
        uses.alert_rules.push(AlertRuleUse {
            id: rule.id.clone(),
            name: rule.name.clone(),
            enabled: rule.enabled,
            attribute: rule.attribute.clone(),
            role: if watches { "device" } else { "mode" },
            deleted,
            turns_on: rule.error.as_deref()
                == Some(AlertRule::deleted_device_error(id, true).as_str()),
        });
    }
    uses.alert_rules.sort_by(|a, b| a.name.cmp(&b.name));

    for ignore in house.alert_ignores {
        if ignore.device_id.as_deref() == Some(id) {
            uses.alert_ignores.push(AlertIgnoreUse {
                id: ignore.id.clone(),
                kind: ignore.kind,
                until: ignore.until,
                note: ignore.note.clone(),
            });
        }
    }

    for d in house.devices {
        if is_group(d) {
            if members(d).iter().any(|m| *m == id || canonical == Some(*m)) {
                uses.helpers.push(HelperUse {
                    id: d.device_id.clone(),
                    name: d.effective_name().to_string(),
                    role: "group_member",
                    attribute: attr(d, "attribute", "on").to_string(),
                    deleted: false,
                });
            }
        } else if is_threshold(d) {
            let source = attr(d, "source_device_id", "");
            if source == id || source == gone {
                uses.helpers.push(HelperUse {
                    id: d.device_id.clone(),
                    name: d.effective_name().to_string(),
                    role: "threshold_source",
                    attribute: attr(d, "source_attribute", "value").to_string(),
                    deleted: source == gone,
                });
            }
        }
    }
    uses.helpers.sort_by(|a, b| a.name.cmp(&b.name));

    for r in house.rotations {
        if r.device_id == id {
            uses.rotations.push(RotationUse {
                id: r.id,
                name: r.name.clone(),
            });
        }
    }
    uses.rotations.sort_by(|a, b| a.name.cmp(&b.name));
    uses
}

// ── Mentions in text ─────────────────────────────────────────────────────────

/// Fields that name a device or a mode as such: the resolver's, which
/// replacing rewrites. Not text.
const REFERENCE_FIELDS: &[&str] = &["device_id", "device_ids", "picture_from", "mode_id", "mode"];

fn id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Whether `text` contains `needle` as a whole id: not as part of a longer
/// one (`yolink.door1` in `yolink.door12`).
fn contains_whole(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(at) = text[from..].find(needle) {
        let start = from + at;
        let end = start + needle.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(id_char) && !after.is_some_and(id_char) {
            return true;
        }
        from = start + needle.len().max(1);
        while !text.is_char_boundary(from) && from < text.len() {
            from += 1;
        }
    }
    false
}

fn kind_of_field(field: &str) -> &'static str {
    if field.contains("topic") {
        "mqtt_topic"
    } else if field == "script" {
        "script"
    } else if field == "condition" || field.ends_with("expression") || field == "trigger_condition"
    {
        "expression"
    } else {
        "text"
    }
}

/// Every script, expression, topic and other text in `rule` that contains
/// `id` exactly: in a topic, also as its two parts (`yolink/door1`), the way
/// a device's topics spell it.
pub fn mentions(rule: &Rule, id: &str) -> Vec<ByHand> {
    let Ok(Value::Object(rule)) = serde_json::to_value(rule) else {
        return Vec::new();
    };
    let as_topic = hc_types::device_id::split(id).map(|(i, l)| format!("{i}/{l}"));
    let mut out = BTreeSet::new();
    for (key, value) in &rule {
        let part = match key.as_str() {
            "trigger" | "triggers" => "trigger",
            "conditions" => "condition",
            "actions" => "action",
            "required_expression" | "trigger_condition" | "variables" => "rule",
            // Its name, its error (which names a removed device) and the rest
            // are not something to change.
            _ => continue,
        };
        scan(value, key, part, id, as_topic.as_deref(), &mut out);
    }
    out.into_iter().collect()
}

fn scan(
    v: &Value,
    field: &str,
    part: &'static str,
    id: &str,
    as_topic: Option<&str>,
    out: &mut BTreeSet<ByHand>,
) {
    match v {
        Value::String(text) => {
            if REFERENCE_FIELDS.contains(&field) {
                return;
            }
            let kind = kind_of_field(field);
            let hit = contains_whole(text, id)
                || (kind == "mqtt_topic" && as_topic.is_some_and(|t| contains_whole(text, t)));
            if hit {
                out.insert(ByHand {
                    part,
                    kind,
                    field: field.to_string(),
                });
            }
        }
        Value::Array(items) => {
            for item in items {
                scan(item, field, part, id, as_topic, out);
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                // A map keyed by the id (a command's parameters, say).
                if contains_whole(key, id) && !REFERENCE_FIELDS.contains(&field) {
                    out.insert(ByHand {
                        part,
                        kind: "text",
                        field: field.to_string(),
                    });
                }
                scan(child, key, part, id, as_topic, out);
            }
        }
        _ => {}
    }
}

// ── What its uses ask of it ──────────────────────────────────────────────────

/// What a place asks of the device it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    /// An attribute read: a trigger's, a check's, an alert rule's, a helper's.
    Read,
    /// An attribute set by a command.
    Set,
    /// One of the device's actions called.
    Action,
}

/// A place that names the device.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct UsedBy {
    /// `automation`, `scene`, `alert_rule`, `helper` or `rotation`.
    pub kind: &'static str,
    pub id: String,
    pub name: String,
}

/// One attribute or action the device's uses rely on, and which uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub ask: Ask,
    pub name: String,
    pub used_by: Vec<UsedBy>,
}

/// Everything the places naming `id` read from it, set on it or call on it,
/// from what they actually say (the vocabulary check's reading of
/// automations, [`walk_touches`]).
pub fn needs_of(id: &str, house: &House) -> Vec<Need> {
    let known = known(house.devices, id);
    let gone = placeholder(id);
    let is_it =
        |r: &str| r == id || r == gone.as_str() || reference_points_to_device(r, id, &known);
    let mut needs: BTreeMap<(Ask, String), BTreeSet<UsedBy>> = BTreeMap::new();
    let mut need = |ask: Ask, name: &str, by: &UsedBy| {
        needs
            .entry((ask, name.to_string()))
            .or_default()
            .insert(by.clone());
    };
    let command =
        |state: &Value, by: &UsedBy, need: &mut dyn FnMut(Ask, &str, &UsedBy)| match asked(state) {
            Some(Asked::Action(a)) => need(Ask::Action, a, by),
            Some(Asked::Set(keys)) => {
                for k in keys {
                    need(Ask::Set, k, by);
                }
            }
            None => {}
        };

    for rule in house.rules {
        let Ok(v) = serde_json::to_value(rule) else {
            continue;
        };
        let by = UsedBy {
            kind: "automation",
            id: rule.id.to_string(),
            name: rule.name.clone(),
        };
        walk_touches(&v, &mut |touch| match touch {
            Touch::Read { device, attribute } if is_it(device) => {
                need(Ask::Read, attribute, &by);
            }
            Touch::Write { device, state } if is_it(device) => command(state, &by, &mut need),
            _ => {}
        });
    }
    for scene in house.scenes {
        if let Some(state) = scene.states.get(id) {
            let by = UsedBy {
                kind: "scene",
                id: scene.id.to_string(),
                name: scene.name.clone(),
            };
            command(state, &by, &mut need);
        }
    }
    for r in house.rotations.iter().filter(|r| r.device_id == id) {
        let by = UsedBy {
            kind: "rotation",
            id: r.id.to_string(),
            name: r.name.clone(),
        };
        for choice in &r.choices {
            command(&choice.command, &by, &mut need);
        }
    }
    for rule in house.alert_rules {
        if rule.device_ids.iter().any(|d| d == id || *d == gone) {
            let by = UsedBy {
                kind: "alert_rule",
                id: rule.id.clone(),
                name: rule.name.clone(),
            };
            need(Ask::Read, &rule.attribute, &by);
        }
    }
    let uses = uses_of(
        id,
        None,
        &House {
            rules: &[],
            scenes: &[],
            alert_rules: &[],
            alert_ignores: &[],
            rotations: &[],
            ..*house
        },
    );
    for h in uses.helpers {
        let by = UsedBy {
            kind: "helper",
            id: h.id,
            name: h.name,
        };
        need(Ask::Read, &h.attribute, &by);
    }

    needs
        .into_iter()
        .map(|((ask, name), by)| Need {
            ask,
            name,
            used_by: by.into_iter().collect(),
        })
        .collect()
}

/// Something the old device's uses rely on that the new device does not
/// offer the same way.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Problem {
    /// `missing`: the new device has no such attribute or action.
    /// `read_only`: it has the attribute but does not take it as a command.
    /// `different`: it has it, as another kind of value or in another unit.
    pub problem: &'static str,
    /// `attribute` or `action`.
    pub what: &'static str,
    pub name: String,
    /// The uses would do nothing, or never be true, on the new device:
    /// replacing is refused until the caller says it knows.
    pub blocks: bool,
    pub message: String,
    pub used_by: Vec<UsedBy>,
}

/// What `needs` (the old device's, [`needs_of`]) finds wrong with the new
/// device. `from` is the old device's schema, when it is still there to
/// compare kinds and units with.
///
/// A command the old device's own schema did not take either (an attribute
/// it only reported, an action it never declared) is listed but does not
/// block: moving it loses nothing.
///
/// A device that declares nothing (no schema, or an empty one) is judged by
/// what it reports: a read of something it reports is fine, and a command
/// cannot be judged at all, so it is let through, as the vocabulary check
/// lets it through.
pub fn compatibility(
    needs: &[Need],
    from: Option<&DeviceSchema>,
    to: &DeviceState,
    to_schema: Option<&DeviceSchema>,
) -> Vec<Problem> {
    let declares = to_schema.is_some_and(|s| !s.attributes.is_empty() || !s.actions.is_empty());
    let mut out = Vec::new();
    for n in needs {
        let declared = to_schema.and_then(|s| s.attributes.get(&n.name));
        // A command the old device did not take either (its schema says so)
        // loses nothing by moving: it is said, and does not block.
        let old_took = match (n.ask, from) {
            (Ask::Read, _) | (_, None) => true,
            (_, Some(s)) if s.attributes.is_empty() && s.actions.is_empty() => true,
            (Ask::Action, Some(s)) => s.actions.iter().any(|a| a.id == n.name),
            (Ask::Set, Some(s)) => {
                s.attributes.get(&n.name).is_some_and(|a| a.writable)
                    || s.actions.iter().any(|a| a.id == n.name)
            }
        };
        let mut problem =
            |problem: &'static str, what: &'static str, blocks: bool, message: String| {
                out.push(Problem {
                    problem,
                    what,
                    name: n.name.clone(),
                    blocks: blocks && old_took,
                    message: if blocks && !old_took {
                        format!("{message}; the old device did not take it either")
                    } else {
                        message
                    },
                    used_by: n.used_by.clone(),
                });
            };
        match n.ask {
            Ask::Action => {
                if declares && !to_schema.is_some_and(|s| s.actions.iter().any(|a| a.id == n.name))
                {
                    problem(
                        "missing",
                        "action",
                        true,
                        format!(
                            "`{}` is called, and the new device has no such action",
                            n.name
                        ),
                    );
                }
                continue;
            }
            Ask::Read => {
                if declared.is_none() && !to.attributes.contains_key(&n.name) {
                    problem(
                        "missing",
                        "attribute",
                        true,
                        format!(
                            "`{}` is read, and the new device neither declares nor reports it",
                            n.name
                        ),
                    );
                    continue;
                }
            }
            Ask::Set => {
                if !declares {
                    continue;
                }
                match declared {
                    // An action written as a key, the shape before actions
                    // were declared: the plugins that took it still do.
                    None if to_schema.is_some_and(|s| s.actions.iter().any(|a| a.id == n.name)) => {
                        continue
                    }
                    None => {
                        problem(
                            "missing",
                            "attribute",
                            true,
                            format!(
                                "`{}` is set, and the new device has no such attribute",
                                n.name
                            ),
                        );
                        continue;
                    }
                    Some(a) if !a.writable => {
                        problem(
                            "read_only",
                            "attribute",
                            true,
                            format!("`{}` is set, and the new device only reports it", n.name),
                        );
                        continue;
                    }
                    Some(_) => {}
                }
            }
        }
        // It is there: the same kind of value, in the same unit?
        let (Some(old), Some(new)) = (from.and_then(|s| s.attributes.get(&n.name)), declared)
        else {
            continue;
        };
        if !kinds_carry(old.kind, new.kind) {
            problem(
                "different",
                "attribute",
                false,
                format!(
                    "`{}` was {:?} on the old device and is {:?} on the new one; values \
                     compared or set may need changing",
                    n.name, old.kind, new.kind
                ),
            );
        } else if let (Some(a), Some(b)) = (old.unit.as_deref(), new.unit.as_deref()) {
            if !units_agree(a, b) {
                problem(
                    "different",
                    "attribute",
                    false,
                    format!(
                        "`{}` was in {a} on the old device and is in {b} on the new one; \
                         values compared or set may need changing",
                        n.name
                    ),
                );
            }
        }
    }
    out
}

// ── Following it to another device ───────────────────────────────────────────

/// `to` in place of `from` in a scene. A scene that already sets `to` keeps
/// what it says for it, and only loses `from`'s entry.
pub fn replace_in_scene(scene: &mut Scene, from: &str, to: &str) -> bool {
    let Some(state) = scene.states.remove(from) else {
        return false;
    };
    scene.states.entry(to.to_string()).or_insert(state);
    true
}

/// `to` in place of `from` (or of the placeholder its removal left) among an
/// alert rule's devices, and as the mode it is limited to. A rule turned off
/// only because `from` was removed is turned on again.
pub fn replace_in_alert_rule(rule: &mut AlertRule, from: &str, to: &str) -> bool {
    let gone = placeholder(from);
    let mut changed = false;
    if rule.device_ids.iter().any(|d| d == from || *d == gone) {
        let mut next: Vec<String> = Vec::with_capacity(rule.device_ids.len());
        for d in &rule.device_ids {
            let d = if d == from || *d == gone {
                to
            } else {
                d.as_str()
            };
            if !next.iter().any(|n| n == d) {
                next.push(d.to_string());
            }
        }
        rule.device_ids = next;
        changed = true;
    }
    if rule.mode.as_deref() == Some(from) {
        rule.mode = Some(to.to_string());
        changed = true;
    }
    if rule.error.as_deref() == Some(AlertRule::deleted_device_error(from, true).as_str()) {
        rule.error = None;
        rule.enabled = true;
        changed = true;
    } else if rule.error.as_deref() == Some(AlertRule::deleted_device_error(from, false).as_str()) {
        rule.error = None;
        changed = true;
    }
    changed
}

/// `to` in place of `from` in an ignore for one device.
pub fn replace_in_ignore(ignore: &mut AlertIgnore, from: &str, to: &str) -> bool {
    if ignore.device_id.as_deref() != Some(from) {
        return false;
    }
    ignore.device_id = Some(to.to_string());
    true
}

/// `to` in place of `from` in a helper: among a group's members (named by id
/// or by `from_canonical`, the name automations use), or as a threshold's
/// source (or the placeholder its removal left). A member naming `to` by
/// `to_canonical` is rewritten to its id too, when `to` is about to take
/// another name. Never makes a helper a member or the source of itself.
pub fn replace_in_helper(
    helper: &mut DeviceState,
    from: &str,
    from_canonical: Option<&str>,
    to: &str,
    to_canonical: Option<&str>,
) -> bool {
    if helper.device_id == to {
        return false;
    }
    if is_group(helper) {
        let before: Vec<String> = members(helper).into_iter().map(str::to_string).collect();
        let mut next: Vec<String> = Vec::with_capacity(before.len());
        for m in &before {
            let m = if m == from
                || Some(m.as_str()) == from_canonical
                || Some(m.as_str()) == to_canonical
            {
                to
            } else {
                m.as_str()
            };
            if !next.iter().any(|n| n == m) {
                next.push(m.to_string());
            }
        }
        if next == before {
            return false;
        }
        helper
            .attributes
            .insert("member_ids".into(), serde_json::json!(next));
        true
    } else if is_threshold(helper) {
        let source = attr(helper, "source_device_id", "");
        if source != from && source != placeholder(from) {
            return false;
        }
        helper
            .attributes
            .insert("source_device_id".into(), serde_json::json!(to));
        true
    } else {
        false
    }
}

// ── Letting go of a removed device ───────────────────────────────────────────

/// Take a removed device out of a scene. `Some(left_empty)` when it was in it.
pub fn remove_from_scene(scene: &mut Scene, id: &str) -> Option<bool> {
    scene.states.remove(id)?;
    Some(scene.states.is_empty())
}

/// Take a removed device out of an alert rule. `Some(turned_off)` when the
/// rule named it: a rule watching other devices too only loses it; one that
/// watched nothing else keeps it as `DELETED:<id>`, is turned off and says
/// why in `error`, so it can be pointed at another device later, the way an
/// automation is. A mode it was limited to is left as it is: the rule then
/// never holds, and says nothing false.
pub fn remove_from_alert_rule(rule: &mut AlertRule, id: &str) -> Option<bool> {
    if !rule.device_ids.iter().any(|d| d == id) {
        return None;
    }
    if rule.device_ids.iter().any(|d| d != id) {
        rule.device_ids.retain(|d| d != id);
        return Some(false);
    }
    rule.device_ids = vec![placeholder(id)];
    rule.error = Some(AlertRule::deleted_device_error(id, rule.enabled));
    rule.enabled = false;
    Some(true)
}

/// Take a removed device out of a helper. `Some(left_empty)` when the helper
/// named it: a group loses the member (and is left empty when it had no
/// other); a threshold has nothing else to follow, so its source becomes
/// `DELETED:<id>` (always "left empty") until it is pointed at another.
pub fn remove_from_helper(
    helper: &mut DeviceState,
    id: &str,
    canonical: Option<&str>,
) -> Option<bool> {
    if is_group(helper) {
        let before: Vec<String> = members(helper).into_iter().map(str::to_string).collect();
        let next: Vec<&String> = before
            .iter()
            .filter(|m| *m != id && Some(m.as_str()) != canonical)
            .collect();
        if next.len() == before.len() {
            return None;
        }
        let empty = next.is_empty();
        helper
            .attributes
            .insert("member_ids".into(), serde_json::json!(next));
        Some(empty)
    } else if is_threshold(helper) {
        if attr(helper, "source_device_id", "") != id {
            return None;
        }
        helper.attributes.insert(
            "source_device_id".into(),
            serde_json::json!(placeholder(id)),
        );
        Some(true)
    } else {
        None
    }
}

// ── Names ────────────────────────────────────────────────────────────────────

/// What the old device's name ends with once another has taken it.
pub const REPLACED_SUFFIX: &str = " (replaced)";
const REPLACED_CANONICAL_SUFFIX: &str = "_replaced";

/// One device's names, before and after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameChange {
    pub before: String,
    pub after: String,
    pub canonical_before: Option<String>,
    pub canonical_after: Option<String>,
}

impl NameChange {
    fn unchanged(d: &DeviceState) -> Self {
        Self {
            before: d.effective_name().to_string(),
            after: d.effective_name().to_string(),
            canonical_before: d.canonical_name.clone(),
            canonical_after: d.canonical_name.clone(),
        }
    }

    pub fn changes(&self) -> bool {
        self.before != self.after || self.canonical_before != self.canonical_after
    }
}

/// The new device taking the old one's names: the old device's name with
/// " (replaced)" for the old one, and its name for automations likewise, so
/// both stay distinct and the canonical names unique.
///
/// Worked out from the devices as they are, so running it again after it
/// was done (or half done) ends in the same place: an old device already
/// called "<new device's name> (replaced)" has given its name, and a
/// canonical name already ending `_replaced` gives the part before that
/// unless a third device holds it.
pub fn taken_names(
    from: &DeviceState,
    to: &DeviceState,
    devices: &[DeviceState],
) -> (NameChange, NameChange) {
    let mut old = NameChange::unchanged(from);
    let mut new = NameChange::unchanged(to);

    let name = from
        .effective_name()
        .strip_suffix(REPLACED_SUFFIX)
        .filter(|base| *base == to.effective_name())
        .unwrap_or(from.effective_name())
        .to_string();
    old.after = format!("{name}{REPLACED_SUFFIX}");
    new.after = name;

    if let Some(canonical) = from.canonical_name.as_deref() {
        let taken = |candidate: &str| {
            devices.iter().any(|d| {
                d.device_id != from.device_id
                    && d.device_id != to.device_id
                    && d.canonical_name.as_deref() == Some(candidate)
            })
        };
        // Done before (or half done): the old device already has its
        // `_replaced` name, and the part before it is the new device's or
        // nobody's.
        let base = canonical
            .strip_suffix(REPLACED_CANONICAL_SUFFIX)
            .filter(|base| !base.is_empty() && !taken(base))
            .unwrap_or(canonical);
        let mut replaced = format!("{base}{REPLACED_CANONICAL_SUFFIX}");
        let mut n = 2;
        while taken(&replaced) {
            replaced = format!("{base}{REPLACED_CANONICAL_SUFFIX}_{n}");
            n += 1;
        }
        if canonical != base {
            replaced = canonical.to_string();
        }
        old.canonical_after = Some(replaced);
        new.canonical_after = Some(base.to_string());
    }
    (old, new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::schema::{AttributeKind, AttributeSchema, DeviceAction};
    use serde_json::json;

    fn device(id: &str, name: &str, attrs: Value) -> DeviceState {
        let mut d = DeviceState::new(id, name, "plugin.test");
        d.attributes = serde_json::from_value(attrs).unwrap();
        d
    }

    fn helper(id: &str, attrs: Value) -> DeviceState {
        let mut d = DeviceState::new(id, id, crate::glue::GLUE_PLUGIN_ID);
        d.attributes = serde_json::from_value(attrs).unwrap();
        d
    }

    fn schema(
        attrs: &[(&str, AttributeKind, bool, Option<&str>)],
        actions: &[&str],
    ) -> DeviceSchema {
        let mut s = DeviceSchema::default();
        for (name, kind, writable, unit) in attrs {
            let mut a = AttributeSchema::new(*kind);
            a.writable = *writable;
            a.unit = unit.map(str::to_string);
            s.attributes.insert(name.to_string(), a);
        }
        for id in actions {
            s.actions.push(
                serde_json::from_value::<DeviceAction>(json!({"id": id, "label": id})).unwrap(),
            );
        }
        s
    }

    fn rule(name: &str, trigger: Value, conditions: Value, actions: Value) -> Rule {
        serde_json::from_value(json!({
            "id": uuid::Uuid::new_v4(),
            "name": name,
            "enabled": true,
            "priority": 0,
            "trigger": trigger,
            "conditions": conditions,
            "actions": actions
                .as_array()
                .unwrap()
                .iter()
                .map(|a| json!({ "action": a, "enabled": true }))
                .collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn alert_rule(id: &str, devices: &[&str]) -> AlertRule {
        serde_json::from_value(json!({
            "id": id, "name": id, "device_ids": devices, "attribute": "open", "value": true,
        }))
        .unwrap()
    }

    fn ignore(id: &str, device: Option<&str>) -> AlertIgnore {
        serde_json::from_value(json!({ "id": id, "kind": "offline", "device_id": device })).unwrap()
    }

    fn scene(name: &str, states: Value) -> Scene {
        Scene {
            id: uuid::Uuid::new_v4(),
            name: name.into(),
            states: serde_json::from_value(states).unwrap(),
        }
    }

    fn rotation(name: &str, device: &str, commands: &[Value]) -> Rotation {
        serde_json::from_value(json!({
            "id": uuid::Uuid::new_v4(),
            "name": name,
            "device_id": device,
            "choices": commands.iter().map(|c| json!({ "command": c })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    const OLD: &str = "yolink.door1";
    const NEW: &str = "zigbee.door2";

    struct Fixture {
        devices: Vec<DeviceState>,
        schemas: HashMap<String, DeviceSchema>,
        rules: Vec<Rule>,
        scenes: Vec<Scene>,
        alert_rules: Vec<AlertRule>,
        alert_ignores: Vec<AlertIgnore>,
        rotations: Vec<Rotation>,
    }

    impl Fixture {
        fn house(&self) -> House<'_> {
            House {
                devices: &self.devices,
                schemas: &self.schemas,
                rules: &self.rules,
                scenes: &self.scenes,
                alert_rules: &self.alert_rules,
                alert_ignores: &self.alert_ignores,
                rotations: &self.rotations,
            }
        }
    }

    fn fixture() -> Fixture {
        let mut old = device(
            OLD,
            "Laundry Door",
            json!({"open": false, "battery_pct": 80}),
        );
        old.canonical_name = Some("laundry_room.laundry_door".into());
        let mut new = device(NEW, "Contact 3", json!({"open": false}));
        new.canonical_name = Some("contact_3".into());
        let lamp = device("hue.lamp", "Lamp", json!({"on": false}));
        let group = helper(
            "core.group_doors",
            json!({"member_ids": ["laundry_room.laundry_door", "yolink.door9"], "attribute": "open"}),
        );
        let threshold = helper(
            "core.threshold_battery",
            json!({"source_device_id": OLD, "source_attribute": "battery_pct"}),
        );
        Fixture {
            devices: vec![old, new, lamp, group, threshold],
            schemas: HashMap::new(),
            rules: vec![
                rule(
                    "By id",
                    json!({"DeviceStateChanged": {"device_id": OLD, "attribute": "open", "to": true}}),
                    json!([]),
                    json!([{"SetDeviceState": {"device_id": "hue.lamp", "state": {"on": true}}}]),
                ),
                rule(
                    "By name",
                    json!("ManualTrigger"),
                    json!([{"DeviceState": {"device_id": "Laundry Door", "attribute": "open", "op": "Eq", "value": true}}]),
                    json!([]),
                ),
                rule(
                    "Script only",
                    json!({"MqttMessage": {"topic_pattern": "homecore/devices/yolink/door1/state"}}),
                    json!([]),
                    json!([{"RunScript": {"script": "let d = device(\"yolink.door1\");"}}]),
                ),
                rule(
                    "Another door",
                    json!({"DeviceStateChanged": {"device_id": "yolink.door12", "attribute": "open"}}),
                    json!([]),
                    json!([{"RunScript": {"script": "device(\"yolink.door12\")"}}]),
                ),
            ],
            scenes: vec![scene(
                "Night",
                json!({OLD: {"on": false}, "hue.lamp": {"on": false}}),
            )],
            alert_rules: vec![
                alert_rule("left-open", &[OLD]),
                alert_rule("others", &["x.y"]),
            ],
            alert_ignores: vec![ignore("i1", Some(OLD)), ignore("i2", None)],
            rotations: vec![rotation("Chimes", OLD, &[json!({"action": "chime"})])],
        }
    }

    #[test]
    fn every_place_naming_a_device_is_found_with_the_part_naming_it() {
        let f = fixture();
        let uses = uses_of(OLD, Some(NEW), &f.house());

        let by_name: HashMap<&str, &AutomationUse> = uses
            .automations
            .iter()
            .map(|a| (a.name.as_str(), a))
            .collect();
        assert_eq!(by_name["By id"].parts, vec![RulePart::Trigger]);
        assert_eq!(by_name["By name"].parts, vec![RulePart::Condition]);
        // Text only: no part to rewrite, two mentions to change by hand.
        let script = by_name["Script only"];
        assert!(script.parts.is_empty());
        assert_eq!(
            script.by_hand,
            vec![
                ByHand {
                    part: "action",
                    kind: "script",
                    field: "script".into()
                },
                ByHand {
                    part: "trigger",
                    kind: "mqtt_topic",
                    field: "topic_pattern".into()
                },
            ]
        );
        // `yolink.door12` is another device, not a mention of `yolink.door1`.
        assert!(!by_name.contains_key("Another door"));

        assert_eq!(uses.scenes.len(), 1);
        assert_eq!(uses.scenes[0].has_both, Some(false));
        assert_eq!(uses.alert_rules.len(), 1);
        assert_eq!(uses.alert_rules[0].role, "device");
        assert_eq!(uses.alert_ignores.len(), 1);
        let roles: Vec<_> = uses
            .helpers
            .iter()
            .map(|h| (h.id.as_str(), h.role))
            .collect();
        assert_eq!(
            roles,
            vec![
                ("core.group_doors", "group_member"),
                ("core.threshold_battery", "threshold_source"),
            ]
        );
        assert_eq!(uses.rotations.len(), 1);
        // Two automations by part, a scene, an alert rule, an ignore, two
        // helpers, a rotation; the script-only rule is not counted.
        assert_eq!(uses.count(), 8);
        assert_eq!(uses.by_hand_count(), 2);
    }

    #[test]
    fn what_a_removed_device_left_behind_is_found_by_its_id() {
        let mut f = fixture();
        f.devices.retain(|d| d.device_id != OLD);
        f.rules[0] = rule(
            "By id",
            json!({"DeviceStateChanged": {"device_id": format!("DELETED:{OLD}"), "attribute": "open"}}),
            json!([]),
            json!([]),
        );
        f.rules[0].enabled = false;
        f.rules[0].error = Some(format!("{RULE_DELETED_DEVICE_ERROR}{OLD}"));
        assert_eq!(
            remove_from_alert_rule(&mut f.alert_rules[0], OLD),
            Some(true)
        );
        let threshold = f.devices.iter_mut().find(|d| is_threshold(d)).unwrap();
        assert_eq!(remove_from_helper(threshold, OLD, None), Some(true));

        let uses = uses_of(OLD, None, &f.house());
        let a = uses.automations.iter().find(|a| a.name == "By id").unwrap();
        assert!(a.deleted && a.turns_on);
        assert!(uses.alert_rules[0].deleted && uses.alert_rules[0].turns_on);
        let t = uses
            .helpers
            .iter()
            .find(|h| h.role == "threshold_source")
            .unwrap();
        assert!(t.deleted);
        // The scene and the rotation still hold the plain id.
        assert_eq!((uses.scenes.len(), uses.rotations.len()), (1, 1));
    }

    #[test]
    fn what_the_uses_ask_is_checked_against_the_new_device() {
        let mut f = fixture();
        f.schemas.insert(
            OLD.into(),
            schema(
                &[
                    ("open", AttributeKind::Bool, false, None),
                    ("battery_pct", AttributeKind::Integer, false, Some("%")),
                    ("on", AttributeKind::Bool, true, None),
                ],
                &["chime"],
            ),
        );
        // The new one: `open` as text, `on` it only reports, no battery, no chime.
        f.schemas.insert(
            NEW.into(),
            schema(
                &[
                    ("open", AttributeKind::String, false, None),
                    ("on", AttributeKind::Bool, false, None),
                ],
                &["identify"],
            ),
        );
        let needs = needs_of(OLD, &f.house());
        let asked: Vec<(Ask, &str)> = needs.iter().map(|n| (n.ask, n.name.as_str())).collect();
        assert_eq!(
            asked,
            vec![
                (Ask::Read, "battery_pct"),
                (Ask::Read, "open"),
                (Ask::Set, "on"),
                (Ask::Action, "chime"),
            ]
        );
        // `open` is read by both automations, the alert rule and the group.
        let open = needs.iter().find(|n| n.name == "open").unwrap();
        let kinds: BTreeSet<&str> = open.used_by.iter().map(|u| u.kind).collect();
        assert_eq!(
            kinds,
            BTreeSet::from(["alert_rule", "automation", "helper"])
        );

        let to = f.devices.iter().find(|d| d.device_id == NEW).unwrap();
        let problems = compatibility(&needs, f.schemas.get(OLD), to, f.schemas.get(NEW));
        let got: Vec<(&str, &str, &str, bool)> = problems
            .iter()
            .map(|p| (p.problem, p.what, p.name.as_str(), p.blocks))
            .collect();
        assert_eq!(
            got,
            vec![
                ("missing", "attribute", "battery_pct", true),
                ("different", "attribute", "open", false),
                ("read_only", "attribute", "on", true),
                ("missing", "action", "chime", true),
            ]
        );
    }

    #[test]
    fn what_the_old_device_did_not_take_either_does_not_block() {
        let mut f = fixture();
        // Both only report `on`, which the scene sets; neither has `chime`.
        let sensor = schema(
            &[
                ("open", AttributeKind::Bool, false, None),
                ("battery_pct", AttributeKind::Integer, false, None),
                ("on", AttributeKind::Bool, false, None),
            ],
            &["identify"],
        );
        f.schemas.insert(OLD.into(), sensor.clone());
        f.schemas.insert(NEW.into(), sensor);
        let needs = needs_of(OLD, &f.house());
        let to = f.devices.iter().find(|d| d.device_id == NEW).unwrap();
        let problems = compatibility(&needs, f.schemas.get(OLD), to, f.schemas.get(NEW));
        let got: Vec<(&str, &str, bool)> = problems
            .iter()
            .map(|p| (p.problem, p.name.as_str(), p.blocks))
            .collect();
        assert_eq!(
            got,
            vec![("read_only", "on", false), ("missing", "chime", false)]
        );
        assert!(problems[0]
            .message
            .ends_with("the old device did not take it either"));
    }

    #[test]
    fn a_device_that_declares_nothing_is_judged_by_what_it_reports() {
        let f = fixture();
        let needs = needs_of(OLD, &f.house());
        let to = f.devices.iter().find(|d| d.device_id == NEW).unwrap();
        let problems = compatibility(&needs, None, to, None);
        // It reports `open`; it does not report `battery_pct`; its commands
        // cannot be judged.
        let got: Vec<(&str, &str)> = problems
            .iter()
            .map(|p| (p.problem, p.name.as_str()))
            .collect();
        assert_eq!(got, vec![("missing", "battery_pct")]);
    }

    #[test]
    fn each_place_follows_the_device_once_and_a_second_run_changes_nothing() {
        let mut f = fixture();

        let s = &mut f.scenes[0];
        assert!(replace_in_scene(s, OLD, NEW));
        assert!(!replace_in_scene(s, OLD, NEW));
        assert_eq!(s.states.get(NEW), Some(&json!({"on": false})));
        assert!(!s.states.contains_key(OLD));

        let r = &mut f.alert_rules[0];
        assert!(replace_in_alert_rule(r, OLD, NEW));
        assert!(!replace_in_alert_rule(r, OLD, NEW));
        assert_eq!(r.device_ids, vec![NEW.to_string()]);

        let i = &mut f.alert_ignores[0];
        assert!(replace_in_ignore(i, OLD, NEW));
        assert!(!replace_in_ignore(i, OLD, NEW));

        for h in f
            .devices
            .iter_mut()
            .filter(|d| is_group(d) || is_threshold(d))
        {
            let canonical = Some("laundry_room.laundry_door");
            assert!(replace_in_helper(h, OLD, canonical, NEW, Some("contact_3")));
            assert!(!replace_in_helper(
                h,
                OLD,
                canonical,
                NEW,
                Some("contact_3")
            ));
        }
        let group = f.devices.iter().find(|d| is_group(d)).unwrap();
        assert_eq!(members(group), vec![NEW, "yolink.door9"]);
        let threshold = f.devices.iter().find(|d| is_threshold(d)).unwrap();
        assert_eq!(attr(threshold, "source_device_id", ""), NEW);
    }

    #[test]
    fn a_scene_that_sets_both_keeps_the_new_devices_own_state() {
        let mut s = scene("Both", json!({OLD: {"on": false}, NEW: {"on": true}}));
        assert!(replace_in_scene(&mut s, OLD, NEW));
        assert_eq!(s.states.len(), 1);
        assert_eq!(s.states.get(NEW), Some(&json!({"on": true})));
    }

    #[test]
    fn a_group_never_becomes_a_member_of_itself() {
        let mut g = helper("core.group_doors", json!({"member_ids": [OLD]}));
        assert!(!replace_in_helper(
            &mut g,
            OLD,
            None,
            "core.group_doors",
            None
        ));
        assert_eq!(members(&g), vec![OLD]);
    }

    #[test]
    fn a_removed_device_leaves_each_place_in_the_way_that_fits_it() {
        let mut f = fixture();
        // A scene and a group lose it.
        assert_eq!(remove_from_scene(&mut f.scenes[0], OLD), Some(false));
        assert_eq!(remove_from_scene(&mut f.scenes[0], OLD), None);
        let mut only = scene("Only", json!({OLD: {"on": true}}));
        assert_eq!(remove_from_scene(&mut only, OLD), Some(true));

        let group = f.devices.iter_mut().find(|d| is_group(d)).unwrap();
        assert_eq!(
            remove_from_helper(group, OLD, Some("laundry_room.laundry_door")),
            Some(false)
        );
        assert_eq!(members(group), vec!["yolink.door9"]);
        assert_eq!(remove_from_helper(group, OLD, None), None);

        // An alert rule watching others too only loses it and stays on.
        let mut several = alert_rule("several", &[OLD, "x.y"]);
        assert_eq!(remove_from_alert_rule(&mut several, OLD), Some(false));
        assert!(several.enabled && several.error.is_none());
        assert_eq!(several.device_ids, vec!["x.y".to_string()]);

        // One watching only it is turned off, says why, and comes back on
        // when pointed at another device.
        let only = &mut f.alert_rules[0];
        assert_eq!(remove_from_alert_rule(only, OLD), Some(true));
        assert!(!only.enabled);
        assert_eq!(only.device_ids, vec![format!("DELETED:{OLD}")]);
        assert!(only.error.as_deref().unwrap().contains(OLD));
        assert_eq!(remove_from_alert_rule(only, OLD), None);
        assert!(replace_in_alert_rule(only, OLD, NEW));
        assert!(only.enabled && only.error.is_none());
        assert_eq!(only.device_ids, vec![NEW.to_string()]);

        // One a person had off before stays off when pointed elsewhere.
        let mut off = alert_rule("off", &[OLD]);
        off.enabled = false;
        assert_eq!(remove_from_alert_rule(&mut off, OLD), Some(true));
        assert!(replace_in_alert_rule(&mut off, OLD, NEW));
        assert!(!off.enabled && off.error.is_none());

        // A threshold keeps a marker where its source was.
        let threshold = f.devices.iter_mut().find(|d| is_threshold(d)).unwrap();
        assert_eq!(remove_from_helper(threshold, OLD, None), Some(true));
        assert_eq!(
            attr(threshold, "source_device_id", ""),
            format!("DELETED:{OLD}")
        );
        assert!(replace_in_helper(threshold, OLD, None, NEW, None));
        assert_eq!(attr(threshold, "source_device_id", ""), NEW);
    }

    #[test]
    fn the_new_device_takes_the_name_and_running_it_again_ends_the_same() {
        let f = fixture();
        let from = f.devices[0].clone();
        let to = f.devices[1].clone();
        let (old, new) = taken_names(&from, &to, &f.devices);
        assert_eq!(old.after, "Laundry Door (replaced)");
        assert_eq!(new.after, "Laundry Door");
        assert_eq!(
            old.canonical_after.as_deref(),
            Some("laundry_room.laundry_door_replaced")
        );
        assert_eq!(
            new.canonical_after.as_deref(),
            Some("laundry_room.laundry_door")
        );

        // Half done: the old device's canonical name moved, nothing else.
        let mut half = from.clone();
        half.canonical_name = old.canonical_after.clone();
        let (old2, new2) = taken_names(&half, &to, &f.devices);
        assert_eq!(old2.after, old.after);
        assert_eq!(new2.after, new.after);
        assert_eq!(old2.canonical_after, old.canonical_after);
        assert_eq!(new2.canonical_after, new.canonical_after);

        // All done: both renamed. Again changes nothing.
        let mut done_from = from.clone();
        done_from.name_override = Some(old.after.clone());
        done_from.canonical_name = old.canonical_after.clone();
        let mut done_to = to.clone();
        done_to.name_override = Some(new.after.clone());
        done_to.canonical_name = new.canonical_after.clone();
        let (old3, new3) = taken_names(&done_from, &done_to, &f.devices);
        assert!(!old3.changes() && !new3.changes());
    }
}
