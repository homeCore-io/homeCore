//! What a keypad, Pico or VCRX reports and accepts, declared for any client.
//!
//! Buttons were the long-standing gap: a Pico fires `~DEVICE` press events all
//! day, but nothing ever said *which* buttons it has. `dbxml.rs` has parsed the
//! list since discovery was written — it was just kept for LED queries and
//! never published, so a rule editor asking "which button?" had nothing to
//! offer but a number box.
//!
//! `available_buttons` fixes that, and the action declarations give the two
//! commands these devices accept a typed form instead of a raw JSON payload.

use plugin_sdk_rs::device_actions::{with_actions, Action, Param, Source};
use plugin_sdk_rs::types::schema::{
    AttributeCategory, AttributeKind, AttributeOption, AttributeSchema, BoolStates, DeviceSchema,
    StateLabel,
};
use serde_json::Value;

use crate::config::{DeviceConfig, DeviceKind, SceneConfig};
use crate::labels::Labels;
use crate::lip::protocol::led_component_for_phantom_button;

fn ro(kind: AttributeKind, display: &str) -> AttributeSchema {
    AttributeSchema {
        kind,
        // Button state is reported, never written: a rule presses a button
        // with `press_button`, it does not assign "press" to an attribute.
        writable: false,
        display_name: Some(display.to_string()),
        ..Default::default()
    }
}

/// A writable attribute, with its range where it has one.
fn rw(kind: AttributeKind, display: &str, unit: Option<&str>) -> AttributeSchema {
    AttributeSchema {
        kind,
        writable: true,
        display_name: Some(display.to_string()),
        unit: unit.map(str::to_string),
        ..Default::default()
    }
}

/// **What a dimmer is, said out loud.**
///
/// `translate_output_state` has always published `brightness_pct` and
/// `translate_command` has always accepted it — the level round trip works and
/// always has. What was missing was the *declaration*, and a client that will
/// not offer a control the plugin has not promised is left with nothing to
/// draw: every Lutron dimmer in the house showed a brightness it could read
/// and a slider it could not move. The owner, on the Office's Overhead: *"The
/// brightness shows 25% but there's no visible bar."*
///
/// Only the kinds that really take one. A Switch is on or off, a Pico accepts
/// nothing at all, and declaring a level for either would be the opposite
/// mistake.
/// A percentage the zone reports to a tenth: `brightness_pct`, `speed_pct`,
/// `position` — decimals, 0–100, as the shared vocabulary has them.
fn pct(display: &str) -> AttributeSchema {
    AttributeSchema {
        min: Some(0.0),
        max: Some(100.0),
        ..rw(AttributeKind::Float, display, Some("%"))
    }
}

/// `transition_ms`: the fade for the level change it is sent with. Written
/// alongside a level or `on`, never on its own; it is not published.
fn transition_ms() -> AttributeSchema {
    AttributeSchema {
        min: Some(0.0),
        category: Some(AttributeCategory::Config),
        ..rw(AttributeKind::Integer, "Fade", Some("ms"))
    }
}

fn output_attributes(kind: &DeviceKind) -> Option<Vec<(String, AttributeSchema)>> {
    match kind {
        // One brightness, in percent. The 0–255 `brightness` twin is gone:
        // the shared name is `brightness_pct`, and a second scale for the
        // same fact was one a reader had to guess at.
        DeviceKind::Dimmer => Some(vec![
            ("on".into(), rw(AttributeKind::Bool, "Power", None)),
            ("brightness_pct".into(), pct("Brightness")),
            ("transition_ms".into(), transition_ms()),
        ]),
        DeviceKind::Switch => Some(vec![("on".into(), rw(AttributeKind::Bool, "Power", None))]),
        // The ladder `translate_output_state` reports and `translate_command`
        // accepts, in both of the forms it accepts it: the named speed a
        // person picks, and the percentage the zone level really is.
        DeviceKind::FanControl => Some(vec![
            ("on".into(), rw(AttributeKind::Bool, "Power", None)),
            (
                "speed".into(),
                AttributeSchema {
                    options: Some(
                        FAN_SPEEDS
                            .iter()
                            .copied()
                            .map(AttributeOption::from)
                            .collect::<Vec<_>>(),
                    ),
                    ..rw(AttributeKind::Enum, "Speed", None)
                },
            ),
            ("speed_pct".into(), pct("Speed")),
            ("transition_ms".into(), transition_ms()),
        ]),
        // A shade reports where it is; raising, lowering and stopping are
        // verbs, and are declared as actions rather than invented attributes.
        DeviceKind::Shade => Some(vec![("position".into(), pct("Position"))]),
        _ => None,
    }
}

/// The speeds a Maestro fan controller has, in the order a person reads them.
///
/// One list, used for the declaration and by the tests that check it against
/// `translate_command` — a speed that is offered but not accepted is a control
/// that does nothing.
pub const FAN_SPEEDS: [&str; 5] = ["off", "low", "medium", "medium-high", "high"];

/// The momentary verbs an output accepts that are not attribute writes.
fn output_actions(kind: &DeviceKind) -> Vec<Action> {
    match kind {
        DeviceKind::Shade => vec![
            Action::new("raise")
                .label("Raise the shade")
                .category("Movement")
                .icon("arrow-up")
                .sentence("raise {device}"),
            Action::new("lower")
                .label("Lower the shade")
                .category("Movement")
                .icon("arrow-down")
                .sentence("lower {device}"),
            Action::new("stop")
                .label("Stop the shade")
                .category("Movement")
                .icon("stop")
                .sentence("stop {device}"),
        ],
        _ => vec![],
    }
}

/// Activating is the whole of what a scene — phantom or contact-closure — does.
fn activate_action() -> Action {
    Action::new("activate")
        .label("Activate the scene")
        .category("Scenes")
        .icon("scene")
        .sentence("activate {device}")
}

#[cfg(test)]
pub fn device_schema_json(cfg: &DeviceConfig) -> Option<Value> {
    device_schema_json_named(cfg, &Labels::new())
}

/// The schema for one device, or `None` for kinds with nothing to declare.
/// `labels` are the household's names for its buttons.
///
/// A Pico gets one: it sends no commands to the repeater (truly read-only
/// hardware), but its button catalogue is exactly what a trigger picker
/// needs, and its buttons can still be named.
pub fn device_schema_json_named(cfg: &DeviceConfig, labels: &Labels) -> Option<Value> {
    if let Some(attrs) = output_attributes(&cfg.kind) {
        let schema = DeviceSchema {
            attributes: attrs.into_iter().collect(),
            ..Default::default()
        };
        let actions = output_actions(&cfg.kind);
        return if actions.is_empty() {
            serde_json::to_value(&schema).ok()
        } else {
            Some(with_actions(&schema, actions))
        };
    }

    // `occupied`, the shared name. The group used to publish the same
    // reading a second time as `occupancy`; one name is enough.
    if cfg.kind == DeviceKind::OccupancyGroup {
        let occupied = AttributeSchema {
            states: Some(BoolStates {
                when_true: StateLabel::verbed("occupied", "detects occupancy"),
                when_false: StateLabel::verbed("vacant", "becomes vacant"),
            }),
            ..ro(AttributeKind::Bool, "Occupied")
        };
        let schema = DeviceSchema {
            attributes: [("occupied".to_string(), occupied)].into_iter().collect(),
            ..Default::default()
        };
        return serde_json::to_value(&schema).ok();
    }

    // A pulsed CCO is published as a scene because that is how it behaves: it
    // takes `activate`, never latches, and — the Integration Guide is explicit
    // that momentary outputs must not be queried — reports nothing at all. An
    // empty attribute set is the honest declaration, not a missing one.
    if cfg.kind == DeviceKind::CcoPulsed {
        return Some(with_actions(
            &DeviceSchema::default(),
            vec![activate_action()],
        ));
    }

    match cfg.kind {
        DeviceKind::Keypad | DeviceKind::Vcrx | DeviceKind::Pico => {}
        _ => return None,
    }

    let mut attrs = std::collections::HashMap::new();
    if !cfg.all_buttons.is_empty() {
        attrs.insert(
            "available_buttons".into(),
            ro(AttributeKind::Json, "Buttons"),
        );
    }
    // Every button gets an attribute, whether it has ever been pressed or not.
    // A button only appears in state after someone presses it, so listing them
    // from the schema is what makes an untouched keypad show all six — and
    // they are all pressable from the UI regardless.
    for (b, label) in buttons_named(cfg, labels) {
        attrs.insert(format!("button_{b}"), ro(AttributeKind::String, &label));
    }
    // What each button is called, by number: the household's name, else
    // the engraving, else what it does. What a screen draws on a keypad.
    if !cfg.all_buttons.is_empty() || !labels.is_empty() {
        attrs.insert(
            "button_names".into(),
            ro(AttributeKind::Json, "Button names"),
        );
    }

    // **A keypad's news is which button was pressed.** `button_N` accumulates
    // the last action per button, so the state says which buttons have ever
    // fired and in no order; `last_button` is the one fact that answers "what
    // just happened here", and a client summarising a Pico reads it.
    attrs.insert(
        "last_button".to_string(),
        ro(AttributeKind::Integer, "Last button"),
    );
    attrs.insert(
        "last_button_name".to_string(),
        ro(AttributeKind::String, "Last button pressed"),
    );
    // homeCore's button trigger reads these: the button's number, set for a
    // moment as it happens and cleared at once.
    for (k, label) in [
        ("pushed", "Button pushed"),
        ("held", "Button held"),
        ("released", "Button released"),
        ("double_tapped", "Button double-tapped"),
    ] {
        attrs.insert(k.to_string(), ro(AttributeKind::Integer, label));
    }

    // One per button that has an LED — 0 off, 1 on, 2 slow flash, 3 rapid.
    // Only the buttons this device reports an LED for: `cfg.buttons` is the
    // list discovery kept precisely because it holds the ones with LEDs.
    for b in &cfg.buttons {
        attrs.insert(
            format!("led_{b}"),
            AttributeSchema {
                min: Some(0.0),
                max: Some(3.0),
                category: Some(AttributeCategory::Diagnostic),
                ..ro(AttributeKind::Integer, &format!("Button {b} LED"))
            },
        );
    }

    // A contact-closure input is a contact: `open`, true when open. A VCRX
    // has several on the one device, so each is `cci_{N}_open` — the shared
    // meaning, numbered — rather than the `"open"`/`"closed"` strings it was.
    for c in &cfg.ccis {
        attrs.insert(
            cci_attribute(*c),
            AttributeSchema {
                states: Some(BoolStates {
                    when_true: StateLabel::verbed("open", "opens"),
                    when_false: StateLabel::verbed("closed", "closes"),
                }),
                ..ro(AttributeKind::Bool, &format!("{} open", cci_name(*c)))
            },
        );
    }

    let schema = DeviceSchema {
        attributes: attrs,
        ..Default::default()
    };

    let button_param = || {
        let p = Param::int("button").label("Button").required();
        if cfg.all_buttons.is_empty() {
            p
        } else {
            // The catalogue convention: the list is the device's own, so a
            // client offers this keypad's actual buttons — by engraving, since
            // that is what is printed on the wall, while still sending the
            // number the protocol wants.
            p.options_from(
                Source::attribute("available_buttons")
                    .label_key("name")
                    .value_key("number"),
            )
        }
    };
    // Naming a button is the household's, kept by the plugin; nothing goes
    // to the repeater, so a Pico takes it too.
    let name_action = Action::new("set_button_name")
        .label("Name a button")
        .category("Buttons")
        .icon("edit")
        .description(
            "What the household calls it. Leave the name empty to go back to the engraving.",
        )
        .sentence("call button {button} on {device} {name}")
        .param(button_param())
        .param(Param::string("name").label("Name"));

    // A Pico sends nothing to the repeater: `translate_command` returns an
    // empty command list for it, so a press or an LED would be a control
    // that does nothing.
    if cfg.kind == DeviceKind::Pico {
        return Some(with_actions(&schema, vec![name_action]));
    }

    Some(with_actions(
        &schema,
        vec![
            Action::new("press_button")
                .label("Press a button")
                .category("Buttons")
                .icon("remote")
                .sentence("press button {button} on {device}")
                .param(button_param()),
            Action::new("set_led")
                .label("Set a button LED")
                .category("Buttons")
                .icon("lightbulb")
                .description("LED component is the button number + 80; the offset is applied here.")
                .sentence("set the LED of button {button} on {device} to {state}")
                .param(button_param())
                .param(
                    Param::enum_("state")
                        .label("LED")
                        .required()
                        .labelled_options([
                            ("0", "Off"),
                            ("1", "On"),
                            ("2", "Slow flash"),
                            ("3", "Rapid flash"),
                        ])
                        .default("1"),
                ),
            name_action,
        ],
    ))
}

/// **What a phantom scene is, including whether it can be read back.**
///
/// Every scene takes `activate`. What differs between them is whether anything
/// comes back: a scene's state is its phantom button's LED, and RadioRA 2 only
/// reports one where the programming assigned one — an unassigned button
/// answers 255, which is not a state at all. So the house has scenes that
/// genuinely report on/off and scenes whose `on` is only what this plugin
/// optimistically wrote when it pressed the button, and a client that cannot
/// tell them apart shows a confident toggle for both.
///
/// `reports_state` is learned, not configured: it turns true the first time a
/// real LED state arrives for the scene, and the schema is republished. Until
/// then the scene declares the action and nothing to read.
pub fn scene_schema_json(reports_state: bool) -> Value {
    let mut attrs = std::collections::HashMap::new();
    // Which phantom button this scene is, and — when there is one — which LED
    // reports it. Declared and published so "supports status" is something a
    // client can *show*, with the plumbing behind it, rather than a fact it
    // has to infer from an attribute being absent. It is also the first thing
    // anyone needs when a scene will not report: the button is right, the LED
    // was never assigned.
    attrs.insert(
        "phantom_button".to_string(),
        AttributeSchema {
            category: Some(AttributeCategory::Diagnostic),
            ..ro(AttributeKind::Integer, "Phantom button")
        },
    );
    if !reports_state {
        // **The scene still publishes an `active`, and it is not a reading.**
        // `publish_scene_initial_states` writes `active: false` and an
        // activation optimistically writes `active: true`; for a scene with no
        // LED nothing ever confirms either. Declaring it primary would hand a client a
        // confident toggle over a value nothing checks — but leaving it
        // undeclared leaves a value on the device that nothing can label at
        // all. Diagnostic says both: it is there, and it is not the answer.
        attrs.insert(
            "active".to_string(),
            AttributeSchema {
                category: Some(AttributeCategory::Diagnostic),
                states: Some(BoolStates {
                    when_true: StateLabel::verbed("last activated", "was activated"),
                    when_false: StateLabel::new("not activated since restart"),
                }),
                ..ro(AttributeKind::Bool, "Last activation (unconfirmed)")
            },
        );
    }
    if reports_state {
        attrs.insert(
            "led_component".to_string(),
            AttributeSchema {
                category: Some(AttributeCategory::Diagnostic),
                ..ro(AttributeKind::Integer, "Status LED")
            },
        );
        attrs.insert(
            "active".to_string(),
            AttributeSchema {
                // Written by pressing the button, never by assigning to
                // `active` — `handle_homecore_command` dispatches a scene on
                // `activate` alone, so a writable one would be a control that
                // does nothing.
                states: Some(BoolStates {
                    when_true: StateLabel::verbed("active", "activates"),
                    when_false: StateLabel::verbed("inactive", "deactivates"),
                }),
                ..ro(AttributeKind::Bool, "Active")
            },
        );
    }
    let schema = DeviceSchema {
        attributes: attrs,
        ..Default::default()
    };
    with_actions(&schema, vec![activate_action()])
}

/// **What a timeclock event is: a switch that can also be fired by hand.**
///
/// `enabled` is writable because enabling one is what an operator does with
/// it, and it matches what the device publishes — the wire key was `enable`
/// while the state said `enabled`, so a client echoing back what it read was
/// ignored. Both spellings are accepted now.
///
/// The value is optimistic: RA2 has no query for an individual event's
/// enabled state, so what is published is what this plugin last sent. There is
/// no better source, and saying nothing would leave a client unable to show
/// the switch at all.
pub fn timeclock_schema_json() -> Value {
    let mut attrs = std::collections::HashMap::new();
    attrs.insert(
        "enabled".to_string(),
        AttributeSchema {
            states: Some(BoolStates {
                when_true: StateLabel::verbed("enabled", "is enabled"),
                when_false: StateLabel::verbed("disabled", "is disabled"),
            }),
            ..rw(AttributeKind::Bool, "Enabled", None)
        },
    );
    let schema = DeviceSchema {
        attributes: attrs,
        ..Default::default()
    };
    with_actions(
        &schema,
        vec![Action::new("execute")
            .label("Run the event now")
            .category("Timeclock")
            .icon("play")
            .description("Fires the event once, for testing. Does not change its schedule.")
            .sentence("run {device} now")],
    )
}

/// What a scene publishes about its own plumbing, to fill the attributes
/// [`scene_schema_json`] declares.
///
/// `include_led` only once the repeater has **answered** for this scene: a
/// state publish cannot unsay a key, so naming an LED before knowing there is
/// one would leave a stale `led_component` on every Pico-tied scene for the
/// life of the retained topic. Absent until confirmed, then published once.
pub fn scene_plumbing_state(cfg: &SceneConfig, include_led: bool) -> Value {
    let mut state = serde_json::json!({ "phantom_button": cfg.button_component });
    if include_led {
        state["led_component"] =
            serde_json::json!(led_component_for_phantom_button(cfg.button_component));
    }
    state
}

/// What a contact-closure input is called. A visor receiver's two inputs are
/// components 32 and 33 — its "Input 1" and "Input 2" — and calling them
/// "Input 32" named a socket nobody can find on the box.
pub fn cci_name(component: u32) -> String {
    match component {
        32 => "Input 1".into(),
        33 => "Input 2".into(),
        c => format!("Input {c}"),
    }
}

/// The attribute a contact-closure input publishes: `cci_{N}_open`.
pub fn cci_attribute(component: u32) -> String {
    format!("cci_{component}_open")
}

/// What a contact-closure event means for its `open` attribute. The repeater
/// reports a closed contact as a press (3) and an open one as a release (4).
pub fn cci_open(closed: bool) -> bool {
    !closed
}

/// Keys this device used to publish under names it no longer uses, as a
/// partial that removes them. Published once at
/// registration so a retained state does not carry a stale `brightness`,
/// `occupancy` or `cci_N` string after the plugin moved on.
pub fn retired_state(cfg: &DeviceConfig) -> Option<Value> {
    let mut keys: Vec<String> = match cfg.kind {
        DeviceKind::Dimmer => vec!["brightness".into()],
        DeviceKind::OccupancyGroup => vec!["occupancy".into()],
        _ => vec![],
    };
    keys.extend(cfg.ccis.iter().map(|c| format!("cci_{c}")));
    if keys.is_empty() {
        return None;
    }
    Some(plugin_sdk_rs::removal_patch(
        keys.iter().map(String::as_str),
    ))
}

/// Number and engraving for every button, with a sensible name where Lutron
/// engraved nothing.
#[cfg(test)]
pub fn buttons_with_labels(cfg: &DeviceConfig) -> Vec<(u32, String)> {
    buttons_named(cfg, &Labels::new())
}

/// Number and name for every button: the household's name when it gave one,
/// else the engraving, else a sensible name where Lutron engraved nothing.
pub fn buttons_named(cfg: &DeviceConfig, labels: &Labels) -> Vec<(u32, String)> {
    cfg.all_buttons
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let engraved = cfg.button_names.get(i).map(String::as_str).unwrap_or("");
            let label = if let Some(named) = labels.get(b) {
                named.clone()
            } else if engraved.is_empty() {
                unengraved_name(&cfg.kind, *b).map_or_else(|| format!("Button {b}"), str::to_string)
            } else {
                engraved.to_string()
            };
            (*b, label)
        })
        .collect()
}

/// What a button nobody engraved is, where its component number says.
///
/// A seeTouch keypad's raise and lower rockers are components 16–19 (top
/// pair 16/17, bottom pair 18/19, per the Integration Guide) and carry no
/// engraving, so they read "Button 18" and "Button 19" in every picker and
/// sentence — on a keypad whose other buttons say "Outside" and "Deck". A
/// Pico's raise and lower are 5 and 6; its On, Favorite and Off are 2, 3
/// and 4, on the 5-button and the 2-button (2 and 4) alike. Anything else
/// keeps its number: an unengraved programmed button is the installer's to
/// name.
fn unengraved_name(kind: &DeviceKind, component: u32) -> Option<&'static str> {
    match (kind, component) {
        (DeviceKind::Keypad, 16 | 18) => Some("Lower"),
        (DeviceKind::Keypad, 17 | 19) => Some("Raise"),
        (DeviceKind::Pico, 2) => Some("On"),
        (DeviceKind::Pico, 3) => Some("Favorite"),
        (DeviceKind::Pico, 4) => Some("Off"),
        (DeviceKind::Pico, 5) => Some("Raise"),
        (DeviceKind::Pico, 6) => Some("Lower"),
        _ => None,
    }
}

/// The state a device publishes about its own buttons, merged into its first
/// state publish and again whenever a button is named. `None` when discovery
/// never learned them and nobody has named one.
///
/// `available_buttons` is objects rather than bare numbers so a client can
/// show the name and send the number — `label_key` / `value_key` on the
/// action parameter. `button_names` is the same names keyed by number, for
/// a screen drawing the keypad; it also carries a name given to a button
/// discovery never listed.
#[cfg(test)]
pub fn button_catalogue(cfg: &DeviceConfig) -> Option<Value> {
    button_catalogue_named(cfg, &Labels::new())
}

pub fn button_catalogue_named(cfg: &DeviceConfig, labels: &Labels) -> Option<Value> {
    if cfg.all_buttons.is_empty() && labels.is_empty() {
        return None;
    }
    let named = buttons_named(cfg, labels);
    let mut names = serde_json::Map::new();
    for (number, name) in &named {
        names.insert(number.to_string(), serde_json::json!(name));
    }
    for (number, name) in labels {
        names
            .entry(number.to_string())
            .or_insert_with(|| serde_json::json!(name));
    }
    let mut out = serde_json::json!({ "button_names": names });
    if !cfg.all_buttons.is_empty() {
        let list: Vec<Value> = named
            .into_iter()
            .map(|(number, name)| serde_json::json!({ "number": number, "name": name }))
            .collect();
        out["available_buttons"] = serde_json::json!(list);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(kind: DeviceKind, all_buttons: Vec<u32>) -> DeviceConfig {
        DeviceConfig {
            integration_id: 1,
            name: "Test".into(),
            kind,
            area: None,
            fade_secs: None,
            invert_position: false,
            buttons: vec![],
            all_buttons,
            button_names: vec![],
            ccis: vec![],
        }
    }

    /// The whole point: a Pico has no LEDs, so the old `buttons` list is empty
    /// for it, and it still has buttons a person presses.
    #[test]
    fn a_pico_publishes_its_buttons_and_only_a_naming_action() {
        let v = device_schema_json(&cfg(DeviceKind::Pico, vec![2, 3, 4, 5, 6])).unwrap();
        assert!(v["attributes"]["available_buttons"].is_object());
        assert!(v["attributes"]["button_2"].is_object());
        // Nothing it sends the repeater: only naming its buttons, which the
        // plugin keeps.
        let ids: Vec<&str> = v["actions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["id"].as_str())
            .collect();
        assert_eq!(ids, ["set_button_name"]);
    }

    #[test]
    fn a_keypad_declares_press_and_led_against_its_own_buttons() {
        let v = device_schema_json(&cfg(DeviceKind::Keypad, vec![1, 2, 3])).unwrap();
        let actions = v["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[2]["id"], "set_button_name");

        let press = &actions[0];
        assert_eq!(press["id"], "press_button");
        assert_eq!(
            press["params"][0]["options_from"]["attribute"]["attribute"],
            "available_buttons"
        );

        let led = &actions[1];
        assert_eq!(led["id"], "set_led");
        assert_eq!(led["params"][1]["options"][2]["label"], "Slow flash");
    }

    /// A config written before discovery learned buttons must still work — it
    /// simply offers a number rather than a list.
    #[test]
    fn no_catalogue_leaves_a_plain_number_param() {
        let v = device_schema_json(&cfg(DeviceKind::Keypad, vec![])).unwrap();
        let press = &v["actions"][0];
        assert_eq!(press["params"][0]["kind"], "int");
        assert!(press["params"][0].get("options_from").is_none());
        // No catalogue means no per-button attributes — but a keypad still
        // reports which button was pressed, and that is the news — as the
        // last one, and as the button trigger's four events.
        let attrs = v["attributes"].as_object().unwrap();
        assert_eq!(attrs.len(), 6);
        assert!(attrs.contains_key("last_button"));
        assert!(attrs.contains_key("last_button_name"));
    }

    #[test]
    fn a_dimmer_has_no_button_schema() {
        // It has a schema now — its level, which it always accepted and never
        // declared — but nothing about buttons, which is what this has always
        // been about. A dimmer has no buttons and takes no press.
        let v = device_schema_json(&cfg(DeviceKind::Dimmer, vec![])).unwrap();
        let attrs = v["attributes"].as_object().unwrap();
        assert!(!attrs.keys().any(|k| k.starts_with("button")));
        assert!(attrs.get("available_buttons").is_none());
        assert!(v.get("actions").is_none());
    }

    #[test]
    fn the_catalogue_is_omitted_when_unknown() {
        assert!(button_catalogue(&cfg(DeviceKind::Pico, vec![])).is_none());
    }

    /// Engravings are what is printed on the wall, so they are what a person
    /// picks by — while the number is still what goes on the wire.
    #[test]
    fn the_catalogue_carries_engravings() {
        let mut c = cfg(DeviceKind::Keypad, vec![1, 2, 3]);
        c.button_names = vec!["Overhead On".into(), String::new(), "All Off".into()];
        let v = button_catalogue(&c).unwrap();
        assert_eq!(
            v["available_buttons"],
            serde_json::json!([
                { "number": 1, "name": "Overhead On" },
                // No engraving — named for its number rather than left blank.
                { "number": 2, "name": "Button 2" },
                { "number": 3, "name": "All Off" },
            ])
        );
        // And the attribute a device sheet renders carries it too.
        let schema = device_schema_json(&c).unwrap();
        assert_eq!(
            schema["attributes"]["button_1"]["display_name"],
            "Overhead On"
        );
        assert_eq!(schema["attributes"]["button_2"]["display_name"], "Button 2");
    }

    /// A keypad's raise and lower rockers are never engraved; they are named
    /// for what they do rather than "Button 18". An unengraved ordinary
    /// button keeps its number — that one is the installer's to name.
    #[test]
    fn unengraved_rockers_are_named_for_what_they_do() {
        let mut k = cfg(DeviceKind::Keypad, vec![1, 5, 16, 17, 18, 19]);
        k.button_names = vec!["OH1 Toggle".into(), String::new()];
        let names: Vec<String> = buttons_with_labels(&k)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(
            names,
            ["OH1 Toggle", "Button 5", "Lower", "Raise", "Lower", "Raise"]
        );

        let p = cfg(DeviceKind::Pico, vec![2, 3, 4, 5, 6]);
        let names: Vec<String> = buttons_with_labels(&p)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(names, ["On", "Favorite", "Off", "Raise", "Lower"]);

        // An engraving always wins, and a VCRX's buttons are just numbered.
        let mut p2 = cfg(DeviceKind::Pico, vec![2, 4]);
        p2.button_names = vec!["Lamps".into(), String::new()];
        let names: Vec<String> = buttons_with_labels(&p2)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(names, ["Lamps", "Off"]);
        let v = cfg(DeviceKind::Vcrx, vec![18]);
        assert_eq!(buttons_with_labels(&v)[0].1, "Button 18");
    }

    /// The household's name wins over the engraving, which wins over the
    /// number; `button_names` says all of them by number.
    #[test]
    fn button_names_carry_the_households_names_over_the_engravings() {
        let mut c = cfg(DeviceKind::Keypad, vec![1, 2, 3, 18]);
        c.button_names = vec!["Scene 1".into(), "Scene 2".into(), String::new()];
        let labels: Labels = [(1, "Movie".to_string())].into_iter().collect();
        let v = button_catalogue_named(&c, &labels).unwrap();
        assert_eq!(
            v["button_names"],
            serde_json::json!({ "1": "Movie", "2": "Scene 2", "3": "Button 3", "18": "Lower" })
        );
        assert_eq!(v["available_buttons"][0]["name"], "Movie");
        // With no names given, the engravings from discovery.
        let plain = button_catalogue(&c).unwrap();
        assert_eq!(plain["button_names"]["1"], "Scene 1");
        // The device sheet and the pickers read the same names.
        let schema = device_schema_json_named(&c, &labels).unwrap();
        assert_eq!(schema["attributes"]["button_1"]["display_name"], "Movie");
        assert_eq!(schema["attributes"]["button_names"]["kind"], "json");
    }

    /// A config from before discovery knows no buttons, but a name given to
    /// one is still said.
    #[test]
    fn a_name_without_a_catalogue_is_still_said() {
        let c = cfg(DeviceKind::Keypad, vec![]);
        let labels: Labels = [(4, "Porch".to_string())].into_iter().collect();
        let v = button_catalogue_named(&c, &labels).unwrap();
        assert_eq!(v, serde_json::json!({ "button_names": { "4": "Porch" } }));
        assert!(button_catalogue_named(&c, &Labels::new()).is_none());
        let schema = device_schema_json_named(&c, &labels).unwrap();
        assert!(schema["attributes"].get("button_names").is_some());
        assert!(device_schema_json(&c).unwrap()["attributes"]
            .get("button_names")
            .is_none());
    }

    #[test]
    fn naming_a_button_is_declared_against_the_keypads_own_buttons() {
        let v = device_schema_json(&cfg(DeviceKind::Keypad, vec![1, 2])).unwrap();
        let name = v["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "set_button_name")
            .expect("declared");
        assert_eq!(
            name["params"][0]["options_from"]["attribute"]["attribute"],
            "available_buttons"
        );
        assert_eq!(name["params"][1]["name"], "name");
        assert_ne!(name["params"][1]["required"], true);
        plugin_sdk_rs::conformance::check_device_schema_json(&v).assert_ok();
        let pico = device_schema_json(&cfg(DeviceKind::Pico, vec![2, 4])).unwrap();
        plugin_sdk_rs::conformance::check_device_schema_json(&pico).assert_ok();
    }

    /// The picker must send a number while showing the engraving.
    #[test]
    fn the_button_param_maps_label_to_value() {
        let mut c = cfg(DeviceKind::Keypad, vec![1]);
        c.button_names = vec!["Overhead On".into()];
        let v = device_schema_json(&c).unwrap();
        let src = &v["actions"][0]["params"][0]["options_from"]["attribute"];
        assert_eq!(src["label_key"], "name");
        assert_eq!(src["value_key"], "number");
    }
}

#[cfg(test)]
mod output_schema_tests {
    use super::*;
    use crate::config::DeviceConfig;
    use crate::devices::DeviceEntry;
    use serde_json::json;

    fn cfg(kind: DeviceKind) -> DeviceConfig {
        DeviceConfig {
            integration_id: 1,
            name: "Test".into(),
            kind,
            area: None,
            fade_secs: None,
            invert_position: false,
            buttons: vec![],
            all_buttons: vec![],
            button_names: vec![],
            ccis: vec![],
        }
    }

    /// **A dimmer that never said it could be dimmed.**
    ///
    /// The level round trip has always worked — `translate_output_state`
    /// publishes `brightness_pct` and `translate_command` accepts it — but
    /// nothing declared it, and a client that refuses to offer a control the
    /// plugin has not promised had nothing to draw. Every Lutron dimmer in the
    /// house showed a brightness it could read and a slider it could not move.
    #[test]
    fn a_dimmer_declares_the_level_it_already_takes() {
        let v = device_schema_json(&cfg(DeviceKind::Dimmer)).expect("a schema");
        let attrs = v["attributes"].as_object().expect("attributes");
        let b = &attrs["brightness_pct"];
        assert_eq!(b["writable"], true);
        assert_eq!(b["min"], 0.0);
        assert_eq!(b["max"], 100.0);
        assert_eq!(b["unit"], "%");
        assert_eq!(attrs["on"]["writable"], true);
    }

    #[test]
    fn a_switch_declares_power_and_no_level() {
        // Declaring a level for something that is on or off would be the
        // opposite mistake: a slider that cannot mean anything.
        let v = device_schema_json(&cfg(DeviceKind::Switch)).expect("a schema");
        let attrs = v["attributes"].as_object().expect("attributes");
        assert_eq!(attrs["on"]["writable"], true);
        assert!(!attrs.contains_key("brightness_pct"));
    }

    /// The mirror of the promise: every speed offered is a speed the command
    /// path really takes. A picker listing "turbo" would be a control that
    /// does nothing.
    #[test]
    fn a_fan_declares_every_speed_it_accepts_and_no_others() {
        let v = device_schema_json(&cfg(DeviceKind::FanControl)).expect("a schema");
        let attrs = v["attributes"].as_object().expect("attributes");
        let offered: Vec<String> = attrs["speed"]["options"]
            .as_array()
            .expect("options")
            .iter()
            .map(|o| o.as_str().unwrap().to_string())
            .collect();
        assert_eq!(offered, FAN_SPEEDS);

        let dev = DeviceEntry::new(cfg(DeviceKind::FanControl), "lutron.1".into());
        for speed in FAN_SPEEDS {
            assert!(
                !dev.translate_command(&json!({ "speed": speed }), 0.0)
                    .is_empty(),
                "{speed} is offered but not accepted"
            );
        }
        assert!(dev
            .translate_command(&json!({ "speed": "turbo" }), 0.0)
            .is_empty());
    }

    #[test]
    fn a_fan_declares_the_percentage_and_the_power_it_also_takes() {
        let v = device_schema_json(&cfg(DeviceKind::FanControl)).expect("a schema");
        let attrs = v["attributes"].as_object().expect("attributes");
        assert_eq!(attrs["speed_pct"]["max"], 100.0);
        assert_eq!(attrs["speed_pct"]["unit"], "%");
        assert_eq!(attrs["on"]["writable"], true);

        let dev = DeviceEntry::new(cfg(DeviceKind::FanControl), "lutron.1".into());
        assert!(!dev
            .translate_command(&json!({ "speed_pct": 40 }), 0.0)
            .is_empty());
        assert!(!dev
            .translate_command(&json!({ "on": true }), 0.0)
            .is_empty());
    }

    /// A shade's position is an attribute; raising and lowering are verbs.
    /// Declaring the verbs as attributes would put three checkboxes on a
    /// client that stay checked.
    #[test]
    fn a_shade_declares_its_position_and_its_three_verbs() {
        let v = device_schema_json(&cfg(DeviceKind::Shade)).expect("a schema");
        assert_eq!(v["attributes"]["position"]["writable"], true);
        assert_eq!(v["attributes"]["position"]["unit"], "%");

        let ids: Vec<&str> = v["actions"]
            .as_array()
            .expect("actions")
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["raise", "lower", "stop"]);

        let dev = DeviceEntry::new(cfg(DeviceKind::Shade), "lutron.1".into());
        for verb in ids {
            assert!(
                !dev.translate_command(&json!({ verb: true }), 0.0)
                    .is_empty(),
                "{verb} is declared but not accepted"
            );
        }
    }

    /// `occupied`, once. The old `occupancy` twin is neither declared nor
    /// published.
    #[test]
    fn an_occupancy_group_declares_occupied_only() {
        let v = device_schema_json(&cfg(DeviceKind::OccupancyGroup)).expect("a schema");
        let attrs = v["attributes"].as_object().expect("attributes");
        assert_eq!(attrs.len(), 1);
        assert_eq!(attrs["occupied"]["writable"], false);
        assert_eq!(attrs["occupied"]["states"]["when_false"]["label"], "vacant");

        let dev = DeviceEntry::new(cfg(DeviceKind::OccupancyGroup), "lutron.1".into());
        let state = dev.translate_occupancy_state(true);
        assert_eq!(state, json!({"occupied": true}));
    }

    /// The shared names, in the shared kinds: decimals for the percentages,
    /// `transition_ms` writable alongside a level, and no raw `brightness`.
    #[test]
    fn levels_are_declared_as_the_vocabulary_has_them() {
        let d = device_schema_json(&cfg(DeviceKind::Dimmer)).expect("a schema");
        let attrs = d["attributes"].as_object().expect("attributes");
        assert!(!attrs.contains_key("brightness"));
        assert_eq!(attrs["brightness_pct"]["kind"], "float");
        assert_eq!(attrs["transition_ms"]["unit"], "ms");
        assert_eq!(attrs["transition_ms"]["kind"], "integer");
        assert_eq!(attrs["transition_ms"]["writable"], true);

        let f = device_schema_json(&cfg(DeviceKind::FanControl)).expect("a schema");
        assert_eq!(f["attributes"]["speed_pct"]["kind"], "float");
        let s = device_schema_json(&cfg(DeviceKind::Shade)).expect("a schema");
        assert_eq!(s["attributes"]["position"]["kind"], "float");

        // And every name a dimmer publishes is one it declares.
        let dev = DeviceEntry::new(cfg(DeviceKind::Dimmer), "lutron.1".into());
        let state = dev.translate_output_state(42.0).unwrap();
        for k in state.as_object().unwrap().keys() {
            assert!(attrs.contains_key(k), "{k} is published but not declared");
        }
    }

    /// A VCRX's contact inputs are `open` bools, numbered.
    #[test]
    fn contact_inputs_are_declared_as_open_bools() {
        let mut c = cfg(DeviceKind::Vcrx);
        c.ccis = vec![30, 32];
        let v = device_schema_json(&c).expect("a schema");
        let attrs = v["attributes"].as_object().expect("attributes");
        assert_eq!(attrs["cci_30_open"]["kind"], "bool");
        assert_eq!(attrs["cci_32_open"]["states"]["when_true"]["label"], "open");
        // Named as the receiver labels them, not by component number.
        assert_eq!(attrs["cci_32_open"]["display_name"], "Input 1 open");
        assert_eq!(attrs["cci_30_open"]["display_name"], "Input 30 open");
        assert!(!attrs.contains_key("cci_30"));
        // Closed is a press, open a release.
        assert!(!cci_open(true));
        assert!(cci_open(false));
    }

    /// Old names are removed from the retained state, not left to linger.
    #[test]
    fn retired_names_are_cleared() {
        let d = retired_state(&cfg(DeviceKind::Dimmer)).unwrap();
        assert_eq!(d, json!({"_hc": {"remove": ["brightness"]}}));
        let g = retired_state(&cfg(DeviceKind::OccupancyGroup)).unwrap();
        assert_eq!(g, json!({"_hc": {"remove": ["occupancy"]}}));
        let mut v = cfg(DeviceKind::Vcrx);
        v.ccis = vec![30];
        assert_eq!(
            retired_state(&v).unwrap(),
            json!({"_hc": {"remove": ["cci_30"]}})
        );
        assert!(retired_state(&cfg(DeviceKind::Switch)).is_none());
    }

    /// A momentary output has nothing to read — the Integration Guide forbids
    /// querying it — so it declares an action and an empty attribute set,
    /// which is a different statement from declaring nothing at all.
    #[test]
    fn a_pulsed_cco_offers_activation_and_reads_nothing() {
        let v = device_schema_json(&cfg(DeviceKind::CcoPulsed)).expect("a schema");
        assert!(v["attributes"].as_object().expect("attributes").is_empty());
        assert_eq!(v["actions"][0]["id"], "activate");

        let dev = DeviceEntry::new(cfg(DeviceKind::CcoPulsed), "lutron.1".into());
        assert!(!dev
            .translate_command(&json!({ "activate": true }), 0.0)
            .is_empty());
    }
}

#[cfg(test)]
mod timeclock_schema_tests {
    use super::*;

    /// The state said `enabled` and the command wanted `enable`, so a client
    /// echoing back the attribute it read was silently ignored. The schema
    /// declares `enabled` writable, which is now true.
    #[test]
    fn a_timeclock_declares_the_switch_it_publishes() {
        let v = timeclock_schema_json();
        let enabled = &v["attributes"]["enabled"];
        assert_eq!(enabled["writable"], true);
        assert_eq!(enabled["states"]["when_true"]["label"], "enabled");
    }

    #[test]
    fn a_timeclock_can_be_fired_by_hand() {
        let v = timeclock_schema_json();
        assert_eq!(v["actions"][0]["id"], "execute");
    }
}

#[cfg(test)]
mod scene_schema_tests {
    use super::*;

    /// **The distinction the house actually has.** A phantom button with no
    /// LED assigned answers 255 — no state — and this plugin's `on` for that
    /// scene is only what it optimistically wrote when it pressed the button.
    /// Declaring `on` there would give a client a confident toggle reporting a
    /// value nothing confirms.
    #[test]
    fn a_scene_that_cannot_report_says_so_rather_than_claiming_to() {
        let v = scene_schema_json(false);
        let on = &v["attributes"]["active"];
        // The scene publishes one — optimistically, on activation — so
        // leaving it undeclared would leave a value nothing can label. What
        // it must not be is a reading: `diagnostic` keeps it off the headline
        // and out of any list of what the device is telling you.
        assert_eq!(on["category"], "diagnostic");
        assert_eq!(on["writable"], false);
        assert!(on["display_name"].as_str().unwrap().contains("unconfirmed"));
        assert_eq!(v["actions"][0]["id"], "activate");

        // The scene that really reports declares it as a reading.
        let reporting = scene_schema_json(true);
        assert!(reporting["attributes"]["active"]["category"].is_null());
        assert!(reporting["attributes"].get("on").is_none());
    }

    fn cfg() -> SceneConfig {
        SceneConfig {
            name: "Deck On".into(),
            main_repeater_id: 1,
            button_component: 3,
        }
    }

    /// "Supports status" is something a client can show, not infer: the scene
    /// names the button it is and the LED that reports it.
    #[test]
    fn a_reporting_scene_names_the_led_behind_its_status() {
        let v = scene_schema_json(true);
        assert_eq!(v["attributes"]["led_component"]["category"], "diagnostic");

        let state = scene_plumbing_state(&cfg(), true);
        assert_eq!(state["phantom_button"], 3);
        assert_eq!(state["led_component"], 103); // button + 100
    }

    /// **The button is published before anything is known; the LED only once
    /// it is.** A state publish cannot unsay a key, so naming an LED on the
    /// assumption a scene has one would leave every Pico-tied scene carrying a
    /// stale `led_component` forever.
    #[test]
    fn the_button_goes_out_first_and_the_led_only_when_confirmed() {
        let before = scene_plumbing_state(&cfg(), false);
        assert_eq!(before["phantom_button"], 3);
        assert!(before.get("led_component").is_none());

        let confirmed = scene_plumbing_state(&cfg(), true);
        assert_eq!(confirmed["phantom_button"], 3);
        assert_eq!(confirmed["led_component"], 103);
    }

    /// A scene with no LED still says which button it is — that is the first
    /// thing anyone needs when asking why it never reports.
    #[test]
    fn a_scene_without_one_still_names_its_button() {
        let v = scene_schema_json(false);
        let attrs = v["attributes"].as_object().expect("attributes");
        assert!(attrs.contains_key("phantom_button"));
        assert!(!attrs.contains_key("led_component"));

        let state = scene_plumbing_state(&cfg(), false);
        assert_eq!(state["phantom_button"], 3);
        assert!(state.get("led_component").is_none());
    }

    #[test]
    fn a_scene_with_an_led_declares_what_it_reports() {
        let v = scene_schema_json(true);
        let on = &v["attributes"]["active"];
        // Activation goes through the action; assigning to `on` is not a
        // command this plugin dispatches.
        assert_eq!(on["writable"], false);
        assert_eq!(on["states"]["when_true"]["label"], "active");
        assert_eq!(on["states"]["when_false"]["label"], "inactive");
        assert_eq!(v["actions"][0]["id"], "activate");
    }
}
