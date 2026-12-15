use serde_json::{json, Value};
use std::collections::HashMap;

use plugin_sdk_rs::device_actions::{with_actions, Action, Param};
use plugin_sdk_rs::types::schema::{
    AttributeCategory, AttributeKind, AttributeOption, AttributeSchema, BoolStates, DeviceSchema,
    StateLabel,
};

use crate::hue::models::{BridgeTarget, HueAuxDevice, HueGroupedLight, HueLight, HueScene};
use crate::hue::resources::{white_swatch, xy_to_hex};
use crate::hue::scene_lights::SceneLight;

pub fn bridge_state(target: &BridgeTarget, online: bool, summary: Value) -> Value {
    let integration_state = summary
        .get("integration_state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let pairing_status = match integration_state {
        "connected" => "paired",
        "auth_required" => "unpaired",
        "unreachable" => "unreachable",
        _ => "unknown",
    };
    json!({
        "bridge_id": target.bridge_id,
        "host": target.host,
        "name": target.name,
        "online": online,
        "integration_state": integration_state,
        "pairing_status": pairing_status,
        "kind": "hue_bridge",
        "summary": summary,
    })
}

pub fn command_result_patch(
    operation: &str,
    success: bool,
    error: Option<&str>,
    error_code: Option<&str>,
) -> Value {
    let mut patch = json!({
        "last_command": operation,
        "last_command_success": success,
    });

    if let Some(err) = error {
        patch["last_command_error"] = json!(err);
    } else {
        patch["last_command_error"] = Value::Null;
    }

    if let Some(code) = error_code {
        patch["last_command_error_code"] = json!(code);
    } else {
        patch["last_command_error_code"] = Value::Null;
    }

    patch
}

pub fn command_result_patch_with_metrics(
    operation: &str,
    success: bool,
    error: Option<&str>,
    error_code: Option<&str>,
    latency_ms: u128,
    retry_count: u32,
) -> Value {
    let mut patch = command_result_patch(operation, success, error, error_code);
    patch["last_command_latency_ms"] = json!(latency_ms);
    patch["last_command_retry_count"] = json!(retry_count);
    patch
}

/// All fields needed to build a `plugin_command_result` event payload.
pub struct CommandResult<'a> {
    pub plugin_id: &'a str,
    pub device_id: &'a str,
    pub operation: &'a str,
    pub success: bool,
    pub error: Option<&'a str>,
    pub error_code: Option<&'a str>,
    pub latency_ms: u128,
    pub retry_count: u32,
}

pub fn command_result_event(r: CommandResult) -> Value {
    let mut payload = json!({
        "plugin_id": r.plugin_id,
        "device_id": r.device_id,
        "operation": r.operation,
        "success": r.success,
        "latency_ms": r.latency_ms,
        "retry_count": r.retry_count,
    });
    if let Some(err) = r.error {
        payload["error"] = json!(err);
    }
    if let Some(code) = r.error_code {
        payload["error_code"] = json!(code);
    }
    payload
}

pub fn bridge_pairing_event(
    plugin_id: &str,
    device_id: &str,
    bridge_id: &str,
    phase: &str,
    success: Option<bool>,
    error: Option<&str>,
) -> Value {
    let mut payload = json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "bridge_id": bridge_id,
        "phase": phase,
    });

    if let Some(v) = success {
        payload["success"] = json!(v);
    }
    if let Some(v) = error {
        payload["error"] = json!(v);
    }

    payload
}

pub fn scene_activated_event(
    plugin_id: &str,
    device_id: &str,
    scene_id: &str,
    source: &str,
) -> Value {
    json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "scene_id": scene_id,
        "source": source,
    })
}

pub fn group_action_event(plugin_id: &str, device_id: &str, group_id: &str, source: &str) -> Value {
    json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "group_id": group_id,
        "source": source,
    })
}

pub fn entertainment_action_event(
    plugin_id: &str,
    device_id: &str,
    config_id: &str,
    active: bool,
    source: &str,
) -> Value {
    json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "config_id": config_id,
        "active": active,
        "action": if active { "start" } else { "stop" },
        "source": source,
    })
}

pub fn entertainment_status_changed_event(
    plugin_id: &str,
    device_id: &str,
    config_id: &str,
    active: Option<bool>,
    status: Option<&str>,
    config_type: Option<&str>,
    source: &str,
) -> Value {
    let mut payload = json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "config_id": config_id,
        "source": source,
    });

    if let Some(v) = active {
        payload["active"] = json!(v);
    }
    if let Some(v) = status {
        payload["status"] = json!(v);
    }
    if let Some(v) = config_type {
        payload["entertainment_type"] = json!(v);
    }

    payload
}

pub fn button_event(
    plugin_id: &str,
    device_id: &str,
    bridge_id: &str,
    resource_id: &str,
    event: &str,
) -> Value {
    json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "bridge_id": bridge_id,
        "resource_id": resource_id,
        "event": event,
    })
}

pub fn rotary_event(
    plugin_id: &str,
    device_id: &str,
    bridge_id: &str,
    resource_id: &str,
    action: Option<&str>,
    direction: Option<&str>,
    steps: Option<i64>,
) -> Value {
    let mut payload = json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "bridge_id": bridge_id,
        "resource_id": resource_id,
    });
    if let Some(v) = action {
        payload["action"] = json!(v);
    }
    if let Some(v) = direction {
        payload["direction"] = json!(v);
    }
    if let Some(v) = steps {
        payload["steps"] = json!(v);
    }
    payload
}

pub fn light_state(light: &HueLight) -> Value {
    let mut state = json!({
        "kind": "hue_light",
        "bridge_id": light.bridge_id,
        "resource_id": light.resource_id,
        "on": light.on,
        "supports_dimming": light.supports_dimming,
        "supports_color_xy": light.supports_color_xy,
        "supports_gradient": light.supports_gradient,
        "supports_identify": light.supports_identify,
    });

    if let Some(brightness) = light.brightness_pct {
        state["brightness_pct"] = json!(published_brightness(brightness));
    }
    if let Some(kelvin) = light
        .color_temp_mirek
        .and_then(|m| kelvin_from_event_mirek(u64::from(m)))
    {
        state["color_temp"] = json!(kelvin);
    }
    if let Some((x, y)) = light.color_xy {
        state["color_xy"] = json!({ "x": x, "y": y });
    }
    if let Some(effect) = &light.effect {
        state["effect"] = json!(effect);
    }
    if !light.effect_values.is_empty() {
        state["effect_values"] = json!(light.effect_values);
    }
    // The flashes it can do, beside its effects: the step editor offers
    // only these (the signal action declares the same).
    if !light.signal_values.is_empty() {
        state["signal_values"] = json!(light.signal_values);
    }
    if let Some(status) = &light.dynamic_status {
        state["dynamic_status"] = json!(status);
    }
    if let Some(speed) = light.dynamic_speed {
        state["dynamic_speed"] = json!(speed);
    }
    // Fewer than a gradient takes is no gradient: the event path removes it,
    // so the read must not put it back.
    if light.gradient_points.len() >= crate::hue::api::MIN_GRADIENT_POINTS {
        let points = light
            .gradient_points
            .iter()
            .map(|(x, y)| json!({ "x": x, "y": y }))
            .collect::<Vec<_>>();
        state["gradient_points"] = Value::Array(points);
    }
    // Mirek runs backwards to Kelvin, so the smallest mirek is the
    // *largest* Kelvin. Getting this pair the obvious way round would hand
    // every warmth control an inverted scale.
    if let Some(min) = light.mirek_min.filter(|m| *m > 0) {
        state["color_temp_max"] = json!(kelvin_from_mirek(min));
    }
    if let Some(max) = light.mirek_max.filter(|m| *m > 0) {
        state["color_temp_min"] = json!(kelvin_from_mirek(max));
    }
    if light.gradient_points_capable > 0 {
        state["gradient_points_capable"] = json!(light.gradient_points_capable);
    }
    state["supports_color_temp"] = json!(light.supports_color_temp);
    // Which of its colours is showing: a light keeps reporting its last xy
    // and its last white both, and a screen should not have to guess.
    let mode = if light.gradient_points.len() > 1 {
        Some("gradient")
    } else if light.color_temp_mirek.is_some() {
        Some("color_temp")
    } else if light.color_xy.is_some() {
        Some("color")
    } else {
        None
    };
    if let Some(m) = mode {
        state["color_mode"] = json!(m);
    }
    for (k, v) in [
        ("model_id", &light.model_id),
        ("product_name", &light.product_name),
        ("archetype", &light.archetype),
        ("sw_version", &light.software_version),
        ("update_state", &light.update_state),
        ("room_rid", &light.room_rid),
        ("room_name", &light.room_name),
    ] {
        if let Some(v) = v {
            state[k] = json!(v);
        }
    }

    state
}

/// "candle" → "Candle", "no_effect" → "None".
pub fn effect_label(effect: &str) -> String {
    if effect == "no_effect" {
        return "None".into();
    }
    let mut out = effect.replace('_', " ");
    if let Some(first) = out.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    out
}

/// What one light can be told, declared from what it can do: a white-only
/// bulb is offered no colour, and its warmth runs over its own range, not
/// every Hue light's.
pub fn light_schema(light: &HueLight) -> DeviceSchema {
    let mut attrs = HashMap::new();
    attrs.insert(
        "on".into(),
        AttributeSchema {
            kind: AttributeKind::Bool,
            writable: true,
            display_name: Some("Power".into()),
            states: Some(BoolStates {
                when_true: StateLabel::verbed("on", "turns on"),
                when_false: StateLabel::verbed("off", "turns off"),
            }),
            ..Default::default()
        },
    );
    if light.supports_dimming {
        attrs.insert(
            "brightness_pct".into(),
            AttributeSchema {
                kind: AttributeKind::Float,
                writable: true,
                display_name: Some("Brightness".into()),
                unit: Some("%".into()),
                // 0 is off, as the capabilities and the command say.
                min: Some(0.0),
                max: Some(100.0),
                step: Some(1.0),
                ..Default::default()
            },
        );
    }
    if light.supports_color_temp {
        attrs.insert(
            "color_temp".into(),
            AttributeSchema {
                kind: AttributeKind::ColorTemp,
                writable: true,
                display_name: Some("Colour Temperature".into()),
                unit: Some("K".into()),
                min: Some(f64::from(kelvin_from_mirek(
                    light.mirek_max.filter(|m| *m > 0).unwrap_or(500),
                ))),
                max: Some(f64::from(kelvin_from_mirek(
                    light.mirek_min.filter(|m| *m > 0).unwrap_or(153),
                ))),
                step: Some(100.0),
                ..Default::default()
            },
        );
    }
    if light.supports_color_xy {
        attrs.insert(
            "color_xy".into(),
            AttributeSchema {
                kind: AttributeKind::ColorXy,
                writable: true,
                display_name: Some("Colour".into()),
                ..Default::default()
            },
        );
    }
    if !light.effect_values.is_empty() {
        attrs.insert(
            "effect".into(),
            AttributeSchema {
                kind: AttributeKind::Enum,
                writable: true,
                display_name: Some("Effect".into()),
                options: Some(
                    light
                        .effect_values
                        .iter()
                        .map(|e| AttributeOption::new(e.clone()).labelled(effect_label(e)))
                        .collect(),
                ),
                ..Default::default()
            },
        );
        attrs.insert(
            "dynamic_speed".into(),
            AttributeSchema {
                kind: AttributeKind::Float,
                writable: true,
                display_name: Some("Effect speed".into()),
                min: Some(0.0),
                max: Some(1.0),
                step: Some(0.05),
                ..Default::default()
            },
        );
    }
    if light.supports_gradient {
        attrs.insert(
            "gradient_points".into(),
            AttributeSchema {
                kind: AttributeKind::Json,
                writable: true,
                display_name: Some("Gradient".into()),
                ..Default::default()
            },
        );
    }
    let diagnostic = |display: &str| AttributeSchema {
        kind: AttributeKind::String,
        display_name: Some(display.into()),
        category: Some(AttributeCategory::Diagnostic),
        ..Default::default()
    };
    attrs.insert("model_id".into(), diagnostic("Model"));
    attrs.insert("product_name".into(), diagnostic("Product"));
    attrs.insert("sw_version".into(), diagnostic("Software"));
    attrs.insert("update_state".into(), diagnostic("Software update"));
    insert_showing_attrs(&mut attrs);
    DeviceSchema {
        attributes: attrs,
        ..Default::default()
    }
}

/// `scene` and `scene_name`: the scene a light or room shows now. Declared
/// rather than left to the published values, which are absent whenever no
/// scene matches.
fn insert_showing_attrs(attrs: &mut HashMap<String, AttributeSchema>) {
    attrs.insert(
        "scene".into(),
        AttributeSchema {
            kind: AttributeKind::String,
            display_name: Some("Scene".into()),
            ..Default::default()
        },
    );
    attrs.insert(
        "scene_name".into(),
        AttributeSchema {
            kind: AttributeKind::String,
            display_name: Some("Scene name".into()),
            ..Default::default()
        },
    );
}

/// `{"action": "apply_scene", "scene_id": …}`: this light's part of a scene
/// and nothing else, the rest of the room left as it is.
fn apply_scene_action() -> Action {
    Action::new("apply_scene")
        .label("Show its part of a scene")
        .category("Scenes")
        .icon("scene")
        .description("Sets this light as the scene would, leaving the other lights alone.")
        .param(Param::device_ref("scene_id").label("Scene").required())
        .param(
            Param::int("transition_ms")
                .label("Fade over")
                .unit("ms")
                .range(0.0, 6_000_000.0),
        )
        .sentence("set {device} as in the scene {scene_id}")
}

/// A scene's `lights`: each light's part, by its device id. A part whose
/// light has no device id (none could be made; `ids::device_id` has said
/// why in the log) is left out: an entry naming device `""` points nowhere
/// and a screen or rule reading it would act on nothing.
pub fn scene_light_entries(lights: &[SceneLight]) -> Vec<Value> {
    lights
        .iter()
        .filter(|l| !l.device_id.is_empty())
        .map(scene_light_entry)
        .collect()
}

/// One light's part of a scene, in the light's own attribute names.
pub fn scene_light_entry(l: &SceneLight) -> Value {
    let mut e = json!({ "device_id": l.device_id });
    if let Some(on) = l.on {
        e["on"] = json!(on);
    }
    if let Some(b) = l.brightness_pct {
        e["brightness_pct"] = json!(published_brightness(b));
    }
    let bri = l.brightness_pct.unwrap_or(100.0);
    if let Some(k) = l.mirek.and_then(|m| kelvin_from_event_mirek(u64::from(m))) {
        e["color_temp"] = json!(k);
    }
    if let Some((x, y)) = l.xy {
        e["color_xy"] = json!({ "x": x, "y": y });
    }
    if l.gradient.len() > 1 {
        e["gradient_points"] = json!(l
            .gradient
            .iter()
            .map(|(x, y)| json!({ "x": x, "y": y }))
            .collect::<Vec<_>>());
    }
    if let Some(effect) = &l.effect {
        e["effect"] = json!(effect);
    }
    // A swatch for a screen, the way the scene's palette is drawn.
    let hex = if l.on == Some(false) {
        None
    } else if let Some(m) = l.mirek {
        Some(white_swatch(f64::from(m)))
    } else if let Some((x, y)) = l.gradient.first().copied().or(l.xy) {
        Some(xy_to_hex(x, y, bri))
    } else if l.brightness_pct.is_some() {
        Some(white_swatch(366.0))
    } else {
        None
    };
    if let Some(hex) = hex {
        e["color_hex"] = json!(hex);
    }
    e
}

/// A light's declared actions, beside its attributes.
pub fn light_actions(light: &HueLight) -> Vec<Action> {
    let mut out = Vec::new();
    if light.supports_identify {
        out.push(
            Action::new("identify")
                .label("Flash it to find it")
                .category("Light")
                .icon("search")
                .sentence("flash {device} to find it"),
        );
    }
    out.push(
        Action::new("breathe")
            .label("Pulse once")
            .category("Light")
            .icon("light")
            .sentence("pulse {device} once"),
    );
    if light.supports_dimming {
        out.push(brightness_step_action());
    }
    if let Some(signal) = signal_action(&light.signal_values) {
        out.push(signal);
    }
    out.push(apply_scene_action());
    out
}

/// Brighter or dimmer by an amount (`dimming_delta`). An action, not an
/// attribute: nothing reports a step back, so it has no value to show.
/// `{"brightness_step": n}` on its own is still taken.
fn brightness_step_action() -> Action {
    Action::new("brightness_step")
        .label("Brighter or dimmer")
        .category("Light")
        .icon("light")
        .description("Changes the brightness by this much; less than zero is dimmer.")
        .param(
            Param::float("brightness_step")
                .label("By")
                .unit("%")
                .range(-100.0, 100.0)
                .step(1.0)
                .required(),
        )
        .sentence("change the brightness of {device} by {brightness_step}")
}

/// The kinds of flash `signal` can ask for, in the order they are offered.
const SIGNAL_KINDS: [(&str, &str); 3] = [
    ("on_off", "Blink"),
    ("on_off_color", "Blink in a colour"),
    ("alternating", "Alternate two colours"),
];

/// `signal`, offering only the kinds in `supported` (a light's own
/// `signal_values`); `None` when it supports none of them. A colour kind
/// brings its colours: `color` for both, `second_color` for `alternating`.
/// The parser also takes them as `colors`, a list of `{x, y}`; the action
/// schema has no list kind to declare that with.
fn signal_action<S: AsRef<str>>(supported: &[S]) -> Option<Action> {
    let kinds: Vec<(&str, &str)> = SIGNAL_KINDS
        .into_iter()
        .filter(|(k, _)| supported.iter().any(|s| s.as_ref() == *k))
        .collect();
    if kinds.is_empty() {
        return None;
    }
    let has = |k: &str| kinds.iter().any(|(v, _)| *v == k);
    let colours = has("on_off_color") || has("alternating");
    let two = has("alternating");
    let mut action = Action::new("signal")
        .label("Flash, then put it back")
        .category("Light")
        .icon("alert")
        .description("Blinks for a while, then returns to how it was.")
        .param(
            Param::enum_("kind")
                .label("How")
                .labelled_options(kinds.clone()),
        )
        .param(
            Param::duration("duration_secs")
                .label("For")
                .unit("s")
                .range(1.0, 65_534.0)
                .default(5),
        );
    if colours {
        action = action.param(Param::color_xy("color").label("Colour"));
    }
    if two {
        action = action.param(Param::color_xy("second_color").label("Second colour"));
    }
    Some(action.sentence("flash {device}"))
}

/// What a room or zone can flash: it reports no `signal_values` of its own.
fn group_signal_action() -> Action {
    signal_action(&SIGNAL_KINDS.map(|(k, _)| k)).expect("every kind is offered")
}

/// Kelvin from mirek — the reciprocal megakelvin Hue speaks in.
///
/// homeCore's own vocabulary for colour temperature is Kelvin: the device
/// schema advertises `color_temp` in K, and the warmth control paints a
/// blue-to-amber scale that only means anything the Kelvin way round. Mirek
/// stops at this boundary, which is where the bridge's units belong.
pub fn kelvin_from_mirek(mirek: u16) -> u32 {
    if mirek == 0 {
        return 0;
    }
    (1_000_000f64 / f64::from(mirek)).round() as u32
}

/// Kelvin from a mirek the bridge reported, or `None` when it is outside the
/// range Hue defines (153–500) — garbage is ignored, not published as a
/// temperature.
pub fn kelvin_from_event_mirek(mirek: u64) -> Option<u32> {
    (153..=500)
        .contains(&mirek)
        .then(|| kelvin_from_mirek(mirek as u16))
}

/// `brightness_pct` as published. Hue reports the level it holds even when
/// off, and its dimmest steps sit below 1 %; a level above zero shows as at
/// least 1 %, so a light that is on never reads as 0 % (off). Two decimals.
pub fn published_brightness(pct: f64) -> f64 {
    if !pct.is_finite() || pct <= 0.0 {
        return 0.0;
    }
    ((pct.min(100.0) * 100.0).round() / 100.0).max(1.0)
}

/// What kind of device a set of retired names belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredKind {
    Light,
    Sensor,
}

/// The names this plugin once published and no longer does, as a partial that
/// removes them from homeCore's stored state, which otherwise keeps a dropped
/// name forever with its last value. Rooms, zones and scenes retired nothing.
pub fn retired_state(kind: RetiredKind) -> Value {
    let names: &[&str] = match kind {
        RetiredKind::Light => &[
            "color_temp_mirek",
            "color_temp_mirek_min",
            "color_temp_mirek_max",
        ],
        RetiredKind::Sensor => &[
            "temperature_c",
            "temperature_f",
            "temperature_unit",
            "illuminance_lux",
            "illuminance_raw",
            "illuminance_unit",
            "contact_state",
        ],
    };
    plugin_sdk_rs::removal_patch(names.iter().copied())
}

/// Mirek from Kelvin, clamped to the range every Hue light accepts.
pub fn mirek_from_kelvin(kelvin: f64) -> u16 {
    if kelvin.is_nan() || kelvin <= 0.0 {
        return 500;
    }
    ((1_000_000f64 / kelvin).round() as i64).clamp(153, 500) as u16
}

pub fn light_capabilities(light: &HueLight) -> Value {
    let mut caps = serde_json::Map::new();
    caps.insert("on".to_string(), json!({ "type": "boolean" }));

    if light.supports_dimming {
        caps.insert(
            "brightness_pct".to_string(),
            json!({ "type": "number", "minimum": 0.0, "maximum": 100.0 }),
        );
        caps.insert(
            "brightness_step".to_string(),
            json!({ "type": "number", "minimum": -100.0, "maximum": 100.0 }),
        );
    }
    // How long a change takes, as rooms say it.
    caps.insert(
        "transition_ms".to_string(),
        json!({ "type": "integer", "minimum": 0 }),
    );

    if light.supports_color_temp {
        let max_k = kelvin_from_mirek(light.mirek_min.filter(|m| *m > 0).unwrap_or(153));
        let min_k = kelvin_from_mirek(light.mirek_max.filter(|m| *m > 0).unwrap_or(500));
        caps.insert(
            "color_temp".to_string(),
            json!({ "type": "integer", "minimum": min_k, "maximum": max_k, "unit": "K" }),
        );
    }

    if light.supports_color_xy {
        caps.insert(
            "color_xy".to_string(),
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                    "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 }
                }
            }),
        );
    }

    if !light.effect_values.is_empty() {
        caps.insert(
            "effect".to_string(),
            json!({ "type": "string", "enum": light.effect_values }),
        );
    }

    if light.dynamic_status.is_some() || light.dynamic_speed.is_some() {
        caps.insert(
            "dynamic_speed".to_string(),
            json!({ "type": "number", "minimum": 0.0, "maximum": 1.0 }),
        );
    }

    if light.supports_gradient {
        caps.insert(
            "gradient_points".to_string(),
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 }
                    }
                }
            }),
        );
    }

    if light.supports_identify {
        // A blink to find it: only `true` does anything.
        caps.insert(
            "identify".to_string(),
            json!({ "type": "boolean", "enum": [true] }),
        );
    }

    Value::Object(caps)
}

pub fn grouped_light_state(group: &HueGroupedLight) -> Value {
    let mut state = json!({
        "kind": "hue_grouped_light",
        "bridge_id": group.bridge_id,
        "resource_id": group.resource_id,
    });

    if let Some(area) = &group.area {
        state["area"] = json!(area);
    }
    if let Some(kind) = &group.group_kind {
        state["group_kind"] = json!(kind);
    }

    if let Some(on) = group.on {
        state["on"] = json!(on);
    }
    if let Some(brightness) = group.brightness_pct {
        state["brightness_pct"] = json!(published_brightness(brightness));
    }
    if let Some(rid) = &group.owner_rid {
        state["group_rid"] = json!(rid);
    }
    state["light_ids"] = json!(group.light_ids);
    state["supports_color_xy"] = json!(group.supports_color);
    state["supports_color_temp"] = json!(group.supports_color_temp);

    state
}

/// A room or zone: everything its lights share.
pub fn group_schema(group: &HueGroupedLight) -> Value {
    let mut attrs = HashMap::new();
    attrs.insert(
        "on".into(),
        AttributeSchema {
            kind: AttributeKind::Bool,
            writable: true,
            display_name: Some("Power".into()),
            states: Some(BoolStates {
                when_true: StateLabel::verbed("on", "turns on"),
                when_false: StateLabel::verbed("off", "turns off"),
            }),
            ..Default::default()
        },
    );
    attrs.insert(
        "brightness_pct".into(),
        AttributeSchema {
            kind: AttributeKind::Float,
            writable: true,
            display_name: Some("Brightness".into()),
            unit: Some("%".into()),
            min: Some(1.0),
            max: Some(100.0),
            step: Some(1.0),
            ..Default::default()
        },
    );
    // Colour and white are writable on a room (the bridge passes them to its
    // lights) but a grouped_light reports neither, so neither is declared:
    // a declared attribute that never arrives is a control that reads
    // nothing. `supports_color_xy` / `supports_color_temp` say what a
    // write would reach.
    insert_showing_attrs(&mut attrs);
    let filled = crate::aux_schema::with_published(
        DeviceSchema {
            attributes: attrs,
            ..Default::default()
        },
        &grouped_light_state(group),
    );
    with_actions(
        &filled,
        vec![
            Action::new("breathe")
                .label("Pulse once")
                .category("Light")
                .icon("light")
                .sentence("pulse {device} once"),
            brightness_step_action(),
            group_signal_action(),
            group_activate_action(),
            Action::new("save_scene")
                .label("Save how it is now as a scene")
                .category("Scenes")
                .param(Param::string("name").label("Its name").required())
                .sentence("save {device} as the scene {name}"),
        ],
    )
}

pub fn grouped_light_capabilities() -> Value {
    json!({
        "on": { "type": "boolean" },
        "brightness_pct": { "type": "number", "minimum": 0.0, "maximum": 100.0 },
        "brightness_step": { "type": "number", "minimum": -100.0, "maximum": 100.0 },
        "transition_ms": { "type": "integer", "minimum": 0 }
    })
}

pub fn scene_state(scene: &HueScene) -> Value {
    let mut state = json!({
        "kind": "hue_scene",
        "bridge_id": scene.bridge_id,
        "resource_id": scene.resource_id,
        "name": scene.name,
    });

    if let Some(group_rid) = &scene.group_rid {
        state["group_rid"] = json!(group_rid);
    }
    if let Some(group_name) = &scene.group_name {
        state["group_name"] = json!(group_name);
    }
    if let Some(area) = &scene.area {
        state["area"] = json!(area);
    }
    if let Some(kind) = &scene.group_kind {
        state["group_kind"] = json!(kind);
    }
    if let Some(active) = scene.active {
        state["active"] = json!(active);
    }
    if let Some(status) = &scene.status {
        state["status"] = json!(status);
    }
    state["palette"] = json!(scene.palette);
    if scene.smart {
        state["smart"] = json!(true);
    } else {
        state["lights"] = json!(scene_light_entries(&scene.lights));
    }
    state["dynamic_capable"] = json!(scene.dynamic_capable);

    state
}

/// How a scene comes on: the same three for a scene and for a room.
fn recall_params(action: Action) -> Action {
    action
        .param(Param::bool_("dynamic").label("Keep its colours moving"))
        .param(
            Param::int("transition_ms")
                .label("Fade in over")
                .unit("ms")
                .range(0.0, 6_000_000.0),
        )
        .param(
            Param::float("brightness_pct")
                .label("Brightness")
                .unit("%")
                .range(1.0, 100.0),
        )
}

fn activate_action() -> Action {
    recall_params(
        Action::new("activate")
            .label("Activate the scene")
            .category("Scenes")
            .icon("scene"),
    )
    .sentence("activate {device}")
}

/// A room or zone shows one of its scenes: `{"action": "activate",
/// "scene_id": …}`, the Hue scene's id or its homeCore device id.
fn group_activate_action() -> Action {
    recall_params(
        Action::new("activate")
            .label("Show one of its scenes")
            .category("Scenes")
            .icon("scene")
            .param(Param::string("scene_id").label("Scene").required()),
    )
    .sentence("show the scene {scene_id} in {device}")
}

/// **What a Hue bridge is: whether it is reachable, whether it is paired, and
/// the two things you can tell it to do.**
///
/// The last device in the house declaring nothing. It publishes its host, its
/// pairing status and a whole API summary blob, and a client had to infer
/// every one of them — including which of those is the point of the device,
/// which for a bridge is not obvious from the names alone.
///
/// `primary` is declared here rather than left to core: `fill_primary` ranks
/// what no table names alphabetically, which would lead with
/// `integration_state` — the machine's word for what `pairing_status` says in
/// a person's. A plugin that knows better is meant to say so.
pub fn bridge_schema() -> Value {
    let ro = |kind: AttributeKind, display: &str| AttributeSchema {
        kind,
        writable: false,
        display_name: Some(display.to_string()),
        ..Default::default()
    };
    let diagnostic = |kind: AttributeKind, display: &str| AttributeSchema {
        category: Some(AttributeCategory::Diagnostic),
        ..ro(kind, display)
    };
    let enum_of = |display: &str, options: &[&str]| AttributeSchema {
        options: Some(options.iter().map(|o| AttributeOption::new(*o)).collect()),
        ..ro(AttributeKind::Enum, display)
    };

    let mut attrs = HashMap::new();
    attrs.insert(
        "online".to_string(),
        AttributeSchema {
            states: Some(BoolStates {
                when_true: StateLabel::verbed("online", "comes online"),
                when_false: StateLabel::verbed("offline", "goes offline"),
            }),
            ..ro(AttributeKind::Bool, "Online")
        },
    );
    attrs.insert(
        "pairing_status".to_string(),
        enum_of("Pairing", &["paired", "unpaired", "unreachable", "unknown"]),
    );
    // The raw form `pairing_status` is derived from — same fact, the API's
    // words. Declared so it is not inferred, categorised so it does not
    // compete with the reading it explains.
    attrs.insert(
        "integration_state".to_string(),
        AttributeSchema {
            category: Some(AttributeCategory::Diagnostic),
            ..enum_of(
                "Integration state",
                &["connected", "auth_required", "unreachable", "unknown"],
            )
        },
    );
    // What the bridge is and where it lives. `bridge_id`, `name` and `kind`
    // the shared lexicon already claims; `host` it does not, and only this
    // plugin knows it is an address rather than a reading.
    attrs.insert(
        "host".to_string(),
        diagnostic(AttributeKind::String, "Host"),
    );
    // The whole API summary, kept for the operator looking at a bridge that
    // has stopped working. No dedicated control, and never the headline.
    attrs.insert(
        "summary".to_string(),
        diagnostic(AttributeKind::Json, "Summary"),
    );

    let schema = DeviceSchema {
        attributes: attrs,
        primary: vec!["online".to_string(), "pairing_status".to_string()],
        ..Default::default()
    };

    with_actions(
        &schema,
        vec![
            Action::new("refresh")
                .label("Refresh from the bridge")
                .category("Bridge")
                .icon("refresh")
                .description("Re-reads lights, groups, scenes and sensors now.")
                .sentence("refresh {device}"),
            Action::new("pair_bridge")
                .label("Pair with the bridge")
                .category("Bridge")
                .icon("link")
                .description("Press the bridge's link button first, then run this.")
                .sentence("pair with {device}"),
        ],
    )
}

/// **What a Hue scene is: one thing to do, and — from the bridge — whether it
/// is the one currently applied.**
///
/// Hue reports `status.active` as `"inactive" | "static" | "dynamic_palette"`
/// and this plugin flattens it to a bool, so `active` is declared `Bool`:
/// declaring the enum would describe a value nothing publishes.
///
/// `reports_status` is not a guess — `fetch_scenes` either found `status` on
/// the resource or it did not, and a bridge too old to report it would
/// otherwise leave a client rendering a state row that never fills in.
/// A scene's schema, including everything [`scene_state`] publishes.
///
/// A scene declared `active` and published eight more attributes — the bridge
/// and resource ids, the room it belongs to — every one of them a value a
/// person could read and nothing could label or rank.
pub fn scene_schema_for(scene: &HueScene) -> Value {
    let declared = scene_schema(scene.active.is_some());
    let filled = match serde_json::from_value::<DeviceSchema>(declared.clone()) {
        Ok(mut parsed) => {
            if !scene.smart {
                // One entry per light: its device id and what the scene sets
                // it to, in the light's own attribute names.
                parsed.attributes.insert(
                    "lights".into(),
                    AttributeSchema {
                        kind: AttributeKind::Json,
                        display_name: Some("Lights".into()),
                        ..Default::default()
                    },
                );
            }
            crate::aux_schema::with_published(parsed, &scene_state(scene))
        }
        // Unparseable is not worth losing the actions over; publish what the
        // hand-written half said.
        Err(_) => return declared,
    };
    let mut actions = vec![activate_action()];
    if !scene.smart {
        actions.push(
            Action::new("rename")
                .label("Rename the scene")
                .category("Scenes")
                .param(Param::string("name").label("New name").required())
                .sentence("rename {device} to {name}"),
        );
        actions.push(
            Action::new("delete")
                .label("Delete the scene")
                .category("Scenes")
                .confirm("Delete this scene from the Hue bridge? The Hue app loses it too.")
                .sentence("delete {device}"),
        );
    }
    with_actions(&filled, actions)
}

pub fn scene_schema(reports_status: bool) -> Value {
    let mut attrs = HashMap::new();
    if reports_status {
        attrs.insert(
            "active".to_string(),
            AttributeSchema {
                kind: AttributeKind::Bool,
                // Recalling the scene is the action; assigning to `active` is
                // not a command this plugin dispatches.
                writable: false,
                display_name: Some("Active".to_string()),
                states: Some(BoolStates {
                    when_true: StateLabel::verbed("active", "activates"),
                    when_false: StateLabel::verbed("inactive", "deactivates"),
                }),
                ..Default::default()
            },
        );
    }
    let schema = DeviceSchema {
        attributes: attrs,
        ..Default::default()
    };
    with_actions(&schema, vec![activate_action()])
}

pub fn scene_capabilities() -> Value {
    json!({
        "action": {
            "type": "string",
            // Both, because both are accepted: `activate` is what the schema
            // declares and what hc-lutron's scenes use, `activate_scene` is
            // what this plugin has always taken.
            "enum": ["activate_scene", "activate"]
        }
    })
}

pub fn aux_state(aux: &HueAuxDevice) -> Value {
    let mut state = json!({
        "kind": format!("hue_{}", aux.resource_type),
        "bridge_id": aux.bridge_id,
        "resource_type": aux.resource_type,
        "resource_id": aux.resource_id,
    });

    if let Some(obj) = aux.attributes.as_object() {
        for (k, v) in obj {
            state[k] = v.clone();
        }
    }

    state
}

pub fn aux_capabilities(aux: &HueAuxDevice) -> Value {
    // The sensor's own top sensitivity: 2 on the first motion sensors, 4 on
    // newer ones. 2 where the bridge does not say.
    let sensitivity_max = aux
        .attributes
        .get("motion_sensitivity_max")
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let specific = match aux.resource_type.as_str() {
        "motion" => Some(json!({
            "motion": { "type": "boolean" },
            "motion_valid": { "type": "boolean" },
            "enabled": { "type": "boolean" },
            "motion_sensitivity": { "type": "integer", "minimum": 0, "maximum": sensitivity_max }
        })),
        // A room's: what its sensors report together. It takes no settings
        // (the bridge refuses them), so it declares none.
        "grouped_motion" => Some(json!({
            "motion": { "type": "boolean" },
            "motion_valid": { "type": "boolean" },
            "temperature": { "type": "number", "unit": "°C" },
            "temperature_valid": { "type": "boolean" },
            "illuminance": { "type": "number", "minimum": 0.0, "unit": "lux" },
            "illuminance_valid": { "type": "boolean" }
        })),
        "temperature" => Some(json!({
            "temperature": { "type": "number", "unit": "°C" },
            "temperature_valid": { "type": "boolean" },
            "enabled": { "type": "boolean" }
        })),
        "light_level" => Some(json!({
            "illuminance": { "type": "number", "minimum": 0.0, "unit": "lux" },
            "illuminance_valid": { "type": "boolean" },
            "enabled": { "type": "boolean" }
        })),
        "grouped_light_level" => Some(json!({
            "illuminance": { "type": "number", "minimum": 0.0, "unit": "lux" },
            "illuminance_valid": { "type": "boolean" }
        })),
        "contact" => Some(json!({
            "open": { "type": "boolean" },
            "enabled": { "type": "boolean" },
            "tampered": { "type": "boolean" }
        })),
        "device_power" => Some(json!({
            "battery_pct": { "type": "number", "minimum": 0.0, "maximum": 100.0 },
            "battery_state": { "type": "string" }
        })),
        "zigbee_connectivity" => Some(json!({
            "connectivity_status": { "type": "string" }
        })),
        "button" => Some(json!({
            "button_event": { "type": "string" },
            "button_updated": { "type": "string" },
            "button_repeat_interval_ms": { "type": "integer", "minimum": 0 }
        })),
        "relative_rotary" => Some(json!({
            "rotary_action": { "type": "string" },
            "rotary_direction": { "type": "string" },
            "rotary_steps": { "type": "integer" },
            "rotary_updated": { "type": "string" }
        })),
        "entertainment_configuration" => Some(json!({
            "entertainment_active": { "type": "boolean" },
            "entertainment_status": { "type": "string", "enum": ["active", "inactive"] },
            "entertainment_type": { "type": "string" },
            "entertainment_name": { "type": "string" },
            "entertainment_owner": { "type": "string" },
            "entertainment_channel_count": { "type": "integer", "minimum": 0 },
            "entertainment_segment_count": { "type": "integer", "minimum": 0 },
            "entertainment_proxy_type": { "type": "string" },
            "action": { "type": "string", "enum": ["activate_entertainment", "deactivate_entertainment"] }
        })),
        "bridge_home" => Some(json!({
            "child_count": { "type": "integer", "minimum": 0 },
            "id_v1": { "type": "string" }
        })),
        _ => None,
    };

    if let Some(v) = specific {
        return v;
    }

    let mut caps = serde_json::Map::new();
    if let Some(obj) = aux.attributes.as_object() {
        for (key, value) in obj {
            let t = match value {
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Object(_) => "object",
                Value::Array(_) => "array",
                Value::Null => "null",
            };
            caps.insert(key.clone(), json!({ "type": t }));
        }
    }
    Value::Object(caps)
}

#[cfg(test)]
mod bridge_schema_tests {
    use super::*;
    use crate::hue::models::BridgeTarget;

    /// The declaration must cover what `bridge_state` actually publishes,
    /// or a client is back to inferring the difference between a reading and
    /// an address.
    #[test]
    fn every_attribute_the_bridge_publishes_is_declared() {
        let target = BridgeTarget {
            bridge_id: "abc".into(),
            host: "10.0.0.2".into(),
            name: "hue-abc".into(),
            app_key: None,
            verify_tls: false,
            allow_self_signed: true,
        };
        let state = bridge_state(&target, true, json!({ "integration_state": "connected" }));
        let schema = bridge_schema();
        let declared = schema["attributes"].as_object().expect("attributes");

        for name in state.as_object().expect("state").keys() {
            // `bridge_id`, `name` and `kind` are named by the shared lexicon
            // and demoted there; the rest this plugin declares itself.
            if matches!(name.as_str(), "bridge_id" | "name" | "kind") {
                continue;
            }
            assert!(
                declared.contains_key(name),
                "{name} is published but not declared"
            );
        }
    }

    /// A bridge is for whether it is reachable and paired. Left to the
    /// alphabet, `integration_state` would lead — the machine's word for what
    /// `pairing_status` says in a person's.
    #[test]
    fn the_bridge_says_which_of_its_readings_lead() {
        let schema = bridge_schema();
        assert_eq!(
            schema["primary"].as_array().expect("primary"),
            &[json!("online"), json!("pairing_status")]
        );
        assert_eq!(
            schema["attributes"]["online"]["states"]["when_false"]["label"],
            "offline"
        );
        assert_eq!(
            schema["attributes"]["integration_state"]["category"],
            "diagnostic"
        );
        assert_eq!(schema["attributes"]["summary"]["category"], "diagnostic");
    }

    /// The mirror of the declaration: both actions are payloads
    /// `parse_homecore_command` really dispatches.
    #[test]
    fn both_declared_actions_are_accepted() {
        use crate::commands::{parse_homecore_command, PluginCommand};
        let schema = bridge_schema();
        let ids: Vec<&str> = schema["actions"]
            .as_array()
            .expect("actions")
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["refresh", "pair_bridge"]);

        assert!(matches!(
            parse_homecore_command(json!({ "action": "refresh" })),
            PluginCommand::Refresh
        ));
        assert!(matches!(
            parse_homecore_command(json!({ "action": "pair_bridge" })),
            PluginCommand::PairBridge
        ));
    }
}

#[cfg(test)]
mod scene_schema_tests {
    use super::*;
    use crate::hue::scene_lights::parse_actions;

    fn relax() -> HueScene {
        let raw = json!({ "actions": [
            {
                "target": { "rid": "l1", "rtype": "light" },
                "action": {
                    "on": { "on": true },
                    "dimming": { "brightness": 56.3 },
                    "color_temperature": { "mirek": 447 }
                }
            },
            {
                "target": { "rid": "l2", "rtype": "light" },
                "action": {
                    "on": { "on": true },
                    "dimming": { "brightness": 0.2 },
                    "color": { "xy": { "x": 0.6, "y": 0.35 } }
                }
            },
            {
                "target": { "rid": "l3", "rtype": "light" },
                "action": { "on": { "on": false } }
            }
        ]});
        HueScene {
            bridge_id: "b1".into(),
            resource_id: "s1".into(),
            device_id: "hue.b1_s1".into(),
            name: "Relax".into(),
            area: Some("living_room".into()),
            group_kind: Some("room".into()),
            active: Some(false),
            group_rid: Some("r1".into()),
            group_name: Some("Living Room".into()),
            palette: vec![],
            status: Some("inactive".into()),
            dynamic_capable: false,
            smart: false,
            lights: parse_actions(&raw, |rid| format!("hue.b1_{rid}")),
        }
    }

    /// Each light's part, in the light's own names: Kelvin, a percentage
    /// that never reads 0 while on, xy as an object.
    #[test]
    fn a_scene_publishes_what_it_sets_each_light_to() {
        let state = scene_state(&relax());
        let lights = state["lights"].as_array().expect("lights");
        assert_eq!(lights.len(), 3);
        assert_eq!(lights[0]["device_id"], "hue.b1_l1");
        assert_eq!(lights[0]["on"], true);
        assert_eq!(lights[0]["brightness_pct"], json!(56.3));
        assert_eq!(lights[0]["color_temp"], json!(2237));
        assert!(lights[0].get("color_xy").is_none());
        assert!(lights[0]["color_hex"].as_str().unwrap().starts_with('#'));
        assert_eq!(lights[1]["brightness_pct"], json!(1.0));
        assert_eq!(lights[1]["color_xy"], json!({ "x": 0.6, "y": 0.35 }));
        assert_eq!(lights[2], json!({ "device_id": "hue.b1_l3", "on": false }));
        let schema = scene_schema_for(&relax());
        assert_eq!(schema["attributes"]["lights"]["kind"], "json");
        plugin_sdk_rs::conformance::check_device_schema_json(&schema).assert_ok();
    }

    #[test]
    fn a_part_without_a_device_id_is_left_out() {
        let mut s = relax();
        s.lights[1].device_id = String::new();
        let state = scene_state(&s);
        let lights = state["lights"].as_array().expect("lights");
        assert_eq!(lights.len(), 2);
        assert!(lights.iter().all(|l| l["device_id"] != ""));
    }

    #[test]
    fn a_smart_scene_publishes_no_lights() {
        let mut s = relax();
        s.smart = true;
        assert!(scene_state(&s).get("lights").is_none());
    }

    /// The light declares the action and the two attributes a screen reads.
    #[test]
    fn a_light_offers_its_part_of_a_scene() {
        let light = HueLight::sample();
        let actions = light_actions(&light);
        let apply = actions
            .iter()
            .map(|a| a.build())
            .find(|a| a["id"] == "apply_scene")
            .expect("apply_scene is declared");
        let params: Vec<&str> = apply["params"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert_eq!(params, ["scene_id", "transition_ms"]);
        let schema = light_schema(&light);
        assert!(schema.attributes.contains_key("scene"));
        let full = with_actions(&schema, actions);
        plugin_sdk_rs::conformance::check_device_schema_json(&full).assert_ok();
        assert!(schema.attributes.contains_key("scene_name"));
    }

    /// A scene had capabilities but no schema, so a client had no action to
    /// offer and nothing to render.
    #[test]
    fn a_scene_declares_the_one_thing_it_does() {
        let v = scene_schema(true);
        assert_eq!(v["actions"][0]["id"], "activate");
        assert_eq!(v["actions"].as_array().expect("actions").len(), 1);
    }

    /// Hue reports `status.active` as a string enum and this plugin flattens
    /// it to a bool, so `Bool` is what the state carries and `Bool` is what
    /// the schema must say. Activation is the action; assigning to `active`
    /// is not a command this plugin dispatches.
    #[test]
    fn a_scene_that_reports_declares_active_as_the_bool_it_publishes() {
        let v = scene_schema(true);
        let active = &v["attributes"]["active"];
        assert_eq!(active["kind"], "bool");
        assert_eq!(active["writable"], false);
        assert_eq!(active["states"]["when_true"]["label"], "active");
        assert_eq!(active["states"]["when_false"]["label"], "inactive");
    }

    /// A bridge that does not report `status` on its scenes would otherwise
    /// leave a client rendering a state row that never fills in.
    #[test]
    fn a_scene_from_a_bridge_that_does_not_report_declares_no_state() {
        let v = scene_schema(false);
        assert!(v["attributes"].as_object().expect("attributes").is_empty());
        assert_eq!(v["actions"][0]["id"], "activate");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hue::models::HueLight;
    use serde_json::json;

    fn aux(resource_type: &str) -> HueAuxDevice {
        HueAuxDevice {
            bridge_id: "bridge-1".to_string(),
            area: None,
            owner_rid: "owner-1".to_string(),
            resource_type: resource_type.to_string(),
            resource_id: "rid-1".to_string(),
            device_id: "device-1".to_string(),
            name: "test".to_string(),
            attributes: json!({}),
        }
    }

    #[test]
    fn button_and_rotary_capabilities_include_expected_fields() {
        let button_caps = aux_capabilities(&aux("button"));
        assert!(button_caps.get("button_event").is_some());
        assert!(button_caps.get("button_updated").is_some());
        assert!(button_caps.get("button_repeat_interval_ms").is_some());

        let rotary_caps = aux_capabilities(&aux("relative_rotary"));
        assert!(rotary_caps.get("rotary_action").is_some());
        assert!(rotary_caps.get("rotary_direction").is_some());
        assert!(rotary_caps.get("rotary_steps").is_some());
        assert!(rotary_caps.get("rotary_updated").is_some());
    }

    #[test]
    fn grouped_sensor_capabilities_include_compacted_fields() {
        let grouped_motion_caps = aux_capabilities(&aux("grouped_motion"));
        assert!(grouped_motion_caps.get("motion").is_some());
        assert!(grouped_motion_caps.get("temperature").is_some());
        assert!(grouped_motion_caps.get("illuminance").is_some());

        let grouped_light_caps = aux_capabilities(&aux("grouped_light_level"));
        assert!(grouped_light_caps.get("illuminance").is_some());
        for caps in [&grouped_motion_caps, &grouped_light_caps] {
            for gone in [
                "temperature_c",
                "temperature_f",
                "temperature_unit",
                "illuminance_raw",
                "illuminance_lux",
                "illuminance_unit",
            ] {
                assert!(caps.get(gone).is_none(), "{gone} is not offered");
            }
        }
        let contact = aux_capabilities(&aux("contact"));
        assert!(contact.get("open").is_some());
        assert!(contact.get("contact_state").is_none());
    }

    #[test]
    fn entertainment_and_bridge_home_capabilities_include_expected_fields() {
        let entertainment_caps = aux_capabilities(&aux("entertainment_configuration"));
        assert!(entertainment_caps.get("entertainment_active").is_some());
        assert!(entertainment_caps.get("entertainment_status").is_some());
        assert!(entertainment_caps.get("entertainment_type").is_some());
        assert!(entertainment_caps.get("entertainment_name").is_some());
        assert!(entertainment_caps.get("entertainment_owner").is_some());
        assert!(entertainment_caps
            .get("entertainment_channel_count")
            .is_some());
        assert!(entertainment_caps
            .get("entertainment_segment_count")
            .is_some());
        assert!(entertainment_caps.get("entertainment_proxy_type").is_some());

        let bridge_home_caps = aux_capabilities(&aux("bridge_home"));
        assert!(bridge_home_caps.get("child_count").is_some());
        assert!(bridge_home_caps.get("id_v1").is_some());
    }

    #[test]
    fn light_capabilities_include_advanced_fields_when_supported() {
        let light = HueLight {
            area: None,
            bridge_id: "bridge-1".to_string(),
            owner_rid: "owner-1".to_string(),
            resource_id: "rid-1".to_string(),
            device_id: "dev-1".to_string(),
            name: "Light".to_string(),
            on: true,
            brightness_pct: Some(50.0),
            supports_dimming: true,
            color_temp_mirek: Some(300),
            mirek_min: Some(153),
            mirek_max: Some(500),
            color_xy: Some((0.3, 0.4)),
            supports_color_xy: true,
            effect: Some("candle".to_string()),
            effect_values: vec!["candle".to_string(), "fire".to_string()],
            dynamic_status: Some("dynamic_palette".to_string()),
            dynamic_speed: Some(0.6),
            gradient_points: vec![(0.2, 0.3), (0.4, 0.5)],
            supports_gradient: true,
            supports_identify: true,
            ..HueLight::sample()
        };

        let caps = light_capabilities(&light);
        assert!(caps.get("effect").is_some());
        assert!(caps.get("dynamic_speed").is_some());
        assert!(caps.get("gradient_points").is_some());
        assert!(caps.get("identify").is_some());

        let state = light_state(&light);
        assert_eq!(state.get("effect").and_then(Value::as_str), Some("candle"));
        assert_eq!(
            state.get("dynamic_speed").and_then(Value::as_f64),
            Some(0.6)
        );
        assert_eq!(
            state
                .get("gradient_points")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            state.get("supports_identify").and_then(Value::as_bool),
            Some(true)
        );
    }
}

#[cfg(test)]
mod colour_temperature_tests {
    use super::*;

    /// **The schema promised Kelvin and the plugin only ever spoke mirek.**
    ///
    /// `build_light_schema` advertises `color_temp` as a writable attribute in
    /// Kelvin, 2000–6535. Nothing published it and nothing accepted it, so a
    /// warmth control on a Hue light read `—` forever and every drag went
    /// nowhere. Found by putting one on a page and looking at it.
    #[test]
    fn kelvin_and_mirek_are_reciprocal() {
        // The two ends of the range every Hue light reports.
        assert_eq!(kelvin_from_mirek(153), 6536);
        assert_eq!(kelvin_from_mirek(500), 2000);
        // The lamp on the office page, which read nothing at all.
        assert_eq!(kelvin_from_mirek(366), 2732);
    }

    #[test]
    fn a_kelvin_write_lands_on_the_mirek_the_bridge_wants() {
        assert_eq!(mirek_from_kelvin(2732.0), 366);
        assert_eq!(mirek_from_kelvin(2000.0), 500);
        assert_eq!(mirek_from_kelvin(6535.0), 153);
    }

    #[test]
    fn a_write_outside_the_range_is_clamped_rather_than_refused() {
        // A slider handed the schema's own bounds can land a hair outside
        // them; the bridge rejects the whole command for one stray unit.
        assert_eq!(mirek_from_kelvin(10_000.0), 153);
        assert_eq!(mirek_from_kelvin(1_000.0), 500);
        assert_eq!(mirek_from_kelvin(0.0), 500);
        assert_eq!(mirek_from_kelvin(-5.0), 500);
    }

    #[test]
    fn a_round_trip_keeps_the_value_the_light_reported() {
        for mirek in [153u16, 200, 250, 300, 366, 400, 500] {
            let back = mirek_from_kelvin(f64::from(kelvin_from_mirek(mirek)));
            assert_eq!(back, mirek, "round trip through Kelvin moved {mirek}");
        }
    }

    #[test]
    fn zero_mirek_is_not_a_division_by_zero() {
        assert_eq!(kelvin_from_mirek(0), 0);
    }

    /// Edges of the kelvin ↔ mirek conversion at Hue's own limits.
    #[test]
    fn mirek_kelvin_edges() {
        assert_eq!(kelvin_from_mirek(153), 6536);
        assert_eq!(kelvin_from_mirek(154), 6494);
        assert_eq!(kelvin_from_mirek(499), 2004);
        assert_eq!(mirek_from_kelvin(6536.0), 153);
        assert_eq!(mirek_from_kelvin(6500.0), 154);
        assert_eq!(mirek_from_kelvin(2001.0), 500);
        assert_eq!(mirek_from_kelvin(f64::NAN), 500);
    }

    /// A mirek outside Hue's 153–500 is ignored, not published as a colour
    /// temperature.
    #[test]
    fn an_invalid_event_mirek_is_ignored() {
        assert_eq!(kelvin_from_event_mirek(0), None);
        assert_eq!(kelvin_from_event_mirek(152), None);
        assert_eq!(kelvin_from_event_mirek(501), None);
        assert_eq!(kelvin_from_event_mirek(65_535), None);
        assert_eq!(kelvin_from_event_mirek(153), Some(6536));
        assert_eq!(kelvin_from_event_mirek(500), Some(2000));
    }

    /// A light publishes kelvin and only kelvin.
    #[test]
    fn a_light_publishes_no_mirek() {
        let state = light_state(&HueLight::sample());
        let obj = state.as_object().unwrap();
        assert!(obj.contains_key("color_temp"));
        assert!(obj.keys().all(|k| !k.contains("mirek")), "{obj:?}");
        let caps = light_capabilities(&HueLight::sample());
        assert!(caps
            .as_object()
            .unwrap()
            .keys()
            .all(|k| !k.contains("mirek")));
        assert!(light_schema(&HueLight::sample())
            .attributes
            .keys()
            .all(|k| !k.contains("mirek")));
    }

    #[test]
    fn published_brightness_edges() {
        assert_eq!(published_brightness(0.0), 0.0);
        assert_eq!(published_brightness(-1.0), 0.0);
        assert_eq!(published_brightness(f64::NAN), 0.0);
        // Hue's dimmest steps are below 1 %; on never reads as off.
        assert_eq!(published_brightness(0.2), 1.0);
        assert_eq!(published_brightness(0.99), 1.0);
        assert_eq!(published_brightness(1.0), 1.0);
        assert_eq!(published_brightness(42.567), 42.57);
        assert_eq!(published_brightness(100.0), 100.0);
        assert_eq!(published_brightness(100.4), 100.0);
    }
}

#[cfg(test)]
mod group_schema_tests {
    use super::*;
    use crate::hue::models::HueGroupedLight;

    #[test]
    fn retired_names_are_removed() {
        assert_eq!(
            retired_state(RetiredKind::Light),
            json!({ "_hc": { "remove": [
                "color_temp_mirek", "color_temp_mirek_min", "color_temp_mirek_max",
            ] } })
        );
        assert_eq!(
            retired_state(RetiredKind::Sensor),
            json!({ "_hc": { "remove": [
                "temperature_c", "temperature_f", "temperature_unit",
                "illuminance_lux", "illuminance_raw", "illuminance_unit", "contact_state",
            ] } })
        );
    }

    /// A room declares only what it publishes, and offers `activate` with
    /// the `scene_id` its command handler reads.
    #[test]
    fn a_room_declares_what_it_publishes_and_its_scene_action() {
        let group = HueGroupedLight::sample();
        let schema = group_schema(&group);
        let attrs = schema["attributes"].as_object().unwrap();
        assert!(attrs.contains_key("on"));
        assert!(attrs.contains_key("brightness_pct"));
        assert_eq!(attrs["brightness_pct"]["min"], json!(1.0));
        // Sync adds the scene it shows, null when none.
        let mut state = grouped_light_state(&group);
        state
            .as_object_mut()
            .unwrap()
            .extend(crate::hue::scene_lights::showing_attrs(None));
        for name in attrs.keys() {
            assert!(
                state.get(name).is_some(),
                "{name} is declared but never published"
            );
        }
        let actions = schema["actions"].as_array().unwrap();
        let activate = actions
            .iter()
            .find(|a| a["id"] == "activate")
            .expect("a room declares activate");
        let params: Vec<&str> = activate["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert!(params.contains(&"scene_id"));
        assert!(params.contains(&"transition_ms"));
        assert!(!params.contains(&"duration_ms"));
    }

    #[test]
    fn signal_and_scene_params_use_the_shared_names() {
        let wire = serde_json::to_string(&group_schema(&HueGroupedLight::sample())).unwrap();
        assert!(!wire.contains("duration_ms"), "{wire}");
        assert!(wire.contains("duration_secs"));
    }

    /// `brightness_step` is taken, so it is declared: on a dimmable light and
    /// on a room, and in both capability lists.
    #[test]
    fn brightness_step_is_declared_where_it_is_taken() {
        let has_step =
            |actions: Vec<Action>| actions.iter().any(|a| a.build()["id"] == "brightness_step");
        let mut light = HueLight::sample();
        light.supports_dimming = true;
        assert!(has_step(light_actions(&light)));
        assert!(light_capabilities(&light).get("brightness_step").is_some());
        let full = with_actions(&light_schema(&light), light_actions(&light));
        plugin_sdk_rs::conformance::check_device_schema_json(&full).assert_ok();
        light.supports_dimming = false;
        assert!(!has_step(light_actions(&light)));

        let group = serde_json::to_value(group_schema(&HueGroupedLight::sample())).unwrap();
        assert!(group.to_string().contains("\"brightness_step\""), "{group}");
        assert!(grouped_light_capabilities()
            .get("brightness_step")
            .is_some());
    }

    /// A light is offered only the flashes it says it can do, and a colour
    /// flash comes with somewhere to put its colours.
    #[test]
    fn a_light_offers_only_its_own_signals() {
        let signal = |values: &[&str]| {
            let mut light = HueLight::sample();
            light.signal_values = values.iter().map(|v| v.to_string()).collect();
            light_actions(&light)
                .iter()
                .map(Action::build)
                .find(|a| a["id"] == "signal")
        };
        let names = |a: &Value, key: &str| -> Vec<String> {
            a[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    p["name"]
                        .as_str()
                        .or(p["value"].as_str())
                        .unwrap()
                        .to_string()
                })
                .collect()
        };
        assert!(signal(&[]).is_none());
        assert!(signal(&["no_signal"]).is_none());

        let blink = signal(&["no_signal", "on_off"]).unwrap();
        assert_eq!(names(&blink, "params"), ["kind", "duration_secs"]);
        assert_eq!(names(&blink["params"][0], "options"), ["on_off"]);

        let all = signal(&["no_signal", "on_off", "on_off_color", "alternating"]).unwrap();
        assert_eq!(
            names(&all, "params"),
            ["kind", "duration_secs", "color", "second_color"]
        );
        assert_eq!(all["params"][2]["kind"], "color_xy");

        let one = signal(&["on_off", "on_off_color"]).unwrap();
        assert_eq!(names(&one, "params"), ["kind", "duration_secs", "color"]);
    }
}
