# plugin-sdk-rs — the Rust plugin SDK

The Rust plugin SDK for [homeCore](https://github.com/homeCore-io/homeCore).
Async MQTT client, device registration, state publishing, the management
protocol, capability actions, notices, alerts, files sent to actions, and a
plugin's own screens.

The crate is named **`plugin-sdk-rs`**.

The whole process of building a plugin — devices, actions, settings, alerts,
its own screens and cards, testing and releasing — is in
`docs/plugin-development.md`; this page is the SDK's reference.

## Installing

This SDK lives at `sdk/rust` in the homeCore repository, and every Rust plugin
lives at `plugins/<name>` in that same repository. They are workspace members
together, so a plugin depends on the SDK by path:

```toml
[dependencies]
plugin-sdk-rs = { path = "../../sdk/rust" }
tokio         = { version = "1", features = ["full"] }
anyhow        = "1"
serde_json    = "1"
```

That is the whole story for a plugin in this repo: no tag to pin, no version to
chase, and an SDK edit is live in every plugin on the next `cargo build`. The
repo-root `cargo fmt` / `clippy` / `test` already cover the SDK, core and all
the plugins together, so a change here that breaks a plugin fails immediately
rather than at that plugin's next release.

This used to work very differently — plugins were separate repositories pinning
a git tag, redirected to a local checkout by a `[patch]` table in a
`plugins/Cargo.toml` meta-workspace. All of that is gone. If you find
instructions mentioning `hc-plugin-sdk-rs`, a tag pin, or that patch table, they
predate the monorepo.

**The crate is not on crates.io.** For a plugin *outside* this repository, depend
on it by git tag, so core's `hc-types` — the plugin ABI it re-exports — cannot
change under you:

```toml
plugin-sdk-rs = { git = "https://github.com/homeCore-io/homeCore", tag = "v0.3.20" }
```

No `path` key: cargo finds `plugin-sdk-rs` by package name among the repo's
workspace members. The tag is a **core** release tag (`v0.3.20`), because the
SDK ships with core now rather than on its own tags.

## Quick start

```rust
use plugin_sdk_rs::{PluginClient, PluginConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = PluginClient::connect(PluginConfig {
        broker_host: "127.0.0.1".into(),
        broker_port: 1883,
        plugin_id: "plugin.example".into(),
        password: String::new(),
    })
    .await?;

    // Take every handle you need BEFORE starting the loop — `run` and
    // `run_managed` consume the client.
    let publisher = client.device_publisher();

    // Start the event loop first. See "Start the event loop before you
    // register" below — this ordering is not stylistic.
    let event_loop = tokio::spawn(async move {
        client
            .run(|device_id, payload| {
                println!("Command for {device_id}: {payload}");
            })
            .await
    });

    // `<instance>.example_sensor` (`example.example_sensor` for plugin.example).
    let id = publisher.device_id("example_sensor")?;
    publisher
        .register_device_full(&id, "Example Sensor", Some("sensor"), None, None)
        .await?;
    publisher.subscribe_commands(&id).await?;
    publisher
        .publish_state(&id, &serde_json::json!({ "temperature": 21.5 }))
        .await?;

    // Returns only when the loop stops.
    event_loop.await?
}
```

Real plugins call `run_managed` instead, so homeCore can supervise them — see
below. Start from `plugins/hc-plugin-template` in this repository, which is a
working plugin rather than a skeleton, then read `plugins/hc-wled` for the
smallest real one and `plugins/hc-roku` for discovery, notices, and capability
actions together.

## Start the event loop before you register

`run` / `run_managed` is what *drives* the MQTT connection. Until one of them is
polling, nothing you publish leaves the process — it queues, and the queue holds
64 messages.

Registering one device costs four of them (register, subscribe, state,
availability). So a plugin that registers its devices and *then* calls
`run_managed` works fine with three devices and **hangs at startup with
seventeen**, never reaching the line that would have drained the queue. There is
no error and no log line; it simply stops.

Measured against a real broker, a plugin registering 40 devices gets through 12
of them in the register-first order and all 40 in this one:

```rust
let publisher = client.device_publisher();
let notices   = client.notices();
let mgmt      = client.enable_management(60, version, config_path, None).await?;

tokio::spawn(async move { client.run_managed(on_command, mgmt).await });

// ...now register, subscribe, and publish.
```

Nothing is lost by starting early: a command for a device you have not
registered cannot arrive, because the subscription that would carry it does not
exist until you make it.

## Names and units

A shared idea has one name and one unit, for everything a device reports or
takes: `on`, `brightness_pct` (0–100), `color_temp` (kelvin), `transition_ms`,
`open` (`true` = open), `occupied`, `battery_pct`, `humidity`, `illuminance`
(lux), temperatures in **°C**, and the rest of
`hc_types::device_vocabulary::TERMS`. Convert from the device's own scale
inside the plugin, both ways — `plugins/hc-plugin-template` shows it with
`pct_from_level` / `level_from_pct` and a test at each end of the scale.
Commands arrive as an attribute write, `{"on": true}`, or a declared action,
`{"action": "toggle"}` — never `{"command": …}`; `{"on": true}` restores the
last level. The whole of it is "Names and units" in
`docs/plugin-development.md`.

## Device ids

A device id is `<instance>.<local id>`: the instance is your plugin as
installed (`plugin.hue` → `hue`), the local id is yours. Build ids with the
SDK, never by hand:

```rust
use plugin_sdk_rs::local_id;
// From the device's permanent identity: a serial, a MAC, a hub-assigned
// number. Never a display name or the order devices were found in.
let local = local_id(&[&bridge_serial, &upstream_id])
    .ok_or_else(|| anyhow::anyhow!("no usable id"))?;
let id = publisher.device_id(&local)?; // "hue.001788fffe6841b3_…"
```

A local id is `a-z 0-9 _ -`, starting with a letter or digit, at most 64;
`local_id` lower-cases and cleans each part and never cuts an id short
(`None` instead, so two devices never end up one). Add the hub when one
instance can serve more than one. Topics follow the id: a device's topics
are in your plugin's branch, `homecore/devices/<instance>/<local>/…`, which
the broker lets only your plugin write. A plugin id with `_` in it has no
instance name, so `device_id` refuses it.

Registration refuses any other id (one without an instance, or another
instance's) with an error naming it, and publishing for such an id is an
error too: a device never goes out on a topic that isn't its own.

## What it gives you

- **`PluginClient`** — async MQTT connection with automatic reconnect and
  topic re-subscription. `connect` takes a `PluginConfig`.
- **`DevicePublisher`** — a cloneable handle, so spawned tasks can publish
  without holding the client.
- **Device registration** — `register_device_typed` for a known
  `device_type`, `register_device_full` for name/area/capabilities.
- **Device schema** — `register_device_schema` declares what a device reports
  and accepts: attribute kinds, ranges, units, both names of every boolean,
  which readings are housekeeping, and the actions it takes that are not
  attribute writes. **Not optional in practice.** A client will not offer a
  control the plugin has not promised, so a device without a schema is a row
  of raw JSON that nobody can operate. See
  [Declaring a device](https://homecore.io/docs/plugins/developing-plugins#declaring-a-device).
- **State publishing** — full (retained) and partial (only the keys given; a null stays a null, `removal_patch` removes keys), each with
  a `_with_change` variant that attaches provenance, so the UI and the audit
  log can say what caused a change.
- **Management protocol** — heartbeat, remote config, dynamic log level, via
  `enable_management` plus `run_managed`.
- **Notices** — structured, self-clearing problem reports. See below.
- **Capability actions** — declare plugin-specific commands ("Pair bridge",
  "Rescan devices") that the web UI renders as buttons and MCP can call, with
  no UI code at either end. `device_actions` for the simple ones,
  `streaming` for the ones that report progress as they go.
- **Cross-device state** — `subscribe_state` plus `run_managed_with_state`,
  for a plugin that consumes *other* plugins' devices the way hc-thermostat
  reads sensors it does not own (`run_managed_with_state_retain` also says
  whether a state was the broker's retained copy, which can be hours old,
  rather than a new report); `subscribe_availability` plus
  `ManagementHandle::with_availability_handler` to hear whether those devices
  are online (`(device_id, online)` per retained availability message), and
  `subscribe_schema` plus `with_schema_handler` to read their schemas (a
  thermostat checking its sensor's unit).
- **Log forwarding** — `MqttLogLayer` ships tracing logs to core, so they
  appear in the live log stream alongside core's own.
- **Conformance** — `conformance::check_all` holds the rules every homeCore
  plugin follows: both names of every boolean, housekeeping declared as such,
  no control the command path ignores, no action nobody can phrase, no action
  inheriting core's 5 s timeout by accident. Call it from a test; nine plugins
  had hand-written the same checks before it existed. See [Let the build check
  it for you](https://homecore.io/docs/plugins/developing-plugins#let-the-build-check-it-for-you).

## Notices

A notice is how a plugin says something is wrong in a way the UI can render:
missing credentials, an unreachable hub, nothing discovered yet. They appear
on the plugin's card in the web UI, with the remedy when there is one.

```rust
use plugin_sdk_rs::types::PluginNotice;

let notices = client.notices();

notices.raise(
    PluginNotice::error("bridge_unreachable", "The bridge stopped answering")
        .with_remedy("Check that the bridge is powered on and reachable"),
);

// ...and when it answers again:
notices.clear("bridge_unreachable");
```

**A notice is state, not a log line.** It stays up while the condition holds,
and clearing it is your job — so re-evaluate after each discovery sweep, each
reconnect, each config change, rather than deciding once at startup. A plugin
that raises `no_devices_configured` at boot and never looks again is still
showing it after the user's devices arrive.

Levels are `info`, `warning`, and `error`. `with_remedy` adds the sentence
that tells the operator what to do about it.

Raising or clearing a notice wakes the heartbeat, so the change reaches
homeCore within a second rather than at the next interval. Re-raising one
unchanged sends nothing extra, so raising from a polling loop is fine.

The set of registered devices wakes it too: a heartbeat goes out 2 s after
the last device was registered or removed, and no later than 5 s after the
first of a burst, so homeCore's count of the plugin's devices does not wait
for the next regular heartbeat. Registering a device it already has sends
nothing extra.

For devices that stop answering, `NotAnswering` keeps one
`devices_not_answering` warning that names them all:

```rust
let not_answering = plugin_sdk_rs::NotAnswering::new(client.notices(), "WLED controller");
not_answering.failed(&dev.hc_id, format!("{} ({})", dev.name, dev.host));
not_answering.answered(&dev.hc_id); // cleared when the last one answers
```

The SDK raises two notices itself: `connection_replaced` when the plugin is
pushed off the broker seconds after connecting more than 3 times in 5
minutes (another client with the same id; cleared after 5 quiet minutes), and
`login_refused` when the broker rejects its credentials (it keeps retrying,
backing off to a minute). homeCore's own broker refuses a login by hanging up
without an answer, so three connections in a row closed before the login was
accepted count as refused; a broker that cannot be reached at all does not.

Nothing larger than the broker accepts is sent (`MAX_PUBLISH_BYTES`, 256 KiB):
the publish fails with an error naming the topic, instead of the broker
hanging up on the plugin on every reconnect.

## One client per plugin id

`PluginClient::connect` refuses a second client for a plugin id whose client
is still alive in this process on the same broker, with an error saying why.
The id is released when the client is dropped. Connect once; retry only what
comes before connecting. A plugin whose runtime cannot continue should exit
non-zero and let homeCore restart it.

## A broker that refuses a subscription

A broker that checks topics (Mosquitto with homeCore's permissions) may
refuse a subscription; the plugin then never hears what it asked for. The
SDK reads the broker's answer to every subscription it makes, and a refused
one is logged and raised as a `subscription_refused` notice naming the
topics. It clears once they are accepted.

## Running the MQTT session yourself

For a service that already handles its own MQTT messages (an integration
running next to homeCore, say), two ways to keep homeCore's protocol
without handing the session to `run`:

- **The SDK drives the session, you handle the messages.**
  `PluginClient::with_mqtt_options(plugin_id, options, queue)` takes your
  `MqttOptions` as they are (client id, Last Will, credentials, session
  settings), then `start_mqtt(on_event)` polls, reconnects and passes you
  every event. `command_of(&publish)` reads a device command.
  `driver.session().publisher()` publishes, and `driver.shutdown()` marks
  your devices offline and disconnects within the stop deadline.
- **You drive the session.** `Session::attach(client, plugin_id)` on your
  own rumqttc client; after every poll of your event loop call
  `session.after_poll(&event, &mut eventloop)`, and wait as long as it
  returns after a failed poll. It also sends again what a failed connection
  left unsent; the older `session.observe(&event, &eventloop.pending)` does
  everything but that, so move to `after_poll`. Set `TCP_NODELAY` on your
  event loop.

Either way the session behaves like a plugin `run` drives: it subscribes
again to what it tracks on every connect, says its alerts again, publishes
the manifest you give `set_manifest` (config schema, settings form, alert
kinds and screens included), follows the house's time zone and location,
notices refused logins and subscriptions, waits longer after a refused
login, and `start_heartbeat` sends the usual heartbeat. Management actions
(`manage/cmd`) are answered only by `run_managed`.

Subscribe to your own topics with `session.subscribe(topic, qos)`, never
straight on the client. The broker answers subscriptions by packet id only,
and the session pins each answer on a topic in the order it asked; one
subscribe it didn't see shifts every answer after it, and a refusal is
reported against the wrong topic.

## Heartbeat fields, dropped commands, diagnostics

A plugin that is asked to stop sends one last heartbeat with
`"stopping": true` first, before it marks its devices and itself offline, and
no heartbeat after it. homeCore then forgets that copy at once: if another
copy of the plugin is still running, the plugin and its devices stay as they
are and the "copies are running at once" problem ends right away. A plugin that is killed sends neither; the broker
says `offline` for it.

Each heartbeat carries `instance_id` (random per process), `pid`,
`connects`, `replaced` (disconnects within 5 s of connecting) and
`dropped_commands`, plus `diagnostics` when set. Core uses them to spot two
copies of one plugin and commands that went nowhere.

```rust
let dropped = client.dropped_commands();
let busy = client.device_publisher();
let diagnostics = client.diagnostics();
diagnostics.set("event_stream", "up");

client.run_managed(move |device_id, payload| {
    if let Err(e) = cmd_tx.try_send((device_id.clone(), payload)) {
        dropped.record(&device_id, &e.to_string()); // counted; warn, rate-limited
        if matches!(e, mpsc::error::TrySendError::Full(_)) {
            busy.report_busy(&device_id, "My plugin"); // cmd/result failed, code "busy"
        }
    }
}, mgmt).await?;
```

`DevicePublisher` has the same `dropped_commands()` and `diagnostics()`.

## Command results

Core counts a command confirmed when its device reports the attributes it
set (or a state carrying its correlation id, as `publish_state_for_command`
sends) within 5 s — longer when your plugin has other commands waiting.
A command that changes nothing core can see is watched only once your
plugin has sent a command result. When state cannot show the outcome,
publish one (and send it before any older `plugin_command_result` event):

```rust
use plugin_sdk_rs::CommandResult;

publisher.publish_command_result(&device_id, &CommandResult::ok()).await?;
publisher
    .publish_command_result(&device_id, &CommandResult::failed("unreachable", "The bridge did not answer."))
    .await?;
```

It goes to `homecore/devices/<instance>/<local>/cmd/result`, QoS 1, not retained: once per
command, after acting on it.

Core adds keys of its own to every command for its bookkeeping (`_hc` and
`correlation_id`, listed in `COMMAND_METADATA_KEYS`). They are not device
attributes. `command_id(&payload)` reads the command's own id from the raw
payload, and `command_fields(&payload)` gives what the command asks of the
device, without core's keys. A plugin that refuses or reports keys it does
not know, or passes a command on to a device, works from `command_fields`. A failure's message is shown on the rule run
that sent the command.

## Alerts

Notices are about the plugin; **alerts** are about its devices, and live in
the house's alert list (homeCore 0.1.85). Declare the kinds you can raise on
the manifest, then say which are true of a device now — the whole list each
time; an empty one clears them:

```rust
use plugin_sdk_rs::types::{AlertAction, AlertActionTarget, AlertSeverity, PluginAlert, PluginAlertKind};

let mgmt = mgmt.with_alert_kinds([PluginAlertKind {
    topic: "firmware_update".into(),
    label: "Firmware update available".into(),
    description: None,
    severity: AlertSeverity::Info,
    default_on: false, // news, not a problem: off until someone turns it on
}]);

publisher.set_alerts("wled_1", &[
    PluginAlert::new("firmware_update", "Firmware 17.0.0 is out")
        .key("17.0.0") // "skip this one" skips this version, not the kind
        .action(AlertAction {
            label: "Update…".into(),
            id: "install_firmware".into(), // one of the device's actions
            target: AlertActionTarget::Device,
            params: serde_json::json!({ "version": "17.0.0" }),
            confirm: true,
        }),
]).await?;
```

homeCore decides whether each is shown and where it is sent, never shows a
plugin's alert as critical, and lets automations start on, check and act on
them. `set_plugin_alerts` does the same for alerts about the plugin itself.
Alerts are retained and said again on every reconnect.

## Your own screens

A plugin can carry web components — a page for itself, its Devices tab, a
panel and a card for its devices, a step for the automation editor, cards for
any page — and serve them itself. Build them into a folder with one ES module and a
`manifest.json` saying where each goes, ship the folder beside the program as
`ui/`, and:

```rust
if let Some(dir) = plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
    mgmt = mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION"));
}
```

The SDK declares them on the manifest (`ui`, with a hash of the files as their
`build`) and answers homeCore's requests for the files; homeCore passes them to
the web app and keeps none. Each element is handed the app's `host` — the
plugin's devices, commands, actions, settings and the app's look; its types are
`core/sdk/ui` (`@homecore/plugin-ui`). `plugins/hc-ecowitt/ui` is a complete one.

### Pictures it keeps

Pictures a plugin fetches while it runs — a channel's icon from a Roku — can't
be in the built UI. Keep them in a folder and serve it:

```rust
mgmt = mgmt.with_files_dir(config_dir.join(".roku-files"));
```

homeCore passes them to the app at `GET /plugins/{id}/files/{path}` (pictures
only), asking the SDK for them in pieces (`plugin_file`); a screen makes the
address with `host.fileUrl("icons/837-2.23.png")`. **A file's name is its
identity**: the browser keeps each for good, so write a new name when the
contents change (hc-roku names an icon by channel and version). homeCore 0.1.92
and later.

## Actions answered later

`with_custom_handler` answers on the task the request arrived on, and must not
block it. An action that talks to a device answers asynchronously instead:

```rust
mgmt = mgmt.with_async_handler(move |cmd| {
    (cmd["action"] == "status").then(|| {
        let b = bridge.clone();
        Box::pin(async move { b.status().await }) as AsyncActionFuture
    })
});
```

`Some(future)` takes the action (its value is the reply; the SDK adds
`request_id`), `None` passes it on to the custom handler. The SDK's own actions
(`ping`, `get_config`, …) never reach it. hc-roku's are all answered this way.

## Who called

homeCore puts the verified `caller` on every action it passes to a plugin:
`uid`, `username`, `role`, `scopes` and `kind`. An immediate action reads it
from the command its handler is given with `Caller::from_cmd(cmd)`; a
streaming action reads `ctx.caller()`, and the SDK leaves it out of the
action's params. An action declared `requires_role: RequiresRole::SignedIn`
(or `device_actions::Role::SignedIn` on a device action) may be called by
anyone signed in, read-only accounts included, so its handler must limit what
it does to `caller.scopes` (`caller.has_scope("devices:read")`).

A streaming action can send `data` for its own screen with
`ctx.progress_with_data(..)` and `ctx.awaiting_user_with_data(..)` (and
`warning`, which already took it). Every event's `ts` is later than the one
before it, to the microsecond, so a reader that drops repeated times loses
nothing.

## Your own REST access

A plugin that needs homeCore's REST API lists the scopes it wants in its
manifest (`Capabilities { api_scopes: vec!["devices:read".into()], .. }`).
After every start homeCore mints a key holding those scopes (or fewer),
revokes the previous one, and sends it with the `api_access` management
action. The SDK answers that action itself and keeps the grant as an
`ApiAccess` (`url`, `key`, `scopes`; its `Debug` output hides the key):

```rust
let mgmt = client.enable_management(60, version, config_path, None).await?
    .with_capabilities(caps)
    .with_api_access_handler(|a| tracing::info!(url = %a.url, "REST access"));
let access = mgmt.clone(); // every clone sees the same grant
tokio::spawn(async move {
    if let Some(a) = access.wait_for_api_access(Duration::from_secs(30)).await {
        // GET {a.url}/devices with `Authorization: Bearer {a.key}`
    }
});
client.run_managed(on_command, mgmt).await?;
```

`api_access()` returns the latest grant or `None`, `wait_for_api_access`
waits for one (await it on its own task once `run_managed` is running), and
`api_access_updates()` gives a `watch::Receiver` for a task that rebuilds its
client on every new key. The hook runs on the management task: keep it quick.

A plugin written before 0.6.5 that answers `api_access` from
`with_custom_handler` or `with_async_handler` keeps working. The SDK keeps the
grant and calls the hook first, then offers the command to those handlers,
and their reply is what core gets. When neither answers, the SDK replies `ok`,
or `api_access needs a url and a key` when either is missing.

## Files sent to an action

`POST /plugins/{id}/upload/{action}` sends a file to one of your manifest
actions (up to 32 MiB). The SDK receives it in pieces and runs the action as
usual with a `file_path` param — a local file, removed once the action has
replied (copy it first if the action keeps working after replying). A page of
yours sends one with `host.upload(action, file, params)`.

## Where the house is

homeCore publishes its `[location]` coordinates on the retained
`homecore/system/location` topic, beside the time zone. The SDK keeps the
latest: `plugin_sdk_rs::house_location()` returns it once it has arrived, and
`wait_house_location(timeout)` waits for it (call it after `run_managed` has
started). A homeCore older than this SDK never sends it, so keep a fallback,
such as coordinates in your settings.

## Secrets in log fields

`MqttLogLayer` publishes log events to a topic anything can subscribe to,
so secret values must not leak into them. The layer redacts any field
whose name (case-insensitive) contains `password`, `secret`, `token`,
`key`, `psk`, `passcode`, `credential`, or `auth`. Redacted fields are
still emitted with the same name; only the value becomes `<redacted>`.

**Convention:** pass secrets as named tracing fields, never interpolate
them into the message string. Only field *names* are filtered — message
text is published as-is.

```rust
// Good — value is redacted automatically:
tracing::info!(api_key = %config.api_key, "Connecting to bridge");

// Bad — message is published verbatim:
tracing::info!("Connecting with key {}", config.api_key);
```

## Versioning

The SDK re-exports types from core's `hc-types`, which is the plugin ABI: a
required new field there breaks every plugin's build, so additions are
`#[serde(default)]`.

Inside this repository that is enforced for you — the SDK, `hc-types` and every
plugin build and test together at the repo root, so an ABI break is a red CI run
rather than a plugin that fails to compile weeks later. Outside it, pin the core
tag as shown under [Installing](#installing).
