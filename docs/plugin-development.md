# Developing a homeCore plugin — the whole process

This is the end-to-end guide: from an empty directory to a plugin installed on a
house, with its own screens and cards. It is written for people and for agent
sessions alike — read it before building or changing a plugin, then follow the
links into the reference material.

**Source of truth**, when something here disagrees with the code: the types in
`crates/hc-types` (`plugin_capabilities.rs`, `plugin_ui.rs`, `alert.rs`,
`schema.rs`), the Rust SDK (`sdk/rust/src/lib.rs`, `ui.rs`, `upload.rs`), and the
`@homecore/plugin-ui` types (`sdk/ui/index.d.ts`). Fix this page when you find
it wrong.

| Piece | Where |
|---|---|
| A plugin to copy | `plugins/hc-plugin-template` |
| A complete plugin with screens, cards, a step form, uploads, alerts | `plugins/hc-wled` (+ `ui/`) |
| A plugin with a page, a panel and cards in plain Svelte JS | `plugins/hc-ecowitt` (+ `ui/`) |
| Discovery, durable identity, one ordered worker per device, kept icons | `plugins/hc-roku` (+ `ui/`) |
| A plugin that reads devices it doesn't own | `plugins/hc-thermostat` |
| The capability-action conventions, one demo each | `plugins/hc-captest` |
| Rust SDK reference | `sdk/rust/README.md` |
| The `host` a plugin's screens get | `sdk/ui/index.d.ts`, `sdk/ui/README.md` |
| Python / Node.js / .NET SDKs | `../sdks/hc-plugin-sdk-{py,js,dotnet}` (own repos) |
| The web app that loads plugin screens | `../clients/hc-web-svelte/src/lib/pluginUi/` |
| Public docs (operators and authors) | `../homeCore-io.github.io/docs/plugins/` |

---

## 1. What a plugin is

A plugin is a separate process that bridges some system — a hub, a cloud
service, a protocol — into homeCore. It speaks MQTT to homeCore's embedded
broker through an SDK:

- it **registers devices** (with a schema: what each attribute is, what the
  device can do) and **publishes their state**;
- it **receives commands** for them;
- it answers homeCore's **management channel**: heartbeat, its settings, log
  level, and its **actions** (things a person or automation can ask of the
  plugin itself);
- it may raise **alerts** about its devices;
- it may carry **its own screens and cards**, which the web app loads.

homeCore launches a plugin with its config file path as `argv[1]`, supervises
it (restart with backoff), and owns that config file. Everything of an
installed plugin is in one folder under homeCore's home (since core 0.3.26):

```text
plugins/<plugin_id>/
  <version>/                    its program and screens; an update replaces it
  data/                         everything it reads and writes
    config/<plugin_id>.toml     its settings (argv[1]); the device list, lock
                                and files folder the SDK keeps sit beside it
    logs/                       its log files
    tmp/                        its temporary files, when it runs contained
```

The SDKs find all of it from the config path, so a plugin does nothing to be
laid out this way. A second copy (`plugin.zwave-2`) has its own folder. A
plugin listed in homecore.toml by hand keeps the program and config paths its
operator gave it. See "Where a plugin's files are" in §9 for the move from the
layout before 0.3.26.

**Every Rust plugin lives in this repository** as a workspace member
(`plugins/hc-*`), built and tested with the server. Non-Rust plugins
(`../plugins/hc-matter`) and the non-Rust SDKs are their own repos.

## 2. Start a plugin

1. Copy `plugins/hc-plugin-template` to `plugins/hc-<name>`; rename the crate,
   the binary and the plugin id (`plugin.<name>`); add it to the workspace
   `members` in `Cargo.toml`.
2. Read the template's `src/main.rs` top to bottom — its comments are the
   startup contract (section 3).
3. Give it a `config/config.toml.example`. Paths in it are relative to the
   config file's folder unless absolute.
4. Run it against a **sandbox** homeCore (section 9) — never against a real
   house while developing.

## 3. Startup, in the order it has to happen

```text
config → logging → PluginClient::connect → enable_management(...)
  .with_capabilities(manifest)        // its actions
  .with_config_schema / descriptor    // its settings form
  .with_alert_kinds(...)              // alerts it can raise
  .with_ui_dir(dir, version)          // its own screens and cards
→ run_managed (the event loop) → register devices → publish state
```

**Start the event loop before registering anything.** Until `run_managed` is
polling, publishes only queue (64 messages), and a plugin with a dozen devices
deadlocks at startup. The template explains why at length.

**Connect once.** `PluginClient::connect` refuses a second client for a
plugin id whose client is still alive in the same process (on the same
broker), and says why: two clients with one id push each other off the broker
every few seconds and commands reaching the stale one are lost. hc-hue ran
like that for three days. A plugin may retry what comes *before* connecting
(finding its hub, signing in to a cloud) a few times (`MAX_ATTEMPTS`,
`RETRY_DELAY_SECS`); once connected it does not start again in-process. A
failure the runtime can't recover from exits non-zero, and homeCore's
supervisor restarts the plugin with backoff and a clean connection. Keep the
runtime loop going through upstream errors (log, raise a notice) rather than
returning them.

**Stopping is the SDK's job.** homeCore (or a plugin runtime) stops a plugin
with SIGTERM and kills it 2 seconds later. The event loop answers SIGTERM and
Ctrl-C itself: it runs the plugin's `with_stop_handler` if there is one, marks
every registered device offline, reports the plugin offline, disconnects and
exits. Put what has to happen on the way out (leave a heater off, sign out of a
device's session) in that handler, which gets 1 second. Don't install a SIGTERM
handler of your own; it races the SDK's.

## 4. Devices

### Device ids and topics

A device id is `<instance>.<local id>` (`hue.001788fffe6841b3_<rid>`,
`lutron.72`, `zwave-2.5`). The instance is the plugin as core installed it
(`plugin.hue` → `hue`, `hc_types::device_id::instance_of`); the local id is
the plugin's, unique within the instance. The device's topics follow the id:
`homecore/devices/<instance>/<local id>/state|state/partial|availability|schema|alerts|cmd|cmd/result`.
`hc_types::device_id` is the one parser and builder (`split`,
`device_topic`, `parse_device_topic`, `local_id`); the SDKs mirror it.

homeCore's own devices (`core.mode_night`, `core.timer_<name>`,
`core.switch_<name>` and the other helpers) are on MQTT the same way, in the
`core` branch: their whole state, `online` and schema are retained on
`homecore/devices/core/<local id>/state|availability|schema`, and each command
to one is answered on its `cmd/result`. A plugin that follows devices (a
thermostat driving a helper switch) subscribes to a core device exactly as to
any other plugin's.

- **Build every id with the SDK**, never by formatting a prefix:
  `publisher.device_id(local)?` (or `client.device_id`), and
  `plugin_sdk_rs::local_id(&[hub, serial])` for a local id from parts
  (lower-cased, anything outside `a-z 0-9 _ -` made `_`, `None` rather than
  cut past 64). Python `device_id()` / `local_id(*parts)`, JS `deviceId()` /
  `localId([...])`, .NET `DeviceId()` / `DeviceIds.LocalId(...)`. The SDK
  adds the instance, refuses an invalid local id, and puts every topic in the
  plugin's branch.
- **A local id** is `a-z 0-9 _ -`, starts with a letter or digit, at most
  64; no prefix of the plugin's own. Take it from the device's **permanent
  identity** (serial, MAC, hub-assigned UUID or number), never a display
  name, an address or discovery order. Add the hub only where one instance
  serves several (Hue bridges, Reolink NVRs); where an instance talks to one
  hub (Lutron, Caséta, Z-Wave) a second hub is a second instance. Never
  reuse one. A configured id is checked, not rewritten.
- **Ownership:** a dotted id is its instance's, registered or not. Core
  refuses another plugin's registration of it (`plugin_refused` event,
  `refused` alert), and both brokers refuse another login writing in the
  branch or subscribing to its commands (embedded: `hc_api::topic_access`,
  when the broker asks for logins; Mosquitto: fixed roles
  `hc.plugin.<plugin_id>` + `hc.devices.read`, `hc_api::mosquitto_logins`).
  Reading any device's state/availability/schema is allowed.
- A plugin id with `_` (`plugin.hello_node`) has no valid instance until
  core names instances itself: use `-`.

### Topics of its own, for devices that speak MQTT

Some devices publish on topics of their own that can't be changed
(ESPresense nodes always use `espresense/…`). Pointed at homeCore's broker,
they need a plugin that may read and write that branch. A package says
which branches it owns, and homeCore (0.3.11+) lets it, and only it, use
them:

- **Declare it** in `[package.metadata.homecore]`: `topics = ["espresense"]`.
  The release script copies it into the package's `plugin.toml`; a plugin
  listed by hand in `homecore.toml` takes the same `topics = [...]` on its
  `[[plugins]]` entry. A branch is one level, `[a-z0-9_-]`, at most 32, and
  never `homecore`.
- **One plugin per branch, and a copy has its own** (0.3.22+). The package
  owns the branch as declared; a copy owns it with the copy's mark:
  `plugin.zigbee-2` has `zigbee2mqtt-2`, never `zigbee2mqtt`
  (`hc_api::topic_access::copy_branches`). Build the branch from the running
  id the same way, as hc-zigbee's `baseTopicFor` does. homeCore refuses an
  install whose branch another plugin already owns.
- **Devices that can speak only one fixed branch** (ESPresense nodes) make
  the package install-once: say `single_instance = true`, with the reason.
- **What it may do:** publish, subscribe and receive anywhere under
  `<branch>/#`, on the embedded broker (`hc_api::topic_access`) and on
  Mosquitto (its `hc.plugin.<plugin_id>` role). Publishing to a wildcard is
  refused, as everywhere.
- **The devices** sign in with a device login an admin makes
  (`POST /mqtt/logins {profile, user, label}`, the password shown once; make
  it from the plugin's page). A device login may use anything outside
  `homecore/`, never homeCore's own topics.
- **In the Rust SDK**, `DevicePublisher::subscribe_topic(filter)` and
  `publish_topic(topic, payload, retain)` (both refuse `homecore/` and a
  leading wildcard; subscriptions come back after a reconnect), and
  `ManagementHandle::with_message_handler(|topic, payload, retained| …)` to
  hear them. The handler runs on the SDK's event loop: hand each message to a
  channel with `try_send` and count what doesn't fit (hc-espresense).

### Registering, state and commands

- **Register** with `register_device_full(id, name, device_type, area,
  capabilities)` and a **schema** (`register_device_schema` /
  `_json`). `device_type` matters: clients choose cards and controls by it.
- **The schema** says what each attribute is (`kind`, `writable`, `unit`,
  `min`/`max`, `display_name`), its **category** (diagnostic readings out of
  the way), the **names of a boolean's two states**, and the device's
  **actions** with a `sentence` ("apply preset {preset_id} on {device}") so
  automations read naturally.
- **Name your numbers.** An integer attribute with `options`
  (`[{"value": "14", "label": "Halloween 1"}]`) is offered and said by name in
  every picker and automation sentence — no screen of yours needed. Options
  may be per device and change: republish the schema when they do (hc-wled's
  `schema_named`, republished from its slow refresher only when it changed).
- **State:** publish the whole state once, then partials. Never publish a value
  that changes by itself every refresh (uptime, a clock) — every publish is a
  state-changed event. Publish null rather than dropping a key you sometimes
  can't read: a null in a partial is kept as a null (the key stays). A name
  you no longer publish (moved to a shared name) is removed with
  `removal_patch(["old"])`, a partial whose `_hc.remove` lists it; otherwise
  homeCore keeps it with its last value.
- **Commands** arrive on the SDK's callback; hand them to a channel so slow
  device I/O never stalls the MQTT loop. Read and write the same attribute
  names.
- **Availability** is its own retained topic; set it when you lose and regain
  the device.
- **A device that takes pictures** (a camera) keeps its newest in its files
  folder and names it in a `snapshot` attribute (a path there, a new name each
  time), and takes a fresh one on a `take_snapshot` action. Then a rule's
  Notify step can send its picture (`picture_from`) with nothing else to do.
  hc-reolink is the example.

The public page "Developing Plugins" has the long version of each rule.

### Names and units

**One name, one meaning, one unit**, for everything a device reports or takes.
The table is `hc_types::device_vocabulary::TERMS`; read it before naming an
attribute.

- **Use a name from the table when the idea matches**, in its unit and range:
  `on`, `brightness_pct` (0–100, decimals allowed), `color_temp` (kelvin),
  `color_xy`, `transition_ms`, `position` (100 = open), `locked`, `open`
  (`true` = open), `motion`, `occupied`, `temperature`, `humidity`,
  `illuminance` (lux), `setpoint` / `heat_setpoint` / `cool_setpoint`,
  `hvac_mode`, `hvac_action`, `power_w`, `energy_kwh`, `battery_pct`,
  `volume`, `muted`, `media_title`, and the rest of the table.
- **Your own idea gets your own name**, never one of these with another
  meaning. A WLED preset is `preset_id`; a raw 0–255 level is not
  `brightness`.
- **Convert at the edge.** Publish in the table's unit and convert back when
  commanding. Temperatures are **°C**, rain **mm**, pressure **hPa**, wind
  **m/s** — whatever the device reports or the person prefers. Showing °F is
  the app's job, from the person's setting; a plugin has no unit setting.
  Write the conversion as a function with a test at each end of the scale:
  a dimmer's lowest step must not read as 0 % (off) and 100 % must reach the
  device's maximum (99 on Z-Wave, 254 on Zigbee and Matter, 255 on WLED).
  Declare a temperature with `AttributeSchema::temperature()` (or `.celsius()`
  on a setpoint), and test it with `conformance::check_state_temperatures`:
  one with no unit fails the check, and one that arrives in °F is converted
  by core and reported by the vocabulary check.
- **Units in names.** A number names its unit as a suffix — `_pct`, `_ms`,
  `_secs`, `_w`, `_kwh` — unless it is a term whose unit the table sets
  (`temperature`, `humidity`, `volume`, `position`, …). Fades are `_ms`.
- **Two command shapes, no others.** A write to a writable attribute,
  `{"on": true}`, or a declared action, `{"action": "start", …}`. Read
  `action`; never `command`. The app and automations send exactly these.
- **`{"on": true}` restores the last level** where the device can. `0` %
  means off; a light that is on never reports `0` %.

## 5. The plugin's own actions

Declared on the **capability manifest** (`with_capabilities`), each with a
label, a description, a params schema (a JSON-schema subset), a
`requires_role` (`ReadOnly`, `User`, `Admin`, `SignedIn`), optional `timeout_ms`, `stream`
(live stages over SSE), `concurrency`, and `danger` (a screen asks first).
Answer an action that talks to a device with `with_async_handler` (a future),
not `with_custom_handler`, which must not block.

- `POST /plugins/{id}/command` runs an action (its declared role applies);
  `ReadOnly` actions also answer on `POST /plugins/{id}/query`, which needs
  only `devices:read` — use them for catalogues and status your screens read.
- **Files:** `POST /plugins/{id}/upload/{action}` sends a file (≤ 32 MiB) to an
  action. The SDK receives it in pieces and runs the action with a local
  `file_path` param, removing the file once it has replied (copy it first if a
  streaming action keeps working). From a screen: `host.upload(action, file,
  params)`. Example: hc-wled's `install_firmware_file`.

### Who asked, who may ask, and the plugin's own REST access

- **`caller`.** Every action core forwards (`command`, `query`, `upload`)
  carries the verified caller in its params: `{"uid", "username", "role",
  "scopes", "kind"}`. `kind` is `user`, `api_key`, `local_admin` or
  `whitelist`; `role` is the role's wire name (`admin`, `user`,
  `household_member`, `read_only`, ...); `uid` is null for the local
  transports and for a plugin's own key. Core drops any `caller` the client
  sent, so trust it. For a key, judge by `scopes`, not `role`. Do for a
  caller only what their scopes allow. Reading it, per SDK:
  - Rust: `Caller::from_cmd(cmd)` in a custom or async handler, and
    `ctx.caller()` in a streaming action (the SDK takes it out of the params).
  - Python: add a `caller` keyword to `on_action` (`def on_action(self,
    action, params, ctx=None, caller=None)`); a streaming action reads
    `ctx.caller`.
  - Node.js: the fourth argument of `onAction(action, params, ctx, caller)`,
    and `ctx.caller`.
  - .NET: set `OnActionWithCaller` (its last argument is a `Caller`), and
    `StreamContext.Caller`.
- **Who may call.** `requires_role: signed_in` opens an action to every
  signed-in person or key, a household member included. It is spelled
  `RequiresRole::SignedIn` in Rust (and `device_actions::Role::SignedIn` on a
  device action), `RequiresRole.SIGNED_IN` in Python and Node.js, and
  `RequiresRole.SignedIn` in .NET. It is opt-in: use it
  only for an action that is safe for anyone in the house, or that limits
  itself by `caller`. Everything else needs `plugins:write` on `command`:
  `user` (the default), `read_only`, and an action left off the manifest;
  `admin` needs the admin role too. The stream of a `signed_in` action, and
  its `respond` and `cancel`, belong to whoever started it (and admins).
- **`api_scopes` and `api_access`.** A manifest listing `api_scopes` gets the
  plugin an API key, made by core each time the manifest is published (every
  start) and sent as the management action `api_access` with params `{url,
  key, scopes}`. `url` is homeCore's REST base as the plugin reaches it: the
  address its runtime was added with, or loopback for a plugin core runs.
  `users:write` and `api_keys:admin` are never granted. Keep the key in
  memory only: the previous one stops working when a new one is made, and the
  key is deleted when the plugin is uninstalled. A plugin that does not
  answer `api_access` has its key deleted. The key shows in the API keys list
  as `plugin <id>`, and in the audit log as `api_key:plugin <id>`.

  Every SDK answers `api_access` itself (a missing `url` or `key` is answered
  with the error `api_access needs a url and a key`) and keeps the grant, its
  key hidden from logs:

  | | Ask for scopes | Read the grant | Wait for it | Hear each new one |
  |---|---|---|---|---|
  | Rust (0.6.5) | `Capabilities { api_scopes, .. }` | `mgmt.api_access()` | `mgmt.wait_for_api_access(timeout)` | `with_api_access_handler`, `api_access_updates()` |
  | Python (0.5.5) | `Capabilities(api_scopes=[...])` | `self.api_access` | `wait_for_api_access(timeout)` | override `on_api_access(url, key, scopes)` |
  | Node.js | `new Capabilities({ apiScopes })` | `this.apiAccess` | `waitForApiAccess(timeoutMs)` | override `onApiAccess(url, key, scopes)` |
  | .NET | `Capabilities.ApiScopes` | `client.ApiAccess` | `WaitForApiAccessAsync(...)` | `OnApiAccess` |

  In Rust, a plugin that answered `api_access` from its own custom or async
  handler before 0.6.5 keeps working: the SDK keeps the grant first, and that
  handler's reply is what core gets.

### A plugin that names other plugins' devices

A thermostat that reads another plugin's sensor, a bridge that shares
devices, anything that saves a device id it does not own: when a person
replaces that device in homeCore (`POST /devices/{id}/replace-with`) or
deletes it, homeCore cannot see your settings. Declare two actions with
exactly these ids and it lists your places beside its own and asks you to
change them. It is opt-in, needs no SDK support beyond ordinary actions, and
homeCore holds nothing about your plugin. Since homeCore 0.3.29.

**`device_references`** (declare it `read_only`): where you name devices.

```json
// params: {"device_ids": ["yolink.d88b4c01"]}   (absent: every device you name)
{"status": "ok", "references": [
  {"id": "office:sensor", "device_id": "yolink.d88b4c01",
   "where": "Office thermostat, sensor",
   "attribute": "temperature", "access": "read"}
]}
```

- `id`: your own name for the place, the same on every call.
- `where`: a phrase a person recognizes. It is shown under your plugin's
  name, so leave that out.
- `attribute` with `access` (`read` or `set`), and `action`: what you use of
  the device, if you know. homeCore then checks the new device has it and
  warns in the preview.
- Answer from memory, quickly: every plugin together has 3 s. Answer while
  your feature is turned off too, if the ids are still saved.

**`replace_device_reference`**: use `to` wherever you name `from`.

```json
// params: {"from": "yolink.d88b4c01", "to": "zigbee.0x00124b", "dry_run": false,
//          "from_exists": true, "to_device": { ...the new device... }, "caller": {...}}
{"status": "ok", "places": [
  {"id": "office:sensor", "where": "Office thermostat, sensor", "result": "changed",
   "attribute": "temperature", "access": "read"},
  {"id": "garage:switch", "where": "Garage thermostat, switch", "result": "refused",
   "reason": "Door sensor does not report `on` as on or off, so it is not a plug or switch"}
]}
```

- One entry per place that names `from`. `result` is `changed`, `refused`
  (with a `reason` a person can act on; the place stays as it was) or
  `unchanged`. With `dry_run: true` change nothing and answer
  `would_change` or `refused`: that is the preview.
- **Sent twice, it changes nothing more.** A place that no longer names
  `from` is simply not among the places. homeCore sends it again to finish a
  replacement that was only partly done.
- `to_device` is the new device as homeCore knows it: the device as `GET
  /devices/{id}` gives it (`name` is the name a person sees) plus its
  `schema`. Judge from it whether the device suits each place, and refuse a
  place it does not suit. Do not wait for the device to show itself.
- `from` may be a device that no longer exists: `from_exists` is then
  false. Add a `note` to a place when the person should know something
  about a change that went through, as hc-thermostat does when the old
  switch was on and is gone or offline, so it could not be turned off.
- Keep the change the way your own page keeps one, and pick it up without a
  restart. If changing it has a side effect in the house, make it safe
  yourself: hc-thermostat turns the old switch off before it uses the new
  one.
- Whole-action failures are an ordinary error answer. homeCore then reports
  your plugin as "could not be asked", as it does when it is stopped or
  slower than the limit (10 s for all plugins, 5 s for a dry run).

**Who may.** homeCore sends `replace_device_reference` only for a caller who
may run it as `POST /plugins/{id}/command` would: declare the role that
changing the same setting on your page takes (`admin` for hc-matter's bridge,
`user` for hc-espresense). For anyone else your places are listed and left
alone. If the setting is one anybody who may command your devices can change
(hc-thermostat's sensors and switch are device commands), declare
`signed_in` and check `caller.scopes` yourself, since a `signed_in` action
can also be called directly. The places you list are shown to whoever may
read the device's uses, whatever role `device_references` declares.

**Not for people.** homeCore leaves these two actions out of the manifest
it serves to clients, so your plugin's page, hc-tui and the Assistant do not
offer them. Keep them off your own screens too.

**Deleting.** homeCore asks `device_references` before a device is deleted
and shows the places. It never tells you to drop one: decide yourself what a
missing device means, keep the house safe, and say so with an alert.

**A switch you control is turned off before it is deleted.** Once a device
is deleted your commands to it are answered 404, so a heater left on stays
on. When a place says `"access": "set", "attribute": "on"` and the device is
on, homeCore sends it `{"on": false}`, refuses your commands to it meanwhile
(409 "is being deleted"; treat it like any failed command and do not retry
in a tight loop), as it refuses everyone's: automations, scenes and
rotations too. It waits for the device to report off, and deletes it. If it cannot
confirm off, the person is asked a second time before anything is deleted.
So say `access` and `attribute` truthfully:

- `set` + `on`: homeCore can turn it off for you.
- `set` with no attribute (you switch it with payloads of your own):
  homeCore cannot, and asks the person unless the device reports
  `on: false`.
- `set` with another attribute or an action (a lock, a cover): never
  commanded, deleted as before.
- `read`: deleted as before.

**Remembered.** homeCore keeps the fact that your plugin declares
`device_references` across its own restarts, so while your plugin is
stopped it is named as "could not be asked" instead of being left out.

Examples: `plugins/hc-thermostat` (`controller.rs`, `replace_reference`),
`plugins/hc-espresense` (`periods.rs`, `replace_mode`), and hc-matter's
`src/bridge/service.ts`.

## 6. Settings

A plugin's settings are its TOML file, which homeCore owns. Declare a
**schema** (derived from your config structs, so it can't drift) and a
**descriptor** (how to present it: sections, field kinds, conditionals). The
web app draws the form from them, writing only what changed, comments kept.
homeCore restarts the plugin when its file changes. The template's `config.rs`
includes the coverage test that stops a new setting from being uneditable.

### A plugin that saves to its own config file

homeCore saves that file too, when someone changes a setting. Two writers
that each read the file, change it and write it whole lose one of the
changes. So take the lock both sides use, from your read to your write, and
write the file whole. Every SDK has the same two helpers:

```rust
let _held = plugin_sdk_rs::config_file::lock(path);
let mut doc = read(path)?;
// … change it …
plugin_sdk_rs::config_file::write(path, doc.to_string().as_bytes())?;
```

```python
from homecore_plugin_sdk import config_file
with config_file.lock(path):
    text = path.read_text()
    config_file.write(path, change(text))
```

```js
const { configFile } = require('homecore-plugin-sdk');
await configFile.withLock(path, () => {
  const text = fs.readFileSync(path, 'utf8');
  configFile.write(path, change(text));
});
```

```csharp
using (ConfigFile.Lock(path, logger))
{
    var text = File.ReadAllText(path);
    ConfigFile.Write(path, Change(text));
}
```

The Rust SDK's `set_config` already does. `write` puts the text in a file
beside the config and moves it into place, so nobody reads half a file; an
existing file keeps its permissions and a new one is the owner's only
(`0600`).

#### The lock, for anyone writing it again

The lock is a file, made with nothing but a standard library, so every
language takes it alike. homeCore (`config_writer.rs` in hc-api) and the four
SDKs follow these rules to the letter; each pins the name and the line in its
tests, and tests it against another language's process.

- **Name.** `.<config file name>.lock` in the config's folder:
  `config/.config.toml.lock` for `config/config.toml`.
- **Take.** Create it so that creating fails when it exists (`O_CREAT|O_EXCL`:
  Rust `create_new`, Python `open(…, 'x')`, Node `'wx'`, .NET
  `FileMode.CreateNew`), mode `0600`, write one line and close it:
  `pid=<pid> at_ms=<unix time, ms> id=<16 lowercase hex digits, random>\n`.
  Whoever created the file holds the lock. Nothing reads the line but people
  and the holder, who knows its own lock by it.
- **Release.** Read the file; if it holds your line, delete it. If it does
  not (see *stale*), it is someone else's now: leave it and log a warning.
- **Wait.** When creating fails because the file exists, try again after a
  pause of 5 to 15 ms, picked at random each time: waiters that all pause the
  same 10 ms fall in step with the holders, and one of them can find the lock
  taken at every try. After 2 s, log a warning and go ahead **without** the
  lock: a stuck writer must not stop a setpoint from being saved. Any other
  failure to create (no such folder, a folder you can't write) is the same
  warning at once, with no wait.
- **Stale.** A lock file whose modification time is more than 10 s from now,
  behind or ahead, was left by a holder that died. A waiter that finds one:
  1. creates `.<config file name>.lock.takeover` beside it, exclusively, with
     the same kind of line. If that file exists, another waiter is at this
     step: go on waiting (and if the takeover file is itself more than 10 s
     from now, delete it first: its maker died here);
  2. looks at the lock file's time **again**;
  3. deletes the lock file if it is still stale;
  4. deletes the takeover file, and goes back to *take* at once.

  Never delete a stale lock file without the takeover file in hand.
- **Holding long.** An edit holds the lock for milliseconds. Work that could
  hold it for seconds sets the file's modification time to now at least every
  5 s (`refresh` on what `lock` returned), after checking the line is still
  its own.

Why it is so:

- **A holder that crashes** leaves its file. For up to 10 s other writers
  wait their 2 s and go ahead unlocked, with a warning; then the first one
  takes the lock over and all is as before. The pid in the line is not used
  to decide this: a pid means nothing across containers and is used again.
- **Two waiters at one stale lock.** Both saw it stale. Had each simply
  deleted it, the first would delete it and create its own, and the second
  would then delete the first one's new lock and create another: two
  holders. With the takeover file only one of them is between its look and
  its delete at a time, and the second's second look finds a fresh lock (or
  none) and leaves it. Creating the lock afterwards succeeds for one writer,
  as always. What remains needs two rare things at once: a holder that is
  alive after 10 s without a refresh and releases in the instant between
  another's second look and delete; or a waiter that died with the takeover
  file in hand, and two others clearing that file in the same instant. The
  first is logged by the holder at release; both cost what having no lock
  costs, one lost change.
- **The clock.** How long to wait is measured on a clock that only goes
  forward. Staleness has to compare the file's time with the wall clock: set
  forward by more than 10 s while a lock is held, the lock is taken over
  early (the holder sees that at release and says so); set back, a dead
  holder's lock would stand until the clock caught up, which is why a time
  far ahead counts as stale too. A config folder on a network share whose
  server's clock is more than a few seconds off gets no protection.
- **A folder that can't be written.** The lock can't be made, so the edit
  goes ahead unlocked with a warning, and the write that follows fails with
  its own error.
- **Windows.** A file can't be deleted while someone has it open, so nobody
  keeps the lock file open: it is written and closed, and held by existing.
  A delete refused because another process is looking at the file is tried
  again (five times, a pause apart, for the release; at the next try for a
  takeover). Creating a file that is just being deleted is refused with
  "access denied", not "exists": on Windows that is a reason to wait too.
- **What is left behind.** A writer killed in the middle of a write leaves
  `.<name>.tmp.<pid>.<id>`; nothing reads it again, delete it by hand. A
  `.lock` or `.lock.takeover` file left behind clears itself after 10 s, at
  the next save.

### More than one copy of a plugin

homeCore (0.3.2+) can install a plugin more than once: two hubs, two
networks. A copy runs as another id (`plugin.zwave-2`), with its own config
file in the **same folder** as the first's, its own broker login and its own
devices (`zwave-2.<local>`). The SDK builds ids and topics from
`[homecore] plugin_id`, so most of this needs nothing from you. What does:

- **Take the id from the config, never a constant.** Keep your package's id
  as `PACKAGE` (the template's `config.rs`) for the descriptor and the
  config's default; homeCore serves a copy's descriptor under the copy's id.
  Anything else that names your plugin (an action's device picker,
  `Source::devices().plugin_id(..)`; a screen's calls) uses the running id:
  `publisher.plugin_id()`, or `host.pluginId` in a screen.
- **Files beside the config are shared by every copy.** Name each with
  `plugin_sdk_rs::instance_file(&path, plugin_id, PACKAGE)`: the first copy
  keeps the name it has, a copy gets its own. Log files are named per copy
  for you.
- **A port you listen on** needs to be a setting, and a taken port a notice
  that names it (Ecowitt's `receiver_port`, Sonos's `api_port`), never a
  restart loop.
- **A copy claims no hardware by default.** The first copy may find and add
  what is on the network; a copy that did the same would list every device
  twice. In a copy, leave discovery to an action the person presses, and
  give an address no default (a copy with nothing set raises a notice
  saying what to set).
- **Copies are for plugins that drive one controller each** (Z-Wave, Zigbee,
  Matter, Lutron, Caséta, an Ecowitt console). A plugin that serves every
  controller it is given from one instance (Hue, Reolink, WLED, Roku, Sonos)
  has nothing to gain from a copy and would list each device twice: mark it
  install-once.
- **A plugin that must run once** per homeCore says so:
  `single_instance = true` in `[package.metadata.homecore]` (Rust),
  `[tool.homecore]` (Python) or a hand-written `plugin.toml`.
  homeCore then installs no copy of it.

## 7. Notices and alerts

- **Notices** are about the plugin ("no devices configured", "can't reach the
  hub"): conditions refreshed wholesale on every heartbeat, shown on its page.
  Raising or clearing one sends a heartbeat at once, so it shows within a
  second. `NotAnswering` keeps one `devices_not_answering` warning listing the
  configured devices that do not answer. The SDK raises two of its own:
  `connection_replaced` (error: pushed off the broker within 5 s of
  connecting more than 3 times in 5 minutes, cleared after 5 quiet minutes —
  almost always a second copy running with the same id; a drop with a cause
  on the plugin's side does not count) and `login_refused` (error: the broker
  refused the credentials — homeCore's broker just hangs up, so three
  connections in a row closed before it accepted the login count — retried,
  slower, up to a minute apart). The SDK sends nothing larger than the
  broker accepts (256 KiB, `MAX_PUBLISH_BYTES`): such a publish fails with an
  error naming the topic.
- **Alerts** are about its devices, in the house's alert list. Declare the
  kinds (`with_alert_kinds`: topic, label, severity, `default_on`), then say
  which are true now with `set_alerts(device_id, [...])` — **current state,
  not events**: the whole list each time; one you stop sending has cleared.
  An alert may carry a button (`AlertAction`: a device action or a plugin
  action, with params and `confirm`). Plugins can't raise critical alerts;
  news that isn't a problem should be `default_on: false`. Automations can
  start on, check and act on alerts (press their button, wait for them to
  clear). Example: hc-wled's firmware alerts.

### What the heartbeat says, and command results

A heartbeat goes out at the plugin's interval (60 s by default), at once when
a notice changes, and soon after the set of registered devices changes: 2 s
after the last device was registered or removed, 5 s after the first of a
burst at the latest. So the device count homeCore holds for a plugin is a few
seconds old, not up to a minute, after an install or a device coming or going.
All four SDKs do this, with the same two numbers.

Besides version, uptime, device count and notices, every heartbeat carries
(all optional on the wire; core accepts heartbeats without them):

| field | meaning |
|---|---|
| `instance_id` | random, chosen once per process start |
| `pid` | the plugin's process id |
| `connects` | MQTT ConnAcks since the process started (1 = never reconnected) |
| `replaced` | disconnects within 5 s of a ConnAck (likely pushed off by another client with this id) |
| `dropped_commands` | commands the plugin received but could not queue or handle |
| `diagnostics` | free-form object the plugin fills in; core passes it through |
| `stopping` | `true` only in a stopping plugin's last heartbeat, sent first, before it marks its devices and itself offline (SDK 0.6.22, py 0.5.21, js 0.4.20, .NET 0.4.19) |

A heartbeat with `stopping` is not a sign of life. homeCore forgets that copy
at once, so two copies stop reading as a duplicate the moment one leaves.
While another copy of the plugin is still beating, what the leaving copy says
next is taken as its own goodbye: its devices' `offline` (for up to 10 s, or
until its plugin `offline`) is not applied, and the plugin stays active. A
plugin's only copy stopping takes its devices and itself offline at once, as
before. So does an `offline` without the field before it (an older SDK, or a
plugin that was killed and whose `offline` the broker says). The broker still
keeps the leaving copy's retained `offline` for each device until the other
copy next reports it, which is what a restarted homeCore reads first.

The SDK fills in all but two of these itself. **Count commands you drop:** a
command callback that queues with `try_send` must not discard a failure.

```rust
let dropped = client.dropped_commands();
let busy = client.device_publisher();
// in the run_managed callback:
// The command's own id, read before the queue takes the payload.
let command_id = plugin_sdk_rs::command_id(&payload).map(str::to_string);
if let Err(e) = cmd_tx.try_send((device_id.clone(), payload)) {
    dropped.record(&device_id, &e.to_string()); // counted, and logged at warn (rate-limited)
    if matches!(e, mpsc::error::TrySendError::Full(_)) {
        // cmd/result failed, code "busy": "My plugin was too busy to take this command"
        busy.report_busy(&device_id, "My plugin", command_id.as_deref());
    }
}
```

**Diagnostics** are for what a remote operator would otherwise need a shell
for: last good contact with the hub, whether an event stream is up.
`client.diagnostics()` (or `publisher.diagnostics()`) returns a handle with
`set(key, value)`, `remove` and `replace`. Keep it small; it goes out on
every beat. hc-hue publishes per-bridge reachability, last good refresh and
event-stream state.

**Command results.** Core watches a command it can expect to see answered:
one that would change an attribute your device reports, or any command once
your plugin has sent a command result since core started. It has 5 s, plus
1 s for each command to your plugin already waiting (30 s at most), so a
plugin that works one command at a time isn't blamed for a burst. It is
confirmed by a command result, by a state report carrying the command's
id (`publish_state_partial_for_command` echoes it), or by state reports
carrying every attribute the command changes — booleans and strings at the
commanded value, numbers merely present, since you may round or convert. A
report of other attributes (`connection`, `last_seen`, a position, …)
confirms nothing, and nor does one with `last_command_error` set.

**Name the command you answer.** Core stamps each command with its own id
(`_hc.command_id`). A result carrying it (`command_id`, top level) settles
exactly that command; one for a command core no longer waits on (already
confirmed, or its time ran out) settles nothing. A result without one settles
the device's oldest waiting command, so a late answer can settle the next
command instead. Build results with `CommandResult::ok().for_command(&cmd)`
(Python `command=cmd`, Node.js `{ command }`, .NET
`commandId: PluginClient.CommandId(cmd)`), and read the id with
`command_id(&cmd)` before a queue takes the payload.

When state can't show the outcome — the command failed, or it changed
nothing — say so with
`publisher.publish_command_result(device_id, &CommandResult::ok())` or
`CommandResult::failed(code, message)`, each `.for_command(&cmd)`. It goes to
`homecore/devices/<instance>/<local id>/cmd/result` (QoS 1, not retained), once per command,
after acting on it. The message is shown on the rule run that sent the
command, so write it for the person running the house. hc-hue publishes one
for every command. If you also send the older `plugin_command_result` event,
send `cmd/result` first: once core has heard `cmd/result` from your plugin
it ignores the event, and the other order lets one command settle two.

## 8. Its own screens and cards

A plugin can carry web components that the web app puts in its place:

| Slot | Where | Element is given |
|---|---|---|
| `plugin.page` | the Overview tab of its page in Settings › Plugins, in place of the generic action list | `host` |
| `plugin.devices` | the Devices tab of the same page, in place of the app's table of its devices | `host` |
| `plugin.tab` | a tab of its own on the same page, after Devices (needs `id` and `label`; several allowed) | `host` |
| `plugin.settings` | the Settings tab of the same page, in place of the form made from its settings description | `host` |
| `device.panel` | its devices' panel, in place of the generic controls | `host`, `deviceId` |
| `device.section` | a section of its own on its devices' page, after the controls, readings and activity; nothing is replaced | `host`, `deviceId` |
| `rule.step` | the automation editor's form for a step on its devices | `host`, `deviceIds`, `value` |
| `device.card` | its devices' card on Home and the rooms | `host`, `deviceId`, `form` |
| `dashboard.card` | a card of its own a household adds to a page | `host`, `form`, `config` |
| `look.drawing` | how a family of things is drawn, in a look that chooses it | `host`, `thing`, `deviceId` |
| `look.piece` | a piece of a page's frame: a room's header, a display's rest view | `host`, `room` or `things` |
| `look.symbol` | symbols a person can give any device | `host`, `name` |
| `app.assistant` | a helper anyone signed in can open from any page | `host`, `mode` |
| `app.page` | a page of its own in the app's navigation, under Everywhere (needs `section: "everywhere"`, `id` and `label`) | `host` |

homeCore passes each slot to the app as you wrote it, unknown fields included,
and checks only that its `slot` is a dotted lowercase name and its elements
are valid custom element names. The app decides what a slot means, and
ignores a slot or a field it doesn't know, so a slot an older app can't use
does no harm.

**The plugin carries them and serves them.** Build them into a folder with one
ES module and a `manifest.json`:

```json
{
  "host_api": 1,
  "entry": "index.js",
  "slots": [
    { "slot": "plugin.page", "element": "hc-yours-page" },
    { "slot": "device.card", "element": "hc-yours-card", "device_types": ["light"] },
    { "slot": "dashboard.card", "element": "hc-yours-glance", "label": "At a glance",
      "description": "one line under it in Add a card", "forms": ["large", "standard"],
      "settings": "hc-yours-glance-settings" }
  ]
}
```

and in `main.rs`:

```rust
if let Some(dir) = plugin_sdk_rs::ui::find_dir(env!("CARGO_MANIFEST_DIR")) {
    mgmt = mgmt.with_ui_dir(dir, env!("CARGO_PKG_VERSION"));
}
```

`find_dir` looks at `HC_PLUGIN_UI_DIR`, then `ui/` beside the program (how a
package installs it), then `<crate>/ui/dist` (a plugin run from source). The SDK
declares the UI on the manifest with a hash of its files as its `build`, passes
every slot through as declared (homeCore decides which slots exist), and serves
the files when homeCore asks (`ui_file`, 128 KiB pieces). homeCore passes them
to the app at `GET /plugins/{id}/ui/{build}/{file}` and keeps none; the browser
caches each build for good. A stopped plugin offers no screens; the app falls
back to its generic ones whenever a plugin's screen is missing or won't load.

**`app.assistant`** (`{ "slot": "app.assistant", "element": "…", "label":
"Ask" }`) puts a button with its `label` in the app's top bar. It opens the
element in a panel at the right, beside the page on a wide screen (440 px), and
as a page of its own (`/ask`) on a phone; `mode` says which (`panel` or
`page`). The element draws all of the inside, its header and its way to close
included. The app closes it on a `close` event (on a page, that goes back), or
when Escape is pressed inside it and the element did not `preventDefault` the
key. One plugin's at a time: the first running plugin that offers the slot.
hc-mcp (the Assistant) is the example. It needs the app after 0.1.73.

**`app.page`** (`{ "slot": "app.page", "element": "…", "section":
"everywhere", "id": "weather", "label": "Weather", "icon": "weather" }`) adds a
page to the app itself: listed under Everywhere in the sidebar (and in the
phone's Everywhere switcher), at `/everywhere/{id}`. The element draws the
whole page, its title included. `id` follows a tab's rule; the house's own
views (lights, media, climate, security, water) keep their names, and the
first plugin to name an id has it. `icon` is one the app knows (`weather`),
else a plain one. Use it for something a household opens for its own sake,
not for settings: hc-weather's Weather page is the example. It needs the app
after 0.1.133; an older app lists nothing, so nothing may be reachable only
there.

### Pictures the plugin keeps

Pictures fetched from devices while the plugin runs (hc-roku's channel icons)
can't be in the built UI. Keep them in a folder and serve it —
`mgmt.with_files_dir(dir)` — and the app gets them at
`GET /plugins/{id}/files/{path}` (pictures only, through the plugin as
`plugin_file`, in pieces); a screen makes that address with
`host.fileUrl(path)`. **A file's name is its identity**: it is cached for good,
so name a file by what is in it (hc-roku: channel and version). Rust SDK only
for now; never send pictures as data URIs over the management channel.

A plugin that fetches pictures on a timer (hc-weather's radar and cloud
frames) names each by what it shows (layer, time, area), writes it beside
its name first and moves it into place, and deletes the ones that have aged
out: the app keeps every name for good, so a name is never reused.

### A map

`<hc-map>` is the app's street map as an element (app after 0.1.133; check
`customElements.get('hc-map')`): OpenFreeMap's streets drawn by MapLibre, in
the app's light or dark, which a person pans and zooms. A screen lays its own
things over it by setting properties (`MapElement` in `sdk/ui/index.d.ts`):

```js
map.view = { center: [lon, lat], zoom: 6.4 };          // or { bounds: [w, s, e, n] }
map.images = frames.map((f) => ({ id: f.file, url: host.fileUrl(f.file), bounds }));
map.shown = frames.at(-1).file;                         // one picture shows; switching is instant
map.shapes = [{ id, geojson, tone: 'warning' }];        // outlines
map.markers = [{ lon, lat, label: 'Home' }];
```

Give the element a size; it fills its box. It fires `fail` with
`detail: { why, drawn }`: with `drawn: true` only the streets are missing (a
house with no way out to the internet) and everything of yours is still
drawn on a plain ground, so say why in a line; with `drawn: false` the
browser can't draw maps at all, so show something else (hc-weather shows the
newest picture alone). The map is the app's, never bundled in a plugin: it is
large, and one copy serves every plugin.

### The `host`

Every element gets a `host` (types: `sdk/ui/index.d.ts`), scoped to the plugin:

- `devices` — its devices, live (`subscribe`, `list`, `get`, `label`, `history`);
- `alerts` — homeCore's alerts on its devices, live (`subscribe`, `list`): what
  the Alerts page shows (below);
- `command(deviceId, body)`, `action(id, params)`, `query(id, params)`,
  `upload(action, file, params)`;
- `config` — its settings file (admins): `get()`, `patch(section, values)`,
  `replaceTables(section, items)` and `restartPlugin()`;
- `store` — JSON documents the web app keeps for its screens (≤ 2 MiB each);
- `fetch(path)` — homeCore's API as the viewer, for the rest;
- `fileUrl(path)` — where a picture the plugin keeps while it runs is (below);
- `stream(action, params, onEvent)`: runs one of its streaming actions and
  follows it: `onEvent` gets `started` (with the run's `request_id`), then
  each event the plugin sends (`progress`, `item`, `warning`,
  `awaiting_user`, …, with any `data` it attaches), then the one that ends
  it. The handle it returns has `requestId`, `cancel()` and `done`, which
  resolves with the last event (`complete`, `error`, `canceled`, `timeout`
  or `busy`) and never rejects;
- `respond(requestId, response)`: answers a run's `awaiting_user` question in
  the shape its `response_schema` asks for;
- `user`: who is using it as homeCore names them (`username`, `role`);
- `ui` — the app's `confirm`, `openDevice`, `navigate`;
- `me` — who is using it (`can(scope)`, `isAdmin`); decide what to offer with
  `can`, never the role;
- `theme.sheet` — the app's parts as a stylesheet, to adopt into the shadow
  root: `hc-card`, `hc-pill`, `hc-field`, `hc-table`, `hc-tag`, `hc-dot`, and
  for cards `hc-tile` (+ `compact`, `lit`) with `hc-tile-name`/`hc-tile-state`
  — the app's own card frame. Colours and type are CSS custom properties,
  which reach into a shadow root, so screens follow light, dark and themes.

**Two checks run on every plugin's screens in core's CI**, and you can run
both yourself from `core/`:

- `node sdk/ui/phone-guard.js plugins/<yours>/ui/src`: nothing may make a
  phone scroll sideways.
- `node sdk/ui/style-guard.js plugins/<yours>/ui/src --baseline plugins/<yours>/ui/style-guard.baseline.json`:
  colors, fonts and sizes come from the app's named values. No hex color,
  `rgb()` or `hsl()`; `font-family` is `var(--font)` or `var(--font-num)`;
  a `font-size` or `border-radius` in px is on the scale
  (`sdk/ui/style-guard.scale.json`, or use `var(--text-small)`,
  `var(--r-m)` and the rest).
  - A color that is data (a light's color, a palette, a drawing) says so on
    its line or the line above: `/* style-guard: data */`. Anything else
    with a reason to stay: `/* style-guard: ok <reason> */`.
  - What a plugin's screens held when the guard arrived is counted in
    `ui/style-guard.baseline.json`. The check fails only when a file has
    more than its count; a new plugin has no baseline and starts clean.
    After cleaning up, lower it with `--update-baseline`.

`stream`, `respond` and `user` are absent before the app after 0.1.73; check
`typeof host.stream === 'function'`.

`config.replaceTables(section, items)` replaces a whole array of tables in the
settings file (`[[bridges]]`, say). Give every row as `get()` returned it,
with masked secrets left as they are: homeCore restores each from the row it
belongs to. A key missing from a row is removed. It is absent before the app
after 0.1.108; check `typeof host.config.replaceTables === 'function'`.

A screen runs **inside the app, as the person using it**: full trust, as the
plugin's own program already has. Everything on `host` is still scoped to the
plugin, and is the stable way in — the app's internals are not.

### The plugin's page: Overview and Devices

A plugin's page in Settings › Plugins has two tabs of its own. Each answers
one question, and nothing appears on both.

**Overview (`plugin.page`): is it working, and what needs me?**

- Draw the live state, don't list it. Open with a picture of what the plugin
  runs as it is now: dials for thermostats, strips in their colors, a map of
  the network, a wall of camera stills, a day's chart. Panels of text and
  tables of numbers make a bland page nobody reads. See hc-wled (strips),
  hc-zwave (route map), hc-thermostat (dials) and hc-hue (rooms) for the bar.
- Figures at a glance (`hc-stats`), then what needs a look, each with a button
  that opens the device or the setting.
- The hub, bridge, controller or account: how it is connected, and signing in
  or pairing it.
- Things a person runs rather than manages: scenes, favorites.
- Upkeep for the whole plugin, and anything done to the hub rather than to a
  device: read everything again, check every device now, look for what the
  bridge has gained, back up, rebuild routes.
- Never a list of devices. The count tile is the link to the Devices tab, and
  a trouble tile opens it narrowed
  (`host.ui.navigate('/settings/plugins/<id>?tab=devices&show=<chip>')`).
- A notice only for what the page doesn't already say, with a next step. One
  cause is one notice; a homeCore alert is shown once, not again as a row.

**Devices (`plugin.devices`): every device the plugin registers.**

- All of them, each once. A device that only shows as a count is missing.
- Everything about a device is with it: adding, pairing, finding and removing
  are in the toolbar; Forget, Restart, Identify and editors are on the row or
  card they act on, not repeated under Upkeep.
- A hub, bridge, gateway or controller stays on Overview, and so do its
  actions: it is the plugin's connection, not something to browse. The
  toolbar holds only what adds, finds or removes devices.
- A device that is part of another (a camera's spotlight and siren, a board's
  entities) is drawn inside its parent, and is still a row given to the
  toolbar: it is counted, found by its own name, and opens its own page. Set
  `parent_device_id` when registering it; the screen reads that, never the
  shape of an id.
- Opening the tab reads what the plugin already knows (`host.query`). It
  never runs an action against the hub, and never on a timer; a plugin that
  needs the hub's answer for a column keeps it and serves it as a query.
- A plugin without this slot gets the app's table (name, kind, room, now, and
  battery, signal and model when its devices report `battery_pct`, `signal` or
  `rssi`, and a model), with the same toolbar. Declare the slot whenever the
  plugin has something of its own to show or do per device.

**The toolbar is required, and it is the app's: `<hc-list-tools>`.** Search,
sort and filters look and answer the same on every device screen, so a plugin
never builds its own.

```svelte
<hc-list-tools bind:this={tools} placeholder="Find a device" onchange={() => chose++}>
  <button class="hc-btn" onclick={add}>Add a device</button>
</hc-list-tools>
```

```js
let tools = $state();
let chose = $state(0);
$effect(() => {
  if (!tools) return;
  tools.chips = [{ id: 'doors', label: 'Doors' }, { id: 'low', label: 'Low battery', bad: true }];
  tools.sorts = [{ id: 'trouble', label: 'Trouble first' }, { id: 'name', label: 'Name' },
                 { id: 'room', label: 'Room' }, { id: 'heard', label: 'Last heard' }];
  untrack(() => chose++);
});
const rows = $derived.by(() => {
  void chose;
  // An app from before the list tools: the whole list.
  if (typeof tools?.view !== 'function') return all;
  return tools.view(all, {
    text: (d) => [label(d), kind(d), d.room, d.model],
    chips: { doors: isDoor, low: isLow },
    sorts: { trouble: rank, name: label, room: (d) => d.room, heard: (d) => -Date.parse(d.last_seen) },
    name: label
  }).rows;
});
```

- **Search** looks at what `text` returns: always the name, room, kind and
  model, plus anything else a person would look for it by (an address, a
  serial). Every word must match.
- **Sorts**: every list offers Trouble first (the default: not answering, then
  alerts, then low battery), Name, Room and Last heard, with its own after
  them (Battery, Signal, Group). A key is a number (smaller first) or words;
  rows without one go last. In a table, `<th data-sort="battery">` sorts by
  that key when pressed.
- **Chips**: the plugin's kinds, then trouble chips (`bad: true`). The element
  counts them and leaves out an empty one. Several sections on one screen
  (rooms, people, nodes) are chips over one list, not a toolbar each.
- **Actions** for the list go inside the element, and sit at its right.
- It says "Nothing matches" itself; draw nothing for an empty result, and
  your own empty state only when there are no devices at all.
- The search and chip are kept in the address (`q`, `show`, `sort`), so a
  notice on Overview can link straight to a narrowed list.

**A table or cards.** A table when devices are compared by a reading
(sensors, the nodes of a mesh); cards when each has controls or a picture
(speakers, cameras, thermostats). Either way each shows, where the device has
them: name, room, what it says now, battery, signal, model, software and when
it was last heard, in the shared names and units (§4) and the same words for
the same state: "Not answering", "Low, change soon", "Not measured".

**Opening a device.** Every row or card opens the device's own page
(`host.ui.openDevice`), whatever else it offers in place.

**Empty, asking, failed.** No devices: say what adds one, with the button. Still
asking the plugin: say so ("Asking the hub"). A read that failed: a notice
with the reason and what happens next, never an empty list.

**Before release**: both tabs at phone width, in light and dark, by keyboard;
`phone-guard.js` and `style-guard.js` pass. hc-yolink (`ui/src/Page.svelte`,
`Devices.svelte`) is the example of a table, hc-sonos of cards, hc-espresense
of several kinds of device on one screen. `plugin.devices` and
`<hc-list-tools>` need app 0.1.125 or later; an older app shows its own
table on Devices, so until every house has the newer app the list is simply
the app's.

**A section on the device's page (`device.section`).** Use it for what only
the plugin knows about a device and the app's controls do not cover: its
radio and place in a mesh, its own options, upkeep (read again, remove).
The app's controls, readings, chart and activity stay as they are, so do not
draw the device's state or controls again; take `device.panel` only when the
controls themselves must be yours. Like a panel it may name `device_types`.
The page is a narrow column: one column, no wide tables. A section that
fails to load shows nothing. Needs app 0.1.126 or later; an older app
leaves it out.

**Tabs of its own (`plugin.tab`) and its own settings (`plugin.settings`).**
Most plugins need neither: Overview, Devices and the settings form cover
them. Add a tab only for something that is neither a device nor a setting and
is too big for Overview (a mesh network's map, groups). Each needs an `id`
(its name in the address, `?tab=network`) and a `label`; they sit after
Devices in the order declared.

Draw your own settings only when the form made from the settings description
can't do the job (dozens of settings in groups, a choice that changes what
the rest mean). It reads and saves with `host.config`, says when a change
needs a restart, and keeps the app's patterns: save per section, errors
beside the field. Keep the description complete anyway: the app shows its
form whenever the plugin is stopped or the element fails, and that is exactly
when someone needs to fix a setting. Both need app 0.1.126 or later.

### Contracts per slot

- **`rule.step`**: given `deviceIds` (one device, or several set at once) and
  `value` (the first's state). Answer with a `change` event, `detail:
  {action}` — the whole step: a `SetDeviceState`, or a `Parallel` of them (each
  device may be set differently). The editor takes it only if every target is
  the plugin's own device. The element's class may have statics
  `accepts(value)` (else the generic form shows) and
  `describe(host, ids, value)` — the step in words with `{devices}` where the
  names go, used in every automation sentence.
- **Cards** are drawn at a `form`: `compact` (one row), `standard`, `large`
  (two columns). List the sizes in the slot's `forms` (first = size when
  added). A `device.card` replaces the generic card at the sizes it lists —
  for every device of its `device_types`, unless its class has a static
  `accepts(device)` that says no for one (hc-yolink's card takes locks and
  temperature probes and leaves room sensors the app's card).
- **`dashboard.card`** needs a `label`. Each one added is its own card, with
  its own `config` on that page (kept by the web app). Its `settings` element
  gets `host` and `config` and answers `change` with `detail: {config}` — keep
  a working copy: the `config` it is given lags behind its own saves.

### For the looks

A look (Settings › Look in the app) is how the household's pages are drawn:
how each family of things is drawn, the frame around a page, how a room is
grouped. A plugin can add to the choices with three slots. Unlike the others,
they draw **any device in the house**, not only the plugin's, once a look
chooses them. Each needs a `label`, the name the look editor shows next to the
plugin's. `hc-plugin-template/ui/src/index.js` has one of each.

```json
{ "slot": "look.drawing", "element": "hc-yours-bulb", "label": "Bulb", "draws": ["lights"] },
{ "slot": "look.piece", "element": "hc-yours-header", "label": "One line", "draws": ["header"] },
{ "slot": "look.symbol", "element": "hc-yours-symbols", "label": "Brands", "symbols": ["roku", "sonos"] }
```

- **`look.drawing`**: `draws` names the families it can draw: `lights`,
  `switches`, `scenes`, `doors`, `readings`, `watching`, `media`,
  `climate` (thermostats). It is given
  `thing`, the thing's values in plain names (`Thing` in
  `sdk/ui/index.d.ts`: `name`, `on`, `level`, `color`, `state`, `room`, …),
  set afresh as the thing changes, and `deviceId`. **It never commands a
  device**: `host` is still scoped to the plugin's own. It asks for what a
  tap does with an `act` event, `detail: {do: 'switch' | 'run' | 'open'}`, and
  the app does it, asking first where the house says to.
- **`look.piece`**: `draws` is `header` (a room's header, given `room`:
  `{id, name, things}`) or `rest` (a display's rest view, over the whole
  screen, given `things`; it may ask to `wake` with a `wake` event; a touch
  wakes it anyway).
- **`look.symbol`**: `symbols` names them (lowercase, digits, hyphens). The
  element is created once per symbol shown and given `name`; draw it at
  `1em`, in `currentColor` (an inline SVG). They are offered in every card's
  Symbol choice, after the app's own.

**A drawing made in Rive.** A `look.drawing` can be a Rive file instead of
code: add `"rive"`, a `.riv` file in the UI's folder, and `"values": 1`.
The element name is then only its id; the module doesn't need to define it.

```json
{ "slot": "look.drawing", "element": "hc-yours-dial", "label": "Dial", "draws": ["climate"],
  "rive": "dial.riv", "values": 1 }
```

The app fills the file's view model by property name (for thermostats:
`heating`, `cooling`, `on`, `temperature`, `target`, `low`, `high`,
`moving`, `unit`), runs it as fast as the look's motion allows, and sends a
tap to the card. `values` is the version of those names; an app that only
knows an older one leaves the drawing out. Optional `"artboard"` and
`"stateMachine"` pick them by name. The same drawings can also come without a
plugin, as UI extensions (the `hc-extensions` repo).

**Rive from code.** A screen's own code can play a Rive file with the
app's runtime: `host.rive.play(canvas, { src, stateMachine, values })`
returns a player (`set(values)`, `motion(m)`, `destroy()`), run as the
look's motion allows (app 0.1.47; `sdk/ui/index.d.ts`).

If one doesn't load (the plugin is stopped, or its module fails), the app
draws the thing, the header or the rest view as it would without it, and a
symbol as a plain box. Draw only from what you're given: `thing` is the
same data a drawing made in the look editor reads, so the two stay alike.

### Building them

Use anything that makes custom elements — Svelte with `customElement`, Lit,
plain classes. Bundle everything into the one module. Both in-tree UIs use
Svelte 5 with Vite (`build.lib`, `formats: ['es']`, `compilerOptions:
{customElement: true}`), and `public/manifest.json` copied into `dist/`.

Gotchas, each learnt the hard way:

- In a Svelte custom element, **a prop named `host` turns `$host()` into a store
  subscription** — destructure it as `let { host: hc } = $props()`.
- **The app's global stylesheet doesn't reach a shadow root.** Adopt
  `host.theme.sheet` (it carries the app's element defaults too); a CSS file
  imported from JS lands nowhere — import it `?inline` and adopt it.
- A `@container` override must come **after** the rules it overrides.
- Don't assume `/api/v1` is proxied: use `host.query/fetch/...`.
- **Show readings in the person's units** with `host.units.show(value,
  schemaUnit)` (°F, inHg, mph, in) and send what they type back with
  `host.units.toCore`; `host.units.subscribe` hears them change it. It is
  absent before app 0.1.21 — fall back to the schema's unit, as
  `hc-ecowitt/ui/src/lib/units.svelte.js` does.
- **Say what homeCore says, don't decide again.** Whether a battery is low,
  a device has been offline too long, a reading is out of line: homeCore's
  alerts decide that, with the line the house set and what someone chose to
  ignore. Read `host.alerts` (`kind: 'low_battery'` on the device) rather
  than comparing `battery_pct` to a number of your own — a screen that says
  "replace soon" where Alerts says nothing (or the reverse) is a bug. Where a
  device needs an earlier warning (a lock), have the plugin publish
  `battery_low: true` so homeCore alerts on it. `host.alerts` is absent
  before app 0.1.34 — fall back to `battery_low` and 20 %, as
  `hc-hue/ui/src/lib/hue.js` (`batteryLow`) does.
- WLED's screens were the app's own and moved into the plugin with a small
  adapter layer (`hc-wled/ui/src/lib/*` gives the old `#lib/...` names over
  `host`, via Vite aliases) — a pattern for porting existing Svelte screens.

### Developing them

Build the UI (`npm run build`, or `npm run dev` to rebuild on change), restart
the plugin: the new files have a new `build`, so the app loads them. Run the
app against a sandbox homeCore. `vitest` in `ui/` for the screens' logic.

### For a session changing the app's side

The web app (`clients/hc-web-svelte`) holds no plugin-specific code. Its side
is `src/lib/pluginUi/`: `uis.svelte.ts` (which plugins carry what, from
`GET /plugins/ui`; preloads `rule.step` classes), `host.svelte.ts` (the `host`),
`PluginSlot.svelte` / `PluginStep.svelte` (mounting), `kit.css` (the parts),
`types.ts` (a copy of `sdk/ui/index.d.ts` — change both together),
`describe.ts` (step words). The slots are placed in `Details.svelte`
(device.panel), `routes/settings/plugins/[id]` (plugin.page), `routes/everywhere/[view]` with `ConsoleShell.svelte`, `Shell.svelte` and `PhoneEverywhere.svelte` (app.page; `map.ts` is `<hc-map>`), `StepEdit.svelte`
(rule.step), `DeviceCard.svelte` (device.card, in front of
`GenericDeviceCard`), and for dashboard cards `AddCard.svelte`,
`PluginCard.svelte`, `AddedCards.svelte`, Home's pins and `Tools.svelte` /
`CardSettings.svelte`. The looks' slots: `lit/LitDevice.svelte` and
`kinds/SceneKind.svelte` (look.drawing), `lit/RoomHeadKind.svelte` and
`looks/PluginRest.svelte` (look.piece), `PluginSymbol.svelte` through
`Icon.svelte` (look.symbol), offered in `looks/LookEditor.svelte` and
`CardOptions.svelte`; a look names them `plugin:{plugin}/{element}`, and a
symbol `plugin:{plugin}/{element}#{name}`. A dashboard card is a page ref
`card:{plugin}/{element}/{n}`; its settings are the layer change `config`.
Adding a slot means: `SLOTS` in `hc-types/src/plugin_ui.rs` (+ `openapi.yaml`),
the `host` types in `sdk/ui/index.d.ts` (+ the app's copy), and the app's mount
point — not the SDKs, which pass slots through.

## 9. Testing

- **Unit tests** beside the code (`cargo test -p hc-<name>`); `vitest` in `ui/`.
  Test against shapes taken from real devices (hc-wled's tests use the house
  controller's own `/json/state` and `cfg.json`, secrets scrubbed).
- **A sandbox homeCore**: its own `--home` and `--config`, its own broker port,
  plugins configured to talk to **stand-ins** — small local emulators of the
  device (hc-wled's WLED stand-ins, hc-ecowitt's gateway stand-in that posts
  made-up readings). A sandbox runs a plugin either from a `[[plugins]]` entry
  pointing at `target/debug/hc-<name>` (UI from `ui/dist`), or from a package
  installed with `POST /plugins/install {"path": "...tar.zst"}` (UI from the
  installed `ui/`) — the latter proves the release layout.
- **Never test against a real house.** No discovery from a sandbox (it would
  find real devices); no commands to real devices; read-only GETs of a real
  device's info only to copy its shapes, secrets scrubbed before use.
- **Screens**: drive the app against the sandbox in a headless browser and
  look at screenshots at desktop and phone widths; check light and dark.

### Where a plugin's files are

Since core 0.3.26 every plugin homeCore installs keeps its settings, device
list, saved files and logs in `plugins/<plugin_id>/data/` (the tree in §1).
Before, all plugins shared `config/plugins/` (settings, and whatever each kept
beside them) and `config/logs/`.

- **The move is made once, when homeCore starts**, before any plugin runs.
  Per plugin: its files are copied into its folder and compared with the
  originals, its settings file is put in place last, and only then are the old
  files removed. A plugin whose move fails keeps running on its old files,
  says so on its page (`folder_not_moved`, with the reason), and is tried
  again at the next start. A start interrupted in the middle is finished or
  undone by the next one.
- **A backup is made first**: `homecore-backup-before-plugin-folders-<time>.zip`
  in the backups folder, without the history. It holds each plugin's settings
  and what the move is about to move with them (device lists, saved files),
  not caches or logs. It is made once for the move: a later start that only
  tries again the plugins that failed makes no other. None is made at the
  start that put a restored backup in place (that backup is the way back),
  nor when only older leftovers are cleared from the shared folder. The log
  says what it is about to do before it starts, and its size and time when
  done. Data that is compressed already (video, pictures, archives) is stored
  in a backup as it is, so a large file of it does not hold the start. It
  appears in the list of kept backups and counts toward how many are kept.
- **What is moved**: `<id>.toml`; files named for the plugin
  (`.published-device-ids.<id>.json`); the files and folders official plugins
  keep under their own names (`.weather-files`, `reolink-files`, WLED's
  `backups`, …); and its logs (`hc-<name>.log` and the dated ones).
- **What is not**: `managed.toml`; the settings of a plugin listed in
  homecore.toml by hand, or placed on a plugin runtime (homeCore keeps only
  the settings file of those, still in `config/plugins/`); any file that
  cannot be told to be one installed plugin's; and a log that a plugin listed
  by hand writes to as well, because it runs the same program. Those stay
  where they are.
- **Something in the way**: a file where `plugins/<id>/data` (or its `config`
  or `logs`) should be a folder fails that plugin's move, and its page names
  the file. Move or delete it and restart homeCore.
- **Files on both sides** (a backup made on the new layout restored onto a
  house still on the old one, or a house that ran an older homeCore for a
  while) are merged file by file, folders included. A file only one side has
  is kept. The same file is kept once. Of two that differ, the one written
  last is in use and the other is kept beside it as
  `<name>.from-shared-folder` or `<name>.replaced-by-shared-folder`, with a
  warning in the log naming the plugin and the file; delete it when it is not
  wanted. A log keeps the plugin's own, with the shared one beside it. In a
  cache the newer file wins and no second copy is kept.
- **Backups** carry each plugin's settings under the same name as before
  (`config/plugins/<id>.toml`), so a backup from either layout restores onto
  either: restored settings go where the plugin keeps them, and a start
  moves what is still in the shared folder. A backup also carries the rest of
  a plugin's `data/` folder (`plugin-data/<id>/…`): the files beside its
  settings and anything else it wrote there. Not its program, `logs/`, `tmp/`
  or its caches (§10, "Caches"). For a plugin with no folder of its own
  (listed by hand, or not moved yet) it carries the files beside its settings
  that are that plugin's by name (`plugin-beside/<id>/…`).
- **Uninstalling** removes the plugin's folder whole. With "keep settings"
  only `data/config/<id>.toml` stays, and installing it again adopts it.
- **Going back to a homeCore before 0.3.26**: start the older homeCore on
  the same home folder. It copies each plugin's settings file back into
  `config/plugins/` itself, so every plugin starts with its settings and
  broker password. What does **not** come back by itself is everything else in
  `plugins/<id>/data/`: device lists, saved files (WLED's `backups`, Reolink's
  snapshots, weather places) and logs. Plugins make their device list again;
  to keep the rest, stop homeCore and move `plugins/<id>/data/config/*`
  (except `<id>.toml`) back to `config/plugins/` and `plugins/<id>/data/logs/*`
  to `config/logs/`. The older homeCore also drops `contained` from
  `managed.toml`, and runs every plugin uncontained while it is in charge.
  Restoring the backup made before the move, with the older homeCore, brings
  the settings back as they were then; that version restores settings files
  only, not the `plugin-beside/` entries.
- **Coming back to 0.3.26 or later after that**: nothing is lost. A plugin
  that was contained is contained again (the choice is also kept in
  `config/plugins/containment.json`, which the older version leaves alone;
  when it and `managed.toml` disagree the plugin runs contained, and the log
  says so). Settings changed while the older version ran are newer than the
  copy in the plugin's folder, so they are taken into its folder again, with
  a warning in the log naming the plugin, and a backup first. A shared copy
  that is older than the plugin's own is removed as a leftover, with a line
  in the log. Either way the plugin's other files in the shared folders are
  merged into its folder first (see "Files on both sides").

### Running contained

A package that does not come from homeCore's registry (today: one an admin
uploads) runs **contained** unless an admin turns that off for it
(`PATCH /plugins/{id}` with `contained`, since core 0.3.26). homeCore's own
plugins are not contained unless an admin turns it on. Containment is Linux's
Landlock, put on the plugin's process before its program runs; whatever the
plugin starts is under the same rules. Turning it on or off moves nothing: a
plugin's files are in its own folder either way. The answer to the `PATCH`
carries `containment_pending: true` until the plugin has started again and
`containment` says what is in force.

- **What it can reach**: its own folder `plugins/<id>/data/` to read and
  change (settings, the device list and files beside them, logs, `tmp/`), the
  folder its program was installed into (its `ui/` too, to read and run),
  shared libraries (`/usr`, `/lib`, `/lib64`, `/nix/store`), the files a
  program needs to find machines by name, check certificates and tell the time
  (`/etc/resolv.conf`, `/etc/hosts`, `/etc/nsswitch.conf`, `/etc/ssl`,
  `/etc/localtime`, …), and `/dev/null`, `/dev/zero`, `/dev/urandom`.
- **What it cannot**: anything else. Not homeCore's settings or database, not
  `config/plugins/` (other plugins' passwords, `managed.toml`), not another
  plugin's folder, not the home folder, `/tmp`, `/proc`, `/sys` or
  `/etc/passwd`. It cannot change its own program. On Linux 6.12 and later it
  also cannot signal a process it did not start.
- **Its environment is short**: `PATH`, `TZ`, `LANG`, `LANGUAGE`, `LC_*`,
  `SSL_CERT_FILE`, `SSL_CERT_DIR` and `NIX_SSL_CERT_FILE` from homeCore's own
  when set, plus `HOMECORE_SUPERVISED`, `HOMECORE_PLUGIN_DATA` (its folder),
  `HOME` (the same folder) and `TMPDIR` (`tmp/` in it, emptied at each
  start). Nothing else of homeCore's environment reaches it: no key, token or
  proxy setting. A plugin that is not contained starts with homeCore's whole
  environment, as before.
- **The network is not limited**: it connects to any machine and port, and
  uses UDP freely (discovery works). It is not a firewall.
- **Listening needs asking**: a TCP port it listens on must be in its
  package: `listen = [8090]` in `[package.metadata.homecore]` (Rust),
  `[tool.homecore]` (Python) or `"homecore"` in `package.json` (Node), which
  the packaging writes into `plugin.toml`. `0` asks for "a free port the
  system picks". Any other `bind` is refused with "permission denied". On a
  kernel before Linux 6.7 listening cannot be limited, and the plugin's record
  says so (`containment.listening` false).
- **Devices need asking**: `devices = ["/dev/ttyUSB0"]`, each a file under
  `/dev` named in full. An admin sees both lists before installing. A source's
  index that lists what a version asks for (`asks`) is binding: a package
  asking for more than its listing is refused.
- **Nothing to change in a plugin built on an SDK**: logs, the device list,
  `with_files_dir` folders and saving settings (a temporary file renamed over
  them) all land in its folder. Keep anything else you write beside the
  settings file or in `HOMECORE_PLUGIN_DATA`.
- **If it cannot be contained** (a kernel before Linux 5.13, Landlock off,
  macOS or Windows, or its files not yet moved into its folder) the plugin is
  not started and says why on its page (`cannot_contain`); an admin may then
  run it without containment.
- **On a plugin runtime** the runtime contains it, when an admin turns that
  on (the same `PATCH`; a placement is not contained by default). There its
  folder is `plugins/<id>/` on the runtime: its installs, `logs/` and `data/`
  (`HOMECORE_PLUGIN_DATA`). It may change all of that, its own unpacked
  package included, and read and run its interpreter and engines. The
  runtime reads `listen` and `devices` from the package. A plugin that cannot
  be contained there is not started; the runtime's page in homeCore says why
  (`cannot_contain.<plugin_id>`) and it is tried again every minute.
- **Testing**: `plugins/hc-plugin-template/tests/contained.rs` runs the
  template contained with no homeCore and no broker; copy it. Run it for the
  release target too:
  `cargo nextest run -p hc-<name> --target x86_64-unknown-linux-musl`. Or
  install the package into a sandbox homeCore with
  `POST /plugins/install {"path": "...tar.zst"}`: `GET /plugins/{id}` shows
  `contained`, what is enforced (`containment`) and what it asked for
  (`asks`). To see what a program can reach before packaging it, run it by
  hand:
  `cargo run -p hc-sandbox --example contained -- --data ./data --config ./data/config/plugin.<name>.toml --program-dir ./dist --listen 8090 -- ./dist/hc-<name> ./data/config/plugin.<name>.toml`
  (`--runtime-dir` for an interpreter's folder). A "permission denied" on a
  path or a `bind` is the containment speaking.

## 10. CI and releasing

- **CI** (`.github/workflows/ci.yml`): fmt, clippy and tests for the whole
  workspace on the toolchain the Dockerfiles ship, and a job that builds every
  `plugins/*/ui` (`npm ci && npm run build`, must write `dist/manifest.json`).
  Commit `ui/package-lock.json` (the repo ignores lockfiles elsewhere — add
  `!package-lock.json` to the UI's `.gitignore`), and mind that the repo also
  ignores folders named `rules/`.
- **Release a Rust plugin**: bump `version` in its `Cargo.toml`, merge
  `develop` to `main`, wait for CI to pass, then push one tag,
  `hc-<name>-v<version>`. The shared workflow
  (`hc-scripts/.github/workflows/rust-release.yml`) builds the static binary,
  builds `ui/` if it has `package.json`, packs `plugin.toml` + binary + the
  built `ui/` (`ui = "ui"`) into a `.tar.zst`, attaches it to the GitHub
  Release and notifies the registry. homeCore installs the package, the UI
  with it, from the Catalog (**Settings › Plugins › Catalog**), and updates it
  there.
- **The plugin's id comes from its binary name**: `hc-<name>` becomes
  `plugin.<name>` (`hc-wled` is `plugin.wled`). Name the binary for the id you
  want; the id the plugin uses on MQTT must match it.
- **How it shows in the Catalog**: `package.description` is the line under
  its name, and `[package.metadata.homecore]` holds `name` (as people see it)
  and `category` (Lighting, Climate, Media, Hubs, Weather, Tools, or a new
  one), which the Catalog groups by.
- **Its icon**: `icon = "icon.svg"`, and optionally
  `icon_dark = "icon-dark.svg"` for dark themes, in
  `[package.metadata.homecore]` (Rust), `[tool.homecore]` (Python) or
  `"homecore"` in `package.json` (Node): a path in the plugin's folder. The
  release packs the file as `icon.<ext>` beside `plugin.toml`, which names
  it, and uploads it for the registry, so the Catalog shows it before the
  plugin is installed and the Plugins list after. Without one the plugin
  shows its category's symbol, as before. `plugins/hc-plugin-template` has a
  pair to start from. The rules, checked by the registry and again by
  homeCore at install (`crates/hc-api/src/plugin_icon.rs`):
  - **SVG or PNG**, told from the file's content, not its name.
  - **PNG**: square, 128 to 512 px a side, at most 200 KB.
  - **SVG**: at most 100 KB, with `<svg xmlns="http://www.w3.org/2000/svg">`
    as its root. A drawing only: no `<script>`, no `<foreignObject>`, no
    event handlers (`onclick`, …), no `@import`, no DOCTYPE or entities.
    Links (`href`, `url(…)`) may point only inside the file (`#name`) or
    carry an embedded PNG or JPEG (`data:image/png;…`); nothing is loaded
    from anywhere else. Export "plain SVG" and convert text to paths.
  - **Fill the canvas.** The icon is the first thing people look for, so
    the app draws it large: about 34 to 55 px wide, on a rounded tile of 40
    to 64 px that adds only a thin rim. Keep it simple, trim empty margins
    from the file, and check it at that size.
  - **One file sits on a white plate.** With `icon` alone the tile is white
    with a hairline edge in every theme. Draw for white; a maker's mark
    usually is already. The official plugins each ship one file.
  - **`icon_dark` is for an icon drawn for both grounds.** With both files
    the tile takes the theme's own color, with no plate: `icon` in a light
    theme, `icon_dark` in a dark one. It is used only beside `icon`.
  - **A bad icon never stops anything.** The registry lists the version
    without it and the release run says why in a warning; homeCore installs
    the package without it and the install's answer says why (`warning`).
  - **Trademarks.** Ship only an icon that is yours to use, or a mark used
    just to name the product the plugin works with. It must not suggest that
    the product's maker made or endorses the plugin, and it is removed when
    the mark's owner asks.
- **The oldest homeCore it runs on**: `min_core = "0.3.7"` in
  `[package.metadata.homecore]` (Rust), `[tool.homecore]` (Python) or
  `"homecore"` in `package.json` (Node). The Catalog then tells an older
  homeCore to update first instead of offering it. Raise it when the plugin
  relies on something core only just started doing. A Python build refuses a
  value that isn't `X.Y.Z`.
- **MQTT topics of its own**: `topics = ["espresense"]` in
  `[package.metadata.homecore]` (Rust), or `"topics": ["zigbee2mqtt"]` under
  `"homecore"` in `package.json` (Node); see "Topics of its own" in §4. Set
  `min_core` to 0.3.11 or later with it (0.3.20 for a Node plugin): an older
  homeCore installs the package but never lets it use the branch. homeCore
  never opens a package that runs on a runtime, so for those the registry
  entry carries the branches, and the release workflow sends them.
- **Ports and devices** (packages run contained, see "Running contained" in
  §9): `listen = [8090]` and `devices = ["/dev/ttyUSB0"]` in
  `[package.metadata.homecore]` (Rust), `[tool.homecore]` (Python) or
  `"homecore"` in `package.json` (Node), carried into `plugin.toml` by the
  release workflows and `build-*-artifact.sh`.
- **Caches**: name the files and folders the plugin keeps in its data folder
  (beside its settings or at the top of `HOMECORE_PLUGIN_DATA`) that it
  fetches or makes again, such as downloaded map tiles or icons:
  `cache = [".weather-files"]` in the same place. One plain name each, no
  paths. No backup carries them (scheduled, by hand, or the one before a
  move), so a house's backups stay small. Do not name anything the user made
  or that cannot be fetched again (WLED's `backups` and Reolink's snapshots
  are not caches). For a second copy of a package homeCore applies the same
  names with the copy's mark (`.weather-files.weather-2`). Since core 0.3.26.
- **An engine beside it** (plugins on a runtime): a program the plugin starts
  itself that is too large, or too tied to one CPU, to ship inside it, such
  as Zigbee2MQTT for the Zigbee plugin. Name it under `"homecore"` in
  `package.json`: `"engines": { "zigbee2mqtt": "2" }` is any version of
  series 2. The registry lists the builds (`engines` in its index, per CPU).
  homeCore pins the newest of the series when the plugin is installed and
  serves it to the runtime, which unpacks it once and starts the plugin with
  `HC_ENGINE_ZIGBEE2MQTT` set to its folder (the program is in
  `zigbee2mqtt/` inside). An engine changes version only when an admin says
  so (`POST /plugin-runtimes/{id}/engines/update`), never with a plugin
  update; the install before keeps its engine, as the way back. Without the
  variable the plugin is on a runtime older than engines (homeCore 0.3.20):
  say so in a notice rather than failing. Needs `min_core` 0.3.20.
- **What is signed.** The registry's `index.json` is signed with ed25519, and
  homeCore checks that signature against `[registry] public_key`. Each entry
  pins its artifact by `sha256`, which homeCore checks after downloading.
  The artifacts themselves are not signed.
- **Getting listed.** Only the homeCore maintainers can add a plugin to the
  official registry (`homeCore-io/registry`): a release notifies it with a
  `repository_dispatch` that needs an organization token, or a maintainer
  runs its "Publish plugin to registry" workflow by hand with the artifact's
  URL and `sha256`. An outside author opens an issue or a pull request on
  `homeCore-io/registry` with the plugin's repository and a release whose
  assets hold the artifact. Anyone can run a registry of their own: point
  `[registry] url` and `public_key` at it.
- **Listed in another source.** A plugin does not have to be in homeCore's
  registry. A *source* is a signed list in the registry's format with a
  `source` block, at an https address; homeCore's community plugins source
  (`plugins.homecore.io`, repo `homeCore-io/community-plugins`) is one, and its
  `CONTRIBUTING.md` says how to list a plugin there. What homeCore holds a
  source's plugin to, so build for it:
  - It is installed **contained** (see "Running contained"). It runs on
    homeCore's own computer from a native package (one per platform), or on
    a Node.js or Python plugin runtime from a runtime package (see "Node.js
    and Python plugins in a source" under §11). A version with neither a
    package for the house's platform nor one for an interpreter homeCore
    has is not offered there.
  - Its id is `plugin.` and a name of `a-z`, `0-9`, `-` and `_`, not ending
    in `-<number>` (that is how homeCore names a second copy), and not an id
    homeCore's own registry lists: that one wins and yours is hidden.
  - The index lists what each version asks for (`asks`: `devices`, `listen`),
    and the person installing is shown it. A package whose `plugin.toml`
    asks for more than its listing said is refused. Absent means nothing.
  - Packages are fetched over https from the hosts the source allows
    (`source.artifact_hosts`; without it `github.com` and the source's own
    host) and held to the `sha256` in the signed index.
  - The install is pinned to the source and the publisher the source names
    (`community:<owner>/<repo>`). An update must come from the same source
    and publisher; from anywhere else it is refused, and the plugin has to
    be removed first.
  - A source can withdraw a version or the whole plugin (`withdrawn`:
    `reason`, `date`). Houses that have it are told the reason; homeCore
    neither stops nor removes it, and installs it nowhere new.
  - The icon is carried the registry's way: `icon` and `icon_dark` on the
    entry, the file beside the index under `icons/`.
- A core release that changes plugins tags them on the same commit, and gets
  its entry in `homeCore-io.github.io/docs/release-notes.md`, written for the
  people running a house.
- **Compatibility**: an older homeCore ignores slots and fields it doesn't know;
  an older app shows generic screens; a plugin built on an older SDK can still
  offer newer slots (the SDKs pass slots through). Say in the release notes when
  things must be updated together.

### Sources, for whoever runs the house

The Catalog lists homeCore's own registry and every **source** an admin added
in **Settings › Plugins › Sources** (or wrote in `homecore.toml`, below).
homeCore's own source is always there and cannot be removed. No other source is
added until an admin adds it, the community plugins source included.

- **Adding one.** Paste the source's address (https). homeCore reads the list,
  its signature and the key published beside it, and shows the source's name,
  who runs it, its rules and the **fingerprint of its key**. Confirming pins
  that key: from then on only a list signed with it is used. homeCore does
  not run a source and has not looked at what is in it; add one only if you
  trust who runs it.
  To try a source on your own machine before it has an https address, start
  homeCore with `HOMECORE_TRIAL_SOURCE_HTTP_ON_LOOPBACK=1`: it then also takes
  a source at `http://127.0.0.1`, and only there. homeCore warns in its log
  while that is on; leave it off on a homeCore that runs a house.
- **A source that changes its key** is refused, with a notice on the Sources
  page, until an admin confirms the new fingerprint there. Do that only if
  whoever runs the source says the key changed.
- **What the Catalog says.** Every card names its source. Plugins from other
  sources are marked as not reviewed by homeCore, with their author, whether
  the source is open, and the license. When two sources list one id,
  homeCore's own wins; between two sources, the one added first.
- **Installing** a plugin from another source shows where it comes from,
  where it will run (homeCore, or which plugin runtime) and what it can do,
  and asks once. It is kept to its own folder (contained), by homeCore or by
  the runtime it runs on,
  but it can reach your network and the internet: homeCore cannot limit where
  a plugin connects. Updates are never automatic.
- **Withdrawn.** When a source withdraws a plugin or the version you run, the
  plugin shows a notice with the source's reason. homeCore does not stop or
  remove it; that is yours to decide.
- **Turning a source off or removing it** keeps its plugins installed and
  running. They get no updates and say so. Adding the same source again (the
  same key) brings the updates back.
- **A source that fails** (unreachable, a list that is not signed by its key,
  one older than the last, or none accepted for three days) says so on the
  Sources page and in the log, keeps showing its last good list, and never
  hides the other sources. A list older than the last one accepted is
  refused; if the source really took something back, **Accept its list as it
  is** on the Sources page takes it.
- **Backups** carry the sources and the key each is pinned to
  (`config/plugins/sources.json`).

In `homecore.toml`, for a house set up from files. One written here is
changed here, not in the app:

```toml
[[sources]]
url        = "https://plugins.example.net/index.json"
name       = "Sam's plugins"          # optional: the source's own name otherwise
public_key = "<base64 of the source's pubkey.txt>"
enabled    = true
```

The API is `GET/POST /sources`, `POST /sources/preview`,
`PATCH/DELETE /sources/{id}` and `POST /sources/{id}/refresh`, admin only and
audited (`docs/openapi.yaml`).

## 11. Other languages

| | Rust | Python | Node.js | .NET |
|---|---|---|---|---|
| Devices, state, commands, management | ✓ | ✓ | ✓ | ✓ |
| Notices, capability actions (incl. streaming) | ✓ | ✓ | ✓ | ✓ |
| Alerts (`set_alerts`, alert kinds) | ✓ | ✓ | ✓ | ✓ |
| Own screens (`with_ui_dir`, `ui_file`) | ✓ | ✓ | ✓ | ✓ |
| Files to actions (`upload_chunk`) | ✓ | — | ✓ | — |
| Pictures it keeps (`with_files_dir`, `plugin_file`) | ✓ | — | — | — |
| Actions answered asynchronously (`with_async_handler`) | ✓ | — | — | — |
| Other devices' availability (`subscribe_availability`) | ✓ | — | — | — |
| Other devices' schemas (`subscribe_schema`) | ✓ | — | — | — |
| Devices offline on SIGTERM, with a stop hook | ✓ | ✓ | ✓ | ✓ |
| Caller, `requires_role` signed_in | ✓ | ✓ | ✓ | ✓ |
| Own REST access (`api_scopes`, `api_access`) | ✓ | ✓ | ✓ | ✓ |
| Released to the Catalog | ✓ | ✓ | ✓ | — |

The non-Rust SDKs are their own repos (`../sdks/`), released by tag with a
GitHub Release. Nothing is published to npm, crates.io, PyPI or NuGet yet;
install SDKs from their GitHub tags.

**Node.js plugins** are released to the Catalog for the Node.js plugin runtime
by hc-scripts' `node-release.yml`: one pure-JavaScript artifact, installed
from the lock, with a `"homecore"` block in `package.json`. `plugins/hc-matter`
is the example; the docs site's "Releasing a Node.js plugin" has the rules.

**.NET plugins have no release path to the Catalog yet.** They run as
`[[plugins]]` entries on the homeCore host, which starts and supervises them
like any other plugin. An entry has a `binary` and a `config` and no
arguments, so `binary` must be an executable: a .NET single-file publish.

### Packaging a Python plugin

A Python plugin is released to the Catalog as a hermetic artifact (the plugin,
the SDK and every dependency as wheels) that a Python plugin runtime installs
offline. `clients/hc-mcp` (the Assistant) is the example. Its
`pyproject.toml` carries:

```toml
[project]
name = "hc-mcp"
version = "0.1.3"
description = "..."        # the line under its name in the Catalog
dependencies = [
    "homecore-plugin-sdk>=0.5.5",   # required: the runtime installs only what you declare
    # ...
]

[tool.uv.sources]
homecore-plugin-sdk = { git = "https://github.com/homeCore-io/hc-plugin-sdk-py", tag = "v0.5.5" }

# The plugin's own screens ship inside the wheel, where the SDK's
# ui.find_dir looks for them.
[tool.hatch.build.targets.wheel.force-include]
"ui" = "hc_mcp/ui"

[tool.homecore]
id = "plugin.mcp"          # required
entrypoint = "hc_mcp.plugin"   # required: the module the runtime runs
name = "Assistant"         # the Catalog's display name (the id when absent)
category = "Tools"         # where the Catalog groups it
```

- **The SDK dependency** must be listed, pinned to a tag (the SDK is on no
  package index). A plugin that imports the SDK without declaring it is
  refused at build time.
- **Screens**: where a Rust plugin's release packs `ui/` into the tarball, a
  Python plugin bundles its built `ui/` inside the wheel.
- **Releasing**: a workflow in the plugin's repo, triggered by a tag, calls
  `homeCore-io/hc-scripts/.github/workflows/python-release.yml` with
  `plugin_dir` and `sdk_ref` (the SDK tag built into the artifact, which
  should match the pin above):

  ```yaml
  jobs:
    release:
      uses: homeCore-io/hc-scripts/.github/workflows/python-release.yml@main
      with:
        plugin_dir: .
        sdk_ref: v0.5.5
      secrets: inherit
  ```

  It runs `hc-scripts/build-python-artifact.sh` (for x86_64 and aarch64, on
  the target Python), installs the artifact offline and starts it against a
  broker as a release gate (on x86_64), attaches it to the GitHub Release, and notifies
  the registry. Both scripts run on a laptop too.

### Node.js and Python plugins in a source

A source's plugin runs on a plugin runtime the same way homeCore's own do, and
is held to the same rules as a source's native plugin: the source's signed
list, its allowed hosts, the publisher pin, what it asks for, withdrawal, and
containment. What is particular to a runtime package:

- **homeCore fetches it, not the runtime.** homeCore downloads the package
  from the source's allowed hosts, checks it against the `sha256` in the
  signed index, reads it, and hands those bytes to the runtime. A runtime is
  never given an address. Each later time the runtime asks, homeCore finds
  the package in the source's current list again; a source that is off or
  removed, or a version withdrawn or no longer listed, is not handed over.
- **Everything it needs is inside it.** Nothing is installed from a network
  and no install step of the package's is run. A Node.js package carries its
  `node_modules` under `app/` (built with `npm ci --omit=dev
  --ignore-scripts`); nothing runs `npm`. A Python package carries the plugin
  and every dependency as **wheels** in `wheelhouse/`; anything else there
  (an sdist, which would have to be built) is refused, and the install is
  offline with `--only-binary :all:`. A dependency with no wheel for the
  platform cannot be used.
- **It runs on homeCore's interpreter.** The package says which series it
  was built for in its `abi`; the interpreter is the one homeCore's own
  registry lists for that series. A package cannot bring one or name one:
  `binary` in its `plugin.toml` is refused, and a build for a series
  homeCore has no interpreter for is not offered.
- **Installed contained too.** The runtime's own install steps (making
  the environment, installing the wheels, checking the entry point) run
  under the same rules as the plugin will, with the same short environment.
  A runtime host older than 0.2.13 does none of this, so homeCore gives it
  no source plugin and says which runtime to update.
- **Contained on the runtime.** The runtime keeps it to its own folder
  (`plugins/<id>/` there) with a short environment that has no key of the
  runtime's, and tells homeCore what is in force; the plugin's page shows
  that. The admin's switch is the same one. A runtime whose computer cannot
  contain a process does not start it and says so.

The index lists the build like any other, with where it runs:

```json
{ "os": "linux", "arch": "x86_64", "runtime": "node", "abi": "node24-glibc_2_28",
  "url": "https://github.com/…/plugin.thing-1.0.0-node24.tar.zst",
  "sha256": "…", "size": 123456 }
```

- `runtime`: `node` or `python` (absent or `native` is a package homeCore
  runs itself, which has no `abi` and no `engines`).
- `abi`: the interpreter series, a dash, the platform: `node24-glibc_2_28`,
  `cp313-manylinux_2_28`. `os` is `linux`.
- `arch`: `x86_64` or `aarch64`, one entry per architecture. A pure
  JavaScript package is listed once per architecture with the same `url`.
- `engines` (optional, at most four): programs homeCore's registry carries
  that the plugin runs beside itself, each `{ "kind", "series" }`.
- One build per `runtime`, `abi`, `os` and `arch` in a version.

The package is a `.tar.zst` of plain files, folders and links that stay
inside it, with `plugin.toml` at the top:

```toml
id         = "plugin.thing"
name       = "Thing"
version    = "1.0.0"          # the version it is listed under
runtime    = "node"           # as listed
abi        = "node24-glibc_2_28"   # as listed
arch       = "any"            # or the architecture it is listed for
entrypoint = "index.js"       # node: a .js/.mjs/.cjs file under app/
# Python instead: entrypoint = "hc_thing.main" (a module), and
# package = "hc-thing" (the wheel in wheelhouse/ that is the plugin)
ui         = "ui"             # optional: its screens, a folder in the package
listen     = []               # no more than the index lists under asks
devices    = []
```

A package that is another plugin or version than listed, built for another
runtime, series or architecture, names an entry point outside itself, asks
for more than its listing, or holds anything but files, folders and links
within itself is refused at install with the reason, and nothing is placed.
hc-scripts' `build-node-artifact.sh` and `build-python-artifact.sh` write
packages in this shape.

The icon the source lists is fetched and kept in homeCore when the plugin is
installed, and shown from there afterwards.

When no runtime of the kind is added, the Catalog still shows the plugin and
says which runtime it needs; with several that can run it, the admin chooses.

## 12. Before you call a plugin done

- [ ] Starts with the event loop first; survives homeCore restarting.
- [ ] Every device has a `device_type` and a schema; numbers that are choices
      have named options; actions have sentences.
- [ ] Shared ideas use the names and units in `device_vocabulary`, converted
      at the edge and tested at both ends of the scale; commands are attribute
      writes or `{"action": …}`.
- [ ] Nothing it publishes changes by itself every refresh.
- [ ] Settings have a schema and a descriptor; the coverage test passes.
- [ ] Alerts are current state; news is `default_on: false`.
- [ ] Its screens (if any) fall back cleanly, look right at phone width, in
      light and dark, and use `host` — not app internals.
- [ ] Tested on a sandbox with stand-ins, never the real house.
- [ ] README: what it publishes, its commands, actions, alerts, settings, and
      its screens.
- [ ] Public docs page under `homeCore-io.github.io/docs/plugins/`.
