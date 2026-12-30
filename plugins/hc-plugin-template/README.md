# hc-plugin-template

A starting point for a [homeCore](https://github.com/homeCore-io/homeCore)
plugin: the parts every plugin has, and nothing else.

It publishes one virtual light per configured entry, accepts `{"on": true}`,
`{"brightness_pct": 40}` and `{"action": "toggle"}`, and publishes back what
it applied. The stand-in light speaks 0–255, as much hardware does; the plugin
converts to homeCore's 0–100 % where it talks to the device. Replace the
device-talking with your protocol and the shape stays the same.

```
src/
├── main.rs      connect → logs → manage → describe → run → register → consume
└── config.rs    the config file core hands you as argv[1], and how it renders
ui/              its own screens: its page (Overview and Devices), its lights'
                 card, and a drawing, a header and symbols for the looks
                 (plain JS)
├── src/index.js the custom elements
└── public/manifest.json   where each goes
```

The whole process — devices, actions, settings, alerts, screens and cards,
testing, releasing — is in `docs/plugin-development.md`.

## Use it

Plugins live in this repository, as workspace members. Copy the directory and
add it to the workspace:

```sh
cp -r plugins/hc-plugin-template plugins/hc-mything
$EDITOR Cargo.toml          # add "plugins/hc-mything" to [workspace] members
cd plugins/hc-mything
cp config/config.toml.example config/config.toml
cargo run -- config/config.toml
```

With a homeCore running on `127.0.0.1:1883`, the device appears immediately:

```sh
curl localhost:8080/api/v1/devices/template.light_1
curl -X PATCH localhost:8080/api/v1/devices/template.light_1/state \
  -H 'Content-Type: application/json' -d '{"brightness_pct": 80}'
```

Then rename: the package and binary in `Cargo.toml`, the `plugin_id` in the
config, the `[template]` section in `config.rs`, and the `Descriptor::new` id
and section keys that go with it.

Being a workspace member is what gets you CI for free — `cargo fmt`, `clippy`
and `cargo test` at the repo root already cover every member, so there is no
per-plugin workflow to copy. Releasing is one tag, `hc-mything-v0.1.0`.

## The things every plugin does, in the order they have to happen

1. **Read `argv[1]`** for the config path. homeCore owns that file — it lives
   at `plugins/<plugin_id>/data/config/<plugin_id>.toml`, the operator edits it in the UI or
   over the API, and core restarts this one plugin so a fresh process sees the
   new values. You never manage the file yourself.
2. **Connect** with the credentials in `[homecore]`.
3. **Forward your logs.** `MqttLogLayer` ships them to homeCore's live log
   stream, so they sit next to core's own instead of only in this process's
   stderr. Note the filter includes `plugin_sdk_rs` as well as your own crate:
   reconnects and subscription restores are logged by the SDK, and filtering to
   your crate alone hides exactly the lines you want when a plugin misbehaves.
4. **`enable_management`** so core can heartbeat you, restart you, push
   configuration, and change your log level — and so the actions you declare
   become buttons on your plugin's page and calls hc-mcp can make. A plugin
   without this runs, but core cannot supervise it.
5. **Publish a config schema and descriptor.** Together they turn your
   `config.toml` into a real form on the plugin's page. See
   [Configuring your plugin](#configuring-your-plugin) — including the one test
   that keeps a new setting from silently becoming uneditable.
6. **Remember what you registered.** `with_device_persistence` mirrors the
   device set to a JSON file beside your config, so a device dropped from
   config while the plugin was *down* can still be retired. Without it,
   reconcile can only see devices registered in the current process and the
   stale one lingers in homeCore forever, still accepting commands nothing
   executes.
7. **Spawn `run_managed` — before registering anything.** See
   [Why the event loop starts first](#why-the-event-loop-starts-first). This is
   the one ordering in the file that is not interchangeable.
8. **Register devices under ids the SDK builds, then subscribe to their
   commands.** See [Device ids](#device-ids). Registering and subscribing are two
   separate calls, and the classic first bug is doing only the first: the
   device shows up in homeCore, its state updates, and every command silently
   goes nowhere, because nothing is subscribed to its `cmd` topic.
9. **Raise notices — and clear them.** A notice is how a problem reaches the
   operator's screen instead of only the log. It is *state*: it stays up while
   the condition holds, so you must re-evaluate after each discovery sweep,
   reconnect, or config change. A plugin that raises `no_devices_configured`
   at startup and never looks again is still showing it after the user's
   devices arrive.
10. **Consume commands**, applying each one and publishing what actually
    happened. This loop owns the process from then on.

## Device ids

A device id is `<instance>.<local id>`. The instance is your plugin as
homeCore installed it (`template`; a second install is an instance of its
own); the local id is yours, unique within the instance. Build the id with
`publisher.device_id(local)` (or `client.device_id`), never by formatting a
prefix: the SDK adds the instance, refuses an invalid local id, and puts the
device's topics in its instance's branch (`homecore/devices/template/light_1/…`),
which is where the broker checks that the device is yours.

- A local id is `a-z 0-9 _ -`, starts with a letter or digit, at most 64
  characters. No prefix of your own: the instance already says whose it is.
- Take it from the device's permanent identity (a serial, a MAC, a
  hub-assigned number), never a display name or the order devices were found
  in. `plugin_sdk_rs::local_id(&[hub, serial])` builds a valid one from parts:
  lower-cased, anything else made `_`. Add the hub when one instance can talk
  to more than one.
- A configured id (this template's `[[template.devices]] id`) is checked, not
  rewritten: a silent fix-up would move its rules and history to a different
  device the day the rule changed. The template raises a notice for one the
  SDK refuses and leaves that device out.
- Never reuse a local id, and never change one: a device under a new id is a
  new device, without the old one's rules and history.
- Registration refuses any id that isn't `<instance>.<local id>` in your
  instance, with an error naming it; build ids with `device_id` and you never
  see it.

## Why the event loop starts first

`run_managed` is what *drives* the MQTT connection. Until it is polling,
nothing you publish leaves the process — it queues, and the queue holds 64
messages.

Registering one device costs four of them: register, subscribe, state,
availability. So a plugin that registers its devices and calls `run_managed`
afterwards works fine with three devices and **hangs at startup with
seventeen**, never reaching the line that would have drained the queue. It
looks like a hang with no error, on a machine that differs from yours only in
how many devices are configured.

Every shipped plugin spawns the loop first for this reason. Nothing is lost by
starting early: a command for a device you have not registered yet cannot
arrive, because the subscription that would carry it does not exist until you
make it.

## Configuring your plugin

`config.rs` publishes two documents on the capability manifest, and the config
editor uses both:

- **`config_schema()`** — derived from your config structs with `schemars`, so
  it cannot drift from what the plugin actually reads. Authoritative for what
  exists, and for core-side validation.
- **`config_descriptor()`** — hand-written, and about *presentation*: sections,
  units, help text, which fields are secret, which are hidden. A JSON Schema
  cannot express any of that.

Publish both. The descriptor is authoritative for the form, which is the part
worth internalising: **a config field your descriptor omits is not merely
unlabelled, it is unreachable** — the schema still declares it and the plugin
still reads it, but no one can edit it. That is what
`descriptor_covers_every_schema_field` in `config.rs` guards. Add a field to
the structs, forget the descriptor, and the test tells you before an operator
does. Keep it when you rename things; every shipped plugin has it.

The `schema` feature is on by default. Turning it off drops the `schemars`
dependency and gives the operator a raw TOML textarea instead of a form.

## Reconcile, and when not to

After registering, the template calls `reconcile_devices` with the set config
lists, and the SDK unregisters anything else it knows about. That is safe here
because config *is* the source of truth and reading it either works or fails
outright.

**It is not safe for a plugin whose devices come from a bridge or a cloud
API.** On a partial fetch, reconcile unregisters devices that are perfectly
healthy behind a hub that happened to be unreachable — and it does so
confidently, which is worse than leaving a zombie. The shape to copy is an
`all_sources_succeeded` flag tracked across your per-source loop, with the
reconcile inside the `if`.

Plugins whose upstream reports irregularly — battery sensors that go quiet for
hours — should keep the persistence and skip the reconcile entirely. An
operator can clear zombies with `DELETE /api/v1/plugins/{id}/devices`.

Try it: run the template, remove a `[[template.devices]]` entry, restart, and
the device disappears from homeCore.

## Declaring what a device is

Registering a device tells homeCore it exists. The **schema** tells every
client what it can show and what it can change — `device_schema()` in
`main.rs`, published beside the registration.

Skip it and the device still works: state flows, commands arrive. What a
person gets is a row of raw JSON with no controls, because a client will not
offer a control the plugin has not promised. 77 of the 184 devices in the
reference house were in exactly that state, and every one of them was a plugin
that registered and stopped.

## Names, units and the two command shapes

**Use homeCore's names and units, not your device's.** The shared table is
`hc_types::device_vocabulary` (`crates/hc-types/src/device_vocabulary.rs`):
`on`, `brightness_pct` 0–100, `color_temp` in kelvin, `transition_ms`,
temperatures in °C, `battery_pct`, `volume`, `media_title`… An idea only your
device has gets your own name, under one spelling.

**Convert at the edge.** The template's light runs 0–255, so `main.rs` has
`pct_from_level` and `level_from_pct` — publishing converts one way,
commanding the other — with a test at each end of the scale: the lowest lit
step reads 1 %, not 0 % (which means off), and 100 % reaches 255. Nothing
downstream converts again. `{"on": true}` with no level restores the last
one, and a light that is on never reports 0 %.

**Two command shapes, and only two.** Write a writable attribute —
`{"on": true}`, `{"brightness_pct": 40}` — or call a declared action —
`{"action": "toggle"}`. `Light::apply` handles both; read `action`, never
`command`. Declare actions with `device_actions()` (published with the schema
by `with_actions`) so a screen offers them and an automation can phrase them.

## Declaring the rest

Declare what you publish, under the name you publish it. The four rules the
template's own schema demonstrates, each of them a real bug in a shipped
plugin:

| Rule | What goes wrong without it |
|---|---|
| Every boolean names both `states` | A trigger for "turns off" is synthesised as "on, but Not" |
| A `unit` must be true | `%` on a 0-5 level renders a healthy sensor as "2%" |
| Housekeeping carries `category: diagnostic` | A lock's battery ranks beside whether it is locked |
| The command handler and the schema agree on every name | Reading a value and writing it back is silently ignored |

There is more than the template shows — **actions** for things a device *does*
that are not attribute writes, `primary` for which reading leads, `options`
with labels for enums. The [plugin development
guide](https://homecore.io/docs/plugins/developing-plugins#declaring-a-device)
covers all of it, and ends with a checklist worth running before you release.

## The build checks the rules

`main.rs` ends with two tests calling `plugin_sdk_rs::conformance`. **Keep
them.** They hold twelve rules that have each been a real bug in a shipped
plugin — a boolean naming one of its two states, a battery ranked beside the
reading it sits next to, a declared control the command path ignores, an
action nobody can phrase, an action inheriting core's 5-second timeout by
accident.

They used to be a checklist, which is a thing an author skips without
noticing. Now `cargo test` fails.

The one list you maintain by hand is the routed action ids, because that is
the only thing the SDK cannot see — it lives inside your `match`.

## The state contract

homeCore never writes device state. A command arrives on
`homecore/devices/<instance>/<local id>/cmd`, you do whatever the device needs,
and you publish what *actually happened* on its `…/state`. The SDK builds
both topics from the device id.

That is why the UI can correctly show a light as off after a failed command,
and why `publish_state_for_command` is worth using: it attaches provenance, so
the UI and the audit log can say what caused a change rather than showing an
anonymous update.

## Its own screens

`ui/` is the plugin's own page, its lights' card (on Home and the rooms), and
for the looks (Settings › Look) a
"Bulb" drawing for lights, a one-line room header and two symbols, which draw
any device in the house once a look chooses them — plain custom elements, no
framework, no dependencies. `npm run build` in `ui/` copies them to `ui/dist`, which the
plugin serves (`with_ui_dir` in `main.rs`) and the release packs beside the
program. Rebuild and restart the plugin to see a change.

The page has two tabs, and nothing is on both. **Overview** (`plugin.page`,
`hc-template-page`) says whether the plugin is working and what needs
someone: how many lights, how many are on, which are not answering. It never
lists devices. **Devices** (`plugin.devices`, `hc-template-devices`) lists
every light once, under the app's own toolbar, `<hc-list-tools>`: you give it
the chips and sorts and ask it for the rows to draw, so search, sort and
filters work the same on every plugin's device screen. Don't build your own.
The rules for both tabs are in
[`docs/plugin-development.md`](../../docs/plugin-development.md), "The
plugin's page: Overview and Devices".

Each element is handed a `host` — the plugin's devices live, commands, its
actions, the app's confirm and its look (`core/sdk/ui/index.d.ts`). Add slots
in `public/manifest.json`: `device.panel`, `rule.step`, `dashboard.card`. When
the screens outgrow plain JS, switch to Svelte or Lit with Vite, as
`plugins/hc-ecowitt/ui` does. Don't want screens? Delete `ui/` and the
`with_ui_dir` lines.

## Where to go next

All of these are directories in this repository, not separate repos.

| Read | For |
|---|---|
| `docs/plugin-development.md` | The whole process, end to end — start here |
| `plugins/hc-wled` | Everything at once: a real HTTP device, schema with named numbers, alerts, files sent to actions, and screens, a step form and cards in `ui/` |
| `plugins/hc-ecowitt` | A page, a panel and cards in Svelte (`ui/`) |
| `plugins/hc-roku` | Discovery, durable device identity, streaming capability actions |
| `plugins/hc-thermostat` | A cross-device consumer: reads devices it does not own |
| `plugins/hc-captest` | Six minimal demos of the capability-action conventions |
| `sdk/rust/README.md` | Everything the client exposes |
| [Plugin development](https://homecore.io/docs/plugins/developing-plugins) | The protocol itself, in prose |

Python, Node.js, and .NET SDKs exist too — see
[Plugins](https://homecore.io/docs/plugins/overview). They cover everything
here — registration, state, management, notices, capability actions, alerts and
their own screens — except files sent to actions, which is Rust-only today.

## Releasing

Bump the version in your plugin's `Cargo.toml` on `develop`, merge to `main`,
and push one tag — `hc-mything-v0.1.0`. The shared workflow in
[hc-scripts](https://github.com/homeCore-io/hc-scripts) builds a static musl
binary, builds `ui/` (when it has a `package.json`), packages both in the signed
`.tar.zst`, attaches it to the GitHub Release, and
notifies the [registry](https://homecore.io/registry/), which is how homeCore
installs plugins. No per-plugin workflow, no SDK tag first.

## License

Dual-licensed under **MIT** or **Apache-2.0**, at your option.
