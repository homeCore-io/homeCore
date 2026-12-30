# homeCore — Project Context for Claude Code

> Import this file at the start of a Claude Code session with:
> `claude --context HOMECORE_PROJECT_CONTEXT.md`
> or paste contents into the session and say "this is our project context".

---

## Project overview

**homeCore** is a home automation platform written in Rust. Design goals:

- MQTT as the universal device communication fabric (not a plugin — core infrastructure)
- Embedded MQTT broker (`rumqttd`) ships with the binary, zero external dependencies for basic installs
- API-first: every operation available over REST/WebSocket — no UI baked in
- Event-driven rule engine: triggers → conditions → actions, stored as RON files on disk
- Plugin/adapter model: any language can integrate devices via MQTT or REST SDK
- Sandboxed scripting via Rhai (and optionally WASM) for custom logic

Design emphases: true async concurrency, schema-first devices, and MQTT as the native transport fabric.

---

## Architecture layers (top to bottom)

```
Physical world
  └── Zigbee/Z-Wave/BLE/WiFi devices, cloud APIs

Protocol adapters & plugins  (separate processes, any language)
  └── Zigbee2MQTT, zwave-js, custom device plugins, cloud bridges
  └── Communicate via MQTT topics or REST plugin SDK

MQTT broker  (embedded rumqttd — core layer)
  └── Topic schema: homecore/devices/<instance>/<local_id>/state|cmd|availability
  └── TLS, retained messages, QoS 0/1/2
  └── Topic checks per plugin (its own branch), on the embedded broker when
      it asks for logins and on an external Mosquitto (fixed roles); see
      "MQTT ACL model" below

Rust core kernel
  ├── MQTT client (rumqttc) — bridges broker → internal event bus
  ├── Rule engine — triggers, conditions, actions
  ├── State store (redb) — device registry, canonical state
  ├── Scheduler — cron, solar events, delays
  ├── Script runtime — Rhai embedded, WASM interface
  ├── Topic mapper — translates non-standard topics (Tasmota, Shelly, etc.)
  └── Auth / ACL — JWT for REST, MQTT credentials for broker

REST + WebSocket API gateway  (axum)
  └── All state and automation accessible over HTTP/WS

API consumers  (not part of this repo)
  └── Web UI, mobile app, voice assistants, CLI tools, dashboards
```

---

## MQTT topic schema

This is the canonical topic layout. All internal and external communication uses these topics.

A plugin's device id is `<instance>.<local id>` (`hue.001788fffe6841b3_<rid>`,
`lutron.72`): the instance is the plugin as installed (`plugin.hue` → `hue`),
the local id is `[a-z0-9][a-z0-9_-]{0,63}`, taken from the device's permanent
identity. Its topics are in the instance's branch. `hc_types::device_id` is
the one parser/builder (`split`, `device_topic`, `parse_device_topic`,
`local_id`); never format a device topic by hand. Core's own devices are
`core.<local id>` (`core.mode_night`, `core.timer_<name>`,
`core.switch_<name>`; a mode's id is its device id); an ecosystem profile's
are `<profile instance>.<local id>` (`tasmota.kitchen`). An id without an
instance is no device id: core refuses it wherever one is required.

Core's own devices are on MQTT like a plugin's (`hc_core::core_mqtt`): core
publishes each one's whole state, `online` and schema, retained, on
`homecore/devices/core/<local id>/{state,availability,schema}` (at start, on
every change and reconnect; cleared with an empty retained message when the
device is removed), and answers every command to one on its `cmd/result`
(`bad_payload`, `not_found`, `invalid_state`, `unsupported`, `internal`). A
plugin follows a `core.switch_*` as it follows any device. The managers never
wait on the broker: a publisher task follows the public bus (one pending entry
per device, latest state wins) and results go through a bounded queue. The
state bridge ignores core's own state/availability/schema heard back (core is
their source) and takes `cmd/result`, so `command_confirm` holds and confirms
commands to core devices like a plugin's.

```
# Device state  (adapter → broker → core)
homecore/devices/{instance}/{local_id}/state            # full state JSON, retained=true
homecore/devices/{instance}/{local_id}/state/partial    # partial update: only the keys given; a null stays a null; {"_hc":{"remove":[…]}} removes keys

# Commands  (core → broker → adapter), and how each went
homecore/devices/{instance}/{local_id}/cmd              # {"brightness_pct":50} or {"action":"start",…}
homecore/devices/{instance}/{local_id}/cmd/result       # {"ok":bool,"code"?,"message"?,"command_id"?}  (command_id = the cmd's _hc.command_id)

# Availability  (adapter heartbeat, retained)
homecore/devices/{instance}/{local_id}/availability     # "online" | "offline"

# Schema and device alerts (retained)
homecore/devices/{instance}/{local_id}/schema
homecore/devices/{instance}/{local_id}/alerts

# Events  (core → broker → any subscriber)
homecore/events/{event_type}                  # rule_fired, scene_activated, etc.

# Plugin registration
homecore/plugins/{plugin_id}/register         # capability schema JSON
homecore/plugins/{plugin_id}/status           # "active" | "degraded" | "offline"

# System
homecore/system/status                        # broker health, retained
homecore/system/log                           # structured log stream (optional)
```

**Design rationale:**
- Retained messages on `state` and `availability` → new subscribers get last-known state immediately
- Separate `cmd` topics → state flows one direction, commands the other; core never writes to a plugin's `state` (only its own devices', in the `core` branch)
- `state/partial` → high-frequency sensors send diffs, not full blobs
- The instance in the topic → the broker can tell whose a device is from the topic alone, so permissions are per plugin, never per device

---

## MQTT ACL model

A device id with an instance belongs to that instance's plugin, registered or
not. Core refuses another plugin's registration of it (`plugin_refused`
event, `refused` alert), and both brokers check topics against the login:

- **Plugins, runtimes and device logins** (logins core makes): a plugin may
  write its own `homecore/plugins/<plugin_id>/…`, events, and in its branch
  `homecore/devices/<instance>/+/{state,state/partial,availability,schema,alerts,cmd/result}`;
  subscribe to its branch's `cmd`, and read any device's state/partial/
  availability/schema; never another plugin's commands. A device login may
  use anything outside `homecore/`. A plugin whose package declares
  `topics = ["<branch>"]` (kept on its managed record, or on its
  `[[plugins]]` entry) also owns `<branch>/#` outside `homecore/`: one
  plugin per branch (`topic_access::branch_owners`), and a copy owns the
  branch with its mark (`zigbee2mqtt-2` for `plugin.zigbee-2`,
  `topic_access::copy_branches`).
  - **Embedded broker:** vendored rumqttd asks `hc_api::topic_access`
    (`TopicGate`) on every publish, subscription and will, whenever the
    broker asks for logins (any `[[broker.clients]]`). An anonymous
    loopback-only broker has no identities to check.
  - **External Mosquitto:** core keeps the logins in dynamic security with
    fixed roles (`hc_api::mosquitto_logins`): `hc.plugin.<plugin_id>`
    (own topics + branch) and the shared `hc.devices.read`, plus
    `hc.device-login`. Nothing per device, so devices coming and going
    disconnect no one.
- **`[[broker.clients]]` entries** (core's own `internal.core`, scripts):
  unrestricted on the embedded broker; on Mosquitto their `allow_pub` /
  `allow_sub` become the ACL file (`hc-cli broker generate-mosquitto-config`).

```toml
# homecore.toml — a client homeCore doesn't know, such as a script
[[broker.clients]]
id       = "script.energy"
password = "{bcrypt_hash}"
allow_pub = ["homecore/devices/energy/+/state"]
allow_sub = ["homecore/devices/energy/+/cmd"]

[[broker.clients]]
id       = "internal.core"
password = "{bcrypt_hash}"
allow_pub = ["homecore/#"]
allow_sub = ["homecore/#"]
```

See `claude-notes/plans/plugin_identity.md` §3–§5.

---

## Rule engine data model

Rules are stored as RON files on disk and exchanged as JSON over the REST API — no Rust recompilation needed to add automations.

```rust
struct Rule {
    id: Uuid,
    name: String,
    enabled: bool,
    priority: i32,
    trigger: Trigger,
    conditions: Vec<Condition>,   // all must pass (AND logic)
    actions: Vec<Action>,
}

enum Trigger {
    DeviceStateChanged { device_id: String, attribute: Option<String> },
    MqttMessage { topic_pattern: String },
    TimeOfDay { time: NaiveTime, days: Vec<Weekday> },
    SunEvent { event: SunEventType, offset_minutes: i32 },
    WebhookReceived { path: String },
    ManualTrigger,
}

enum Condition {
    DeviceState { device_id: String, attribute: String, op: CompareOp, value: JsonValue },
    TimeWindow { start: NaiveTime, end: NaiveTime },
    ScriptExpression { script: String },   // Rhai expression → bool
}

enum Action {
    SetDeviceState { device_id: String, state: JsonValue },
    PublishMqtt { topic: String, payload: String, retain: bool },
    CallService { url: String, method: String, body: JsonValue },
    FireEvent { event_type: String, payload: JsonValue },
    RunScript { script: String },          // Rhai script
    Notify { channel: String, message: String },
    Delay { duration_ms: u64 },
    Parallel { actions: Vec<Action> },     // concurrent execution
}
```

**Rule engine execution model:**

```
Event arrives on internal bus
  → filter rules whose Trigger matches event type
  → sort matching rules by priority (desc)
  → for each rule:
      → evaluate Conditions (side-effect free, short-circuit AND)
      → if all pass → enqueue Actions
  → action executor:
      → sequential by default
      → Parallel{} group runs concurrently via tokio::join!
      → Delay suspends tokio task, does not block
```

**Test mode:** `POST /api/v1/automations/{id}/test` evaluates all conditions and returns which actions would fire, without executing them.

---

## Device capability schema

Each plugin registers its devices with a JSON Schema document describing attributes. Frontends use this schema to auto-generate control UIs without device-specific knowledge.

```json
{
  "device_id": "hue.001788fffe6841b3_019f9c7b-e17d-4bf0-86c6-30610690fd62",
  "plugin_id": "plugin.hue",
  "name": "Living Room Main",
  "area": "living_room",
  "capabilities": {
    "on":           { "type": "boolean" },
    "brightness_pct": { "type": "number", "minimum": 0, "maximum": 100, "unit": "%" },
    "color_temp":   { "type": "integer", "minimum": 2700, "maximum": 6500, "unit": "K" },
    "color_xy":     { "type": "object", "properties": { "x": {"type":"number"}, "y": {"type":"number"} } }
  }
}
```

**Shared names and units** — `brightness_pct` 0–100, `color_temp` kelvin,
`transition_ms`, temperatures in °C and the rest — are defined once in
`crates/hc-types/src/device_vocabulary.rs`. Plugins convert to them. Core
converts a stray °F or K reading to °C at ingest as a safety net and flags it
as a vocabulary finding (`crates/hc-core/src/unit_ingest.rs`). A cross-device
plugin such as hc-thermostat checks its source's declared unit itself.

---

## Topic mapper (non-standard device support)

Ecosystem profiles (`config/profiles/*.toml`, `hc-topic-map`) translate so
Tasmota, Shelly, Zigbee2MQTT and similar devices work without a plugin. A
profile is an instance of its own (`instance`, default its `name`): its
devices are `<instance>.<local id>` and their commands come on
`homecore/devices/<instance>/<local id>/cmd`. Transforms are Rhai functions
for payload reshaping.

```toml
[ecosystem]
name = "tasmota"            # instance: tasmota

[[ecosystem.state_topics]]
pattern   = "stat/{device}/POWER"   # → device tasmota.<device>
attribute = "on"
coerce    = { on = "onoff_to_bool" }

[[ecosystem.cmd_topics]]
source    = "homecore/devices/tasmota/{device}/cmd"
target    = "cmnd/{device}/POWER"
attribute = "on"
coerce    = { on = "bool_to_onoff" }
```

Rhai transform example:
```javascript
// tasmota_power_to_state: payload is "ON" or "OFF"
fn tasmota_power_to_state(payload) {
    #{ "on": payload == "ON" }
}
```

---

## REST API surface

All endpoints are under `/api/v1/`. Full OpenAPI 3.1 spec lives at `GET /api/v1/openapi.json`.

```
# Devices
GET    /api/v1/devices                    list all devices + current state
GET    /api/v1/devices/{id}               single device + schema
PATCH  /api/v1/devices/{id}/state         command a device
GET    /api/v1/devices/{id}/history       time-series state (query: from, to, attribute, limit)

# Areas (rooms / zones)
GET    /api/v1/areas
POST   /api/v1/areas
PUT    /api/v1/areas/{id}/devices         assign devices to area

# Automations (rules)
GET    /api/v1/automations
POST   /api/v1/automations
GET    /api/v1/automations/{id}
PUT    /api/v1/automations/{id}
PATCH  /api/v1/automations/{id}           enable/disable/priority
DELETE /api/v1/automations/{id}
POST   /api/v1/automations/{id}/test      dry-run, returns would-fire actions

# Scenes
GET    /api/v1/scenes
POST   /api/v1/scenes
POST   /api/v1/scenes/{id}/activate

# Events
GET    /api/v1/events                     recent event log (query: limit, type, device_id)
WS     /api/v1/events/stream              live WebSocket feed

# Plugins
GET    /api/v1/plugins                    registered plugins + health
DELETE /api/v1/plugins/{id}              deregister plugin

# System
GET    /api/v1/health
GET    /api/v1/openapi.json
```

**WebSocket event envelope:**
```json
{
  "type": "device_state_changed",
  "timestamp": "2025-11-14T10:32:00Z",
  "device_id": "hue.001788fffe6841b3_019f9c7b-e17d-4bf0-86c6-30610690fd62",
  "previous": { "on": false },
  "current":  { "on": true, "brightness_pct": 70 }
}
```

Event types: `device_state_changed`, `device_availability_changed`, `rule_fired`, `scene_activated`, `plugin_registered`, `plugin_offline`, `system_alert`.

---

## Plugins

**Read `docs/plugin-development.md` before building or changing a plugin** —
the whole process, including a plugin's own screens and cards (which ship with
the plugin; the web app holds no plugin-specific code) and how to test on a
sandbox, never the real house. `plugins/hc-plugin-template` is the starting
point; `sdk/ui` holds the `host` types a plugin's screens are given.

---

## Repository layout

The workspace root (the folder `workspace-clone.sh` creates) is **not** a git repo.
Each sub-directory is its own independent git repository. `workspace.toml` at the root is
the authoritative repo list (used by `hc-scripts/workspace-clone.sh`).

**`core/` is a monorepo.** It holds the server, its 17 crates, the Rust plugin
SDK (`sdk/rust`, crate `plugin-sdk-rs`) and every Rust plugin
(`plugins/hc-*`) as members of one cargo workspace with one `Cargo.lock`. The
per-plugin repos and `hc-plugin-sdk-rs` are archived read-only; the meta-layout
workspaces (`plugins/Cargo.toml` and friends) that used to stitch them together
are gone. Only non-Rust components stay separate repos: `plugins/hc-matter`
(TypeScript), `clients/hc-web-svelte` (the web app), `clients/hc-mcp` (Python), and the
Python/Node.js/.NET SDKs in `sdks/`.

```
homeCore/                          # container dir (no git)
├── workspace.toml                 # authoritative repo list (-> hc-scripts/)
├── hc-scripts/                    # workspace tooling + reusable GitHub Actions
│   ├── run-dev.sh                 # build all + start server (debug) — NOT sandboxed
│   ├── deploy.sh                  # build + install to /var/tmp/homeCore
│   └── workspace-clone.sh
│
├── core/                          # THE monorepo (git repo: homeCore-io/homeCore)
│   ├── Cargo.toml / Cargo.lock    # virtual workspace: server + crates + SDK + plugins
│   ├── build.sh                   # local build helper
│   ├── config/
│   │   ├── homecore.toml          # prod config
│   │   ├── homecore.dev.toml      # dev config (plugin paths: target/debug/hc-*)
│   │   ├── modes.toml             # solar + named boolean mode definitions
│   │   └── profiles/              # ecosystem profiles (shelly-gen2, tasmota, zigbee2mqtt…)
│   │       └── examples/          # reference profiles (not auto-loaded)
│   ├── crates/                    # 17 internal crates
│   │   ├── hc-types/              # shared types: Event, DeviceState, Rule, MqttMsg
│   │   │                          #   ALSO the plugin ABI — see below
│   │   ├── hc-broker/             # rumqttd embedded broker + TLS config
│   │   ├── hc-mqtt-client/        # rumqttc async client → internal event bus
│   │   ├── hc-topic-map/          # pattern-based topic translation, Rhai transforms
│   │   ├── hc-core/               # rule engine, scheduler, mode/timer/switch managers
│   │   ├── hc-state/              # device registry (redb), history (SQLite), schemas
│   │   ├── hc-api/                # axum HTTP + WebSocket server, all REST handlers
│   │   ├── hc-api-types/          # request/response types shared with Rust clients
│   │   ├── hc-auth/               # JWT HS256, Argon2id passwords, MQTT bcrypt creds
│   │   ├── hc-scripting/          # Rhai sandboxed runtime (conditions + action scripts)
│   │   ├── hc-logging/            # tracing setup, rolling files, log stream ring buffer
│   │   ├── hc-notify/             # notification delivery (Pushover, email, Telegram)
│   │   ├── hc-config/             # config model + the descriptor the UI's forms read
│   │   ├── hc-influx/             # optional InfluxDB v2 export of device state
│   │   ├── hc-time/               # configured-timezone helpers (never chrono::Local)
│   │   ├── hc-web-admin/          # optional static-file mount for a pre-built UI
│   │   └── hc-cli/                # command-line tool: devices, rules, logs, events, admin
│   ├── homecore/                  # the server binary — a workspace member like
│   │   ├── src/                   #   any other; the root is a pure [workspace]
│   │   │   ├── main.rs
│   │   │   └── plugin_manager.rs  # plugin supervision + restart backoff
│   │   └── tests/
│   │       └── integration_test.rs  # end-to-end: virtual device → rule → command
│   ├── sdk/rust/                  # the Rust plugin SDK — crate `plugin-sdk-rs`
│   ├── plugins/                   # every Rust plugin, as workspace members
│   │   ├── hc-yolink/             # YoLink cloud MQTT bridge
│   │   ├── hc-lutron/             # Lutron RadioRA2 telnet bridge
│   │   ├── hc-caseta/             # Lutron Caseta
│   │   ├── hc-sonos/              # Sonos UPnP bridge
│   │   ├── hc-hue/                # Philips Hue bridge
│   │   ├── hc-wled/               # WLED controllers — the fullest example (ui/: page, panel, step, cards)
│   │   ├── hc-isy/                # ISY/IoX controller bridge (Insteon, Z-Wave)
│   │   ├── hc-zwave/              # Z-Wave JS WebSocket bridge
│   │   ├── hc-thermostat/         # virtual thermostat (cross-device consumer)
│   │   ├── hc-ecowitt/            # Ecowitt weather stations
│   │   ├── hc-roku/               # Roku TVs and players (ECP)
│   │   ├── hc-captest/            # capability-spec conformance test plugin
│   │   └── hc-plugin-template/    # starter template — read this first
│   ├── rules/                     # this machine's rules: gitignored, never committed
│   └── docs/
│       ├── devNotes.md            # developer reference (API, rule patterns, device types)
│       └── monorepo-plan.md       # why the SDK and plugins live here now
│
├── sdks/                          # the NON-Rust plugin SDKs (each its own git repo)
│   ├── hc-plugin-sdk-py/          # Python plugin SDK
│   ├── hc-plugin-sdk-js/          # Node.js plugin SDK
│   └── hc-plugin-sdk-dotnet/      # .NET Core plugin SDK
│
├── plugins/                       # plugins that are NOT Rust (each its own git repo)
│   └── hc-matter/                 # Matter bridge (TypeScript, matter.js)
│
└── clients/                       # UI and API consumers (each is its own git repo)
    ├── hc-web-svelte/             # the web app (SvelteKit)
    ├── hc-tui/                    # Terminal UI (ratatui)
    └── hc-mcp/                    # MCP server for Claude integration (Python)
```

---

## Technology choices

| Concern | Choice | Rationale |
|---|---|---|
| Language | Rust (stable) | No GC pauses, memory safety, Tokio ecosystem |
| Async runtime | `tokio` | Mature, performant, shared across all crates |
| Embedded MQTT broker | `rumqttd` 0.19 | Pure Rust, Tokio-native, TLS, authn only |
| Internal MQTT client | `rumqttc` 0.24 | Async, same Tokio runtime |
| External broker (optional) | Mosquitto / EMQX | Config: point `broker.external_url` at it |
| HTTP + WebSocket | `axum` 0.7 | Tower middleware, ergonomic, WS support |
| State / device registry | `redb` 2 | Pure Rust, embedded, ACID, no extra process |
| Time-series history | SQLite via `rusqlite` 0.31 | Simple range queries, wide tooling |
| Scripting | `rhai` 1 (sync feature) | Rust-native, sandboxed, no FFI, fast startup |
| Serialization | `serde` + `serde_json` | Universal |
| Config format | `toml` 0.8 | Human-friendly, Rust standard |
| Auth (REST) | JWT HS256 (`jsonwebtoken`) | Symmetric HMAC-SHA256; Argon2id for passwords |
| Auth (MQTT) | bcrypt credentials per plugin | CONNECT authn on embedded broker; topic ACLs when paired with external Mosquitto |
| Notifications | `hc-notify` crate | Pushover + email (lettre); triggered by rule actions |
| OpenAPI generation | `utoipa` 4 | Derive macros on handlers |
| File-change watching | `notify` 6 | Hot-reload for rules and modes.toml |
| Error handling | `anyhow` (bins) + `thiserror` (libs) | Standard pattern |
| Logging | `tracing` + `tracing-appender` | Structured, async-aware, rolling files |
| Testing | `tokio::test`, integration tests | Unit + end-to-end integration test |

---

## Implementation status

### Phase 1 — Solid kernel ✅ Complete
- [x] Workspace scaffold, all crate stubs
- [x] `hc-types`: `Event`, `DeviceState`, `Rule`, `MqttMessage` types
- [x] `hc-broker`: embed `rumqttd`, config-driven TLS + authn (topic ACLs require external Mosquitto)
- [x] `hc-mqtt-client`: subscribe to `homecore/#`, bridge to internal channel
- [x] `hc-state`: `redb`-backed device registry, get/set/watch
- [x] `hc-core`: rule engine, action executor
- [x] `hc-auth`: JWT HS256 issuance + validation, MQTT credential store, Argon2id passwords
- [x] `hc-api`: axum server, `/health`, `/devices`, `/automations` CRUD, WS stream
- [x] `plugin-sdk-rs`: Rust SDK + `PluginClient` / `DevicePublisher` helpers
- [x] Integration test: virtual device → MQTT → rule fires → command back (`tests/integration_test.rs`)

### Phase 2 — Rule engine depth ✅ Complete
- [x] Time/solar triggers (local solar calc, no cloud) — nanosecond comparison bug fixed 2026-03-24
- [x] Scheduler catch-up window: fires missed triggers within N minutes of restart
- [x] Rhai condition expressions (`ScriptExpression`) and action scripts (`RunScript`)
- [x] `RunScript` side effects: `set_device_state`, `notify`, `http_get/post`, `publish_mqtt`
- [x] Time helpers in Rhai: `current_hour()`, `current_minute()`, `current_weekday()`
- [x] Action sequences: `Delay`, `Parallel`, `RepeatUntil`, `Conditional`
- [x] Rule dry-run / test mode (`POST /automations/{id}/test`)
- [x] Rule import/export JSON (`/automations/import`, `/automations/export`)
- [x] Rules stored as RON files, hot-reloaded on filesystem change (legacy TOML still loadable)
- [x] Auto-generated UUIDs: `id = ""` in rule file → UUID written back on first load
- [x] Verbose rule engine logging: per-trigger, per-condition, per-action with timing

### Phase 3 — Topic mapper + ecosystem ✅ Complete
- [x] `hc-topic-map`: pattern matching, Rhai payload transforms, `partial` flag, `apply_field_map`
- [x] Tasmota, Shelly Gen1/2, Zigbee2MQTT reference profiles in `config/profiles/examples/`
- [x] `plugin-sdk-py` and `plugin-sdk-js`
- [x] Scenes API (native + plugin scenes; activate via MQTT cmd)
- [x] WebSocket event filtering (`?device_id=` and `?event_types=` query params)
- [x] Device capability schema: plugins register JSON schema; `GET /devices/{id}/schema`

### Phase 3 additions (beyond original plan)
- [x] `hc-logging` crate: tracing setup, rolling file sink, log stream ring buffer
- [x] `hc-notify` crate: Pushover + email notifications from rule actions
- [x] `ModeManager`: solar modes (`core.mode_night`, `core.mode_day`) + named boolean modes; `modes.toml` hot-reload
- [x] `TimerManager`: virtual countdown timer devices; start/pause/resume/cancel/restart commands
- [x] `SwitchManager`: virtual on/off switch devices (software flags for rules)
- [x] `GET /logs/stream` WebSocket: live log tail with `level` and `module` filters
- [x] Multi-user: user CRUD, roles (`admin` / `user` / `read_only`), per-role API permissions
- [x] `ZWave` node name → device name sync via `state_bridge`
- [x] Plugin `device_type` field: persisted from registration; used to filter scenes from device list
- [x] IP whitelist auth bypass for local clients; JWT always takes priority when Bearer token present

### Phase 4 — Hardening (remaining)
- [x] **Metrics endpoint** — `GET /api/v1/metrics` Prometheus text 0.0.4; 9 metrics (uptime, devices, rules, plugins, counters for fires/state-changes/scenes/events); no auth required
- [x] **Device history query flexibility** — `GET /devices/{id}/history` accepts `?from=`, `?to=`, `?attribute=`, `?limit=` (default 500, cap 5 000)
- [x] **Device deletion cascading** — `DELETE /devices/{id}` patches rule files replacing device refs with `DELETED:` placeholder, disables affected rules, returns `{ affected_rules: [...] }`; broken rule files produce disabled stubs at load time (never blocks startup)
- [x] **Backup/restore** — `POST /system/backup` streams a zip archive (state.redb, history.db, config, rules); Admin-only; restore by unzipping and copying files back
- [x] **System status** — `GET /system/status` returns uptime, version, rule/device/plugin counts, DB file sizes
- [x] **Telegram notification channel** — `type = "telegram"` in `[[notify.channels]]`; `channel = "all"` fans out to all registered channels
- [x] **`TimeElapsed` condition** — `type = "time_elapsed"` checks ms since attribute last changed; per-attribute timestamp cache in rule engine; dry-run uses `last_seen` baseline
- [x] **Rule test detail** — `POST /automations/{id}/test` now returns `actual`, `expected`, `elapsed_ms`, `reason` per condition
- [x] **Log pruning** — `prune_after_days` config for `[logging.file]` and `[logging.rules_file]`; deletes rotated `.log`/`.log.gz` files older than N days; runs at startup and after each rotation
- [x] **Plugin MQTT log forwarding** — plugins forward tracing logs to `homecore/plugins/{id}/logs` via `MqttLogLayer`; core StateBridge injects them into the `/logs/stream` WebSocket broadcast; configurable `log_forward_level` per plugin
- [x] **All plugins on SDK** — all 7 Rust plugins (hc-hue, hc-wled, hc-yolink, hc-lutron, hc-sonos, hc-isy, hc-zwave) use the official plugin-sdk-rs with management protocol, heartbeat, remote config, dynamic log level, and MQTT log forwarding
- [x] **SDK feature parity** — Rust, Python, Node.js, and .NET SDKs all support: device registration (typed/full/schema), state publishing (full/partial), availability, events, management protocol (heartbeat, config, log level), and log forwarding
- [ ] WASM plugin sandbox (`wasmtime`) — only needed for untrusted third-party plugins
- [ ] HA clustering (`openraft`) — premature; single-node is sufficient for home use

---

## Key design constraints to preserve

1. **MQTT is the device communication fabric** — never route device state through REST-only paths; MQTT is always the source of truth for device state.
2. **Core is side-effect free in conditions** — rule conditions must only read state, never call external services. This makes them safe to evaluate speculatively and test with dry-run.
3. **Rules are data, not code** — stored as RON files, created/modified via API. No recompile to add automations.
4. **Plugin isolation at the MQTT layer** — each plugin has its own credentials, and its devices live in its own topic branch (`homecore/devices/<instance>/…`). Both brokers enforce it per plugin, never per device: the embedded broker through `hc_api::topic_access` once it asks for logins, an external Mosquitto through fixed dynamic-security roles. See "MQTT ACL model".
5. **API-first** — every operation the system can perform is available via REST or WebSocket. The future web UI is just another API consumer.
6. **No cloud dependency** — solar events computed locally from lat/lon config. All automation logic runs offline.

---

## Cutting a release

Read `hc-scripts/README.md` and the Releasing section of the workspace
`AGENTS.md` before pushing a tag.

**Tag last, after CI on the release commit is green.** Push `develop`, merge to
`main`, push, *watch the run*, and only then tag. `just check` passing here does
not predict CI: `ci.yml` pins Rust to the version the Dockerfiles ship (1.100)
and this machine tracks whatever stable it last updated to, so clippy's lint set differs — v0.1.68
was tagged off a commit that then failed CI on `clippy::question_mark`, a lint
1.98 does not emit. It was recoverable only because the release run was
cancelled before publishing. v0.1.66 was not, and had to be superseded.

CI checks what a push changed, not always the whole workspace: only the
plugins touched when nothing else was, and nothing at all on a release merge
whose files already passed on `develop` (`.github/scripts/ci-scope.sh`; the
run's summary says which and why). So `main` is usually green within a
minute of the merge. `gh workflow run ci.yml --ref develop` checks everything.

**The server is compiled on `main`, before the tag.** The merge that bumps
`homecore/Cargo.toml` starts a Release run on `main` whose `prebuild` job
compiles `homecore` and `hc-cli` and stores them for that commit (about
sixteen minutes). Wait for it, then tag: the tag run reuses that build and
only packs and publishes. Tag sooner and it compiles again, as it used to.

`gh workflow run release.yml --ref develop` builds the whole pipeline without
creating a Release, if you want to prove it before choosing a version.

**The version lives in two files and a test enforces it.** Bump
`homecore/Cargo.toml` *and* `info.version` in `docs/openapi.yaml`, then refresh
`Cargo.lock`. `the_spec_is_stamped_with_the_crate_version` fails otherwise —
which is the point: a published spec claiming to describe a version it does not
is worse than no spec.

**Run `just check` after the bump, not before.** A version bump is a change
like any other and the stamp test only sees it once it is made. Checking the
content and then bumping is how v0.1.66 shipped with a tag whose CI was red.

**Every release gets an entry in `homeCore-io.github.io/docs/release-notes.md`,
written as part of cutting it — not afterwards and not selectively.** That page
is the operator-facing history and the only place a person can learn what
changed without reading commits. A tag with no entry is a release nobody
outside this workspace can find out about: v0.1.64 and v0.1.65 shipped without
one, and neither was recoverable afterwards except by reading the log.

Write it for somebody running the house rather than somebody who wrote the
code — what they can now do that they could not, what they must change on
upgrade, and what is deliberately unchanged. A round containing nothing an
operator would notice still gets an entry saying exactly that: "internal only"
is information, and its absence is not.

---

## Config file reference (`homecore.toml`)

```toml
[server]
host = "0.0.0.0"
port = 8080

[broker]
host = "0.0.0.0"
port = 1883
tls_port = 8883
# cert_path = "/etc/homecore/broker.crt"
# key_path  = "/etc/homecore/broker.key"
# external_url = "mqtt://192.168.1.10:1883"  # use external broker instead

[location]
latitude  = 38.9072
longitude = -77.0369
timezone  = "America/New_York"

[auth]
jwt_private_key_path = "/etc/homecore/jwt.key"
jwt_public_key_path  = "/etc/homecore/jwt.pub"
token_expiry_hours   = 24

[storage]
state_db_path   = "/var/lib/homecore/state.redb"
history_db_path = "/var/lib/homecore/history.db"

[[mqtt.clients]]
id       = "internal.core"
password = "CHANGE_ME"
allow_pub = ["homecore/#"]
allow_sub = ["homecore/#"]
```

---

## Immediate next steps for Claude Code

Start here to get Phase 1 running:

1. `cargo new --workspace homecore && cd homecore`
2. Create all crate stubs: `cargo new --lib crates/hc-types`, etc.
3. Define shared types in `hc-types` first — everything else depends on them
4. Stand up `hc-broker` with a minimal `rumqttd` config that accepts connections
5. Write the integration test harness before implementing features — publish a message, assert it appears on the internal channel
6. Build `hc-state` with `redb` — the device registry is the most dependency-free crate and good to validate the storage approach early

**Key crates to add to Cargo.toml:**
```toml
tokio        = { version = "1", features = ["full"] }
rumqttd      = "0.19"
rumqttc      = "0.24"
axum         = { version = "0.7", features = ["ws"] }
redb         = "2"
rusqlite     = { version = "0.31", features = ["bundled"] }
rhai         = "1"
serde        = { version = "1", features = ["derive"] }
serde_json   = "1"
uuid         = { version = "1", features = ["v4", "serde"] }
chrono       = { version = "0.4", features = ["serde"] }
anyhow       = "1"
thiserror    = "1"
tracing      = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
jsonschema   = "0.18"
toml         = "0.8"
utoipa       = { version = "4", features = ["axum_extras"] }
```
