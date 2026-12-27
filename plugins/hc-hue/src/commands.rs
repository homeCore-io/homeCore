use serde_json::Value;

use crate::hue::models::{AccessoryCommand, LightCommand, SceneRecall, Signal};

#[derive(Debug, Clone)]
pub enum PluginCommand {
    Refresh,
    PairBridge,
    SetAvailability(bool),
    SetLightState(LightCommand),
    SetAccessoryState(AccessoryCommand),
    ActivateScene {
        scene_id: Option<String>,
        recall: SceneRecall,
    },
    /// Save a room's or zone's lights as they are as a new scene.
    SaveScene {
        name: String,
    },
    RenameScene {
        name: String,
    },
    DeleteScene,
    /// Give one light its part of a scene and leave the rest alone.
    ApplySceneToLight {
        scene_id: Option<String>,
        transition_ms: Option<u32>,
    },
    SetEntertainmentActive {
        config_id: Option<String>,
        active: bool,
    },
    Raw(Value),
    /// A command this plugin cannot carry out as given, and why — said back
    /// in its `cmd/result`.
    Invalid(String),
}

/// How long a change takes: `transition_ms`, in milliseconds; Hue takes at
/// most a little under two hours. `duration_ms` is the old spelling, still
/// taken quietly from older rules but never declared.
fn transition_ms(payload: &Value) -> Option<u32> {
    payload
        .get("transition_ms")
        .or_else(|| payload.get("duration_ms"))
        .and_then(Value::as_f64)
        .map(|ms| ms.clamp(0.0, 6_000_000.0) as u32)
}

/// How long a `signal` flashes for, in milliseconds: `duration_secs` as
/// declared, or the old `duration_ms` quietly. Hue takes up to 65 534 s.
fn signal_ms(payload: &Value) -> Option<u32> {
    payload
        .get("duration_secs")
        .and_then(Value::as_f64)
        .map(|s| s * 1000.0)
        .or_else(|| payload.get("duration_ms").and_then(Value::as_f64))
        .map(|ms| ms.clamp(0.0, 65_534_000.0) as u32)
}

fn recall_of(payload: &Value) -> SceneRecall {
    SceneRecall {
        dynamic: payload
            .get("dynamic")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        transition_ms: transition_ms(payload),
        brightness_pct: payload
            .get("brightness_pct")
            .and_then(Value::as_f64)
            .map(|b| b.clamp(1.0, 100.0)),
    }
}

/// Which scene a room, zone or light is told to show: `scene_id` as
/// declared — the Hue scene's id or its homeCore device id — or `scene`
/// quietly.
fn scene_of(payload: &Value) -> Option<String> {
    payload
        .get("scene_id")
        .or_else(|| payload.get("scene"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn xy_list(v: Option<&Value>) -> Vec<(f64, f64)> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|p| xy_of(Some(p))).collect())
        .unwrap_or_default()
}

fn xy_of(v: Option<&Value>) -> Option<(f64, f64)> {
    let v = v?;
    Some((
        v.get("x")?.as_f64()?.clamp(0.0, 1.0),
        v.get("y")?.as_f64()?.clamp(0.0, 1.0),
    ))
}

/// A `signal` as asked: its kind, how long, and the colours a colour kind
/// needs — `colors` as a list of `{x, y}`, or `color` and `second_color` as
/// declared. Hue refuses `on_off_color` without exactly one colour and
/// `alternating` without exactly two, so those are refused here, in words.
fn signal_of(payload: &Value) -> Result<Signal, String> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("on_off")
        .to_string();
    let mut colors = xy_list(payload.get("colors"));
    if colors.is_empty() {
        colors = [payload.get("color"), payload.get("second_color")]
            .into_iter()
            .filter_map(xy_of)
            .collect();
    }
    let wanted = match kind.as_str() {
        "on_off" | "no_signal" => 0,
        "on_off_color" => 1,
        "alternating" => 2,
        other => {
            return Err(format!(
                "unknown signal kind '{other}': on_off, on_off_color or alternating"
            ))
        }
    };
    match (wanted, colors.len()) {
        // A plain blink has no colour to use; any given is dropped.
        (0, _) => colors.clear(),
        (1, 0) => return Err("on_off_color needs a color (color)".to_string()),
        // `color` and `second_color` both given for a one-colour blink:
        // the first is the one.
        (1, _) if payload.get("colors").is_none() => colors.truncate(1),
        (1, 1) | (2, 2) => {}
        (1, n) => return Err(format!("on_off_color takes one color, not {n}")),
        (_, n) => {
            return Err(format!(
                "alternating takes two colors (color and second_color), not {n}"
            ))
        }
    }
    Ok(Signal {
        duration_ms: signal_ms(payload).unwrap_or(5_000),
        colors,
        kind,
    })
}

pub fn parse_homecore_command(payload: Value) -> PluginCommand {
    if let Some(action) = payload.get("action").and_then(Value::as_str) {
        if action == "refresh" {
            return PluginCommand::Refresh;
        }
        if action == "pair_bridge" {
            return PluginCommand::PairBridge;
        }
        // `activate` is the declared id — the same one hc-lutron declares, so a
        // client has one action for "run this scene" whatever ran it.
        // `activate_scene` is what this plugin has always accepted and what
        // older rules send.
        if action == "activate_scene" || action == "activate" {
            return PluginCommand::ActivateScene {
                scene_id: scene_of(&payload),
                recall: recall_of(&payload),
            };
        }
        let name = || {
            payload
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string)
        };
        if action == "save_scene" {
            if let Some(name) = name() {
                return PluginCommand::SaveScene { name };
            }
        }
        if action == "rename" {
            if let Some(name) = name() {
                return PluginCommand::RenameScene { name };
            }
        }
        if action == "delete" {
            return PluginCommand::DeleteScene;
        }
        if action == "apply_scene" {
            return PluginCommand::ApplySceneToLight {
                scene_id: scene_of(&payload),
                transition_ms: transition_ms(&payload),
            };
        }
        if action == "breathe" {
            return PluginCommand::SetLightState(LightCommand {
                breathe: true,
                ..Default::default()
            });
        }
        if action == "brightness_step" {
            return match payload.get("brightness_step").and_then(Value::as_f64) {
                Some(0.0) => {
                    PluginCommand::Invalid("a brightness step of 0 changes nothing".to_string())
                }
                Some(step) => PluginCommand::SetLightState(LightCommand {
                    brightness_step: Some(step.clamp(-100.0, 100.0)),
                    transition_ms: transition_ms(&payload),
                    ..Default::default()
                }),
                None => PluginCommand::Invalid(
                    "brightness_step needs an amount (brightness_step, -100 to 100)".to_string(),
                ),
            };
        }
        if action == "signal" {
            return match signal_of(&payload) {
                Ok(signal) => PluginCommand::SetLightState(LightCommand {
                    signal: Some(signal),
                    ..Default::default()
                }),
                Err(why) => PluginCommand::Invalid(why),
            };
        }
        if action == "identify" {
            let light = LightCommand {
                identify: Some(true),
                ..Default::default()
            };
            return PluginCommand::SetLightState(light);
        }
        if action == "stop_dynamic" {
            let light = LightCommand {
                effect: Some("no_effect".to_string()),
                dynamic_speed: Some(0.0),
                ..Default::default()
            };
            return PluginCommand::SetLightState(light);
        }
        if action == "activate_entertainment" {
            let config_id = payload
                .get("config_id")
                .or_else(|| payload.get("entertainment_id"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            return PluginCommand::SetEntertainmentActive {
                config_id,
                active: true,
            };
        }
        if action == "deactivate_entertainment" {
            let config_id = payload
                .get("config_id")
                .or_else(|| payload.get("entertainment_id"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            return PluginCommand::SetEntertainmentActive {
                config_id,
                active: false,
            };
        }
        if action == "save_scene" || action == "rename" {
            return PluginCommand::Invalid(format!("{action} needs a name"));
        }
        return PluginCommand::Invalid(format!("unknown action '{action}'"));
    }

    if let Some(online) = payload.get("online").and_then(Value::as_bool) {
        return PluginCommand::SetAvailability(online);
    }

    // Unified scene activation payload — same as {"action":"activate_scene"} but
    // allows a single activation call across Hue and Lutron scene devices.
    if payload.get("activate").and_then(Value::as_bool) == Some(true) {
        return PluginCommand::ActivateScene {
            scene_id: scene_of(&payload),
            recall: recall_of(&payload),
        };
    }

    let mut light = LightCommand::default();
    let mut found_light_field = false;

    if let Some(on) = payload.get("on").and_then(Value::as_bool) {
        light.on = Some(on);
        found_light_field = true;
    }

    // 0 % is off. Hue reads a brightness of 0 as its dimmest step, not off,
    // so it is sent as off; any other level turns the light on with it.
    if let Some(brightness) = payload.get("brightness_pct").and_then(Value::as_f64) {
        if brightness <= 0.0 {
            light.on = Some(false);
        } else {
            light.brightness_pct = Some(brightness.min(100.0));
            light.on.get_or_insert(true);
        }
        found_light_field = true;
    }

    // `color_temp` in kelvin is what is declared. A mirek write from
    // something older is still taken, quietly; kelvin wins when both come.
    if let Some(kelvin) = payload.get("color_temp").and_then(Value::as_f64) {
        light.color_temp_mirek = Some(crate::translator::mirek_from_kelvin(kelvin));
        found_light_field = true;
    } else if let Some(mirek) = payload.get("color_temp_mirek").and_then(Value::as_u64) {
        light.color_temp_mirek = Some(mirek.clamp(153, 500) as u16);
        found_light_field = true;
    }

    if let Some(color_xy) = payload.get("color_xy").and_then(Value::as_object) {
        let x = color_xy.get("x").and_then(Value::as_f64);
        let y = color_xy.get("y").and_then(Value::as_f64);
        if let (Some(x), Some(y)) = (x, y) {
            light.color_xy = Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)));
            found_light_field = true;
        }
    }

    if let Some(effect) = payload
        .get("effect")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        light.effect = Some(effect.to_string());
        found_light_field = true;
    }

    if let Some(speed) = payload.get("dynamic_speed").and_then(Value::as_f64) {
        light.dynamic_speed = Some(speed.clamp(0.0, 1.0));
        found_light_field = true;
    }

    if let Some(points) = payload.get("gradient_points").and_then(Value::as_array) {
        let parsed = points
            .iter()
            .filter_map(|point| {
                let obj = point.as_object()?;
                let x = obj.get("x")?.as_f64()?.clamp(0.0, 1.0);
                let y = obj.get("y")?.as_f64()?.clamp(0.0, 1.0);
                Some((x, y))
            })
            .collect::<Vec<_>>();
        // Hue shows a gradient of two points at least; the most a light
        // takes is its own, checked where that is known (the API client).
        let least = crate::hue::api::MIN_GRADIENT_POINTS;
        if (1..least).contains(&parsed.len()) {
            return PluginCommand::Invalid(format!(
                "a gradient takes at least {least} points, not {}",
                parsed.len()
            ));
        }
        if !parsed.is_empty() {
            light.gradient_points = Some(parsed);
            found_light_field = true;
        }
    }

    if let Some(identify) = payload.get("identify").and_then(Value::as_bool) {
        light.identify = Some(identify);
        found_light_field = true;
    }

    if let Some(step) = payload
        .get("brightness_step")
        .and_then(Value::as_f64)
        .filter(|s| *s != 0.0)
    {
        light.brightness_step = Some(step.clamp(-100.0, 100.0));
        found_light_field = true;
    }

    // A fade goes with a change, never alone.
    if found_light_field {
        light.transition_ms = transition_ms(&payload);
    }

    if found_light_field {
        return PluginCommand::SetLightState(light);
    }

    let mut accessory = AccessoryCommand::default();
    let mut found_accessory_field = false;

    if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
        accessory.enabled = Some(enabled);
        found_accessory_field = true;
    }

    if let Some(sensitivity) = payload
        .get("motion_sensitivity")
        .and_then(Value::as_u64)
        // The sensor's own top (2 or 4) is applied by the runtime, which
        // knows which sensor this is.
        .map(|v| v.min(u64::from(u8::MAX)) as u8)
    {
        accessory.motion_sensitivity = Some(sensitivity);
        found_accessory_field = true;
    }

    if found_accessory_field {
        return PluginCommand::SetAccessoryState(accessory);
    }

    // A raw bridge request names its path; anything else left here is a
    // command with nothing in it this plugin takes (a misspelt name, a value
    // of the wrong type).
    if payload.get("path").is_some() {
        return PluginCommand::Raw(payload);
    }
    // Without homeCore's own keys, which are in every command.
    let names = plugin_sdk_rs::command_fields(&payload)
        .keys()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    PluginCommand::Invalid(format!(
        "nothing a Hue device takes in this command ({names}): check each name and that its value has the right type"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_brightness_step_of_nothing_says_so() {
        let cmd =
            parse_homecore_command(json!({ "action": "brightness_step", "brightness_step": 0 }));
        assert!(
            matches!(cmd, PluginCommand::Invalid(ref why) if why.contains("changes nothing")),
            "{cmd:?}"
        );
    }
    use serde_json::json;

    #[test]
    fn apply_scene_takes_the_scene_and_an_optional_fade() {
        match parse_homecore_command(json!({
            "action": "apply_scene",
            "scene_id": "hue.b1_s1",
            "transition_ms": 800
        })) {
            PluginCommand::ApplySceneToLight {
                scene_id,
                transition_ms,
            } => {
                assert_eq!(scene_id.as_deref(), Some("hue.b1_s1"));
                assert_eq!(transition_ms, Some(800));
            }
            other => panic!("expected ApplySceneToLight, got {other:?}"),
        }
        // `scene` is taken quietly, as it is for `activate`.
        match parse_homecore_command(json!({ "action": "apply_scene", "scene": "s1" })) {
            PluginCommand::ApplySceneToLight {
                scene_id,
                transition_ms,
            } => {
                assert_eq!(scene_id.as_deref(), Some("s1"));
                assert_eq!(transition_ms, None);
            }
            other => panic!("expected ApplySceneToLight, got {other:?}"),
        }
    }

    /// The mirror of the declaration: `activate` is the action id a scene's
    /// schema offers, so the parser has to accept it. `activate_scene` is what
    /// this plugin has always taken and what older rules send.
    #[test]
    fn both_spellings_of_activation_reach_the_same_command() {
        for payload in [
            json!({ "action": "activate" }),
            json!({ "action": "activate_scene" }),
            json!({ "activate": true }),
        ] {
            match parse_homecore_command(payload.clone()) {
                PluginCommand::ActivateScene { .. } => {}
                other => panic!("expected ActivateScene for {payload}, got {other:?}"),
            }
        }
    }

    #[test]
    fn parses_accessory_enabled_command() {
        let cmd = parse_homecore_command(json!({ "enabled": true }));
        match cmd {
            PluginCommand::SetAccessoryState(accessory) => {
                assert_eq!(accessory.enabled, Some(true));
                assert_eq!(accessory.motion_sensitivity, None);
            }
            _ => panic!("expected SetAccessoryState"),
        }
    }

    #[test]
    fn motion_sensitivity_is_passed_on_for_the_runtime_to_fit() {
        let cmd = parse_homecore_command(json!({ "motion_sensitivity": 99 }));
        match cmd {
            PluginCommand::SetAccessoryState(accessory) => {
                assert_eq!(accessory.motion_sensitivity, Some(99));
            }
            _ => panic!("expected SetAccessoryState"),
        }
    }

    #[test]
    fn action_refresh_takes_precedence() {
        let cmd = parse_homecore_command(json!({
            "action": "refresh",
            "enabled": false,
            "motion_sensitivity": 1
        }));
        match cmd {
            PluginCommand::Refresh => {}
            _ => panic!("expected Refresh"),
        }
    }

    #[test]
    fn parses_pair_bridge_action() {
        let cmd = parse_homecore_command(json!({ "action": "pair_bridge" }));
        match cmd {
            PluginCommand::PairBridge => {}
            _ => panic!("expected PairBridge"),
        }
    }

    #[test]
    fn parses_entertainment_actions() {
        let activate = parse_homecore_command(json!({
            "action": "activate_entertainment",
            "config_id": "abc"
        }));
        match activate {
            PluginCommand::SetEntertainmentActive { config_id, active } => {
                assert_eq!(config_id.as_deref(), Some("abc"));
                assert!(active);
            }
            _ => panic!("expected SetEntertainmentActive(activate)"),
        }

        let deactivate = parse_homecore_command(json!({
            "action": "deactivate_entertainment"
        }));
        match deactivate {
            PluginCommand::SetEntertainmentActive { config_id, active } => {
                assert!(config_id.is_none());
                assert!(!active);
            }
            _ => panic!("expected SetEntertainmentActive(deactivate)"),
        }
    }

    #[test]
    fn parses_advanced_light_fields() {
        let cmd = parse_homecore_command(json!({
            "effect": "candle",
            "dynamic_speed": 1.5,
            "gradient_points": [
                { "x": 0.1, "y": 0.2 },
                { "x": 2.0, "y": -1.0 }
            ]
        }));

        match cmd {
            PluginCommand::SetLightState(light) => {
                assert_eq!(light.effect.as_deref(), Some("candle"));
                assert_eq!(light.dynamic_speed, Some(1.0));
                assert_eq!(light.gradient_points.as_ref().map(Vec::len), Some(2));
                let second = light.gradient_points.unwrap()[1];
                assert_eq!(second, (1.0, 0.0));
            }
            _ => panic!("expected SetLightState"),
        }
    }

    #[test]
    fn parses_stop_dynamic_action_as_light_command() {
        let cmd = parse_homecore_command(json!({ "action": "stop_dynamic" }));

        match cmd {
            PluginCommand::SetLightState(light) => {
                assert_eq!(light.effect.as_deref(), Some("no_effect"));
                assert_eq!(light.dynamic_speed, Some(0.0));
                assert!(light.on.is_none());
                assert!(light.brightness_pct.is_none());
            }
            _ => panic!("expected SetLightState"),
        }
    }

    #[test]
    fn parses_identify_action_as_light_command() {
        let cmd = parse_homecore_command(json!({ "action": "identify" }));

        match cmd {
            PluginCommand::SetLightState(light) => {
                assert_eq!(light.identify, Some(true));
                assert!(light.effect.is_none());
                assert!(light.dynamic_speed.is_none());
            }
            _ => panic!("expected SetLightState"),
        }
    }

    fn light(payload: Value) -> LightCommand {
        match parse_homecore_command(payload.clone()) {
            PluginCommand::SetLightState(l) => l,
            other => panic!("expected SetLightState for {payload}, got {other:?}"),
        }
    }

    /// The declared `brightness_step` action and the bare field reach the
    /// same command.
    #[test]
    fn brightness_step_is_taken_as_an_action_or_a_field() {
        for payload in [
            json!({ "action": "brightness_step", "brightness_step": -20 }),
            json!({ "brightness_step": -20 }),
        ] {
            assert_eq!(light(payload).brightness_step, Some(-20.0));
        }
        assert_eq!(
            light(json!({ "action": "brightness_step", "brightness_step": 400 })).brightness_step,
            Some(100.0)
        );
        assert!(matches!(
            parse_homecore_command(json!({ "action": "brightness_step" })),
            PluginCommand::Invalid(_)
        ));
    }

    /// One point is not a gradient: refused in words rather than sent for
    /// the bridge to refuse.
    #[test]
    fn a_gradient_needs_two_points() {
        let p = json!({ "x": 0.3, "y": 0.3 });
        match parse_homecore_command(json!({ "gradient_points": [p] })) {
            PluginCommand::Invalid(why) => assert!(why.contains("at least 2"), "{why}"),
            other => panic!("expected Invalid, got {other:?}"),
        }
        let l = light(json!({ "gradient_points": [p, p] }));
        assert_eq!(l.gradient_points.map(|g| g.len()), Some(2));
    }

    /// 0 % is off — Hue would read a brightness of 0 as its dimmest step.
    #[test]
    fn zero_brightness_is_off() {
        let l = light(json!({ "brightness_pct": 0 }));
        assert_eq!(l.on, Some(false));
        assert_eq!(l.brightness_pct, None);
        let l = light(json!({ "on": true, "brightness_pct": 0 }));
        assert_eq!(l.on, Some(false));
        let l = light(json!({ "brightness_pct": -3 }));
        assert_eq!(l.on, Some(false));
    }

    #[test]
    fn a_level_turns_the_light_on_and_tops_out_at_100() {
        let l = light(json!({ "brightness_pct": 1 }));
        assert_eq!((l.on, l.brightness_pct), (Some(true), Some(1.0)));
        let l = light(json!({ "brightness_pct": 0.5 }));
        assert_eq!((l.on, l.brightness_pct), (Some(true), Some(0.5)));
        let l = light(json!({ "brightness_pct": 100 }));
        assert_eq!(l.brightness_pct, Some(100.0));
        let l = light(json!({ "brightness_pct": 140 }));
        assert_eq!(l.brightness_pct, Some(100.0));
        // An explicit off with a level stays off.
        let l = light(json!({ "on": false, "brightness_pct": 40 }));
        assert_eq!(l.on, Some(false));
    }

    #[test]
    fn kelvin_is_declared_and_mirek_still_taken_quietly() {
        assert_eq!(
            light(json!({ "color_temp": 2000 })).color_temp_mirek,
            Some(500)
        );
        assert_eq!(
            light(json!({ "color_temp": 6500 })).color_temp_mirek,
            Some(154)
        );
        assert_eq!(
            light(json!({ "color_temp_mirek": 366 })).color_temp_mirek,
            Some(366)
        );
        assert_eq!(
            light(json!({ "color_temp_mirek": 9 })).color_temp_mirek,
            Some(153)
        );
        // Kelvin wins when both come.
        let l = light(json!({ "color_temp": 2000, "color_temp_mirek": 153 }));
        assert_eq!(l.color_temp_mirek, Some(500));
    }

    #[test]
    fn a_fade_is_transition_ms_and_duration_ms_is_still_taken() {
        let l = light(json!({ "on": true, "transition_ms": 400 }));
        assert_eq!(l.transition_ms, Some(400));
        let l = light(json!({ "on": true, "duration_ms": 700 }));
        assert_eq!(l.transition_ms, Some(700));
        let l = light(json!({ "on": true, "transition_ms": 10_000_000 }));
        assert_eq!(l.transition_ms, Some(6_000_000));
        match parse_homecore_command(json!({ "action": "activate", "transition_ms": 2000 })) {
            PluginCommand::ActivateScene { recall, .. } => {
                assert_eq!(recall.transition_ms, Some(2000))
            }
            other => panic!("expected ActivateScene, got {other:?}"),
        }
    }

    #[test]
    fn effect_speed_is_not_hues_speed() {
        // `effect_speed` is WLED's 0–255; Hue's own idea is `dynamic_speed`.
        assert!(matches!(
            parse_homecore_command(json!({ "effect_speed": 0.5 })),
            PluginCommand::Invalid(_)
        ));
    }

    #[test]
    fn a_signal_runs_for_duration_secs() {
        let secs = |p: Value| match parse_homecore_command(p) {
            PluginCommand::SetLightState(LightCommand {
                signal: Some(s), ..
            }) => s.duration_ms,
            other => panic!("expected a signal, got {other:?}"),
        };
        assert_eq!(
            secs(json!({ "action": "signal", "duration_secs": 8 })),
            8_000
        );
        assert_eq!(
            secs(json!({ "action": "signal", "duration_ms": 3000 })),
            3_000
        );
        assert_eq!(secs(json!({ "action": "signal" })), 5_000);
    }

    /// A colour flash goes out with its colours, and one Hue would refuse
    /// for the wrong number of them is refused here, in words.
    #[test]
    fn a_colour_signal_carries_the_colours_it_needs() {
        let colors = |p: Value| match parse_homecore_command(p) {
            PluginCommand::SetLightState(LightCommand {
                signal: Some(s), ..
            }) => Ok(s.colors),
            PluginCommand::Invalid(why) => Err(why),
            other => panic!("expected a signal, got {other:?}"),
        };
        let red = json!({ "x": 0.7, "y": 0.3 });
        let blue = json!({ "x": 0.15, "y": 0.06 });
        assert_eq!(
            colors(json!({ "action": "signal", "kind": "on_off_color", "color": red })),
            Ok(vec![(0.7, 0.3)])
        );
        assert_eq!(
            colors(json!({ "action": "signal", "kind": "alternating",
                           "color": red, "second_color": blue })),
            Ok(vec![(0.7, 0.3), (0.15, 0.06)])
        );
        assert_eq!(
            colors(json!({ "action": "signal", "kind": "alternating", "colors": [red, blue] })),
            Ok(vec![(0.7, 0.3), (0.15, 0.06)])
        );
        // A plain blink sends no colour even if one came with it.
        assert_eq!(
            colors(json!({ "action": "signal", "kind": "on_off", "color": red })),
            Ok(vec![])
        );
        for bad in [
            json!({ "action": "signal", "kind": "on_off_color" }),
            json!({ "action": "signal", "kind": "on_off_color", "colors": [red, blue] }),
            json!({ "action": "signal", "kind": "alternating", "color": red }),
            json!({ "action": "signal", "kind": "strobe" }),
        ] {
            assert!(colors(bad.clone()).is_err(), "{bad}");
        }
    }

    /// A command this plugin does not understand — an action it does not
    /// have, an action missing what it needs, a value of the wrong type — is
    /// refused for what it is. It used to fall through to the raw bridge
    /// request, which answered "raw command requires string field 'path'".
    #[test]
    fn a_command_it_does_not_understand_is_not_a_raw_request() {
        for payload in [
            json!({ "action": "rename" }),
            json!({ "action": "save_scene", "name": "  " }),
            json!({ "action": "frobnicate" }),
            json!({ "transition_ms": 500 }),
            json!({ "brightness_pct": "50" }),
            json!({ "color_xy": { "x": 0.3 } }),
        ] {
            let cmd = parse_homecore_command(payload.clone());
            assert!(
                !matches!(cmd, PluginCommand::Raw(_)),
                "{payload} became a raw bridge request"
            );
            assert!(matches!(cmd, PluginCommand::Invalid(_)), "{payload}");
        }
        match parse_homecore_command(json!({ "action": "rename" })) {
            PluginCommand::Invalid(why) => assert_eq!(why, "rename needs a name"),
            other => panic!("{other:?}"),
        }
        match parse_homecore_command(json!({ "action": "frobnicate" })) {
            PluginCommand::Invalid(why) => assert_eq!(why, "unknown action 'frobnicate'"),
            other => panic!("{other:?}"),
        }
        // A raw request is still one: it names its path.
        assert!(matches!(
            parse_homecore_command(json!({ "method": "GET", "path": "/clip/v2/resource/light" })),
            PluginCommand::Raw(_)
        ));
    }

    #[test]
    fn a_group_names_its_scene_with_scene_id_or_scene() {
        for payload in [
            json!({ "action": "activate", "scene_id": "abc" }),
            json!({ "action": "activate", "scene": "abc" }),
        ] {
            match parse_homecore_command(payload.clone()) {
                PluginCommand::ActivateScene { scene_id, .. } => {
                    assert_eq!(scene_id.as_deref(), Some("abc"), "{payload}")
                }
                other => panic!("expected ActivateScene, got {other:?}"),
            }
        }
    }
}
