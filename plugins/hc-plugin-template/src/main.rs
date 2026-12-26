//! hc-plugin-template — a homeCore plugin, reduced to the parts every plugin has.
//!
//! It publishes one virtual light per `[[template.devices]]` entry, accepts
//! `{"on": true}`, `{"brightness_pct": 40}` and `{"action": "toggle"}`, and
//! publishes back what it applied. The "light" speaks 0–255, as much real
//! hardware does, and the plugin converts to homeCore's 0–100 % at the edge.
//! Replace the device talking with your own protocol and the shape stays the
//! same.
//!
//! What is here because every plugin needs it, in the order it has to happen:
//!
//!   1. Read the config path from `argv[1]` — core hands it to you.
//!   2. Connect to the broker with the credentials in `[homecore]`.
//!   3. Forward logs, so they land in homeCore's live log stream and not only
//!      in this process's stderr.
//!   4. `enable_management`, so core can heartbeat, restart, and reconfigure
//!      you, and so the UI can render your actions as buttons.
//!   5. Publish a config schema and descriptor, so an operator configures you
//!      through a form rather than a TOML textarea.
//!   6. Remember which devices you registered, so a device that disappears
//!      while the plugin is down can still be retired.
//!   7. Spawn `run_managed` — BEFORE registering anything. It drives the MQTT
//!      connection, and publishes only queue (64 of them) until it runs. See
//!      the comment at that call: this ordering is why a plugin that works
//!      with three devices can hang at startup with seventeen.
//!   8. Register devices under ids built by the SDK's `device_id`, subscribe
//!      to their commands, publish state retained.
//!   9. Raise notices for conditions an operator can act on, and CLEAR them
//!      when they stop being true.
//!  10. Consume commands, applying each and publishing what actually happened.
//!
//! **Names and units are homeCore's, not your device's.** `on`,
//! `brightness_pct` (0–100), `color_temp` (kelvin), temperatures in °C: the
//! shared table is `hc_types::device_vocabulary`. Convert from the device's
//! own scale where you talk to it — see [`pct_from_level`] — and nothing
//! downstream ever converts again.
//!
//! Read `plugins/hc-wled` in <https://github.com/homeCore-io/homeCore> next,
//! the smallest complete plugin, then `plugins/hc-roku` there for discovery
//! and streaming actions.

mod config;

use anyhow::Result;
use plugin_sdk_rs::device_actions::{with_actions, Action as DeviceAction};
use plugin_sdk_rs::mqtt_log_layer::{MqttLogHandle, MqttLogLayer};
use plugin_sdk_rs::types::schema::{
    AttributeKind, AttributeSchema, BoolStates, DeviceSchema, StateLabel,
};
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{PluginClient, PluginConfig};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use config::Config;

#[tokio::main]
async fn main() {
    // Two layers: stderr for whoever is watching the process, and the SDK's
    // MQTT layer so the same lines reach homeCore's live log stream. The MQTT
    // layer starts inactive and is switched on once we have a connection.
    let (mqtt_layer, mqtt_logs) = MqttLogLayer::new();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                // The SDK's own target is included on purpose: reconnects,
                // subscription restores and event-loop trouble are logged by
                // `plugin_sdk_rs`, and filtering to your own crate hides
                // exactly the lines you need when a plugin misbehaves.
                "hc_plugin_template=info,plugin_sdk_rs=info".into()
            }),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(mqtt_layer)
        .init();

    // Core passes the config path as the first argument. The fallback is only
    // for running the binary by hand.
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/config.toml".to_string());

    if let Err(e) = run(&config_path, mqtt_logs).await {
        error!(
            config = %config_path,
            error = %e,
            "The template plugin stopped: {e}. It exits with status 1 and homeCore starts it again after a back-off; if the error is about the settings file {config_path}, fix that first"
        );
        std::process::exit(1);
    }
}

/// Where the device snapshot lives: beside the config file core handed us.
///
/// The SDK inserts this plugin's id into the filename, so plugins sharing a
/// config directory cannot share a snapshot and retire each other's devices.
fn snapshot_path(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join(".published-device-ids.json")
}

async fn run(config_path: &str, mqtt_logs: MqttLogHandle) -> Result<()> {
    let cfg = Config::load(config_path)?;

    let client = PluginClient::connect(PluginConfig {
        broker_host: cfg.homecore.broker_host.clone(),
        broker_port: cfg.homecore.broker_port,
        plugin_id: cfg.homecore.plugin_id.clone(),
        password: cfg.homecore.password.clone(),
    })
    .await?
    // Remember what we registered, across restarts. Without this, the
    // reconcile below can only see devices registered in *this* process, so a
    // device dropped from config while the plugin was down would linger in
    // homeCore forever — visible, and accepting commands nothing executes.
    .with_device_persistence(snapshot_path(config_path));

    // Now that there is a connection, start shipping logs down it.
    mqtt_logs.connect(
        client.mqtt_client(),
        &cfg.homecore.plugin_id,
        &cfg.logging.forward_level,
    );

    let publisher = client.device_publisher();
    let notices = client.notices();

    // Management: heartbeat, remote config, log level, and the action manifest
    // the web UI turns into buttons. Without this core cannot supervise you.
    let mgmt = client
        .enable_management(
            60, // heartbeat seconds
            Some(env!("CARGO_PKG_VERSION").to_string()),
            Some(config_path.to_string()),
            None, // a LogLevelHandle, if you wire one up
        )
        .await?
        .with_capabilities(capabilities())
        .with_custom_handler(|cmd| match cmd["action"].as_str()? {
            "say_hello" => Some(json!({ "status": "ok", "message": "hello from the template" })),
            _ => None,
        });

    // Describe this plugin's configuration, so the operator gets a real form
    // instead of a TOML textarea. Both ride on the capability manifest above.
    //
    // The schema says what exists (derived from the structs, so it cannot
    // drift); the descriptor says how to present it. See config.rs — including
    // the coverage test that stops a new setting from becoming uneditable.
    let mgmt = match config::config_schema() {
        Some(schema) => mgmt.with_config_schema(schema),
        None => mgmt,
    };
    let mgmt = mgmt.with_config_descriptor(config::config_descriptor());

    // Asked to stop (SIGTERM from homeCore, or Ctrl-C), the SDK runs this, then
    // marks every device offline, reports the plugin offline and exits. Leave
    // what the plugin controls safe here; it gets 1 second. Don't install a
    // SIGTERM handler of your own.
    let mgmt = mgmt.with_stop_handler(|| async {
        info!("Stopping: asked to stop (SIGTERM from homeCore, or Ctrl-C). Every device is marked offline next");
    });

    // Its own screens — its page (Overview and Devices) and its lights' card
    // (`ui/`, built to `ui/dist`). The plugin carries and serves them; the web
    // app loads them, and falls back to its generic screens without them.
    // Delete `ui/` and this, and the plugin simply has none.
    let mgmt = match plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
        Some(dir) => mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION")),
        None => mgmt,
    };

    // Commands arrive on the SDK's callback, which is synchronous. Hand them to
    // this channel so slow device I/O never stalls the MQTT event loop.
    let (tx, mut rx) = mpsc::channel::<(String, Value)>(64);

    // ── Start the event loop BEFORE registering anything ──────────────────
    //
    // This ordering is load-bearing, and it is the opposite of what reads
    // naturally. `run_managed` is what *drives* the MQTT connection: until it
    // is polling, nothing you publish actually leaves the process, it only
    // queues. The queue holds 64 messages.
    //
    // Registering a device costs four of those (register, subscribe, state,
    // availability), so a plugin that registers its devices first and calls
    // `run_managed` afterwards works fine with three devices and hangs at
    // startup with seventeen — never reaching the line that would have drained
    // the queue. Every shipped plugin spawns the loop first for this reason.
    //
    // Nothing is lost by starting early: commands for devices you have not
    // registered yet cannot arrive, because the subscription that would carry
    // them does not exist until you make it.
    tokio::spawn(async move {
        if let Err(e) = client
            .run_managed(
                move |device_id, payload| {
                    // try_send, not send: dropping a command under load beats
                    // blocking the MQTT event loop behind it.
                    if tx.try_send((device_id.clone(), payload)).is_err() {
                        warn!(
                            device_id = %device_id,
                            "Dropped a command for {device_id}: the command queue (64) is full because earlier commands are still being applied. It is not retried; send it again"
                        );
                    }
                },
                mgmt,
            )
            .await
        {
            error!(
                error = %e,
                "The connection to homeCore's broker ended (the SDK event loop stopped): {e}. It reconnects to the broker by itself, so this is a bug; please report it. The plugin exits so homeCore can start it again"
            );
        }
        // Returning drops `tx`. The command loop at the bottom of this function
        // then sees the channel close and returns, so the process exits and
        // core restarts it — rather than sitting there healthy-looking with no
        // connection behind it.
    });

    // Let the connection establish before publishing. Not required for
    // correctness — the queue covers a slower CONNACK — but it keeps the first
    // registrations off the retry path.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // An empty device list is what a fresh install looks like, and without a
    // notice it is indistinguishable from a healthy plugin: active, zero
    // devices, no explanation.
    if cfg.template.devices.is_empty() {
        notices.raise(
            PluginNotice::warning(
                "no_devices_configured",
                "No devices are configured, so this plugin publishes nothing.",
            )
            .with_remedy("Add a [[template.devices]] entry in this plugin's configuration."),
        );
    } else {
        // Always the other half. A notice is state: raising it without ever
        // clearing it leaves the operator staring at a problem they fixed.
        notices.clear("no_devices_configured");
    }

    // The stand-in devices live here so both the command handler and the
    // publisher can see them. A real plugin would talk to the hardware.
    let state: Arc<Mutex<HashMap<String, Light>>> = Arc::new(Mutex::new(HashMap::new()));

    let schema = device_schema_json();

    let mut live: HashSet<String> = HashSet::new();
    for device in &cfg.template.devices {
        // **Build the device id with the SDK, never by hand.** A device id is
        // `<instance>.<local id>`: the instance is this plugin as homeCore
        // installed it (`template`, or `template-2` for a second copy), and
        // the local id is yours — here the configured `id`, so `light_1`
        // becomes `template.light_1`. Its topics follow from it
        // (`homecore/devices/template/light_1/…`), and core refuses a
        // registration for an id under another plugin's instance.
        //
        // Take the local id from the device's permanent identity — a serial,
        // a MAC, a hub-assigned number — never its display name or the order
        // it was found in; `plugin_sdk_rs::local_id(&[hub, serial])` builds a
        // valid one from parts. A configured id is checked, not rewritten:
        // rules and history are keyed to it, so a silent fix-up would hand
        // them to a different device the day the rule changes.
        let device_id = match publisher.device_id(&device.id) {
            Ok(id) => {
                notices.clear(&format!("bad_device_id_{}", device.id));
                id
            }
            Err(e) => {
                notices.raise(
                    PluginNotice::warning(
                        format!("bad_device_id_{}", device.id),
                        format!("{} is not published: {e}", device.name),
                    )
                    .with_remedy(
                        "Give it an id of a-z, 0-9, _ and - in this plugin's configuration.",
                    ),
                );
                continue;
            }
        };
        live.insert(device_id.clone());

        publisher
            .register_device_full(&device_id, &device.name, Some("light"), None, None)
            .await?;

        // **Say what the device is, not just that it exists.** Registration
        // puts a name in homeCore; the schema is what lets a client render
        // controls for hardware it has never heard of. A device without one
        // shows up as a row of raw JSON — 77 of the 184 devices in the
        // reference house were in that state, and every one of them was a
        // plugin that stopped at the line above.
        publisher
            .register_device_schema_json(&device_id, &schema)
            .await?;

        // Registration and command subscription are SEPARATE, and forgetting
        // this line is the classic first bug: the device appears in homeCore,
        // its state updates, and every command silently goes nowhere, because
        // nothing is subscribed to its cmd topic.
        publisher.subscribe_commands(&device_id).await?;

        let light = Light::default();
        state
            .lock()
            .expect("state mutex")
            .insert(device_id.clone(), light);
        publisher.publish_state(&device_id, &light.state()).await?;
        publisher.publish_availability(&device_id, true).await?;

        info!(
            device_id = %device_id,
            name = %device.name,
            "Registered {device_id} ({}) with homeCore and published its schema, state and online",
            device.name
        );
    }

    // Retire anything homeCore still holds for us that is no longer live.
    //
    // For this template the live set is simply what config lists (the ids
    // built above; an entry whose id was refused has no device), so the
    // reconcile is safe to run unconditionally. A real plugin whose devices
    // come from a bridge or a cloud API must only do this after a sync it
    // trusts: on a partial fetch, reconcile unregisters devices that are
    // perfectly healthy behind a hub that happened to be unreachable. The
    // usual shape is an `all_sources_succeeded` flag tracked across the
    // per-source loop, with the reconcile inside the `if`.
    //
    // Plugins whose upstream reports irregularly — battery sensors that go
    // quiet for hours — should keep the persistence and skip the reconcile
    // entirely. An operator can clear zombies with
    // `DELETE /api/v1/plugins/{id}/devices`.
    match publisher.reconcile_devices(live).await {
        Ok(report) => {
            for id in &report.stale_unregistered {
                info!(
                    device_id = %id,
                    "Removed {id} from homeCore: it was registered before but is no longer in this plugin's configuration"
                );
            }
        }
        Err(e) => warn!(
            error = %e,
            "Could not check homeCore for devices no longer in this plugin's configuration: {e}. Any such device stays in homeCore until the next start, which tries again"
        ),
    }

    // Owns the process from here: apply commands as they arrive, one at a time.
    // Returns only when the event loop above has stopped and closed the channel.
    while let Some((device_id, payload)) = rx.recv().await {
        if let Err(e) = apply(&publisher, &state, &device_id, &payload).await {
            warn!(
                device_id = %device_id,
                command = %payload,
                error = %e,
                "Could not apply the command {payload} to {device_id}: {e}. Its state is unchanged and the command is not retried"
            );
        }
    }
    Ok(())
}

/// Apply a command and publish the result.
///
/// homeCore never writes device state directly — the plugin owns it. A command
/// arrives on `.../cmd`, you do whatever the device needs, and you publish what
/// actually happened on `.../state`. That is why the UI can show a light as off
/// when the bulb refused to turn on.
async fn apply(
    publisher: &plugin_sdk_rs::DevicePublisher,
    state: &Arc<Mutex<HashMap<String, Light>>>,
    device_id: &str,
    payload: &Value,
) -> Result<()> {
    let next = {
        let mut guard = state.lock().expect("state mutex");
        let Some(light) = guard.get_mut(device_id) else {
            warn!(
                device_id,
                "Ignored a command for {device_id}: no configured device has that id, so nothing was changed"
            );
            return Ok(());
        };
        // ...talk to the real device here, and only record what it confirms.
        light.apply(payload)?;
        light.state()
    };

    // `_for_command` attaches provenance, so the UI and the audit log can say
    // what caused the change rather than showing an anonymous update.
    publisher
        .publish_state_for_command(device_id, &next, payload, publisher.plugin_id())
        .await?;
    Ok(())
}

/// The stand-in hardware: a light whose level runs 0–255, as WLED's and many
/// others' do. `level` is kept while the light is off, so `{"on": true}`
/// comes back at the level it had.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Light {
    on: bool,
    level: u8,
}

impl Default for Light {
    fn default() -> Self {
        Self {
            on: false,
            level: 255,
        }
    }
}

/// The device's 0–255 as homeCore's `brightness_pct`, 0–100.
///
/// **Convert at the edge**, in both directions, and test both ends of the
/// scale: the device's lowest step must not read as 0 % (which means off),
/// and 100 % must reach the device's maximum.
fn pct_from_level(level: u8) -> u8 {
    if level == 0 {
        return 0;
    }
    ((f64::from(level) * 100.0 / 255.0).round() as u8).max(1)
}

/// `brightness_pct` as the device's 0–255. Anything above 0 % stays lit.
fn level_from_pct(pct: f64) -> u8 {
    if pct <= 0.0 {
        return 0;
    }
    ((pct.min(100.0) * 255.0 / 100.0).round() as u8).max(1)
}

impl Light {
    /// What homeCore sees: the shared names, in the shared units. A light
    /// that is on never reports 0 %, and one that is off reports 0 %.
    fn state(&self) -> Value {
        let pct = if self.on {
            pct_from_level(self.level)
        } else {
            0
        };
        json!({ "on": self.on, "brightness_pct": pct })
    }

    /// Apply a command — one of the two shapes homeCore sends:
    ///
    /// - **an attribute write**, `{"on": true}` or `{"brightness_pct": 40}`,
    ///   for anything declared `writable`;
    /// - **a declared action**, `{"action": "toggle"}`, for something a device
    ///   *does* that is not setting a value. Read `action`; nothing else.
    fn apply(&mut self, payload: &Value) -> Result<()> {
        if let Some(action) = payload.get("action").and_then(Value::as_str) {
            match action {
                "toggle" => self.set_on(!self.on),
                other => anyhow::bail!("unknown action: {other}"),
            }
            return Ok(());
        }
        if let Some(on) = payload.get("on").and_then(Value::as_bool) {
            self.set_on(on);
        }
        if let Some(pct) = payload.get("brightness_pct").and_then(Value::as_f64) {
            // 0 % is off, and the level is kept for the next `on`.
            match level_from_pct(pct) {
                0 => self.on = false,
                level => {
                    self.level = level;
                    self.on = true;
                }
            }
        }
        Ok(())
    }

    /// `{"on": true}` with no level restores the last one.
    fn set_on(&mut self, on: bool) {
        self.on = on;
        if on && self.level == 0 {
            self.level = 255;
        }
    }
}

/// What a device can *do* beyond setting a value, each called as
/// `{"action": "<id>", …params}`. Declared, so a screen offers it and an
/// automation can phrase it.
fn device_actions() -> Vec<DeviceAction> {
    vec![DeviceAction::new("toggle")
        .label("Toggle")
        .icon("power")
        .sentence("toggle {device}")]
}

/// The schema a light registers: its attributes, and its actions.
fn device_schema_json() -> Value {
    with_actions(&device_schema(), device_actions())
}

/// **What this device reports and accepts, declared once.**
///
/// A client will not offer a control the plugin has not promised, so an
/// undeclared attribute is a value a person can read and not change. Declare
/// exactly what you publish, under the name you publish it — an attribute that
/// is readable as `brightness` and writable as `level` is a control that
/// silently does nothing, which is worse than no control at all.
///
/// Use homeCore's names and units (`hc_types::device_vocabulary`) for shared
/// ideas — `brightness_pct` 0–100, never the device's own 0–255 — and your own
/// name, under one spelling, for an idea only your device has.
///
/// Four rules this covers, each a real bug in a shipped plugin:
///
/// 1. **Every boolean names both of its states.** A boolean is two events, not
///    one: without `states`, a client offering "when the light turns off" has
///    to synthesise it as "on, but Not".
/// 2. **A unit must be true.** `%` on a value that is really a 0-5 level tells
///    a client to render "2%" for a healthy sensor.
/// 3. **Housekeeping says so.** Battery, signal and firmware are not what a
///    device is *for*; `category: diagnostic` keeps them off the headline.
///    `AttributeCategory::for_name` already knows the common names — ask it
///    rather than repeating the list.
/// 4. **Write what you publish.** The command handler and the schema must
///    agree on every name.
///
/// The plugin development guide covers the rest: actions (things a device
/// *does* that are not attribute writes), `primary` (which reading leads), and
/// the checklist to run before releasing.
fn device_schema() -> DeviceSchema {
    let mut attributes = HashMap::new();

    attributes.insert(
        "on".to_string(),
        AttributeSchema {
            kind: AttributeKind::Bool,
            writable: true,
            display_name: Some("Power".to_string()),
            states: Some(BoolStates {
                when_true: StateLabel::verbed("on", "turns on"),
                when_false: StateLabel::verbed("off", "turns off"),
            }),
            ..Default::default()
        },
    );

    attributes.insert(
        "brightness_pct".to_string(),
        AttributeSchema {
            kind: AttributeKind::Float,
            writable: true,
            display_name: Some("Brightness".to_string()),
            unit: Some("%".to_string()),
            // homeCore's range, whatever the device's is. A slider drawn
            // from a wrong range is a control that lies at one end.
            min: Some(0.0),
            max: Some(100.0),
            step: Some(1.0),
            ..Default::default()
        },
    );

    DeviceSchema {
        attributes,
        ..Default::default()
    }
}

/// The action manifest — the *plugin's* actions, not a device's. Every entry
/// becomes a button on the plugin's page in the web UI, and is callable from
/// hc-mcp — with no UI code at either end.
fn capabilities() -> plugin_sdk_rs::types::Capabilities {
    use plugin_sdk_rs::types::{Action, Capabilities, Concurrency, RequiresRole};
    Capabilities {
        spec: "1".into(),
        // Left empty: the SDK fills in the id it connected with.
        plugin_id: String::new(),
        actions: vec![Action {
            id: "say_hello".into(),
            label: "Say hello".into(),
            description: Some("Proves the manifest and the handler are wired together.".into()),
            params: None,
            result: Some(json!({ "message": { "type": "string" } })),
            stream: false,
            cancelable: false,
            concurrency: Concurrency::default(),
            item_key: None,
            item_operations: None,
            requires_role: RequiresRole::User,
            // **Always declare one.** Core's default window is 5 s, which
            // fails any action that talks to hardware — and inheriting a
            // default is not a decision anybody can see. This action does
            // nothing but reply, so it barely needs its own; it declares one
            // anyway, because the next action copied from it will not be so
            // cheap.
            timeout_ms: Some(5_000),
            // true for an action that can't be taken back or interrupts the
            // house (a reboot, forgetting devices): screens ask first.
            danger: false,
        }],
        api_scopes: Vec::new(),
    }
}

#[cfg(test)]
mod conformance_tests {
    /// **What this plugin promises, checked by the build.**
    ///
    /// Twelve rules that have each been a real bug in a shipped homeCore
    /// plugin — a boolean that names only one of its states, a battery
    /// ranked beside the reading it sits next to, a declared control the
    /// command path ignores, an action nobody can phrase. They used to live
    /// in a checklist, which is a thing an author can skip without noticing;
    /// they live in `plugin_sdk_rs::conformance` now, so skipping them fails
    /// `cargo test`.
    ///
    /// Keep this test. Every plugin in this repository has one.
    #[test]
    fn the_declaration_follows_the_rules() {
        plugin_sdk_rs::conformance::check_all(&super::device_schema(), &super::capabilities())
            .assert_ok();
        plugin_sdk_rs::conformance::check_device_schema_json(&super::device_schema_json())
            .assert_ok();
    }

    /// Every attribute declared writable is one `apply` really takes.
    #[test]
    fn every_writable_attribute_is_applied() {
        use serde_json::json;
        let samples = [("on", json!(true)), ("brightness_pct", json!(40))];
        plugin_sdk_rs::conformance::check_writables(&super::device_schema(), |name| {
            let Some((_, v)) = samples.iter().find(|(n, _)| *n == name) else {
                return false;
            };
            let mut light = super::Light {
                on: false,
                level: 10,
            };
            light.apply(&json!({ name: v })).is_ok()
                && light
                    != super::Light {
                        on: false,
                        level: 10,
                    }
        })
        .assert_ok();
    }

    /// The manifest and the handler must agree in both directions: an action
    /// advertised but not routed is a button that does nothing, and one
    /// routed but not advertised is a capability nobody can find.
    ///
    /// The routed list is written out by hand on purpose — it is the one
    /// thing the SDK cannot see, because it lives inside your `match`.
    #[test]
    fn every_action_is_both_advertised_and_routed() {
        plugin_sdk_rs::conformance::check_actions_routed(&super::capabilities(), &["say_hello"])
            .assert_ok();
    }
}

#[cfg(test)]
mod conversion_tests {
    use super::*;

    #[test]
    fn device_level_to_percent() {
        assert_eq!(pct_from_level(0), 0);
        // The lowest step is lit, so it must not read as 0 % (off).
        assert_eq!(pct_from_level(1), 1);
        assert_eq!(pct_from_level(128), 50);
        assert_eq!(pct_from_level(254), 100);
        assert_eq!(pct_from_level(255), 100);
    }

    #[test]
    fn percent_to_device_level() {
        assert_eq!(level_from_pct(0.0), 0);
        assert_eq!(level_from_pct(-5.0), 0);
        // Anything above 0 % stays lit.
        assert_eq!(level_from_pct(0.1), 1);
        assert_eq!(level_from_pct(1.0), 3);
        assert_eq!(level_from_pct(50.0), 128);
        // 100 % reaches the device's maximum, and more is clamped.
        assert_eq!(level_from_pct(100.0), 255);
        assert_eq!(level_from_pct(150.0), 255);
    }

    #[test]
    fn every_whole_percent_survives_the_round_trip() {
        for pct in 0..=100u8 {
            assert_eq!(pct_from_level(level_from_pct(f64::from(pct))), pct);
        }
    }

    #[test]
    fn on_restores_the_last_level_and_zero_percent_is_off() {
        let mut light = Light::default();
        light.apply(&json!({"brightness_pct": 40})).unwrap();
        assert_eq!(light.state(), json!({"on": true, "brightness_pct": 40}));

        light.apply(&json!({"brightness_pct": 0})).unwrap();
        assert_eq!(light.state(), json!({"on": false, "brightness_pct": 0}));

        light.apply(&json!({"on": true})).unwrap();
        assert_eq!(light.state(), json!({"on": true, "brightness_pct": 40}));

        light.apply(&json!({"action": "toggle"})).unwrap();
        assert_eq!(light.state()["on"], json!(false));
        assert!(light.apply(&json!({"action": "explode"})).is_err());
    }
}
