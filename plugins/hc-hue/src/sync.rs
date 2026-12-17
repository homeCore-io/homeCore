use anyhow::Result;
use serde_json::json;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use tracing::{debug, warn};

use crate::hue::api::{
    insert_light_level as insert_light_level_patch, insert_temperature as insert_temperature_patch,
    open_from_contact_report, HueApiClient,
};
use crate::hue::models::{BridgeSnapshot, HueAuxDevice, HueGroupedLight};
use crate::hue::registry::HueRegistry;
use crate::hue::resources::Resources;
use crate::hue::scene_lights;
use crate::translator;
use plugin_sdk_rs::DevicePublisher;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventApplyOutcome {
    Applied,
    Ignored { reason: String },
    NeedsRefresh { reason: String },
}

/// Aggregates feature-flag config for sync operations, avoiding
/// the need to pass 7+ separate arguments through every call site.
pub struct SyncConfig {
    pub compact_motion_facets: bool,
    pub publish_grouped_lights: bool,
    pub publish_grouped_lights_for: Vec<String>,
    pub skip_grouped_lights_for: Vec<String>,
    pub publish_bridge_home: bool,
    pub publish_entertainment_configurations: bool,
}

/// A device's schema could not be sent (too big for the broker, broker
/// away): said, not dropped. Not a reason to stop reading the bridge — the
/// device's state still goes out — so it is not passed on. *Refresh devices*
/// says every schema again.
fn said_schema(device_id: &str, said: anyhow::Result<()>) {
    if let Err(e) = said {
        warn!(device_id, error = %format!("{e:#}"), "Could not send Hue device {device_id}'s schema to homeCore: {e:#}. Its state still goes out; Refresh devices sends the schema again");
    }
}

/// What one read of a bridge brought back: its whole state, or (not paired
/// yet) its public config. Fetched apart from applying it, so the fetch can
/// run while the runtime goes on with commands.
pub enum Fetched {
    Summary(Result<Value>),
    All(Result<Resources>),
}

/// Ask the bridge for what a read applies.
pub async fn fetch_bridge_state(api: &HueApiClient) -> Fetched {
    if api.has_app_key() {
        Fetched::All(api.fetch_all().await)
    } else {
        Fetched::Summary(api.fetch_bridge_summary().await)
    }
}

/// Publish what [`fetch_bridge_state`] brought back.
pub async fn apply_bridge_state(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    api: &HueApiClient,
    cfg: &SyncConfig,
    live: bool,
    fetched: Fetched,
) -> Result<()> {
    let target = api.target();
    let device_id = target.device_id();

    // Not paired yet: there is nothing to read but the bridge's public
    // config, which says it is there and waiting for its button.
    registry.begin_read(&target.bridge_id);
    let resources = match fetched {
        Fetched::All(r) => r,
        Fetched::Summary(summary) => {
            let summary = summary?;
            // Its public config did not answer either: it is not there.
            if summary["integration_state"] == "unreachable" {
                if let Err(e) = say_unreachable(publisher, registry, &device_id).await {
                    warn!(device_id = %device_id, host = %target.host, error = %e, "The Hue bridge at {} does not answer, and homeCore could not be told it is offline: {e}. homeCore may still show it and its devices online", target.host);
                }
                anyhow::bail!("the Hue bridge at {} does not answer", target.host);
            }
            let mut state = translator::bridge_state(target, true, summary.clone());
            // Whether its event stream is up is the runtime's, said here too
            // so the full state does not drop it until the runtime says it again.
            state["live"] = json!(live);
            let state = registry.with_command_result(&device_id, state);
            say_state(publisher, registry, &device_id, &state).await?;
            say_online(publisher, registry, &device_id, true).await?;
            registry.upsert_bridge(
                device_id,
                BridgeSnapshot {
                    online: true,
                    summary,
                },
            );
            return Ok(());
        }
    };

    let resources = match resources {
        Ok(r) => r,
        Err(e) => {
            // Its event stream up, the bridge is there: one failed read (a
            // 503 in a burst) is retried at once, not said as every device
            // of it going offline and back. Two in a row are.
            let failures = registry.read_failed(&target.bridge_id);
            if live && failures < 2 {
                return Err(e);
            }
            // The read's error is the one to report, whatever saying so did.
            if let Err(said) = say_unreachable(publisher, registry, &device_id).await {
                warn!(device_id = %device_id, host = %target.host, error = %said, "The Hue bridge at {} could not be read twice in a row, and homeCore could not be told it is offline: {said}. homeCore may still show it and its devices online", target.host);
            }
            return Err(e);
        }
    };
    registry.read_under_way(&target.bridge_id);
    registry.forget_reachability(&device_id);

    {
        let summary = api.summary_from(&resources);
        let mut state = translator::bridge_state(target, true, summary.clone());
        let bridge_device = resources
            .of("bridge")
            .first()
            .and_then(|b| resources.owner_device(b));
        if let Some(obj) = state.as_object_mut() {
            obj.insert("light_count".into(), json!(resources.count("light")));
            obj.insert("scene_count".into(), json!(resources.count("scene")));
            obj.insert("room_count".into(), json!(resources.count("room")));
            obj.insert("zone_count".into(), json!(resources.count("zone")));
            obj.insert(
                "sensor_count".into(),
                json!(resources
                    .of("device")
                    .iter()
                    .filter(|d| {
                        resources.service_of(d, "light").is_none()
                            && resources.service_of(d, "bridge").is_none()
                    })
                    .count()),
            );
            if let Some(d) = bridge_device {
                let p = crate::hue::resources::product_of(d);
                if let Some(v) = p.model_id {
                    obj.insert("model_id".into(), json!(v));
                }
                if let Some(v) = p.software_version {
                    obj.insert("sw_version".into(), json!(v));
                }
                if let Some(v) = resources.update_state(d) {
                    obj.insert("update_state".into(), json!(v));
                }
            }
        }
        state["live"] = json!(live);
        let state = registry.with_command_result(&device_id, state);
        say_state(publisher, registry, &device_id, &state).await?;
        say_online(publisher, registry, &device_id, true).await?;
        registry.upsert_bridge(
            device_id.clone(),
            BridgeSnapshot {
                online: true,
                summary,
            },
        );
        registry.set_bridge_update_state(
            &device_id,
            bridge_device.and_then(|d| resources.update_state(d)),
        );
        registry.set_rooms(&target.bridge_id, api.rooms(&resources));
        registry.set_button_labels(
            &target.bridge_id,
            crate::hue::api::button_labels(&resources),
        );
    }
    debug!(device_id, "Hue bridge state refreshed");

    {
        let lights = api.lights(&resources);
        let scenes = api.scenes(&resources);
        registry.set_scene_matcher(
            &target.bridge_id,
            scene_lights::SceneMatcher::new(&scenes, &lights),
        );
        let light_owner_to_device = build_light_owner_map(&lights);
        // A battery lamp's battery, compacted onto the lamp: said in its full
        // state. Said after it as a partial, the full state first removed it
        // and the partial put it back, two writes and two history rows per
        // lamp at every resync.
        let lamp_facets = if cfg.compact_motion_facets {
            let aux = api.aux_devices(&resources);
            lamp_facets(
                &aux,
                &build_primary_aux_owner_map(&aux),
                &light_owner_to_device,
            )
        } else {
            HashMap::new()
        };
        let mut published_light_ids: HashSet<String> = HashSet::new();
        for light in &lights {
            published_light_ids.insert(light.device_id.clone());
            let renamed = registry.renamed(&light.device_id, &light.name, light.area.as_deref());
            if registry.ensure_light(light) || renamed {
                publisher
                    .register_device_full(
                        &light.device_id,
                        &light.name,
                        Some("light"),
                        // The Hue room, so moving a light between rooms in
                        // the Hue app moves it in homeCore too. Core keeps
                        // this as the plugin-delivered area; a user's
                        // `area_override` still wins.
                        light.area.as_deref(),
                        Some(translator::light_capabilities(light)),
                    )
                    .await?;
                publisher.subscribe_commands(&light.device_id).await?;
                // What this light can do — its own range, colour only if
                // it has colour — plus everything it publishes that the
                // declaration does not mention.
                let light_schema = crate::aux_schema::with_published(
                    translator::light_schema(light),
                    &translator::light_state(light),
                );
                let with = plugin_sdk_rs::device_actions::with_actions(
                    &light_schema,
                    translator::light_actions(light),
                );
                said_schema(
                    &light.device_id,
                    publisher
                        .register_device_schema_json(&light.device_id, &with)
                        .await,
                );
                debug!(device_id = %light.device_id, name = %light.name, "Registered Hue light device");
            }

            // A light the bridge cannot reach is not there, whatever its
            // last state says: switched off at the wall, or out of range.
            // homeCore takes any state as a sign of life, so such a light
            // gets its "offline" alone; state then "offline" cost two writes
            // and two availability changes for it every resync.
            let reachable = light.reachable.unwrap_or(true);
            registry.set_reachable(&light.device_id, reachable);
            if reachable {
                let mut state = with_showing(registry, light);
                if let (Some(obj), Some(extra)) =
                    (state.as_object_mut(), lamp_facets.get(&light.device_id))
                {
                    obj.extend(extra.clone());
                }
                say_state(publisher, registry, &light.device_id, &state).await?;
                if registry.first_retirement(&light.device_id) {
                    registry.state_touched(&light.device_id);
                    publisher
                        .publish_state_partial(
                            &light.device_id,
                            &translator::retired_state(translator::RetiredKind::Light),
                        )
                        .await?;
                }
            }
            say_online(publisher, registry, &light.device_id, reachable).await?;
            registry
                .set_alerts_if_changed(publisher, &light.device_id, crate::alerts::for_light(light))
                .await;
        }
        for stale_light_id in registry.prune_lights_not_in(&target.bridge_id, &published_light_ids)
        {
            publisher
                .unregister_device(publisher.plugin_id(), &stale_light_id)
                .await?;
            debug!(device_id = %stale_light_id, "Unregistered stale Hue light");
        }

        if cfg.publish_grouped_lights || !cfg.publish_grouped_lights_for.is_empty() {
            let groups = api.grouped_lights(&resources);
            let mut published_group_ids: HashSet<String> = HashSet::new();
            for group in groups {
                if !should_publish_grouped_light(
                    &group,
                    cfg.publish_grouped_lights,
                    &cfg.publish_grouped_lights_for,
                    &cfg.skip_grouped_lights_for,
                ) {
                    continue;
                }
                published_group_ids.insert(group.device_id.clone());

                if group_registration_due(registry, &group) {
                    publisher
                        .register_device_full(
                            &group.device_id,
                            &group.name,
                            Some("group"),
                            group.area.as_deref(),
                            Some(translator::grouped_light_capabilities()),
                        )
                        .await?;
                    publisher.subscribe_commands(&group.device_id).await?;
                    let said = publisher
                        .register_device_schema_json(
                            &group.device_id,
                            &translator::group_schema(&group),
                        )
                        .await;
                    said_schema(&group.device_id, said);
                    debug!(device_id = %group.device_id, name = %group.name, "Registered Hue grouped-light device");
                }

                say_online(publisher, registry, &group.device_id, true).await?;
                let state = group_with_showing(registry, &group);
                say_state(publisher, registry, &group.device_id, &state).await?;
            }
            for stale_group_id in
                registry.prune_groups_not_in(&target.bridge_id, &published_group_ids)
            {
                publisher
                    .unregister_device(publisher.plugin_id(), &stale_group_id)
                    .await?;
            }
        } else {
            for stale_group_id in registry.prune_groups_not_in(&target.bridge_id, &HashSet::new()) {
                publisher
                    .unregister_device(publisher.plugin_id(), &stale_group_id)
                    .await?;
            }
        }

        let mut published_scene_ids: HashSet<String> = HashSet::new();
        for scene in scenes {
            published_scene_ids.insert(scene.device_id.clone());
            let renamed = registry.renamed(&scene.device_id, &scene.name, scene.area.as_deref());
            if registry.ensure_scene(&scene) || renamed {
                publisher
                    .register_device_full(
                        &scene.device_id,
                        &scene.name,
                        Some("scene"),
                        scene.area.as_deref(),
                        Some(translator::scene_capabilities()),
                    )
                    .await?;
                publisher.subscribe_commands(&scene.device_id).await?;
                let said = publisher
                    .register_device_schema_json(
                        &scene.device_id,
                        &translator::scene_schema_for(&scene),
                    )
                    .await;
                said_schema(&scene.device_id, said);
                debug!(device_id = %scene.device_id, name = %scene.name, "Registered Hue scene device");
            } else if registry.scene_status_support_changed(&scene) {
                let said = publisher
                    .register_device_schema_json(
                        &scene.device_id,
                        &translator::scene_schema_for(&scene),
                    )
                    .await;
                said_schema(&scene.device_id, said);
            }

            say_online(publisher, registry, &scene.device_id, true).await?;
            let state =
                registry.with_command_result(&scene.device_id, translator::scene_state(&scene));
            say_state(publisher, registry, &scene.device_id, &state).await?;
        }
        for stale_scene_id in registry.prune_scenes_not_in(&target.bridge_id, &published_scene_ids)
        {
            publisher
                .unregister_device(publisher.plugin_id(), &stale_scene_id)
                .await?;
            debug!(device_id = %stale_scene_id, "Unregistered stale Hue scene");
        }

        let aux_devices = api.aux_devices(&resources);
        let primary_aux_owner_to_device = build_primary_aux_owner_map(&aux_devices);
        let aux_registration_specs = build_aux_registration_specs(
            &aux_devices,
            &primary_aux_owner_to_device,
            &light_owner_to_device,
            cfg.compact_motion_facets,
            cfg.publish_bridge_home,
            cfg.publish_entertainment_configurations,
        );
        let mut aux_published_attrs: HashMap<String, serde_json::Map<String, Value>> =
            HashMap::new();
        let mut registered_publish_ids: HashSet<String> = HashSet::new();
        // Devices whose `enabled` comes from a sensor of their own, which takes
        // it back; a room's grouped motion reports one but refuses the write.
        let mut enabled_writable: HashSet<String> = HashSet::new();
        let mut full_state_published_ids: HashSet<String> = HashSet::new();
        let mut full_states: Vec<(String, Value)> = Vec::new();
        let mut availability: HashMap<String, Presence> = HashMap::new();
        let mut compacted_partial_patches: HashMap<String, serde_json::Map<String, Value>> =
            HashMap::new();
        let mut active_aux_raw_ids: HashSet<String> = HashSet::new();
        let mut stale_publish_ids: HashSet<String> = HashSet::new();
        for aux in aux_devices {
            let publish_device_id = if cfg.compact_motion_facets {
                compact_publish_device_id(
                    &aux,
                    &primary_aux_owner_to_device,
                    &light_owner_to_device,
                )
            } else {
                aux.device_id.clone()
            };

            if should_skip_aux_device(
                &aux,
                &publish_device_id,
                cfg.publish_bridge_home,
                cfg.publish_entertainment_configurations,
            ) {
                continue;
            }
            active_aux_raw_ids.insert(aux.device_id.clone());

            let upsert = registry.upsert_aux(&aux, &publish_device_id);
            let binding_changed = upsert.previous_publish_device_id.is_some();
            if let Some(previous_publish_device_id) = upsert.previous_publish_device_id {
                // What was said for it is no longer true of anything: should
                // it come back, its schema and name must go out again.
                registry.forget_said(&previous_publish_device_id);
                stale_publish_ids.insert(previous_publish_device_id);
            }

            let registration = aux_registration_specs.get(&publish_device_id);
            let renamed = aux_renamed(
                registry,
                &publish_device_id,
                registration
                    .map(|spec| spec.name.as_str())
                    .unwrap_or(aux.name.as_str()),
                aux.area.as_deref(),
            );
            if (upsert.newly_seen || binding_changed || renamed)
                && registered_publish_ids.insert(publish_device_id.clone())
                && !registry.is_primary_device_id(&publish_device_id)
            {
                publisher
                    .register_device_full(
                        &publish_device_id,
                        registration
                            .map(|spec| spec.name.as_str())
                            .unwrap_or(aux.name.as_str()),
                        Some(
                            registration
                                .map(|spec| spec.device_type.as_str())
                                .unwrap_or(aux_device_type(&aux.resource_type)),
                        ),
                        aux.area.as_deref(),
                        registration
                            .map(|spec| Value::Object(spec.capabilities.clone()))
                            .or_else(|| Some(translator::aux_capabilities(&aux))),
                    )
                    .await?;
                // A registration can put core's catalog schema for the type
                // in place of this one's: say it again below.
                registry.forget_aux_schema(&publish_device_id);
                debug!(device_id = %publish_device_id, name = %aux.name, kind = %aux.resource_type, "Registered Hue auxiliary device");
            }

            // A lamp's connectivity is its own availability, said with the
            // lamp above; publishing "available" for the facet here undid it.
            // Its state is diagnostic noise that would change the lamp on
            // every resync, so nothing of it is published here. A sensor's
            // is its availability too, and is said with the sensor below.
            if aux.resource_type == "zigbee_connectivity"
                && publish_device_id != aux.device_id
                && registry.is_primary_device_id(&publish_device_id)
            {
                continue;
            }

            // One availability per device, from all its parts: said per
            // part, a battery's "true" after a disabled motion's "false"
            // flipped it within one pass.
            availability
                .entry(publish_device_id.clone())
                .or_default()
                .add(&aux);

            let mut state = translator::aux_state(&aux);

            // What this device ends up reporting, however many Hue
            // resources compacted onto it — the schema is derived from it
            // once the loop has seen them all.
            if !aux.resource_type.starts_with("grouped_") && state.get("enabled").is_some() {
                enabled_writable.insert(publish_device_id.clone());
            }
            if let Some(obj) = state.as_object() {
                let entry = aux_published_attrs
                    .entry(publish_device_id.clone())
                    .or_default();
                for (k, v) in obj {
                    entry.insert(k.clone(), v.clone());
                }
            }

            let compacted = cfg.compact_motion_facets && publish_device_id != aux.device_id;
            if compacted {
                strip_aux_metadata(&mut state);
                // `enabled` is the main part's (what a write to it changes):
                // a temperature or light level part's said last won, and a
                // motion turned off read back as on.
                if let Some(obj) = state.as_object_mut() {
                    obj.remove("enabled");
                }
                if let Some(obj) = state.as_object() {
                    merge_facet(
                        compacted_partial_patches
                            .entry(publish_device_id.clone())
                            .or_default(),
                        obj,
                    );
                }
            } else if full_state_published_ids.insert(publish_device_id.clone()) {
                full_states.push((publish_device_id.clone(), state));
            } else {
                strip_aux_metadata(&mut state);
                if let (Some(obj), Some((_, full))) = (
                    state.as_object(),
                    full_states
                        .iter_mut()
                        .find(|(id, _)| *id == publish_device_id),
                ) {
                    if let Some(full) = full.as_object_mut() {
                        merge_facet(full, obj);
                    }
                }
            }
        }

        // One full state per device, with everything compacted onto it in
        // it. Said first alone, the main facet's full state removed the
        // others' readings (temperature, light level, battery) from homeCore
        // and their partials put them back: two writes, two change events
        // and two history rows per sensor at every resync.
        //
        // homeCore takes any state as a sign of life, so a sensor that is
        // not there (disabled, out of range) gets its "offline" alone: state
        // first and "offline" after cost two writes and two availability
        // changes every resync, and the other way round left it online.
        for (device_id, mut state) in full_states {
            let patch = compacted_partial_patches.remove(&device_id);
            let available = availability
                .remove(&device_id)
                .is_none_or(|p| p.available());
            registry.set_reachable(&device_id, available);
            if available {
                if let (Some(obj), Some(patch)) = (state.as_object_mut(), patch) {
                    merge_facet(obj, &patch);
                }
                let state = registry.with_command_result(&device_id, state);
                say_state(publisher, registry, &device_id, &state).await?;
            }
            say_online(publisher, registry, &device_id, available).await?;
        }
        // Compacted onto a device this loop does not say in full (a light),
        // unless it is offline: a battery lamp out of reach got its "offline"
        // above and then its battery reading, which put it back online.
        for (device_id, patch) in compacted_partial_patches {
            if !patch.is_empty()
                && !registry.is_unreachable(&device_id)
                && !lamp_facets.contains_key(&device_id)
            {
                registry.state_touched(&device_id);
                publisher
                    .publish_state_partial(&device_id, &Value::Object(patch))
                    .await?;
            }
        }

        // Clear what sensors no longer publish from homeCore's stored state,
        // once a run; compacted facets publish only partials, which never
        // remove a key.
        for device_id in aux_published_attrs.keys() {
            // Not while it is offline (any state puts it back online): it is
            // cleared when it is back.
            if registry.is_primary_device_id(device_id)
                || registry.is_unreachable(device_id)
                || !registry.first_retirement(device_id)
            {
                continue;
            }
            registry.state_touched(device_id);
            publisher
                .publish_state_partial(
                    device_id,
                    &translator::retired_state(translator::RetiredKind::Sensor),
                )
                .await?;
        }

        // Sensors never described themselves. A Hue motion sensor
        // publishes motion, temperature, illuminance and battery, and a
        // client had to infer every one of them and demote the battery by
        // name. Lights, groups and scenes keep their own declared schemas —
        // this is only for the devices that had none.
        for (device_id, attrs) in &aux_published_attrs {
            if registry.is_primary_device_id(device_id) || attrs.is_empty() {
                continue;
            }
            let mut names: Vec<String> = attrs.keys().cloned().collect();
            names.sort();
            if !registry.aux_schema_changed(device_id, &names) {
                continue;
            }
            let mut schema = crate::aux_schema::schema_for_state(attrs);
            if !enabled_writable.contains(device_id) {
                for name in ["enabled", "motion_sensitivity"] {
                    if let Some(a) = schema.attributes.get_mut(name) {
                        a.writable = false;
                    }
                }
            }
            if let Err(e) = publisher.register_device_schema(device_id, &schema).await {
                warn!(device_id = %device_id, error = %e, "Could not send Hue sensor {device_id}'s schema to homeCore: {e}. It is sent again when its attributes change or on Refresh devices");
            }
        }

        for (device_id, attrs) in &aux_published_attrs {
            if registry.is_primary_device_id(device_id) {
                continue;
            }
            registry
                .set_alerts_if_changed(publisher, device_id, crate::alerts::for_accessory(attrs))
                .await;
        }

        for removed in registry.prune_aux_not_in(&target.bridge_id, &active_aux_raw_ids) {
            stale_publish_ids.insert(removed.publish_device_id);
        }

        for stale_publish_id in stale_publish_ids {
            if !registry.is_primary_device_id(&stale_publish_id)
                && !registry.is_aux_publish_device_id_referenced(&stale_publish_id)
            {
                publisher
                    .unregister_device(publisher.plugin_id(), &stale_publish_id)
                    .await?;
            }
        }
    }

    registry.finish_read(&target.bridge_id);
    Ok(())
}

/// What a button reports of its last press, by the button: of a remote's
/// several buttons compacted onto one device, only the latest press counts.
const BUTTON_PRESS_KEYS: [&str; 3] = [
    "button_event",
    "button_updated",
    "button_repeat_interval_ms",
];

/// Add one facet's attributes to a device's. A remote's buttons each say
/// their own last press; merged in resource order, the last button's (often
/// an old press) won, so after every resync the remote showed a press that
/// was not its latest. The latest `button_updated` wins instead.
/// A part's `enabled` said on a device whose main part is another: dropped,
/// as the full read drops it.
fn drop_borrowed_enabled(
    registry: &HueRegistry,
    device_id: &str,
    resource_type: &str,
    patch: &mut serde_json::Map<String, Value>,
) {
    if registry
        .get_aux_binding(device_id)
        .is_some_and(|b| b.resource_type != resource_type)
    {
        patch.remove("enabled");
    }
}

fn merge_facet(into: &mut serde_json::Map<String, Value>, from: &serde_json::Map<String, Value>) {
    let when = |m: &serde_json::Map<String, Value>| {
        m.get("button_updated")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    };
    let older_press = match (when(into), when(from)) {
        (Some(have), Some(new)) => new < have,
        (Some(_), None) => from.contains_key("button_event"),
        _ => false,
    };
    for (k, v) in from {
        if older_press && BUTTON_PRESS_KEYS.contains(&k.as_str()) {
            continue;
        }
        into.insert(k.clone(), v.clone());
    }
}

/// A bridge stopped answering: said once, when it does, for the bridge and
/// every device of it, state before "offline" (homeCore takes any state as
/// a sign of life; the other way round left the bridge showing online, and
/// said every resync it cost two writes and two availability changes). Its
/// lights, rooms, scenes and sensors used to stay "online" while it was
/// gone; its next good read says each of them again.
async fn say_unreachable(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    device_id: &str,
) -> Result<()> {
    if !registry.mark_bridge_offline(device_id) {
        return Ok(());
    }
    registry.state_touched(device_id);
    publisher
        .publish_state_partial(
            device_id,
            &json!({ "online": false, "integration_state": "unreachable" }),
        )
        .await?;
    // Said whatever was said before: this is news (marked just above).
    registry.online_touched(device_id);
    say_online(publisher, registry, device_id, false).await?;
    // With what earlier runs registered: started while the bridge is down,
    // this run has read none of its devices, and they kept their "online".
    let mut ids: std::collections::BTreeSet<String> = registry
        .published_ids_of_bridge(device_id)
        .into_iter()
        .collect();
    ids.extend(
        publisher
            .known_devices()
            .into_iter()
            .filter(|id| id != device_id && crate::hue::ids::belongs_to_bridge(id, device_id)),
    );
    for id in ids {
        registry.set_reachable(&id, false);
        // Earlier runs' devices were never said by this one.
        registry.online_touched(&id);
        say_online(publisher, registry, &id, false).await?;
    }
    Ok(())
}

/// Whether a room's or zone's grouped light is to be registered: first seen,
/// or renamed or moved since it was.
fn group_registration_due(registry: &mut HueRegistry, group: &HueGroupedLight) -> bool {
    let renamed = registry.renamed(&group.device_id, &group.name, group.area.as_deref());
    registry.ensure_group(group) || renamed
}

/// Whether a sensor or switch was renamed, or moved to another room, since
/// it was registered. A light, room or scene it is compacted onto answers
/// for itself.
fn aux_renamed(
    registry: &mut HueRegistry,
    publish_device_id: &str,
    name: &str,
    area: Option<&str>,
) -> bool {
    !registry.is_primary_device_id(publish_device_id)
        && registry.renamed(publish_device_id, name, area)
}

/// A light's full state with the scene it shows, if any.
fn with_showing(registry: &mut HueRegistry, light: &crate::hue::models::HueLight) -> Value {
    let mut state = translator::light_state(light);
    if let (Some(obj), Some(m)) = (
        state.as_object_mut(),
        registry.scene_matcher_mut(&light.bridge_id),
    ) {
        obj.extend(scene_lights::showing_attrs(
            m.light_showing(&light.resource_id).as_ref(),
        ));
    }
    registry.with_command_result(&light.device_id, state)
}

/// A room's or zone's full state with the scene the bridge says it shows,
/// and its last command's result.
fn group_with_showing(registry: &mut HueRegistry, group: &HueGroupedLight) -> Value {
    let mut state = translator::grouped_light_state(group);
    if let (Some(obj), Some(owner), Some(m)) = (
        state.as_object_mut(),
        group.owner_rid.as_deref(),
        registry.scene_matcher_mut(&group.bridge_id),
    ) {
        obj.extend(scene_lights::showing_attrs(m.group_showing(owner).as_ref()));
    }
    registry.with_command_result(&group.device_id, state)
}

/// Map a Hue auxiliary resource type to the canonical homeCore device
/// type. Aligning with the names in
/// `core/config/profiles/examples/device-types.toml` lets the UI pick up
/// the matching schema (icon, attribute hints, etc.) instead of falling
/// back to the generic "sensor" rendering.
///
/// Unknown / opaque resources stay as "sensor" so they're at least
/// listed; the alternative (skipping) hides Hue resources we don't yet
/// recognise without telling anyone.
fn aux_device_type(resource_type: &str) -> &str {
    match resource_type {
        "motion" | "grouped_motion" => "motion_sensor",
        "temperature" => "temperature_sensor",
        "light_level" | "grouped_light_level" => "illuminance_sensor",
        "contact" => "contact_sensor",
        "button" => "button",
        "relative_rotary" => "button",
        "tamper" => "binary_sensor",
        "entertainment_configuration" => "entertainment",
        _ => "sensor",
    }
}

/// Whether the bridge still hears a sensor with this connectivity status.
/// `unidirectional_incoming` is heard but cannot be sent to: a sensor only
/// sends, so its readings still come and it is there.
pub(crate) fn sensor_heard(status: &str) -> bool {
    matches!(status, "connected" | "unidirectional_incoming")
}

/// Whether a sensor is there, from all its parts.
///
/// It is not when the bridge cannot reach it (`zigbee_connectivity`), or when
/// every part that can be switched off is (the whole sensor switched off in
/// the Hue app). One part switched off is not the sensor gone: with motion
/// off, its temperature and light level still report, and calling it offline
/// for that had each of their events bring it back between reads.
#[derive(Debug, Default, Clone, Copy)]
struct Presence {
    cut_off: bool,
    switchable: bool,
    some_enabled: bool,
}

impl Presence {
    fn add(&mut self, aux: &HueAuxDevice) {
        match aux.resource_type.as_str() {
            "motion"
            | "grouped_motion"
            | "temperature"
            | "light_level"
            | "grouped_light_level"
            | "contact" => {
                self.switchable = true;
                if aux
                    .attributes
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
                {
                    self.some_enabled = true;
                }
            }
            "zigbee_connectivity"
                if aux
                    .attributes
                    .get("connectivity_status")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !sensor_heard(s)) =>
            {
                self.cut_off = true;
            }
            _ => {}
        }
    }

    fn available(&self) -> bool {
        !self.cut_off && (!self.switchable || self.some_enabled)
    }
}

/// Hue resource types whose events change nothing this plugin publishes:
/// automations and their scripts, geofencing, HomeKit and Matter, Wi-Fi and
/// Green Power connectivity, discovery, MotionAware areas, the bridge's own
/// resource. A room, zone or device event still reads the bridge again (a
/// lamp moved, a rename).
const IGNORED_EVENT_TYPES: &[&str] = &[
    "behavior_instance",
    "behavior_script",
    "geofence_client",
    "geolocation",
    "homekit",
    "matter",
    "matter_fabric",
    "wifi_connectivity",
    "zgp_connectivity",
    "zigbee_device_discovery",
    "motion_area_configuration",
    "motion_area_candidate",
    "convenience_area_motion",
    "security_area_motion",
    "camera_motion",
    "bridge",
];

pub async fn apply_eventstream_update(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    bridge_id: &str,
    payload: &Value,
) -> Result<EventApplyOutcome> {
    // One message often carries several items for one device (a lamp's on
    // and dimming, a sensor's motion and light level compacted together):
    // gathered, and sent as one partial each at the end.
    registry.begin_batch();
    let outcome = apply_events(publisher, registry, bridge_id, payload).await;
    let flushed = flush_batch(publisher, registry).await;
    let outcome = outcome?;
    flushed?;
    Ok(outcome)
}

async fn apply_events(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    bridge_id: &str,
    payload: &Value,
) -> Result<EventApplyOutcome> {
    let mut applied_any = false;
    let mut ignored_reason: Option<String> = None;
    let mut refresh_reason: Option<String> = None;

    if let Some(events) = payload.as_array() {
        for event in events {
            match apply_event_item(publisher, registry, bridge_id, event).await? {
                EventApplyOutcome::Applied => applied_any = true,
                EventApplyOutcome::Ignored { reason } => {
                    if ignored_reason.is_none() {
                        ignored_reason = Some(reason);
                    }
                }
                EventApplyOutcome::NeedsRefresh { reason } => {
                    if refresh_reason.is_none() {
                        refresh_reason = Some(reason);
                    }
                }
            }
        }
    } else if payload.is_object() {
        match apply_event_item(publisher, registry, bridge_id, payload).await? {
            EventApplyOutcome::Applied => applied_any = true,
            EventApplyOutcome::Ignored { reason } => ignored_reason = Some(reason),
            EventApplyOutcome::NeedsRefresh { reason } => refresh_reason = Some(reason),
        }
    } else {
        return Ok(EventApplyOutcome::Ignored {
            reason: "unsupported_payload_shape".to_string(),
        });
    }

    // A refresh asked for by any event of the batch is still owed when
    // another's patch was applied.
    if let Some(reason) = refresh_reason {
        Ok(EventApplyOutcome::NeedsRefresh { reason })
    } else if applied_any {
        Ok(EventApplyOutcome::Applied)
    } else {
        Ok(EventApplyOutcome::Ignored {
            reason: ignored_reason.unwrap_or_else(|| "empty_event_payload".to_string()),
        })
    }
}

/// The state patch a light's event says: only what it carries, in
/// homeCore's names and units.
fn light_event_patch(item: &Value) -> serde_json::Map<String, Value> {
    let mut patch = serde_json::Map::new();
    if let Some(on) = item
        .get("on")
        .and_then(|o| o.get("on"))
        .and_then(|v| v.as_bool())
    {
        patch.insert("on".to_string(), json!(on));
    }
    if let Some(brightness) = item
        .get("dimming")
        .and_then(|d| d.get("brightness"))
        .and_then(|v| v.as_f64())
    {
        patch.insert(
            "brightness_pct".to_string(),
            json!(translator::published_brightness(brightness)),
        );
    }
    // What is showing now: a temperature set says so with a
    // valid mirek; a colour set invalidates it.
    let mirek_valid = item
        .get("color_temperature")
        .and_then(|ct| ct.get("mirek_valid"))
        .and_then(|v| v.as_bool());
    // `color_temp` in kelvin; mirek stops at this edge. A
    // mirek the bridge marks invalid (it sends one while a
    // colour shows) or one outside any light's range is
    // ignored rather than published as a temperature.
    if let Some(kelvin) = item
        .get("color_temperature")
        .filter(|_| mirek_valid != Some(false))
        .and_then(|ct| ct.get("mirek"))
        .and_then(|v| v.as_u64())
        .and_then(translator::kelvin_from_event_mirek)
    {
        patch.insert("color_temp".to_string(), json!(kelvin));
    }
    match mirek_valid {
        Some(true) => {
            patch.insert("color_mode".to_string(), json!("color_temp"));
        }
        Some(false) => {
            // No white is showing any more. Left alone, the
            // last one stayed in the state beside the new
            // colour, and anything reading `color_temp` saw a
            // temperature the lamp no longer has; a full
            // read already leaves it out. Removed, not nulled: a null
            // stays in homeCore as a key the next full read then drops,
            // one more write each time.
            remove_key(&mut patch, "color_temp");
            if item.get("color").is_some() {
                patch.insert("color_mode".to_string(), json!("color"));
            }
        }
        None => {}
    }
    if item
        .get("gradient")
        .and_then(|g| g.get("points"))
        .and_then(|p| p.as_array())
        .is_some_and(|p| p.len() > 1)
    {
        patch.insert("color_mode".to_string(), json!("gradient"));
    }
    if let Some((x, y)) = item.get("color").and_then(|c| c.get("xy")).and_then(|xy| {
        let x = xy.get("x")?.as_f64()?;
        let y = xy.get("y")?.as_f64()?;
        Some((x, y))
    }) {
        patch.insert("color_xy".to_string(), json!({ "x": x, "y": y }));
    }
    if let Some(effect) = item
        .get("effects_v2")
        .and_then(|e| e.get("status"))
        .and_then(|s| s.get("effect"))
        .or_else(|| item.get("effects").and_then(|e| e.get("status")))
        .or_else(|| item.get("effects").and_then(|e| e.get("effect")))
        .and_then(|v| v.as_str())
    {
        patch.insert("effect".to_string(), json!(effect));
    }
    // As the full read takes it: a running effect's own speed first.
    if let Some(speed) = item
        .pointer("/effects_v2/status/parameters/speed")
        .and_then(|v| v.as_f64())
        .or_else(|| {
            item.get("dynamics")
                .and_then(|d| d.get("speed"))
                .and_then(|v| v.as_f64())
        })
    {
        patch.insert("dynamic_speed".to_string(), json!(speed));
    }
    if let Some(status) = item
        .get("dynamics")
        .and_then(|d| d.get("status"))
        .and_then(|v| v.as_str())
    {
        patch.insert("dynamic_status".to_string(), json!(status));
    }
    if let Some(points) = item
        .get("gradient")
        .and_then(|g| g.get("points"))
        .and_then(|v| v.as_array())
    {
        let gradient_points = points
            .iter()
            .filter_map(|point| {
                let xy = point.get("color")?.get("xy")?;
                let x = xy.get("x")?.as_f64()?;
                let y = xy.get("y")?.as_f64()?;
                Some(json!({ "x": x, "y": y }))
            })
            .collect::<Vec<_>>();
        if gradient_points.len() >= crate::hue::api::MIN_GRADIENT_POINTS {
            patch.insert("gradient_points".to_string(), Value::Array(gradient_points));
        } else {
            // No gradient any more (a plain colour set on a strip): what it
            // was stayed beside the new colour, still called a gradient,
            // until the next read; a full read leaves it out.
            remove_key(&mut patch, "gradient_points");
            if item.get("color").is_some() && !patch.contains_key("color_mode") {
                patch.insert("color_mode".to_string(), json!("color"));
            }
        }
    }
    patch
}

/// Add `key` to what a partial removes. Two removals in one partial share
/// its one `_hc.remove` list; merged as separate patches, the second
/// replaced the first.
fn remove_key(patch: &mut serde_json::Map<String, Value>, key: &str) {
    let hc = patch.entry("_hc".to_string()).or_insert_with(|| json!({}));
    if let Some(hc) = hc.as_object_mut() {
        let list = hc.entry("remove".to_string()).or_insert_with(|| json!([]));
        if let Some(list) = list.as_array_mut() {
            if !list.iter().any(|k| k == key) {
                list.push(json!(key));
            }
        }
    }
}

/// A partial state from an event, unless the device is offline: homeCore
/// takes any state as a sign of life, so one for a lamp out of reach, a
/// sensor switched off or a bridge that stopped answering put it back online
/// until the next read. What changed meanwhile is read when it is back.
async fn say_partial(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    device_id: &str,
    state: &Value,
) -> Result<()> {
    if registry.is_unreachable(device_id) {
        return Ok(());
    }
    registry.state_touched(device_id);
    // Within one event message: gathered, and sent once per device at its end.
    if registry.add_to_batch(device_id, state) {
        return Ok(());
    }
    publisher.publish_state_partial(device_id, state).await
}

/// A device's whole state, unless it is what was last published of it.
async fn say_state(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    device_id: &str,
    state: &Value,
) -> Result<()> {
    if registry.state_unchanged(device_id, state) {
        return Ok(());
    }
    let sent = publisher.publish_state(device_id, state).await;
    if sent.is_err() {
        registry.state_touched(device_id);
    }
    sent
}

/// Whether a device is online, unless that is what was last said of it.
/// Its partials gathered so far go first: said after an "offline", any state
/// put it straight back online.
async fn say_online(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    device_id: &str,
    online: bool,
) -> Result<()> {
    if let Some(patch) = registry.take_batched(device_id) {
        publisher
            .publish_state_partial(device_id, &Value::Object(patch))
            .await?;
    }
    if registry.online_unchanged(device_id, online) {
        return Ok(());
    }
    let sent = publisher.publish_availability(device_id, online).await;
    if sent.is_err() {
        registry.online_touched(device_id);
    }
    sent
}

/// Send the partials gathered while one event message was applied.
async fn flush_batch(publisher: &DevicePublisher, registry: &mut HueRegistry) -> Result<()> {
    let mut first_error = None;
    for (device_id, patch) in registry.take_batch() {
        // Said offline later in the same message: not sent (any state would
        // bring it back online).
        if registry.is_unreachable(&device_id) || patch.is_empty() {
            continue;
        }
        if let Err(e) = publisher
            .publish_state_partial(&device_id, &Value::Object(patch))
            .await
        {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn apply_event_item(
    publisher: &DevicePublisher,
    registry: &mut HueRegistry,
    bridge_id: &str,
    event: &Value,
) -> Result<EventApplyOutcome> {
    // `applied` means "the event type was recognized and dispatched to a known device".
    // It does NOT require that a non-empty state patch was produced — a keep-alive ping
    // or a connectivity notification with no new data still counts as handled.
    // Returning false triggers an expensive fallback full-refresh; only do that for
    // truly unrecognized event types.
    let mut applied = false;
    let mut saw_known_type = false;
    let mut saw_missing_identity = false;
    let mut unknown_resource_type: Option<String> = None;
    // A battery or a lamp's reach changed: its alerts come from the whole
    // device, which a refresh reads in one request.
    let mut alerts_stale = false;
    let Some(data_items) = event.get("data").and_then(|v| v.as_array()) else {
        return Ok(EventApplyOutcome::Ignored {
            reason: "missing_data".to_string(),
        });
    };
    // Something added or removed in the Hue app: a new lamp, a deleted scene.
    // A patch cannot register a device, so read the bridge — one request now.
    if let Some(kind @ ("add" | "delete")) = event.get("type").and_then(|v| v.as_str()) {
        // …unless all of it is of a kind this plugin publishes nothing of.
        let ignored = |i: &Value| {
            i.get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|t| IGNORED_EVENT_TYPES.contains(&t))
        };
        if data_items.iter().all(ignored) {
            return Ok(EventApplyOutcome::Ignored {
                reason: format!("ignored_type_{kind}"),
            });
        }
        return Ok(EventApplyOutcome::NeedsRefresh {
            reason: format!("resource_{kind}"),
        });
    }

    for item in data_items {
        let Some(resource_type) = item.get("type").and_then(|v| v.as_str()) else {
            saw_missing_identity = true;
            continue;
        };
        let Some(rid) = item.get("id").and_then(|v| v.as_str()) else {
            saw_missing_identity = true;
            continue;
        };

        // Nothing this plugin publishes comes from these, so a full read
        // for one gains nothing: it used to follow every Hue automation's
        // tick, geofence and Matter chatter, and on a busy bridge that is
        // one read every few seconds.
        if IGNORED_EVENT_TYPES.contains(&resource_type) {
            saw_known_type = true;
            continue;
        }

        // A rename, or anything else about what a resource is called or is:
        // its registration says that, and a refresh is one request.
        if item.get("metadata").is_some() {
            alerts_stale = true;
        }

        // Switched back on while it was said offline (everything it has was
        // off): its events are not said until a read says it is there, so
        // read now rather than at the next resync.
        if item.get("enabled").and_then(|v| v.as_bool()) == Some(true)
            && registry
                .find_aux_device_id(bridge_id, resource_type, rid)
                .is_some_and(|id| registry.is_unreachable(&id))
        {
            alerts_stale = true;
        }

        match resource_type {
            "light" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_light_device_id(bridge_id, rid) {
                    // The bridge reports a lamp it cannot reach when its room is
                    // commanded, as if it had obeyed. homeCore takes any state
                    // as a sign of life, so said, it put the lamp back online
                    // until the next read. It is read again when it is back.
                    if registry.is_unreachable(&device_id) {
                        continue;
                    }
                    applied = true;
                    let patch = light_event_patch(item);
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                    // Whether it still shows the scene it did.
                    if let Some(showing) = registry
                        .scene_matcher_mut(bridge_id)
                        .and_then(|m| m.on_light_event(rid, item))
                    {
                        say_partial(publisher, registry, &device_id, &showing).await?;
                    }
                }
            }
            "grouped_light" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_group_device_id(bridge_id, rid) {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    if let Some(on) = item
                        .get("on")
                        .and_then(|o| o.get("on"))
                        .and_then(|v| v.as_bool())
                    {
                        patch.insert("on".to_string(), json!(on));
                    }
                    if let Some(brightness) = item
                        .get("dimming")
                        .and_then(|d| d.get("brightness"))
                        .and_then(|v| v.as_f64())
                    {
                        patch.insert(
                            "brightness_pct".to_string(),
                            json!(translator::published_brightness(brightness)),
                        );
                    }

                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                }
            }
            "scene" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_scene_device_id(bridge_id, rid) {
                    applied = true;
                    // `status.active` is a string enum
                    // ("inactive" | "static" | "dynamic_palette"), not a bool —
                    // a recall flips the previous scene to "inactive" and the
                    // new one to "static", and the bridge emits both events, so
                    // this stays in sync even when the change came from the Hue
                    // app rather than homeCore.
                    if let Some(status) = item
                        .get("status")
                        .and_then(|s| s.get("active"))
                        .and_then(|v| v.as_str())
                    {
                        say_partial(
                            publisher,
                            registry,
                            &device_id,
                            &json!({ "active": status != "inactive", "status": status }),
                        )
                        .await?;
                        applied = true;
                    }
                    // Which scene its lights and its room show now. An edit
                    // in the Hue app sends the scene's new actions too.
                    let changes = registry
                        .scene_matcher_mut(bridge_id)
                        .map(|m| m.on_scene_event(bridge_id, rid, item))
                        // No matcher yet: this bridge's scenes have not been
                        // read, and that first read says what this would.
                        .unwrap_or_default();
                    if let Some(actions) = &changes.actions {
                        let lights = translator::scene_light_entries(actions);
                        say_partial(
                            publisher,
                            registry,
                            &device_id,
                            &json!({ "lights": lights }),
                        )
                        .await?;
                    }
                    for (light_device_id, showing) in &changes.lights {
                        say_partial(publisher, registry, light_device_id, showing).await?;
                    }
                    for (owner_rid, showing) in &changes.groups {
                        if let Some(group_device_id) =
                            registry.find_group_device_id_by_owner(bridge_id, owner_rid)
                        {
                            say_partial(publisher, registry, &group_device_id, showing).await?;
                        }
                    }
                }
            }
            "smart_scene" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_scene_device_id(bridge_id, rid) {
                    applied = true;
                    if let Some(state) = item.get("state").and_then(|v| v.as_str()) {
                        say_partial(
                            publisher,
                            registry,
                            &device_id,
                            &json!({ "active": state == "active", "status": state }),
                        )
                        .await?;
                    }
                }
            }
            "motion" | "grouped_motion" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    insert_motion_patch(&mut patch, item);
                    if resource_type == "grouped_motion" {
                        insert_temperature_patch(&mut patch, item);
                        insert_light_level_patch(&mut patch, item);
                    }
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                }
            }
            "temperature" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    insert_temperature_patch(&mut patch, item);
                    drop_borrowed_enabled(registry, &device_id, resource_type, &mut patch);
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                }
            }
            "light_level" | "grouped_light_level" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    insert_light_level_patch(&mut patch, item);
                    drop_borrowed_enabled(registry, &device_id, resource_type, &mut patch);
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                }
            }
            "contact" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    if let Some(v) = item
                        .get("contact_report")
                        .and_then(|c| c.get("state"))
                        .and_then(|v| v.as_str())
                    {
                        patch.insert("open".to_string(), json!(open_from_contact_report(v)));
                    }
                    if let Some(v) = item.get("enabled").and_then(|v| v.as_bool()) {
                        patch.insert("enabled".to_string(), json!(v));
                    }
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                }
            }
            "device_power" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    if let Some(v) =
                        item.get("battery_level")
                            .and_then(|v| v.as_f64())
                            .or_else(|| {
                                item.get("power_state")
                                    .and_then(|p| p.get("battery_level"))
                                    .and_then(|v| v.as_f64())
                            })
                    {
                        patch.insert("battery_pct".to_string(), json!(v));
                    }
                    if let Some(v) =
                        item.get("battery_state")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                item.get("power_state")
                                    .and_then(|p| p.get("battery_state"))
                                    .and_then(|v| v.as_str())
                            })
                    {
                        patch.insert("battery_state".to_string(), json!(v));
                    }
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                }
                // No alert follows from a battery: the patch is all of it.
                // (Read again here, every battery step read the bridge.)
            }
            "device_software_update" => {
                saw_known_type = true;
                // Only where it settles: ready to install, or done. A
                // rollout reports its transfer over and over in between,
                // each of which read the whole bridge.
                let state = item.get("state").and_then(Value::as_str);
                if !matches!(state, Some("transferring" | "installing")) {
                    alerts_stale = true;
                }
            }
            // What a device is: its parts (a lamp moved, a sensor added)
            // need a read; an identify blink or a name (metadata, above)
            // are covered without one.
            "device" => {
                saw_known_type = true;
                if item.get("services").is_some() || item.get("product_data").is_some() {
                    alerts_stale = true;
                }
            }
            // A contact sensor's `tampered` comes from its device's `tamper`
            // resource, which a read puts together; they are rare.
            "tamper" => {
                saw_known_type = true;
                alerts_stale = true;
            }
            "zigbee_connectivity" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    if let Some(status) = item.get("status").and_then(|v| v.as_str()) {
                        let lamp = registry.is_primary_device_id(&device_id);
                        let bridge_down = registry
                            .bridge_is_offline(&crate::hue::ids::device_id(bridge_id, None));
                        let was_there = !registry.is_unreachable(&device_id);
                        if lamp {
                            // A lamp the bridge cannot send to cannot be
                            // commanded: it is there only when connected.
                            let there = status == "connected" && !bridge_down;
                            // The bridge repeats "connected": said and read
                            // only when it changes.
                            if there != was_there {
                                registry.set_reachable(&device_id, there);
                                say_online(publisher, registry, &device_id, there).await?;
                                alerts_stale = true;
                            }
                        } else if sensor_heard(status) {
                            // Heard again: the read knows whether it is
                            // switched off, and says it there.
                            if !was_there {
                                alerts_stale = true;
                            }
                        } else if was_there {
                            // A sensor the bridge no longer hears: its status
                            // first (said after the "offline", any state put
                            // it straight back online), then "offline".
                            say_partial(
                                publisher,
                                registry,
                                &device_id,
                                &json!({"connectivity_status": status}),
                            )
                            .await?;
                            registry.set_reachable(&device_id, false);
                            say_online(publisher, registry, &device_id, false).await?;
                            // Its "not answering" alert comes with the read.
                            alerts_stale = true;
                        }
                        // A sensor heard again is left to the read asked
                        // for above: it knows whether the sensor is switched
                        // off, and "online" said here flipped one that was.
                    } else {
                        alerts_stale = true;
                    }
                } else {
                    // Not one of its devices yet: the read registers it.
                    alerts_stale = true;
                }
            }
            "button" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    let mut button_event_value: Option<String> = None;

                    let report = item
                        .get("button")
                        .and_then(|b| b.get("button_report"))
                        .or_else(|| item.get("button_report"));
                    if let Some(v) = report.and_then(|r| r.get("event")).and_then(|v| v.as_str()) {
                        patch.insert("button_event".to_string(), json!(v));
                        button_event_value = Some(v.to_string());
                        // Which button, and how: "Brighter held".
                        if let (Some(label), Some(word)) =
                            (registry.button_label(rid), crate::hue::api::press_word(v))
                        {
                            patch.insert("last_button".to_string(), json!(label));
                            patch
                                .insert("last_press".to_string(), json!(format!("{label} {word}")));
                        }
                    }
                    if let Some(v) = report
                        .and_then(|r| r.get("updated"))
                        .and_then(|v| v.as_str())
                    {
                        patch.insert("button_updated".to_string(), json!(v));
                        patch.insert("last_pressed_at".to_string(), json!(v));
                    }
                    if let Some(v) = item
                        .get("button")
                        .and_then(|b| b.get("repeat_interval"))
                        .or_else(|| item.get("repeat_interval"))
                        .and_then(|v| v.as_u64())
                    {
                        patch.insert("button_repeat_interval_ms".to_string(), json!(v));
                    }

                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }

                    if let Some(event) = button_event_value {
                        let payload = translator::button_event(
                            publisher.plugin_id(),
                            &device_id,
                            bridge_id,
                            rid,
                            &event,
                        );
                        publisher.publish_event("device_button", &payload).await?;
                    }
                }
            }
            "relative_rotary" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    let report = item
                        .get("relative_rotary")
                        .and_then(|r| r.get("rotary_report").or_else(|| r.get("last_event")))
                        .or_else(|| item.get("rotary_report"));
                    let action = report
                        .and_then(|r| r.get("action"))
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    let direction = report
                        .and_then(|r| r.get("rotation"))
                        .and_then(|r| r.get("direction"))
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    let steps = report
                        .and_then(|r| r.get("rotation"))
                        .and_then(|r| r.get("steps"))
                        .and_then(|v| v.as_i64());

                    if let Some(v) = action.as_deref() {
                        patch.insert("rotary_action".to_string(), json!(v));
                    }
                    if let Some(v) = direction.as_deref() {
                        patch.insert("rotary_direction".to_string(), json!(v));
                    }
                    if let Some(v) = steps {
                        patch.insert("rotary_steps".to_string(), json!(v));
                    }
                    if let Some(v) = report
                        .and_then(|r| r.get("updated"))
                        .and_then(|v| v.as_str())
                    {
                        patch.insert("rotary_updated".to_string(), json!(v));
                    }

                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }

                    if action.is_some() || direction.is_some() || steps.is_some() {
                        let payload = translator::rotary_event(
                            publisher.plugin_id(),
                            &device_id,
                            bridge_id,
                            rid,
                            action.as_deref(),
                            direction.as_deref(),
                            steps,
                        );
                        publisher.publish_event("device_rotary", &payload).await?;
                    }
                }
            }
            "entertainment_configuration" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    let mut active_value: Option<bool> = None;
                    let mut status_value: Option<String> = None;
                    let mut type_value: Option<String> = None;
                    // CLIP v2 says `status: "active" | "inactive"`; older
                    // firmware said `status: {active: bool}`.
                    if let Some(v) = item
                        .get("status")
                        .and_then(|s| s.as_str().map(|s| s == "active"))
                        .or_else(|| {
                            item.get("status")
                                .and_then(|s| s.get("active"))
                                .and_then(|v| v.as_bool())
                        })
                    {
                        active_value = Some(v);
                        patch.insert("entertainment_active".to_string(), json!(v));
                    }
                    if let Some(v) = item.get("status").and_then(|s| {
                        s.as_str()
                            .or_else(|| s.get("status").and_then(|v| v.as_str()))
                    }) {
                        status_value = Some(v.to_string());
                        patch.insert("entertainment_status".to_string(), json!(v));
                    }
                    if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                        patch.insert("entertainment_name".to_string(), json!(name));
                    }
                    if let Some(owner) = item
                        .get("owner")
                        .and_then(|v| v.get("rid"))
                        .and_then(|v| v.as_str())
                    {
                        patch.insert("entertainment_owner".to_string(), json!(owner));
                    }
                    if let Some(channels) = item.get("channels").and_then(|v| v.as_array()) {
                        patch.insert(
                            "entertainment_channel_count".to_string(),
                            json!(channels.len() as u32),
                        );
                    }
                    if let Some(segments) = item.get("segments").and_then(|v| v.as_array()) {
                        patch.insert(
                            "entertainment_segment_count".to_string(),
                            json!(segments.len() as u32),
                        );
                    }
                    if let Some(proxy) = item.get("stream_proxy").and_then(|v| v.get("node")) {
                        patch.insert("entertainment_proxy_type".to_string(), json!(proxy));
                    }
                    if let Some(v) = item.get("configuration_type").and_then(|v| v.as_str()) {
                        type_value = Some(v.to_string());
                        patch.insert("entertainment_type".to_string(), json!(v));
                    }
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        if active_value.is_some() || status_value.is_some() || type_value.is_some()
                        {
                            let payload = translator::entertainment_status_changed_event(
                                publisher.plugin_id(),
                                &device_id,
                                rid,
                                active_value,
                                status_value.as_deref(),
                                type_value.as_deref(),
                                "eventstream_patch",
                            );
                            publisher
                                .publish_event("entertainment_status_changed", &payload)
                                .await?;
                        }
                        applied = true;
                    }
                }
            }
            "bridge_home" => {
                saw_known_type = true;
                if let Some(device_id) = registry.find_aux_device_id(bridge_id, resource_type, rid)
                {
                    applied = true;
                    let mut patch = serde_json::Map::new();
                    if let Some(v) = item
                        .get("children")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                    {
                        patch.insert("child_count".to_string(), json!(v));
                    }
                    if let Some(v) = item.get("id_v1").and_then(|v| v.as_str()) {
                        patch.insert("id_v1".to_string(), json!(v));
                    }
                    if !patch.is_empty() {
                        say_partial(publisher, registry, &device_id, &Value::Object(patch)).await?;
                        applied = true;
                    }
                }
            }
            _ => {
                if unknown_resource_type.is_none() {
                    unknown_resource_type = Some(format!("unknown_resource_type:{resource_type}"));
                }
            }
        }
    }

    if alerts_stale {
        Ok(EventApplyOutcome::NeedsRefresh {
            reason: "alerts".to_string(),
        })
    } else if let Some(reason) = unknown_resource_type {
        // Something it can't patch, whatever came with it (a lamp moved to
        // another room beside its new state, or beside an automation's
        // tick): read the bridge, or the move waits for the next resync.
        Ok(EventApplyOutcome::NeedsRefresh { reason })
    } else if applied {
        Ok(EventApplyOutcome::Applied)
    } else if saw_known_type {
        Ok(EventApplyOutcome::Ignored {
            reason: "recognized_no_patch_or_device".to_string(),
        })
    } else if saw_missing_identity {
        Ok(EventApplyOutcome::Ignored {
            reason: "missing_event_identity".to_string(),
        })
    } else {
        Ok(EventApplyOutcome::Ignored {
            reason: "empty_event_data".to_string(),
        })
    }
}

fn insert_motion_patch(attrs: &mut serde_json::Map<String, Value>, item: &Value) {
    if let Some(v) = crate::hue::api::motion_seen(item) {
        attrs.insert("motion".to_string(), json!(v));
    }
    if let Some(v) = crate::hue::api::motion_valid(item) {
        attrs.insert("motion_valid".to_string(), json!(v));
    }
    if let Some(v) = item.get("enabled").and_then(|v| v.as_bool()) {
        attrs.insert("enabled".to_string(), json!(v));
    }
    if let Some(v) = item
        .get("sensitivity")
        .and_then(|s| s.get("sensitivity"))
        .and_then(|v| v.as_u64())
    {
        attrs.insert("motion_sensitivity".to_string(), json!(v));
    }
    if let Some(v) = item
        .get("sensitivity")
        .and_then(|s| s.get("sensitivity_max"))
        .and_then(|v| v.as_u64())
    {
        attrs.insert("motion_sensitivity_max".to_string(), json!(v));
    }
}

#[derive(Debug, Clone)]
struct AuxRegistrationSpec {
    name: String,
    device_type: String,
    capabilities: serde_json::Map<String, Value>,
    name_priority: u8,
}

fn build_primary_aux_owner_map(aux_devices: &[HueAuxDevice]) -> HashMap<String, String> {
    let mut selected: HashMap<String, (u8, String)> = HashMap::new();

    for aux in aux_devices {
        let Some(priority) = primary_aux_priority(&aux.resource_type) else {
            continue;
        };

        selected
            .entry(aux.owner_rid.clone())
            .and_modify(|current| {
                if priority < current.0 {
                    *current = (priority, aux.device_id.clone());
                }
            })
            .or_insert_with(|| (priority, aux.device_id.clone()));
    }

    selected
        .into_iter()
        .map(|(owner_rid, (_, device_id))| (owner_rid, device_id))
        .collect()
}

fn build_light_owner_map(lights: &[crate::hue::models::HueLight]) -> HashMap<String, String> {
    lights
        .iter()
        .map(|light| (light.owner_rid.clone(), light.device_id.clone()))
        .collect()
}

fn primary_aux_priority(resource_type: &str) -> Option<u8> {
    match resource_type {
        "motion" => Some(0),
        "contact" => Some(1),
        "button" => Some(2),
        "relative_rotary" => Some(3),
        "temperature" => Some(4),
        "light_level" => Some(5),
        _ => None,
    }
}

fn should_compact_to_primary_aux(resource_type: &str) -> bool {
    matches!(
        resource_type,
        "motion"
            | "contact"
            | "button"
            | "relative_rotary"
            | "temperature"
            | "light_level"
            | "grouped_motion"
            | "grouped_light_level"
            | "device_power"
            | "zigbee_connectivity"
    )
}

/// What a lamp's own facets (its battery) add to its state, by the lamp's
/// device id: the attributes a compacted `device_power` would publish.
fn lamp_facets(
    aux_devices: &[HueAuxDevice],
    primary_aux_owner_to_device: &HashMap<String, String>,
    light_owner_to_device: &HashMap<String, String>,
) -> HashMap<String, serde_json::Map<String, Value>> {
    let mut out: HashMap<String, serde_json::Map<String, Value>> = HashMap::new();
    for aux in aux_devices
        .iter()
        .filter(|a| a.resource_type == "device_power")
    {
        // Where the compaction sends it: a sensor on the same device first.
        let goes_to =
            compact_publish_device_id(aux, primary_aux_owner_to_device, light_owner_to_device);
        let Some(lamp) = light_owner_to_device
            .get(&aux.owner_rid)
            .filter(|lamp| **lamp == goes_to)
        else {
            continue;
        };
        let mut state = translator::aux_state(aux);
        strip_aux_metadata(&mut state);
        if let Some(obj) = state.as_object() {
            out.entry(lamp.clone()).or_default().extend(obj.clone());
        }
    }
    out
}

fn compact_publish_device_id(
    aux: &HueAuxDevice,
    primary_aux_owner_to_device: &HashMap<String, String>,
    light_owner_to_device: &HashMap<String, String>,
) -> String {
    if should_compact_to_primary_aux(&aux.resource_type) {
        if let Some(primary_aux_device_id) = primary_aux_owner_to_device.get(&aux.owner_rid) {
            return primary_aux_device_id.clone();
        }
    }

    if matches!(
        aux.resource_type.as_str(),
        "device_power" | "zigbee_connectivity"
    ) {
        if let Some(light_device_id) = light_owner_to_device.get(&aux.owner_rid) {
            return light_device_id.clone();
        }
    }
    aux.device_id.clone()
}

fn merge_capabilities(target: &mut serde_json::Map<String, Value>, capabilities: Value) {
    if let Value::Object(obj) = capabilities {
        target.extend(obj);
    }
}

fn build_aux_registration_specs(
    aux_devices: &[HueAuxDevice],
    primary_aux_owner_to_device: &HashMap<String, String>,
    light_owner_to_device: &HashMap<String, String>,
    compact_motion_facets: bool,
    publish_bridge_home: bool,
    publish_entertainment_configurations: bool,
) -> HashMap<String, AuxRegistrationSpec> {
    let mut specs: HashMap<String, AuxRegistrationSpec> = HashMap::new();

    for aux in aux_devices {
        let publish_device_id = if compact_motion_facets {
            compact_publish_device_id(aux, primary_aux_owner_to_device, light_owner_to_device)
        } else {
            aux.device_id.clone()
        };

        if should_skip_aux_device(
            aux,
            &publish_device_id,
            publish_bridge_home,
            publish_entertainment_configurations,
        ) {
            continue;
        }

        let entry = specs
            .entry(publish_device_id)
            .or_insert_with(|| AuxRegistrationSpec {
                name: aux.name.clone(),
                device_type: aux_device_type(&aux.resource_type).to_string(),
                capabilities: serde_json::Map::new(),
                name_priority: aux_name_priority(&aux.resource_type),
            });
        merge_capabilities(&mut entry.capabilities, translator::aux_capabilities(aux));
        let candidate_name_priority = aux_name_priority(&aux.resource_type);
        if candidate_name_priority < entry.name_priority {
            entry.name = aux.name.clone();
            entry.name_priority = candidate_name_priority;
        }
        if entry.device_type == "sensor" {
            entry.device_type = aux_device_type(&aux.resource_type).to_string();
        }
    }

    specs
}

fn aux_name_priority(resource_type: &str) -> u8 {
    match resource_type {
        "motion" | "contact" | "button" | "relative_rotary" | "temperature" | "light_level" => 0,
        "grouped_motion" | "grouped_light_level" => 1,
        "device_power" | "zigbee_connectivity" => 2,
        "entertainment" => 3,
        _ => 4,
    }
}

fn normalize_group_selector(value: &str) -> String {
    value
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Lower case, each run of anything but letters and digits one `_`, none at
/// the ends.
fn squeeze_selector(value: &str) -> String {
    let mut out = String::new();
    for c in value.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_string()
}

fn grouped_light_matches_selector(group: &HueGroupedLight, selector: &str) -> bool {
    let selector = selector.trim().to_ascii_lowercase();
    if selector.is_empty() {
        return false;
    }

    let name_slug = normalize_group_selector(&group.name);
    let area_slug = group
        .area
        .as_ref()
        .map(|area| normalize_group_selector(area));
    let resource_id = group.resource_id.to_ascii_lowercase();

    if selector == resource_id || selector == name_slug {
        return true;
    }

    if let Some(area_slug) = area_slug.as_ref() {
        if selector == *area_slug {
            return true;
        }
    }

    // Squeezed both sides (each run of other characters one `_`): the
    // plugin page writes "Mom & Dad" as `mom_dad`, this wrote `mom___dad`;
    // either spelling, saved before or after, names the same room.
    // `room:`/`zone:` is the kind, kept apart: `room:kitchen` is no zone
    // named "Room Kitchen".
    let names = [Some(group.name.as_str()), group.area.as_deref()];
    let named = |s: &str| {
        let s = squeeze_selector(s);
        !s.is_empty() && names.iter().flatten().any(|n| squeeze_selector(n) == s)
    };
    match selector.split_once(':') {
        Some((kind, name)) if group.group_kind.as_deref() == Some(kind) && named(name) => {
            return true;
        }
        Some(_) => {}
        None if named(&selector) => return true,
        None => {}
    }

    if let Some(kind) = group.group_kind.as_deref() {
        let kind_selector = format!("{kind}:{name_slug}");
        if selector == kind_selector {
            return true;
        }
        if let Some(area_slug) = area_slug.as_ref() {
            let kind_area_selector = format!("{kind}:{area_slug}");
            if selector == kind_area_selector {
                return true;
            }
        }
    }

    false
}

fn should_publish_grouped_light(
    group: &HueGroupedLight,
    publish_all_grouped_lights: bool,
    publish_grouped_lights_for: &[String],
    skip_grouped_lights_for: &[String],
) -> bool {
    let explicitly_included = publish_grouped_lights_for
        .iter()
        .any(|selector| grouped_light_matches_selector(group, selector));
    let explicitly_excluded = skip_grouped_lights_for
        .iter()
        .any(|selector| grouped_light_matches_selector(group, selector));

    (publish_all_grouped_lights || explicitly_included) && !explicitly_excluded
}

fn should_skip_aux_device(
    aux: &HueAuxDevice,
    publish_device_id: &str,
    publish_bridge_home: bool,
    publish_entertainment_configurations: bool,
) -> bool {
    if aux.resource_type == "bridge_home" && !publish_bridge_home {
        return true;
    }

    if aux.resource_type == "entertainment_configuration" && !publish_entertainment_configurations {
        return true;
    }

    if matches!(
        aux.resource_type.as_str(),
        "device_power" | "zigbee_connectivity"
    ) && publish_device_id == aux.device_id
    {
        return true;
    }

    matches!(
        aux.resource_type.as_str(),
        "grouped_motion" | "grouped_light_level"
    ) && publish_device_id == aux.device_id
}

fn strip_aux_metadata(state: &mut Value) {
    if let Some(obj) = state.as_object_mut() {
        obj.remove("kind");
        obj.remove("bridge_id");
        obj.remove("resource_type");
        obj.remove("resource_id");
    }
}

#[cfg(test)]
mod tests {

    /// Every boolean names both of its states.
    ///
    /// A boolean attribute is two events, not one: a client given only one
    /// name offers one row, and the other direction needs a Not gate wrapped
    /// round the trigger. Half-declaring is worse than not declaring, because
    /// the client's own fallback lexicon is skipped for an attribute that then
    /// has no second name.
    #[test]
    fn every_boolean_names_both_of_its_states() {
        let light = crate::hue::models::HueLight::sample();
        let group: DeviceSchema = serde_json::from_value(crate::translator::group_schema(
            &crate::hue::models::HueGroupedLight::sample(),
        ))
        .unwrap();
        let schemas = [
            ("light", crate::translator::light_schema(&light)),
            ("group", group),
        ];
        for (label, schema) in schemas {
            for (name, attr) in &schema.attributes {
                if !matches!(attr.kind, AttributeKind::Bool) {
                    continue;
                }
                let s = attr
                    .states
                    .as_ref()
                    .unwrap_or_else(|| panic!("{label}.{name} is a bool with no state names"));
                assert!(!s.when_true.label.is_empty(), "{label}.{name}");
                assert!(!s.when_false.label.is_empty(), "{label}.{name}");
                assert_ne!(
                    s.when_true.label, s.when_false.label,
                    "{label}.{name} names both states the same thing"
                );
            }
        }
    }
    use super::*;
    use crate::hue::models::HueAuxDevice;
    use crate::hue::registry::HueRegistry;
    use plugin_sdk_rs::types::schema::{AttributeKind, DeviceSchema};
    use plugin_sdk_rs::DevicePublisher;
    use serde_json::json;

    fn dummy_publisher() -> DevicePublisher {
        DevicePublisher::test_instance("plugin.hue")
    }

    #[test]
    fn maps_aux_resource_types_to_canonical_homecore_types() {
        // entertainment is its own thing.
        assert_eq!(
            aux_device_type("entertainment_configuration"),
            "entertainment"
        );
        // Sensors map to the homeCore canonical types (see
        // core/config/profiles/examples/device-types.toml) so the UI can
        // pick up the right schema.
        assert_eq!(aux_device_type("motion"), "motion_sensor");
        assert_eq!(aux_device_type("temperature"), "temperature_sensor");
        assert_eq!(aux_device_type("light_level"), "illuminance_sensor");
        assert_eq!(aux_device_type("contact"), "contact_sensor");
        assert_eq!(aux_device_type("button"), "button");
        // Anything we don't recognise keeps falling back to "sensor"
        // rather than getting hidden.
        assert_eq!(aux_device_type("unknown_future_type"), "sensor");
    }

    /// Sensor readings publish under the shared names in the shared units —
    /// `temperature` °C, `illuminance` lux — with no unit siblings and no
    /// second spelling.
    /// The temperature a sensor publishes is declared °C in its schema.
    #[test]
    fn every_temperature_is_declared_in_celsius() {
        let mut attrs = serde_json::Map::new();
        insert_motion_patch(
            &mut attrs,
            &json!({ "motion": { "motion": true, "motion_valid": true } }),
        );
        insert_temperature_patch(
            &mut attrs,
            &json!({ "temperature": { "temperature": 2234.0, "temperature_valid": true } }),
        );
        insert_light_level_patch(
            &mut attrs,
            &json!({ "light": { "light_level": 20001.0, "light_level_valid": true } }),
        );
        assert!(attrs.contains_key("temperature"));
        let s = crate::aux_schema::schema_for_state(&attrs);
        plugin_sdk_rs::conformance::check_temperatures(&s).assert_ok();
    }

    #[test]
    fn sensor_patches_use_the_shared_names() {
        let mut attrs = serde_json::Map::new();
        insert_temperature_patch(
            &mut attrs,
            &json!({ "temperature": { "temperature": 2234.0, "temperature_valid": true } }),
        );
        insert_light_level_patch(
            &mut attrs,
            &json!({ "light": { "light_level": 20001.0, "light_level_valid": false } }),
        );
        assert_eq!(
            attrs.get("temperature").and_then(Value::as_f64),
            Some(22.34)
        );
        assert_eq!(
            attrs.get("temperature_valid").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            attrs.get("illuminance").and_then(Value::as_f64),
            Some(100.0)
        );
        assert_eq!(
            attrs.get("illuminance_valid").and_then(Value::as_bool),
            Some(false)
        );
        for gone in [
            "temperature_c",
            "temperature_f",
            "temperature_unit",
            "illuminance_raw",
            "illuminance_lux",
            "illuminance_unit",
        ] {
            assert!(attrs.get(gone).is_none(), "{gone} is not published");
        }
    }

    /// The house's Office Motion sensor, on new ids: its temperature, light
    /// level and battery fold onto the motion resource's device. A second bridge on the same instance
    /// with the same layout gets devices of its own.
    #[test]
    fn compacts_onto_the_primary_by_new_id() {
        let target = |bridge: &str| crate::hue::models::BridgeTarget {
            name: bridge.into(),
            bridge_id: bridge.into(),
            host: "h".into(),
            app_key: None,
            verify_tls: false,
            allow_self_signed: false,
        };
        let aux = |t: &crate::hue::models::BridgeTarget, kind: &str, rid: &str| HueAuxDevice {
            bridge_id: t.bridge_id.clone(),
            area: None,
            owner_rid: "office-motion-device".to_string(),
            resource_type: kind.to_string(),
            resource_id: rid.to_string(),
            device_id: t.resource_device_id(rid),
            name: "Office Motion".to_string(),
            attributes: json!({}),
        };
        let motion_rid = "f8574a7d-4263-497e-95bb-373a302154a2";
        let mut published = HashSet::new();
        for bridge in ["001788FFFE6841B3", "ecb5fafffe0a1b2c"] {
            let t = target(bridge);
            let all = vec![
                aux(&t, "motion", motion_rid),
                aux(&t, "temperature", "5d0b6c2e-1111-4a5b-9c8d-0e1f2a3b4c5d"),
                aux(&t, "light_level", "7a1e3f40-2222-4b6c-8d9e-1f2a3b4c5d6e"),
                aux(&t, "device_power", "9c2f4a51-3333-4c7d-9e0f-2a3b4c5d6e7f"),
            ];
            let primary = build_primary_aux_owner_map(&all);
            for a in &all {
                let id = compact_publish_device_id(a, &primary, &HashMap::new());
                assert_eq!(id, t.resource_device_id(motion_rid), "{}", a.resource_type);
                published.insert(id);
            }
        }
        assert_eq!(
            published,
            HashSet::from([
                "hue.001788fffe6841b3_f8574a7d-4263-497e-95bb-373a302154a2".to_string(),
                "hue.ecb5fafffe0a1b2c_f8574a7d-4263-497e-95bb-373a302154a2".to_string(),
            ])
        );
    }

    /// A sensor out of the bridge's reach is offline; one with no status
    /// said, or connected, is there.
    #[test]
    fn a_remote_shows_its_latest_press_whatever_the_button_order() {
        let on =
            json!({ "button_event": "short_release", "button_updated": "2026-12-15T10:05:00Z" });
        let off = json!({ "button_event": "long_press", "button_updated": "2026-12-14T08:00:00Z", "battery_pct": 70 });
        let mut device = on.as_object().unwrap().clone();
        merge_facet(&mut device, off.as_object().unwrap());
        assert_eq!(
            device["button_event"], "short_release",
            "the older press loses"
        );
        assert_eq!(device["button_updated"], "2026-12-15T10:05:00Z");
        assert_eq!(device["battery_pct"], 70, "the rest still merges");

        let mut device = off.as_object().unwrap().clone();
        merge_facet(&mut device, on.as_object().unwrap());
        assert_eq!(
            device["button_event"], "short_release",
            "the newer press wins"
        );
    }

    #[test]
    fn a_sensor_is_there_unless_cut_off_or_wholly_switched_off() {
        let part = |kind: &str, attributes: Value| HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: kind.to_string(),
            resource_id: format!("rid-{kind}"),
            device_id: "dev".to_string(),
            name: "Sensor".to_string(),
            attributes,
        };
        let of = |parts: &[HueAuxDevice]| {
            let mut p = Presence::default();
            parts.iter().for_each(|a| p.add(a));
            p.available()
        };
        let link = |s: &str| part("zigbee_connectivity", json!({ "connectivity_status": s }));
        let motion = |on: bool| part("motion", json!({ "enabled": on }));
        let temp = |on: bool| part("temperature", json!({ "enabled": on }));
        assert!(of(&[link("connected"), motion(true), temp(true)]));
        assert!(
            !of(&[link("connectivity_issue"), motion(true)]),
            "out of reach"
        );
        assert!(
            of(&[link("connected"), motion(false), temp(true)]),
            "motion off only"
        );
        assert!(!of(&[motion(false), temp(false)]), "the whole sensor off");
        assert!(of(&[part("device_power", json!({ "battery_pct": 40 }))]));
    }

    /// A Hue automation's tick, a geofence or Matter chatter reads nothing
    /// again, even when added or removed; a room change still does.
    #[tokio::test]
    async fn events_of_nothing_published_ask_for_no_read() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        for event in [
            json!({ "type": "update", "data": [
                { "type": "behavior_instance", "id": "b1", "metadata": { "name": "Wake up" } },
                { "type": "geofence_client", "id": "g1" },
            ]}),
            json!({ "type": "add", "data": [{ "type": "behavior_instance", "id": "b2" }] }),
        ] {
            let outcome = apply_event_item(&publisher, &mut registry, "bridge-1", &event)
                .await
                .unwrap();
            assert!(
                matches!(outcome, EventApplyOutcome::Ignored { .. }),
                "{event}: {outcome:?}"
            );
        }
        let room = json!({ "type": "update", "data": [{ "type": "room", "id": "r1" }] });
        let outcome = apply_event_item(&publisher, &mut registry, "bridge-1", &room)
            .await
            .unwrap();
        assert!(matches!(outcome, EventApplyOutcome::NeedsRefresh { .. }));
    }

    #[test]
    fn compacts_temp_lux_battery_to_motion_device() {
        let motion = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: "motion".to_string(),
            resource_id: "rid-motion".to_string(),
            device_id: "motion-dev".to_string(),
            name: "Sensor".to_string(),
            attributes: json!({}),
        };
        let temp = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: "temperature".to_string(),
            resource_id: "rid-temp".to_string(),
            device_id: "temp-dev".to_string(),
            name: "Sensor".to_string(),
            attributes: json!({}),
        };

        let map = build_primary_aux_owner_map(&[motion.clone(), temp.clone()]);
        let light_map: HashMap<String, String> = HashMap::new();
        assert_eq!(
            compact_publish_device_id(&temp, &map, &light_map),
            "motion-dev"
        );
        assert_eq!(
            compact_publish_device_id(&motion, &map, &light_map),
            "motion-dev"
        );
    }

    #[test]
    fn compacts_zigbee_connectivity_to_owner_light_when_no_motion_device() {
        let zigbee = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-2".to_string(),
            resource_type: "zigbee_connectivity".to_string(),
            resource_id: "rid-zigbee".to_string(),
            device_id: "zigbee-dev".to_string(),
            name: "Light Owner".to_string(),
            attributes: json!({}),
        };

        let motion_map: HashMap<String, String> = HashMap::new();
        let mut light_map: HashMap<String, String> = HashMap::new();
        light_map.insert("owner-2".to_string(), "light-dev".to_string());

        assert_eq!(
            compact_publish_device_id(&zigbee, &motion_map, &light_map),
            "light-dev"
        );
    }

    #[test]
    fn compacts_grouped_sensor_resources_to_motion_device() {
        let grouped_motion = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: "grouped_motion".to_string(),
            resource_id: "rid-grouped-motion".to_string(),
            device_id: "grouped-motion-dev".to_string(),
            name: "Sensor".to_string(),
            attributes: json!({}),
        };
        let grouped_light = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: "grouped_light_level".to_string(),
            resource_id: "rid-grouped-light".to_string(),
            device_id: "grouped-light-dev".to_string(),
            name: "Sensor".to_string(),
            attributes: json!({}),
        };
        let motion = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: "motion".to_string(),
            resource_id: "rid-motion".to_string(),
            device_id: "motion-dev".to_string(),
            name: "Sensor".to_string(),
            attributes: json!({}),
        };

        let motion_map = build_primary_aux_owner_map(&[motion]);
        let light_map: HashMap<String, String> = HashMap::new();

        assert_eq!(
            compact_publish_device_id(&grouped_motion, &motion_map, &light_map),
            "motion-dev"
        );
        assert_eq!(
            compact_publish_device_id(&grouped_light, &motion_map, &light_map),
            "motion-dev"
        );
    }

    #[test]
    fn skips_standalone_grouped_sensor_devices_and_bridge_home_by_default() {
        let grouped_motion = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: "grouped_motion".to_string(),
            resource_id: "rid-grouped-motion".to_string(),
            device_id: "grouped-motion-dev".to_string(),
            name: "Grouped Sensor".to_string(),
            attributes: json!({}),
        };
        let bridge_home = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "bridge-owner".to_string(),
            resource_type: "bridge_home".to_string(),
            resource_id: "rid-bridge-home".to_string(),
            device_id: "bridge-home-dev".to_string(),
            name: "Bridge Home".to_string(),
            attributes: json!({}),
        };

        assert!(should_skip_aux_device(
            &grouped_motion,
            &grouped_motion.device_id,
            false,
            false
        ));
        assert!(should_skip_aux_device(
            &bridge_home,
            &bridge_home.device_id,
            false,
            false
        ));
        assert!(!should_skip_aux_device(
            &bridge_home,
            &bridge_home.device_id,
            true,
            true
        ));
    }

    #[test]
    fn compacts_remote_facets_to_button_owner_device() {
        let button = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-remote".to_string(),
            resource_type: "button".to_string(),
            resource_id: "rid-button".to_string(),
            device_id: "button-dev".to_string(),
            name: "Dial Switch".to_string(),
            attributes: json!({}),
        };
        let rotary = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-remote".to_string(),
            resource_type: "relative_rotary".to_string(),
            resource_id: "rid-rotary".to_string(),
            device_id: "rotary-dev".to_string(),
            name: "Dial Switch".to_string(),
            attributes: json!({}),
        };
        let battery = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-remote".to_string(),
            resource_type: "device_power".to_string(),
            resource_id: "rid-battery".to_string(),
            device_id: "battery-dev".to_string(),
            name: "Dial Switch".to_string(),
            attributes: json!({}),
        };

        let primary_map = build_primary_aux_owner_map(&[rotary.clone(), button.clone()]);
        let light_map: HashMap<String, String> = HashMap::new();

        assert_eq!(
            compact_publish_device_id(&button, &primary_map, &light_map),
            "button-dev"
        );
        assert_eq!(
            compact_publish_device_id(&rotary, &primary_map, &light_map),
            "button-dev"
        );
        assert_eq!(
            compact_publish_device_id(&battery, &primary_map, &light_map),
            "button-dev"
        );
    }

    #[test]
    fn skips_standalone_support_facets_without_owner_device() {
        let battery = HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-support".to_string(),
            resource_type: "device_power".to_string(),
            resource_id: "rid-battery".to_string(),
            device_id: "battery-dev".to_string(),
            name: "Battery".to_string(),
            attributes: json!({}),
        };

        assert!(should_skip_aux_device(
            &battery,
            &battery.device_id,
            false,
            false
        ));
    }

    #[test]
    fn publishes_grouped_lights_by_selector() {
        let kitchen = HueGroupedLight {
            bridge_id: "bridge-1".to_string(),
            resource_id: "group-kitchen".to_string(),
            device_id: "group-dev".to_string(),
            name: "Kitchen".to_string(),
            area: Some("kitchen".to_string()),
            group_kind: Some("room".to_string()),
            on: Some(true),
            brightness_pct: Some(50.0),
            owner_rid: None,
            light_ids: vec![],
            supports_color: false,
            supports_color_temp: false,
        };

        assert!(should_publish_grouped_light(
            &kitchen,
            false,
            &[String::from("Kitchen")],
            &[]
        ));
        assert!(should_publish_grouped_light(
            &kitchen,
            false,
            &[String::from("room:kitchen")],
            &[]
        ));
        assert!(!should_publish_grouped_light(
            &kitchen,
            true,
            &[],
            &[String::from("room:kitchen")]
        ));
    }

    #[test]
    fn a_colour_set_clears_the_white_it_replaced() {
        let to_colour = light_event_patch(&json!({
            "type": "light", "id": "l1",
            "color": { "xy": { "x": 0.6, "y": 0.3 } },
            "color_temperature": { "mirek": 366, "mirek_valid": false }
        }));
        assert!(to_colour.get("color_temp").is_none());
        assert_eq!(to_colour["_hc"]["remove"], json!(["color_temp"]));
        assert_eq!(to_colour["color_mode"], json!("color"));

        let to_white = light_event_patch(&json!({
            "type": "light", "id": "l1",
            "color_temperature": { "mirek": 366, "mirek_valid": true }
        }));
        assert_eq!(to_white["color_temp"], json!(2732));
        assert_eq!(to_white["color_mode"], json!("color_temp"));

        // An event that says nothing about colour leaves it alone.
        let dim = light_event_patch(&json!({
            "type": "light", "id": "l1", "dimming": { "brightness": 40.0 }
        }));
        assert!(!dim.contains_key("color_temp"));
    }

    #[tokio::test]
    async fn ignores_known_event_type_without_registered_device() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        let payload = json!({
            "data": [
                {
                    "type": "light",
                    "id": "unknown-light-rid",
                    "on": { "on": true }
                }
            ]
        });

        let outcome = apply_eventstream_update(&publisher, &mut registry, "bridge-1", &payload)
            .await
            .expect("eventstream update");

        assert_eq!(
            outcome,
            EventApplyOutcome::Ignored {
                reason: "recognized_no_patch_or_device".to_string()
            }
        );
    }

    #[tokio::test]
    async fn grouped_sensor_events_do_not_request_refresh() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        let payload = json!({
            "data": [
                {
                    "type": "grouped_motion",
                    "id": "unknown-grouped-motion-rid",
                    "motion": { "motion": true },
                    "temperature": { "temperature": 2210.0, "temperature_valid": true },
                    "light": { "light_level": 17000.0, "light_level_valid": true }
                },
                {
                    "type": "grouped_light_level",
                    "id": "unknown-grouped-light-rid",
                    "light": { "light_level": 17000.0, "light_level_valid": true }
                }
            ]
        });

        let outcome = apply_eventstream_update(&publisher, &mut registry, "bridge-1", &payload)
            .await
            .expect("eventstream update");

        assert_eq!(
            outcome,
            EventApplyOutcome::Ignored {
                reason: "recognized_no_patch_or_device".to_string()
            }
        );
    }

    /// A room renamed in the Hue app is registered again under its new name
    /// and area, as a light or a scene is. It kept the old one until the
    /// plugin restarted.
    #[test]
    fn a_renamed_room_is_registered_again() {
        let mut registry = HueRegistry::default();
        let mut group = crate::hue::models::HueGroupedLight::sample();
        assert!(group_registration_due(&mut registry, &group), "first seen");
        assert!(!group_registration_due(&mut registry, &group), "unchanged");
        group.name = "Lounge".into();
        group.area = Some("lounge".into());
        assert!(group_registration_due(&mut registry, &group), "renamed");
        assert!(!group_registration_due(&mut registry, &group), "said once");
    }

    /// A sensor renamed or moved to another room in the Hue app is registered
    /// again. A facet compacted onto a light never speaks for the light.
    #[test]
    fn a_renamed_sensor_is_registered_again_but_never_renames_a_light() {
        let mut registry = HueRegistry::default();
        let sensor = "hue.b1_m1";
        assert!(!aux_renamed(
            &mut registry,
            sensor,
            "Hall sensor",
            Some("hall")
        ));
        assert!(!aux_renamed(
            &mut registry,
            sensor,
            "Hall sensor",
            Some("hall")
        ));
        assert!(aux_renamed(
            &mut registry,
            sensor,
            "Hall sensor",
            Some("landing")
        ));
        assert!(aux_renamed(
            &mut registry,
            sensor,
            "Landing sensor",
            Some("landing")
        ));
        assert!(!aux_renamed(
            &mut registry,
            sensor,
            "Landing sensor",
            Some("landing")
        ));

        let light = crate::hue::models::HueLight::sample();
        registry.ensure_light(&light);
        registry.renamed(&light.device_id, &light.name, light.area.as_deref());
        assert!(!aux_renamed(
            &mut registry,
            &light.device_id,
            "Battery",
            None
        ));
        assert!(
            !registry.renamed(&light.device_id, &light.name, light.area.as_deref()),
            "the light's own name is left as it was"
        );
    }

    /// A room is the same room by either spelling of its name.
    #[test]
    fn a_room_selector_matches_squeezed_or_not() {
        let mut group = HueGroupedLight::sample();
        group.name = "Mom & Dad".to_string();
        group.group_kind = Some("room".to_string());
        for s in ["room:mom_dad", "room:mom___dad", "mom_dad", "Mom & Dad"] {
            assert!(grouped_light_matches_selector(&group, s), "{s}");
        }
        assert!(!grouped_light_matches_selector(&group, "room:mom"));
        assert!(!grouped_light_matches_selector(&group, "zone:mom_dad"));
        let mut zone = HueGroupedLight::sample();
        zone.name = "Room Kitchen".to_string();
        zone.group_kind = Some("zone".to_string());
        assert!(!grouped_light_matches_selector(&zone, "room:kitchen"));
    }

    /// A sensor the bridge hears but cannot send to still sends its readings.
    #[test]
    fn a_sensor_heard_one_way_is_there() {
        assert!(sensor_heard("connected"));
        assert!(sensor_heard("unidirectional_incoming"));
        assert!(!sensor_heard("connectivity_issue"));
        assert!(!sensor_heard("disconnected"));
    }

    /// A battery lamp's battery goes in its full state, by the lamp's id.
    #[test]
    fn a_lamps_battery_is_part_of_its_state() {
        let power = HueAuxDevice {
            bridge_id: "b1".to_string(),
            area: None,
            owner_rid: "dev-lamp".to_string(),
            resource_type: "device_power".to_string(),
            resource_id: "p1".to_string(),
            device_id: "hue.b1_p1".to_string(),
            name: "Go".to_string(),
            attributes: json!({ "battery_pct": 80, "battery_state": "normal" }),
        };
        let owners = HashMap::from([("dev-lamp".to_string(), "hue.b1_l1".to_string())]);
        let facets = lamp_facets(&[power], &HashMap::new(), &owners);
        let lamp = &facets["hue.b1_l1"];
        assert_eq!(lamp["battery_pct"], 80);
        assert!(!lamp.contains_key("resource_type"), "metadata stripped");
    }

    /// A device with a sensor and a lamp: its battery is the sensor's.
    #[test]
    fn a_battery_beside_a_sensor_stays_the_sensors() {
        let power = HueAuxDevice {
            bridge_id: "b1".to_string(),
            area: None,
            owner_rid: "dev-both".to_string(),
            resource_type: "device_power".to_string(),
            resource_id: "p1".to_string(),
            device_id: "hue.b1_p1".to_string(),
            name: "Both".to_string(),
            attributes: json!({ "battery_pct": 80 }),
        };
        let primary = HashMap::from([("dev-both".to_string(), "hue.b1_m1".to_string())]);
        let lamps = HashMap::from([("dev-both".to_string(), "hue.b1_l1".to_string())]);
        assert!(lamp_facets(&[power], &primary, &lamps).is_empty());
    }

    /// A plain colour on a gradient strip ends the gradient: its points go,
    /// in the same removal as a white that went.
    #[test]
    fn a_plain_colour_ends_a_gradient() {
        let patch = light_event_patch(&json!({
            "type": "light", "id": "l1",
            "color": { "xy": { "x": 0.3, "y": 0.3 } },
            "color_temperature": { "mirek": null, "mirek_valid": false },
            "gradient": { "points": [] }
        }));
        assert_eq!(
            patch["_hc"]["remove"],
            json!(["color_temp", "gradient_points"])
        );
        assert_eq!(patch["color_mode"], "color");
        assert!(!patch.contains_key("gradient_points"));
    }

    /// A type it can't patch asks for a read even beside ones it ignores.
    #[tokio::test]
    async fn something_unknown_beside_ignored_types_still_reads() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        let payload = json!({ "data": [
            { "type": "behavior_instance", "id": "b1" },
            { "type": "mystery_resource", "id": "m1" }
        ] });
        let outcome = apply_eventstream_update(&publisher, &mut registry, "b1", &payload)
            .await
            .unwrap();
        assert!(
            matches!(outcome, EventApplyOutcome::NeedsRefresh { .. }),
            "{outcome:?}"
        );
    }

    /// An event for a device said offline is not said: any state would put
    /// it back online. The test publisher has no broker, so saying it would
    /// fail.
    #[tokio::test]
    async fn nothing_is_said_for_a_device_said_offline() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        registry.set_reachable("hue.b1_l", false);
        assert!(say_partial(
            &publisher,
            &mut registry,
            "hue.b1_l",
            &json!({ "temperature": 20 })
        )
        .await
        .is_ok());
        registry.forget_reachability("hue.b1");
        assert!(
            !registry.is_unreachable("hue.b1_l"),
            "a good read starts again"
        );
    }

    /// A lamp the bridge cannot reach still gets light events when its room
    /// is commanded. Said, they put it back online; they are left unsaid
    /// until it is back.
    #[tokio::test]
    async fn an_unreachable_lamps_light_events_are_not_said() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        let light = crate::hue::models::HueLight::sample();
        registry.ensure_light(&light);
        let payload = json!({ "data": [ { "type": "light", "id": "l1", "on": { "on": true } } ] });

        registry.set_reachable(&light.device_id, false);
        let outcome = apply_eventstream_update(&publisher, &mut registry, "b1", &payload)
            .await
            .unwrap();
        assert!(
            matches!(outcome, EventApplyOutcome::Ignored { .. }),
            "{outcome:?}"
        );

        // Back, it is said again (the test publisher has no broker, so
        // saying it is what fails).
        registry.set_reachable(&light.device_id, true);
        let said = apply_eventstream_update(&publisher, &mut registry, "b1", &payload).await;
        assert!(said.is_err(), "it tried to say it");
    }

    /// The bridge sends several events in one message. A lamp deleted (or a
    /// scene added, or a room renamed) next to a light's update still needs
    /// the bridge read: the light's patch being applied used to swallow the
    /// refresh, and the change waited for the next resync.
    #[tokio::test]
    async fn a_refresh_asked_for_in_a_batch_is_not_lost_to_an_applied_event() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        registry.ensure_light(&crate::hue::models::HueLight::sample());
        let payload = json!([
            { "type": "update", "data": [ { "type": "light", "id": "l1" } ] },
            { "type": "delete", "data": [ { "type": "light", "id": "l2" } ] }
        ]);

        let outcome = apply_eventstream_update(&publisher, &mut registry, "b1", &payload)
            .await
            .expect("eventstream update");

        assert_eq!(
            outcome,
            EventApplyOutcome::NeedsRefresh {
                reason: "resource_delete".to_string()
            }
        );
    }

    #[tokio::test]
    async fn requests_refresh_for_unknown_event_type() {
        let publisher = dummy_publisher();
        let mut registry = HueRegistry::default();
        let payload = json!({
            "data": [
                {
                    "type": "mystery_resource",
                    "id": "mystery-1"
                }
            ]
        });

        let outcome = apply_eventstream_update(&publisher, &mut registry, "bridge-1", &payload)
            .await
            .expect("eventstream update");

        assert_eq!(
            outcome,
            EventApplyOutcome::NeedsRefresh {
                reason: "unknown_resource_type:mystery_resource".to_string()
            }
        );
    }
}
