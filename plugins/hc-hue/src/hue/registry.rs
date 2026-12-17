use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

use super::models::{BridgeSnapshot, HueAuxDevice, HueGroupedLight, HueLight, HueScene};
use super::scene_lights::SceneMatcher;

#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredLight {
    pub bridge_id: String,
    pub light_rid: String,
    pub supports_gradient: bool,
    pub supports_identify: bool,
    pub effect_values: Vec<String>,
    /// The lamp's own colour-temperature range in mirek (min, max), or
    /// `None` when it has no colour temperature.
    pub mirek_range: Option<(u16, u16)>,
}

impl RegisteredLight {
    /// The mirek range a light takes: its own where the bridge says it, Hue's
    /// 153–500 where it does not, none without colour temperature.
    pub fn mirek_range_of(light: &HueLight) -> Option<(u16, u16)> {
        if !light.supports_color_temp {
            return None;
        }
        let min = light.mirek_min.filter(|m| *m > 0).unwrap_or(153);
        let max = light.mirek_max.filter(|m| *m > 0).unwrap_or(500);
        Some(if min <= max { (min, max) } else { (153, 500) })
    }
}

#[derive(Debug, Clone)]
pub struct RegisteredGroup {
    pub bridge_id: String,
    pub group_rid: String,
    /// The room or zone it is the grouped light of.
    pub owner_rid: Option<String>,
    /// `room`, `zone`, or the bridge's whole home.
    pub kind: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RegisteredScene {
    pub bridge_id: String,
    pub scene_rid: String,
    /// Whether the bridge reported `status.active` for this scene, which is
    /// what the published schema claims. Kept so a scene whose answer changes
    /// — a new scene, a bridge that gains the field — republishes its schema
    /// rather than declaring a state row that never fills in.
    pub reports_status: bool,
    pub smart: bool,
    /// The room or zone the scene is of.
    pub group_rid: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RegisteredAux {
    pub bridge_id: String,
    pub resource_type: String,
    pub resource_rid: String,
    pub publish_device_id: String,
    /// A motion sensor's highest sensitivity, as the bridge reports it.
    pub motion_sensitivity_max: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuxUpsertResult {
    pub newly_seen: bool,
    pub previous_publish_device_id: Option<String>,
}

/// Reads of a bridge between two sends of everything, unchanged or not.
const RESEND_EVERY_READS: u32 = 10;

/// Merge partial `patch` into `into`, as homeCore would apply one after the
/// other: a later value wins, and `_hc.remove` lists are kept in step (a key
/// set after a removal is no longer removed, a key removed after being set
/// is dropped from the values).
pub fn merge_partial(into: &mut Map<String, Value>, patch: &Value) {
    let Some(patch) = patch.as_object() else {
        return;
    };
    let removing: Vec<String> = patch
        .get("_hc")
        .and_then(|h| h.get("remove"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for (k, v) in patch {
        if k == "_hc" {
            continue;
        }
        into.insert(k.clone(), v.clone());
        if let Some(list) = into
            .get_mut("_hc")
            .and_then(|h| h.get_mut("remove"))
            .and_then(Value::as_array_mut)
        {
            list.retain(|r| r.as_str() != Some(k));
        }
    }
    if removing.is_empty() {
        return;
    }
    for k in &removing {
        into.remove(k);
    }
    let hc = into
        .entry("_hc")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(hc) = hc.as_object_mut() {
        let list = hc
            .entry("remove")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = list.as_array_mut() {
            for k in removing {
                if !list.iter().any(|r| r.as_str() == Some(&k)) {
                    list.push(Value::String(k));
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct HueRegistry {
    by_device_id: HashMap<String, BridgeSnapshot>,
    /// Lamps and sensors their bridge cannot reach, by published id.
    unreachable: HashSet<String>,
    /// Reads that failed in a row, by bridge id.
    failed_reads: HashMap<String, u32>,
    /// What else of each light its schema says (dimming, colour, flashes,
    /// speed, gradient size), so a change to any of it says the schema again.
    light_schema_said: HashMap<String, String>,
    /// Each device's whole state as last published (hashed), and whether
    /// it was last said online: a read that finds them the same sends
    /// nothing. Any partial in between forgets the state, so the next full
    /// state still goes out (homeCore replaces a state with a full one).
    sent_state: HashMap<String, u64>,
    sent_online: HashMap<String, bool>,
    /// Reads of each bridge since everything of it was last sent in full.
    reads_since_resend: HashMap<String, u32>,
    /// The partials of one event message, by device: sent together at its
    /// end, one message per device instead of one per item.
    batch: Option<std::collections::BTreeMap<String, Map<String, Value>>>,
    lights_by_device_id: HashMap<String, RegisteredLight>,
    groups_by_device_id: HashMap<String, RegisteredGroup>,
    scenes_by_device_id: HashMap<String, RegisteredScene>,
    aux_by_device_id: HashMap<String, RegisteredAux>,
    /// publish device id → the attribute names its published schema covers.
    aux_schema_attrs: HashMap<String, Vec<String>>,
    /// bridge id → its rooms and zones, for the plugin page.
    rooms: HashMap<String, Vec<serde_json::Value>>,
    /// bridge id → button rid → what the button is called ("Brighter").
    /// Per bridge, so a read replaces what that bridge said: a remote
    /// removed in the Hue app takes its labels with it.
    button_labels: HashMap<String, HashMap<String, String>>,
    /// device id → the alerts last said for it, as JSON, so an unchanged list
    /// is not said again every resync.
    alerts_said: HashMap<String, String>,
    /// bridge device id → its own `device_software_update` state.
    bridge_updates: HashMap<String, String>,
    /// device id → the name and area it was last registered with, so a
    /// rename or a move in the Hue app reaches homeCore.
    registered_as: HashMap<String, (String, Option<String>)>,
    /// Devices whose retired attribute names have been cleared this run.
    retired_cleared: HashSet<String>,
    /// bridge id → its scenes and lights, for which scene each shows.
    scene_matchers: HashMap<String, SceneMatcher>,
    /// device id → the `last_command*` keys its last command published.
    /// A full read says them again, so it does not wipe them from homeCore
    /// and put them back at the next command: a write each way.
    command_results: HashMap<String, serde_json::Map<String, serde_json::Value>>,
    /// Bridges (lowercase id) whose next read registers and says everything
    /// again: asked for by *Refresh devices*, or left by a read that stopped
    /// partway (a registration that failed is tried again).
    republish: HashSet<String>,
    /// The read under way is such a one.
    republishing: bool,
}

impl HueRegistry {
    /// A bridge's scenes and lights as of its last refresh. What was said for
    /// each light carries over, so a light whose scene did not change stays
    /// quiet on its next event.
    pub fn set_scene_matcher(&mut self, bridge_id: &str, mut matcher: SceneMatcher) {
        if let Some(older) = self.scene_matchers.get(bridge_id) {
            matcher.carry_said(older);
        }
        self.scene_matchers.insert(bridge_id.to_string(), matcher);
    }

    pub fn scene_matcher(&self, bridge_id: &str) -> Option<&SceneMatcher> {
        self.scene_matchers.get(bridge_id)
    }

    pub fn scene_matcher_mut(&mut self, bridge_id: &str) -> Option<&mut SceneMatcher> {
        self.scene_matchers.get_mut(bridge_id)
    }

    /// The published grouped light of a room or zone.
    pub fn find_group_device_id_by_owner(
        &self,
        bridge_id: &str,
        owner_rid: &str,
    ) -> Option<String> {
        self.groups_by_device_id
            .iter()
            .find_map(|(device_id, binding)| {
                (binding.bridge_id == bridge_id && binding.owner_rid.as_deref() == Some(owner_rid))
                    .then(|| device_id.clone())
            })
    }

    /// A bridge's `update_state`, from its last summary.
    pub fn bridge_update_state(&self, device_id: &str) -> Option<&str> {
        self.bridge_updates.get(device_id).map(String::as_str)
    }

    pub fn set_bridge_update_state(&mut self, device_id: &str, state: Option<&str>) {
        match state {
            Some(s) => self
                .bridge_updates
                .insert(device_id.to_string(), s.to_string()),
            None => self.bridge_updates.remove(device_id),
        };
    }

    /// Whether a device's name or area differs from what it was registered
    /// with (recording the new one). A device not seen before is not a change:
    /// its registration says it.
    pub fn renamed(&mut self, device_id: &str, name: &str, area: Option<&str>) -> bool {
        let now = (name.to_string(), area.map(str::to_string));
        match self
            .registered_as
            .insert(device_id.to_string(), now.clone())
        {
            Some(before) => before != now,
            None => false,
        }
    }

    pub fn set_rooms(&mut self, bridge_id: &str, rooms: Vec<serde_json::Value>) {
        self.rooms.insert(bridge_id.to_string(), rooms);
    }

    /// Every bridge's rooms and zones.
    pub fn rooms(&self) -> Vec<serde_json::Value> {
        let mut out: Vec<_> = self.rooms.values().flatten().cloned().collect();
        // A room is a device only when it is published as one.
        for r in &mut out {
            let published = r
                .get("device_id")
                .and_then(|d| d.as_str())
                .is_some_and(|d| self.groups_by_device_id.contains_key(d));
            if !published {
                r["device_id"] = serde_json::Value::Null;
            }
        }
        out.sort_by(|a, b| {
            let k = |v: &serde_json::Value, f: &str| {
                v.get(f).and_then(|x| x.as_str()).unwrap_or("").to_string()
            };
            (k(a, "kind"), k(a, "name")).cmp(&(k(b, "kind"), k(b, "name")))
        });
        out
    }

    pub fn set_button_labels(&mut self, bridge_id: &str, labels: HashMap<String, String>) {
        self.button_labels.insert(bridge_id.to_string(), labels);
    }

    pub fn button_label(&self, rid: &str) -> Option<&str> {
        self.button_labels
            .values()
            .find_map(|labels| labels.get(rid))
            .map(String::as_str)
    }

    /// Forget everything said about a device that is gone: its schema's
    /// attribute set, its alerts, the name it was registered with. Kept, a
    /// device removed and later added again (the same lamp re-paired, a
    /// sensor back in the house) had its schema and alerts taken as already
    /// said, and core, which dropped them on the unregister, never heard
    /// them again. Forgetting is always safe: the worst it costs is saying
    /// something once more.
    pub fn forget_said(&mut self, device_id: &str) {
        self.sent_state.remove(device_id);
        self.sent_online.remove(device_id);
        self.aux_schema_attrs.remove(device_id);
        self.alerts_said.remove(device_id);
        self.registered_as.remove(device_id);
        self.retired_cleared.remove(device_id);
        self.bridge_updates.remove(device_id);
    }

    /// Say a device's alerts when they differ from what was last said.
    pub async fn set_alerts_if_changed(
        &mut self,
        publisher: &plugin_sdk_rs::DevicePublisher,
        device_id: &str,
        alerts: Vec<plugin_sdk_rs::types::PluginAlert>,
    ) {
        let said = serde_json::to_string(&alerts).unwrap_or_default();
        if self.alerts_said.get(device_id) == Some(&said) {
            return;
        }
        // An empty list is said once too: alerts are retained, and one left
        // from before a restart (a battery changed meanwhile) must clear.
        match publisher.set_alerts(device_id, &alerts).await {
            Ok(()) => {
                self.alerts_said.insert(device_id.to_string(), said);
            }
            Err(e) => tracing::warn!(
                device_id,
                error = %e,
                "Could not send Hue device {device_id}'s alerts (such as a low battery) to homeCore: {e}. They are sent again on the next read"
            ),
        }
    }

    pub fn upsert_bridge(&mut self, device_id: String, snapshot: BridgeSnapshot) {
        self.by_device_id.insert(device_id, snapshot);
    }

    /// Note whether the bridge can reach a lamp or sensor.
    pub fn set_reachable(&mut self, device_id: &str, reachable: bool) {
        if reachable {
            self.unreachable.remove(device_id);
        } else {
            self.unreachable.insert(device_id.to_string());
        }
    }

    /// A good read of a bridge says again which of its devices are there.
    pub fn forget_reachability(&mut self, bridge_device_id: &str) {
        self.unreachable
            .retain(|id| !crate::hue::ids::belongs_to_bridge(id, bridge_device_id));
    }

    /// Whether the bridge last said it cannot reach this lamp or sensor.
    pub fn is_unreachable(&self, device_id: &str) -> bool {
        self.unreachable.contains(device_id)
    }

    /// Whether a bridge is marked as not answering.
    pub fn bridge_is_offline(&self, device_id: &str) -> bool {
        self.by_device_id.get(device_id).is_some_and(|s| !s.online)
    }

    /// Something said of the bridge put it back online in homeCore: its next
    /// failure is news again.
    pub fn forget_bridge_offline(&mut self, device_id: &str) {
        if let Some(s) = self.by_device_id.get_mut(device_id) {
            s.online = true;
        }
    }

    /// Mark a bridge as not answering. True when that is news: it was
    /// online, or not known yet.
    pub fn mark_bridge_offline(&mut self, device_id: &str) -> bool {
        match self.by_device_id.get_mut(device_id) {
            Some(s) if !s.online => false,
            Some(s) => {
                s.online = false;
                true
            }
            None => {
                self.by_device_id.insert(
                    device_id.to_string(),
                    BridgeSnapshot {
                        online: false,
                        summary: serde_json::Value::Null,
                    },
                );
                true
            }
        }
    }

    pub fn bridge_count(&self) -> usize {
        self.by_device_id.len()
    }

    pub fn online_count(&self) -> usize {
        self.by_device_id
            .values()
            .filter(|snapshot| snapshot.online)
            .count()
    }

    pub fn total_summary_bytes(&self) -> usize {
        self.by_device_id
            .values()
            .map(|snapshot| snapshot.summary.to_string().len())
            .sum()
    }

    /// Record a light; true when it is to be registered: new, its
    /// capabilities changed (firmware added effects, a white range), or the
    /// read is republishing.
    pub fn ensure_light(&mut self, light: &HueLight) -> bool {
        let before = self.lights_by_device_id.insert(
            light.device_id.clone(),
            RegisteredLight {
                bridge_id: light.bridge_id.clone(),
                light_rid: light.resource_id.clone(),
                supports_gradient: light.supports_gradient,
                supports_identify: light.supports_identify,
                effect_values: light.effect_values.clone(),
                mirek_range: RegisteredLight::mirek_range_of(light),
            },
        );
        let said = format!(
            "{}|{}|{:?}|{}|{}",
            light.supports_dimming,
            light.supports_color_xy,
            light.signal_values,
            light.dynamic_status.is_some() || light.dynamic_speed.is_some(),
            light.gradient_points_capable,
        );
        let schema_changed = self
            .light_schema_said
            .insert(light.device_id.clone(), said.clone())
            .is_some_and(|before| before != said);
        let now = &self.lights_by_device_id[&light.device_id];
        self.republishing || schema_changed || before.as_ref() != Some(now)
    }

    pub fn get_light_binding(&self, device_id: &str) -> Option<&RegisteredLight> {
        self.lights_by_device_id.get(device_id)
    }

    pub fn light_count(&self) -> usize {
        self.lights_by_device_id.len()
    }

    pub fn find_light_device_id(&self, bridge_id: &str, light_rid: &str) -> Option<String> {
        self.lights_by_device_id
            .iter()
            .find_map(|(device_id, binding)| {
                if binding.bridge_id == bridge_id && binding.light_rid == light_rid {
                    Some(device_id.clone())
                } else {
                    None
                }
            })
    }

    pub fn ensure_group(&mut self, group: &HueGroupedLight) -> bool {
        let existed = self.groups_by_device_id.contains_key(&group.device_id);
        self.groups_by_device_id.insert(
            group.device_id.clone(),
            RegisteredGroup {
                bridge_id: group.bridge_id.clone(),
                group_rid: group.resource_id.clone(),
                owner_rid: group.owner_rid.clone(),
                kind: group.group_kind.clone(),
            },
        );
        !existed || self.republishing
    }

    pub fn get_group_binding(&self, device_id: &str) -> Option<&RegisteredGroup> {
        self.groups_by_device_id.get(device_id)
    }

    pub fn group_count(&self) -> usize {
        self.groups_by_device_id.len()
    }

    pub fn find_group_device_id(&self, bridge_id: &str, group_rid: &str) -> Option<String> {
        self.groups_by_device_id
            .iter()
            .find_map(|(device_id, binding)| {
                if binding.bridge_id == bridge_id && binding.group_rid == group_rid {
                    Some(device_id.clone())
                } else {
                    None
                }
            })
    }

    pub fn ensure_scene(&mut self, scene: &HueScene) -> bool {
        if !self.republishing {
            if let Some(known) = self.scenes_by_device_id.get_mut(&scene.device_id) {
                // Moved to another room, or made smart: what commands check.
                known.group_rid = scene.group_rid.clone();
                known.smart = scene.smart;
                return false;
            }
        }
        self.scenes_by_device_id.insert(
            scene.device_id.clone(),
            RegisteredScene {
                bridge_id: scene.bridge_id.clone(),
                scene_rid: scene.resource_id.clone(),
                reports_status: scene.active.is_some(),
                smart: scene.smart,
                group_rid: scene.group_rid.clone(),
            },
        );
        true
    }

    /// Whether what this scene can report has changed since its schema was
    /// published, recording the new answer.
    ///
    /// False for a scene just added by [`Self::ensure_scene`] — that one's
    /// schema goes out with its registration.
    pub fn scene_status_support_changed(&mut self, scene: &HueScene) -> bool {
        let Some(known) = self.scenes_by_device_id.get_mut(&scene.device_id) else {
            return false;
        };
        let reports = scene.active.is_some();
        if known.reports_status == reports {
            return false;
        }
        known.reports_status = reports;
        true
    }

    pub fn get_scene_binding(&self, device_id: &str) -> Option<&RegisteredScene> {
        self.scenes_by_device_id.get(device_id)
    }

    /// The Hue scene a command names by its homeCore device id.
    pub fn scene_rid_for(&self, device_id: &str) -> Option<String> {
        self.scenes_by_device_id
            .get(device_id)
            .map(|b| b.scene_rid.clone())
    }

    /// One of this bridge's scenes, by its homeCore device id or its Hue id.
    pub fn scene_on_bridge(&self, bridge_id: &str, id: &str) -> Option<RegisteredScene> {
        self.scenes_by_device_id
            .get(id)
            .or_else(|| {
                self.scenes_by_device_id
                    .values()
                    .find(|s| s.scene_rid == id)
            })
            .filter(|s| s.bridge_id.eq_ignore_ascii_case(bridge_id))
            .cloned()
    }

    /// Whether another bridge has a scene by this id.
    pub fn scene_known_elsewhere(&self, bridge_id: &str, id: &str) -> bool {
        self.scenes_by_device_id.iter().any(|(d, s)| {
            (d == id || s.scene_rid == id) && !s.bridge_id.eq_ignore_ascii_case(bridge_id)
        })
    }

    pub fn scene_count(&self) -> usize {
        self.scenes_by_device_id.len()
    }

    pub fn find_scene_device_id(&self, bridge_id: &str, scene_rid: &str) -> Option<String> {
        self.scenes_by_device_id
            .iter()
            .find_map(|(device_id, binding)| {
                if binding.bridge_id == bridge_id && binding.scene_rid == scene_rid {
                    Some(device_id.clone())
                } else {
                    None
                }
            })
    }

    pub fn upsert_aux(&mut self, aux: &HueAuxDevice, publish_device_id: &str) -> AuxUpsertResult {
        let previous_publish_device_id =
            self.aux_by_device_id
                .get(&aux.device_id)
                .and_then(|existing| {
                    if existing.publish_device_id != publish_device_id {
                        Some(existing.publish_device_id.clone())
                    } else {
                        None
                    }
                });
        let newly_seen = self.republishing || !self.aux_by_device_id.contains_key(&aux.device_id);
        self.aux_by_device_id.insert(
            aux.device_id.clone(),
            RegisteredAux {
                bridge_id: aux.bridge_id.clone(),
                resource_type: aux.resource_type.clone(),
                resource_rid: aux.resource_id.clone(),
                publish_device_id: publish_device_id.to_string(),
                motion_sensitivity_max: aux
                    .attributes
                    .get("motion_sensitivity_max")
                    .and_then(serde_json::Value::as_u64)
                    .map(|m| m.min(u64::from(u8::MAX)) as u8),
            },
        );
        AuxUpsertResult {
            newly_seen,
            previous_publish_device_id,
        }
    }

    pub fn aux_count(&self) -> usize {
        self.aux_by_device_id.len()
    }

    pub fn get_aux_binding(&self, device_id: &str) -> Option<&RegisteredAux> {
        self.aux_by_device_id.get(device_id)
    }

    pub fn find_aux_device_id(
        &self,
        bridge_id: &str,
        resource_type: &str,
        resource_rid: &str,
    ) -> Option<String> {
        self.aux_by_device_id.values().find_map(|binding| {
            if binding.bridge_id == bridge_id
                && binding.resource_type == resource_type
                && binding.resource_rid == resource_rid
            {
                Some(binding.publish_device_id.clone())
            } else {
                None
            }
        })
    }

    /// Whether an auxiliary device's published attribute set has changed since
    /// its schema was last described, recording the new set.
    ///
    /// A sensor's attributes depend on which Hue resources compacted onto it,
    /// so the schema is derived from what it published rather than declared up
    /// front — and republished only when that set changes, not on every poll.
    pub fn aux_schema_changed(&mut self, device_id: &str, names: &[String]) -> bool {
        if self.aux_schema_attrs.get(device_id).map(Vec::as_slice) == Some(names) {
            return false;
        }
        self.aux_schema_attrs
            .insert(device_id.to_string(), names.to_vec());
        true
    }

    /// Forget the schema said for a sensor, so it is said again: a
    /// registration lets core put its catalog's schema for the type in its
    /// place.
    pub fn forget_aux_schema(&mut self, device_id: &str) {
        self.aux_schema_attrs.remove(device_id);
    }

    /// Forget what has already been published, without forgetting the
    /// bindings that make commands work.
    ///
    /// **Publication is gated on first sighting** — `ensure_light` and friends
    /// return false for a device already in the registry, so a refresh
    /// re-reads the bridge and republishes nothing. That is right for the
    /// periodic loop and wrong for the operator pressing *Refresh devices*,
    /// which is the button somebody reaches for when a device looks wrong: a
    /// schema lost from core (an unregister deletes it, and so does a restore
    /// from an older backup) could only be restored by restarting the plugin.
    ///
    /// Clearing the *seen* sets makes the next pass re-register and republish
    /// everything exactly once. The `rid`/`publish_device_id` bindings live in
    /// the same maps, so they are rebuilt by that pass before anything reads
    /// them, and pruning still works: it runs on what the pass just saw.
    /// True the first time it is asked about a device in this run: the
    /// moment to clear the names this plugin no longer publishes from the
    /// state homeCore stored before.
    pub fn first_retirement(&mut self, device_id: &str) -> bool {
        self.retired_cleared.insert(device_id.to_string())
    }

    /// Whether `patch` is the command result last kept for `device_id`.
    pub fn command_result_is(&self, device_id: &str, patch: &serde_json::Value) -> bool {
        patch
            .as_object()
            .is_some_and(|p| self.command_results.get(device_id) == Some(p))
    }

    /// Remember what a command published for `device_id` (see
    /// `command_results`).
    pub fn set_command_result(&mut self, device_id: &str, patch: &serde_json::Value) {
        if let Some(obj) = patch.as_object() {
            self.command_results
                .insert(device_id.to_string(), obj.clone());
        }
    }

    /// `state` with the last command result for `device_id` added, if any.
    pub fn with_command_result(
        &self,
        device_id: &str,
        mut state: serde_json::Value,
    ) -> serde_json::Value {
        if let (Some(obj), Some(said)) =
            (state.as_object_mut(), self.command_results.get(device_id))
        {
            for (k, v) in said {
                obj.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        state
    }

    /// Say everything again for these bridges at their next good read:
    /// registrations, schemas, alerts. What routes a command to a device is
    /// kept: clearing it, as this did, left every device of a bridge whose
    /// read then failed refused as `unmanaged_device` until a later one.
    pub fn forget_publications<'a>(&mut self, bridge_ids: impl IntoIterator<Item = &'a str>) {
        self.registered_as.clear();
        self.aux_schema_attrs.clear();
        self.alerts_said.clear();
        self.retired_cleared.clear();
        self.sent_state.clear();
        self.sent_online.clear();
        self.republish
            .extend(bridge_ids.into_iter().map(str::to_ascii_lowercase));
    }

    /// A read of `bridge_id` starts: it republishes if asked to, or if the
    /// last one stopped partway.
    pub fn begin_read(&mut self, bridge_id: &str) {
        let key = bridge_id.to_ascii_lowercase();
        self.republishing = self.republish.contains(&key);
        // Every so often everything is sent again whatever was sent before:
        // a safety net for a message lost on the way, at one read in ten.
        let reads = self.reads_since_resend.entry(key).or_insert(0);
        *reads += 1;
        if *reads >= RESEND_EVERY_READS || self.republishing {
            *reads = 0;
            let bridge_device_id = crate::hue::ids::device_id(bridge_id, None);
            let theirs = |id: &str| crate::hue::ids::belongs_to_bridge(id, &bridge_device_id);
            self.sent_state.retain(|id, _| !theirs(id));
            self.sent_online.retain(|id, _| !theirs(id));
        }
    }

    /// Whether `state` is what was last published of `device_id`; if not,
    /// it is noted as published now.
    pub fn state_unchanged(&mut self, device_id: &str, state: &Value) -> bool {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        state.to_string().hash(&mut h);
        let hash = h.finish();
        if self.sent_state.get(device_id) == Some(&hash) {
            return true;
        }
        self.sent_state.insert(device_id.to_string(), hash);
        false
    }

    /// Something other than its whole state was published for `device_id`
    /// (a partial), or a publish failed: its next full state goes out.
    pub fn state_touched(&mut self, device_id: &str) {
        self.sent_state.remove(device_id);
    }

    /// Whether `online` is what was last said of `device_id`; if not, it is
    /// noted as said now.
    pub fn online_unchanged(&mut self, device_id: &str, online: bool) -> bool {
        if self.sent_online.get(device_id) == Some(&online) {
            return true;
        }
        self.sent_online.insert(device_id.to_string(), online);
        false
    }

    /// Forget whether `device_id` was said online (a publish failed).
    pub fn online_touched(&mut self, device_id: &str) {
        self.sent_online.remove(device_id);
    }

    /// Gather partials from here on, until [`take_batch`](Self::take_batch).
    pub fn begin_batch(&mut self) {
        self.batch = Some(Default::default());
    }

    /// Add `patch` to the gathered partials of `device_id`; false when no
    /// batch is open (publish it now instead).
    pub fn add_to_batch(&mut self, device_id: &str, patch: &Value) -> bool {
        let Some(batch) = self.batch.as_mut() else {
            return false;
        };
        let into = batch.entry(device_id.to_string()).or_default();
        merge_partial(into, patch);
        true
    }

    /// The gathered partials of one device, taken out to publish now (its
    /// availability is about to be said, which they must come before).
    pub fn take_batched(&mut self, device_id: &str) -> Option<Map<String, Value>> {
        self.batch.as_mut().and_then(|b| b.remove(device_id))
    }

    /// Close the batch, and the partials gathered in it.
    pub fn take_batch(&mut self) -> std::collections::BTreeMap<String, Map<String, Value>> {
        self.batch.take().unwrap_or_default()
    }

    /// The bridge answered and its devices are being said: until
    /// [`finish_read`](Self::finish_read), a stop partway (a registration
    /// that failed) makes the next read say them all again.
    pub fn read_under_way(&mut self, bridge_id: &str) {
        self.republish.insert(bridge_id.to_ascii_lowercase());
        self.failed_reads.remove(&bridge_id.to_ascii_lowercase());
    }

    /// How many reads of a bridge have failed in a row.
    pub fn failed_read_count(&self, bridge_id: &str) -> u32 {
        self.failed_reads
            .get(&bridge_id.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    /// A read failed: how many have now, in a row.
    pub fn read_failed(&mut self, bridge_id: &str) -> u32 {
        let n = self
            .failed_reads
            .entry(bridge_id.to_ascii_lowercase())
            .or_default();
        *n += 1;
        *n
    }

    /// Every device of `bridge_id` has been said.
    pub fn finish_read(&mut self, bridge_id: &str) {
        self.republish.remove(&bridge_id.to_ascii_lowercase());
        self.republishing = false;
    }

    pub fn is_primary_device_id(&self, device_id: &str) -> bool {
        self.lights_by_device_id.contains_key(device_id)
            || self.groups_by_device_id.contains_key(device_id)
            || self.scenes_by_device_id.contains_key(device_id)
            || self.by_device_id.contains_key(device_id)
    }

    pub fn is_aux_publish_device_id_referenced(&self, device_id: &str) -> bool {
        self.aux_by_device_id
            .values()
            .any(|binding| binding.publish_device_id == device_id)
    }

    pub fn prune_groups_not_in(
        &mut self,
        bridge_id: &str,
        keep_device_ids: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        // Only this bridge's: another bridge's devices are not in its read.
        let stale = self
            .groups_by_device_id
            .iter()
            .filter(|(device_id, b)| {
                b.bridge_id.eq_ignore_ascii_case(bridge_id) && !keep_device_ids.contains(*device_id)
            })
            .map(|(device_id, _)| device_id)
            .cloned()
            .collect::<Vec<_>>();
        for device_id in &stale {
            self.groups_by_device_id.remove(device_id);
            self.forget_said(device_id);
        }
        stale
    }

    /// Drop any light registration whose device_id isn't in `keep_device_ids`,
    /// returning the removed ids so the caller can issue an
    /// `unregister_device` for each.
    pub fn prune_lights_not_in(
        &mut self,
        bridge_id: &str,
        keep_device_ids: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        // Only this bridge's: another bridge's devices are not in its read.
        let stale = self
            .lights_by_device_id
            .iter()
            .filter(|(device_id, b)| {
                b.bridge_id.eq_ignore_ascii_case(bridge_id) && !keep_device_ids.contains(*device_id)
            })
            .map(|(device_id, _)| device_id)
            .cloned()
            .collect::<Vec<_>>();
        for device_id in &stale {
            self.lights_by_device_id.remove(device_id);
            self.forget_said(device_id);
        }
        stale
    }

    /// Drop any scene registration whose device_id isn't in `keep_device_ids`,
    /// returning the removed ids so the caller can issue an
    /// `unregister_device` for each.
    pub fn prune_scenes_not_in(
        &mut self,
        bridge_id: &str,
        keep_device_ids: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        // Only this bridge's: another bridge's devices are not in its read.
        let stale = self
            .scenes_by_device_id
            .iter()
            .filter(|(device_id, b)| {
                b.bridge_id.eq_ignore_ascii_case(bridge_id) && !keep_device_ids.contains(*device_id)
            })
            .map(|(device_id, _)| device_id)
            .cloned()
            .collect::<Vec<_>>();
        for device_id in &stale {
            self.scenes_by_device_id.remove(device_id);
            self.forget_said(device_id);
        }
        stale
    }

    pub fn prune_aux_not_in(
        &mut self,
        bridge_id: &str,
        keep_raw_device_ids: &std::collections::HashSet<String>,
    ) -> Vec<RegisteredAux> {
        let stale_keys = self
            .aux_by_device_id
            .iter()
            .filter(|(device_id, b)| {
                b.bridge_id.eq_ignore_ascii_case(bridge_id)
                    && !keep_raw_device_ids.contains(*device_id)
            })
            .map(|(device_id, _)| device_id)
            .cloned()
            .collect::<Vec<_>>();

        let mut removed = Vec::new();
        for device_id in stale_keys {
            if let Some(binding) = self.aux_by_device_id.remove(&device_id) {
                removed.push(binding);
            }
            self.forget_said(&device_id);
        }
        // A sensor's published device goes with the last facet that named it.
        for binding in &removed {
            let id = &binding.publish_device_id;
            if !self.is_primary_device_id(id) && !self.is_aux_publish_device_id_referenced(id) {
                self.forget_said(id);
            }
        }
        removed
    }

    /// Snapshot every device_id this plugin has registered with homeCore
    /// as of the last successful sync — bridges, lights, groups, scenes,
    /// aux devices, and any aux compact-publish targets. Fed into
    /// `DevicePublisher::reconcile_devices` as the authoritative live
    /// set; the SDK handles diff + unregister + persistence.
    /// The devices this plugin publishes for a bridge (given by its own
    /// device id), the bridge itself left out: its lights, rooms, scenes and
    /// the sensors and switches their facets are published as.
    pub fn published_ids_of_bridge(&self, bridge_device_id: &str) -> Vec<String> {
        let mut out: HashSet<String> = HashSet::new();
        out.extend(self.lights_by_device_id.keys().cloned());
        out.extend(self.groups_by_device_id.keys().cloned());
        out.extend(self.scenes_by_device_id.keys().cloned());
        out.extend(
            self.aux_by_device_id
                .values()
                .map(|b| b.publish_device_id.clone()),
        );
        let mut ids: Vec<String> = out
            .into_iter()
            .filter(|id| {
                id != bridge_device_id && crate::hue::ids::belongs_to_bridge(id, bridge_device_id)
            })
            .collect();
        ids.sort();
        ids
    }

    pub fn all_device_ids(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        out.extend(self.by_device_id.keys().cloned());
        out.extend(self.lights_by_device_id.keys().cloned());
        out.extend(self.groups_by_device_id.keys().cloned());
        out.extend(self.scenes_by_device_id.keys().cloned());
        out.extend(self.aux_by_device_id.keys().cloned());
        for binding in self.aux_by_device_id.values() {
            out.insert(binding.publish_device_id.clone());
        }
        out
    }

    /// Forget every registration belonging to one bridge — the bridge device
    /// itself (`bridge_device_id`, i.e. `target.device_id()`) plus all of its
    /// lights, groups, scenes and aux devices (and their compact-publish
    /// targets). Returns the removed device_ids, deduped, so the caller can
    /// reconcile them out of homeCore. Bridge id is matched case-insensitively
    /// (Hue reports uppercase; config stores lowercase). Used by
    /// `unpair_bridge` to delete a bridge's devices when it's removed.
    pub fn remove_all_for_bridge(
        &mut self,
        bridge_id: &str,
        bridge_device_id: &str,
    ) -> Vec<String> {
        let mut removed: HashSet<String> = HashSet::new();
        let matches = |b: &str| b.eq_ignore_ascii_case(bridge_id);

        if self.by_device_id.remove(bridge_device_id).is_some() {
            removed.insert(bridge_device_id.to_string());
        }
        self.scene_matchers.retain(|b, _| !matches(b));

        let light_ids: Vec<String> = self
            .lights_by_device_id
            .iter()
            .filter(|(_, b)| matches(&b.bridge_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in light_ids {
            self.lights_by_device_id.remove(&id);
            removed.insert(id);
        }

        let group_ids: Vec<String> = self
            .groups_by_device_id
            .iter()
            .filter(|(_, b)| matches(&b.bridge_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in group_ids {
            self.groups_by_device_id.remove(&id);
            removed.insert(id);
        }

        let scene_ids: Vec<String> = self
            .scenes_by_device_id
            .iter()
            .filter(|(_, b)| matches(&b.bridge_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in scene_ids {
            self.scenes_by_device_id.remove(&id);
            removed.insert(id);
        }

        let aux_ids: Vec<String> = self
            .aux_by_device_id
            .iter()
            .filter(|(_, b)| matches(&b.bridge_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in aux_ids {
            if let Some(binding) = self.aux_by_device_id.remove(&id) {
                removed.insert(id);
                removed.insert(binding.publish_device_id);
            }
        }

        for id in &removed {
            self.forget_said(id);
        }
        // What was said of them goes too: a re-paired bridge's lamps got the
        // last command's fields back, and its devices started "offline".
        let theirs = |id: &str| {
            removed.contains(id) || crate::hue::ids::belongs_to_bridge(id, bridge_device_id)
        };
        self.command_results.retain(|id, _| !theirs(id));
        self.unreachable.retain(|id| !theirs(id));
        self.light_schema_said.retain(|id, _| !theirs(id));
        self.sent_state.retain(|id, _| !theirs(id));
        self.sent_online.retain(|id, _| !theirs(id));
        self.reads_since_resend
            .remove(&bridge_id.to_ascii_lowercase());
        self.failed_reads.remove(&bridge_id.to_ascii_lowercase());
        self.rooms.retain(|b, _| !matches(b));
        self.button_labels.retain(|b, _| !matches(b));

        removed.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hue::models::{HueAuxDevice, HueScene};
    use serde_json::json;
    use std::collections::HashSet;

    /// A bridge that stops answering is said offline once, not every
    /// resync; a good read brings it back.
    #[test]
    fn a_bridge_is_said_offline_once() {
        let mut r = HueRegistry::default();
        assert!(r.mark_bridge_offline("hue.b"));
        assert!(r.bridge_is_offline("hue.b"));
        assert!(!r.mark_bridge_offline("hue.b"));
        r.upsert_bridge(
            "hue.b".into(),
            BridgeSnapshot {
                online: true,
                summary: json!({}),
            },
        );
        assert!(!r.bridge_is_offline("hue.b"));
        assert!(r.mark_bridge_offline("hue.b"));
    }

    /// A full read carries the last command's result, so it doesn't wipe it
    /// from homeCore; what the read itself says wins.
    #[test]
    fn a_full_state_keeps_the_last_command_result() {
        let mut r = HueRegistry::default();
        let state = json!({ "on": true });
        assert_eq!(r.with_command_result("hue.b_l1", state.clone()), state);
        r.set_command_result(
            "hue.b_l1",
            &json!({ "last_command": "set_light_state", "last_command_success": true, "on": false }),
        );
        let said = r.with_command_result("hue.b_l1", state);
        assert_eq!(said["last_command"], "set_light_state");
        assert_eq!(said["last_command_success"], true);
        assert_eq!(said["on"], true, "the read's own value wins");
        assert_eq!(
            r.with_command_result("hue.b_l2", json!({})),
            json!({}),
            "another light has none"
        );
    }

    fn scene(device_id: &str, active: Option<bool>) -> HueScene {
        HueScene {
            bridge_id: "bridge-1".to_string(),
            resource_id: format!("rid-{device_id}"),
            device_id: device_id.to_string(),
            name: "Evening".to_string(),
            area: None,
            group_kind: None,
            active,
            group_rid: None,
            group_name: None,
            palette: vec![],
            status: None,
            dynamic_capable: false,
            smart: false,
            lights: vec![],
        }
    }

    /// A command names a scene by its device id, and only by that: the id
    /// from before ids carried their instance finds nothing.
    #[test]
    fn a_scene_by_its_device_id_only() {
        let mut registry = HueRegistry::default();
        let rid = "35643f80-6f9b-4069-8cc1-44959cf0cc29";
        let mut s = scene(
            "hue.001788fffe6841b3_35643f80-6f9b-4069-8cc1-44959cf0cc29",
            None,
        );
        s.bridge_id = "001788FFFE6841B3".into();
        s.resource_id = rid.into();
        registry.ensure_scene(&s);
        assert_eq!(registry.scene_rid_for(&s.device_id).as_deref(), Some(rid));
        assert_eq!(
            registry
                .scene_rid_for("hue_001788fffe6841b3_scene_35643f80_6f9b_4069_8cc1_44959cf0cc29")
                .as_deref(),
            None
        );
        assert_eq!(registry.scene_rid_for("hue.001788fffe6841b3_other"), None);
    }

    /// **The button somebody presses when a device looks wrong.** Publication
    /// is gated on first sighting, so a refresh republished nothing and a
    /// schema core had lost could only be restored by restarting the plugin.
    #[test]
    fn forgetting_publications_makes_the_next_pass_say_everything_again() {
        let mut registry = HueRegistry::default();
        let s = scene("hue_scene_1", Some(true));
        assert!(registry.ensure_scene(&s));
        assert!(!registry.ensure_scene(&s), "already published");

        registry.forget_publications(["bridge-1"]);
        registry.begin_read("bridge-1");

        assert!(
            registry.ensure_scene(&s),
            "after forgetting, the next pass republishes"
        );
        registry.finish_read("bridge-1");
        registry.begin_read("bridge-1");
        assert!(!registry.ensure_scene(&s), "said once, not every pass");
    }

    /// A freshly registered scene publishes its schema with its registration,
    /// so it must not also count as a change.
    #[test]
    fn a_new_scene_is_not_a_change() {
        let mut registry = HueRegistry::default();
        let s = scene("hue_scene_1", Some(false));
        assert!(registry.ensure_scene(&s));
        assert!(!registry.scene_status_support_changed(&s));
    }

    /// A bridge that starts reporting `status.active` — or a scene replaced by
    /// one that does — has to republish, or the schema keeps denying a state
    /// the device now publishes.
    #[test]
    fn gaining_or_losing_status_republishes_once() {
        let mut registry = HueRegistry::default();
        registry.ensure_scene(&scene("hue_scene_1", None));

        assert!(registry.scene_status_support_changed(&scene("hue_scene_1", Some(true))));
        assert!(!registry.scene_status_support_changed(&scene("hue_scene_1", Some(false))));
        assert!(registry.scene_status_support_changed(&scene("hue_scene_1", None)));
    }

    fn aux(device_id: &str, publish_device_id: &str) -> (HueAuxDevice, String) {
        (
            HueAuxDevice {
                bridge_id: "bridge-1".to_string(),
                area: None,
                owner_rid: "owner-1".to_string(),
                resource_type: "grouped_motion".to_string(),
                resource_id: format!("rid-{device_id}"),
                device_id: device_id.to_string(),
                name: "Aux".to_string(),
                attributes: json!({}),
            },
            publish_device_id.to_string(),
        )
    }

    #[test]
    fn a_sensor_removed_and_added_again_has_its_schema_said_again() {
        let mut registry = HueRegistry::default();
        let (a, publish) = aux("aux-1", "hue.bridge-1_motion");
        registry.upsert_aux(&a, &publish);
        let names = vec!["motion".to_string()];
        assert!(registry.aux_schema_changed(&publish, &names));
        assert!(!registry.aux_schema_changed(&publish, &names));
        assert!(!registry.renamed(&publish, "Hall", None));

        // Removed in the Hue app: core is told to unregister it.
        let removed = registry.prune_aux_not_in("bridge-1", &HashSet::new());
        assert_eq!(removed.len(), 1);

        // Back again: core dropped its schema with the unregister, so the
        // schema has to be said again rather than taken as already said.
        registry.upsert_aux(&a, &publish);
        assert!(registry.aux_schema_changed(&publish, &names));
    }

    #[test]
    fn a_bridges_button_labels_are_replaced_by_its_next_read() {
        let mut registry = HueRegistry::default();
        registry.set_button_labels(
            "b1",
            HashMap::from([("btn-old".to_string(), "Brighter".to_string())]),
        );
        registry.set_button_labels(
            "b2",
            HashMap::from([("btn-2".to_string(), "Off".to_string())]),
        );
        assert_eq!(registry.button_label("btn-old"), Some("Brighter"));
        // The remote was removed from b1.
        registry.set_button_labels("b1", HashMap::new());
        assert_eq!(registry.button_label("btn-old"), None);
        assert_eq!(registry.button_label("btn-2"), Some("Off"));
        // Unpairing b2 takes its labels and rooms.
        registry.set_rooms("b2", vec![json!({ "name": "Hall" })]);
        registry.remove_all_for_bridge("B2", "hue.b2");
        assert_eq!(registry.button_label("btn-2"), None);
        assert!(registry.rooms().is_empty());
    }

    #[test]
    fn upsert_aux_tracks_publish_device_changes() {
        let mut registry = HueRegistry::default();
        let (aux, first_publish_id) = aux("aux-1", "standalone-dev");

        let first = registry.upsert_aux(&aux, &first_publish_id);
        assert!(first.newly_seen);
        assert_eq!(first.previous_publish_device_id, None);

        let second = registry.upsert_aux(&aux, "merged-dev");
        assert!(!second.newly_seen);
        assert_eq!(
            second.previous_publish_device_id,
            Some("standalone-dev".to_string())
        );
        assert_eq!(
            registry.find_aux_device_id("bridge-1", "grouped_motion", "rid-aux-1"),
            Some("merged-dev".to_string())
        );
    }

    #[test]
    fn prune_aux_not_in_returns_removed_bindings() {
        let mut registry = HueRegistry::default();
        let (aux1, publish1) = aux("aux-1", "publish-1");
        let (aux2, publish2) = aux("aux-2", "publish-2");
        registry.upsert_aux(&aux1, &publish1);
        registry.upsert_aux(&aux2, &publish2);

        let keep = HashSet::from([String::from("aux-2")]);
        let removed = registry.prune_aux_not_in("bridge-1", &keep);

        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].publish_device_id, "publish-1");
        assert_eq!(registry.aux_count(), 1);
    }

    /// With two bridges, reading one must not drop the other's devices: it
    /// used to, so every device of a second bridge was unregistered and
    /// registered again on every resync.
    #[test]
    fn pruning_one_bridge_leaves_the_other_alone() {
        let mut registry = HueRegistry::default();
        let mut a = crate::hue::models::HueLight::sample();
        a.bridge_id = "AAAA".into();
        a.device_id = "hue.aaaa_1".into();
        let mut b = crate::hue::models::HueLight::sample();
        b.bridge_id = "bbbb".into();
        b.device_id = "hue.bbbb_1".into();
        registry.ensure_light(&a);
        registry.ensure_light(&b);

        let removed = registry.prune_lights_not_in("bbbb", &HashSet::new());
        assert_eq!(removed, vec!["hue.bbbb_1".to_string()]);
        assert!(registry.get_light_binding("hue.aaaa_1").is_some());
    }

    #[test]
    fn remove_all_for_bridge_removes_only_that_bridge_case_insensitively() {
        let mut registry = HueRegistry::default();

        // Two bridges' aux devices; bridge-1 stored uppercase (as Hue reports).
        let (mut aux_a, _) = aux("aux-a", "pub-a");
        aux_a.bridge_id = "AABBCC".to_string();
        let (mut aux_b, _) = aux("aux-b", "pub-b");
        aux_b.bridge_id = "ddeeff".to_string();
        registry.upsert_aux(&aux_a, "pub-a");
        registry.upsert_aux(&aux_b, "pub-b");
        // The bridge's own device row for bridge-1.
        registry.upsert_bridge(
            "hue.aabbcc".to_string(),
            BridgeSnapshot {
                online: true,
                summary: json!({}),
            },
        );

        // Request lowercase — must still match the uppercase-stored bridge_id.
        let removed: HashSet<String> = registry
            .remove_all_for_bridge("aabbcc", "hue.aabbcc")
            .into_iter()
            .collect();

        assert!(removed.contains("hue.aabbcc")); // bridge device
        assert!(removed.contains("aux-a")); // its aux device
        assert!(removed.contains("pub-a")); // its aux compact-publish target
        assert_eq!(removed.len(), 3);

        // The other bridge is untouched.
        assert_eq!(registry.bridge_count(), 0);
        assert_eq!(registry.aux_count(), 1);
        assert_eq!(
            registry.find_aux_device_id("ddeeff", "grouped_motion", "rid-aux-b"),
            Some("pub-b".to_string())
        );
    }

    /// Partials of one message merge as homeCore would apply them in turn.
    #[test]
    fn partials_merge_in_order() {
        let mut m = Map::new();
        merge_partial(
            &mut m,
            &serde_json::json!({"on": true, "brightness_pct": 10}),
        );
        merge_partial(
            &mut m,
            &serde_json::json!({"brightness_pct": 40, "_hc": {"remove": ["scene"]}}),
        );
        merge_partial(
            &mut m,
            &serde_json::json!({"scene": "s1", "_hc": {"remove": ["on"]}}),
        );
        assert_eq!(
            Value::Object(m),
            serde_json::json!({"brightness_pct": 40, "scene": "s1", "_hc": {"remove": ["on"]}})
        );
    }

    /// The same state twice is sent once; a partial between, a failed
    /// publish or every tenth read sends it again.
    #[test]
    fn an_unchanged_state_is_sent_once() {
        let mut r = HueRegistry::default();
        let state = serde_json::json!({"on": true});
        assert!(!r.state_unchanged("hue.b1_l", &state));
        assert!(r.state_unchanged("hue.b1_l", &state));
        r.state_touched("hue.b1_l");
        assert!(!r.state_unchanged("hue.b1_l", &state));
        assert!(!r.online_unchanged("hue.b1_l", true));
        assert!(r.online_unchanged("hue.b1_l", true));
        assert!(!r.online_unchanged("hue.b1_l", false));
        for _ in 0..RESEND_EVERY_READS - 1 {
            r.begin_read("b1");
            assert!(r.state_unchanged("hue.b1_l", &state));
        }
        r.begin_read("b1");
        assert!(!r.state_unchanged("hue.b1_l", &state));
        assert!(!r.online_unchanged("hue.b1_l", false));
    }

    /// The same command result again changes nothing.
    #[test]
    fn a_repeated_command_result_is_known() {
        let mut r = HueRegistry::default();
        let ok =
            serde_json::json!({"last_command": "set_light_state", "last_command_success": true});
        assert!(!r.command_result_is("hue.b1_l", &ok));
        r.set_command_result("hue.b1_l", &ok);
        assert!(r.command_result_is("hue.b1_l", &ok));
    }
}
