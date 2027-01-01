# homeCore — Developer Notes

Practical reference for building, testing, and iterating on the codebase.
Also covers rule engine design analysis, complex rule patterns, action type guides,
worked examples, native device types, and implementation notes.

---

## Running a dev session end-to-end

This is the standard workflow for spinning up the full system and interacting with it while you develop. You need **three terminal windows** open at the same time.

---

### Terminal 1 — the server

**Don't run plain `cargo run -p homecore` from this repo's root.** homeCore uses
the current working directory as its base, so from `core/` it loads
`config/homecore.toml`, which declares real plugins (`[[plugins]]` for YoLink,
Lutron, Sonos and Z-Wave) whose configs, when present under `plugins/*/config/`,
point at real hubs and cloud accounts. Develop against a throwaway home with a
config of its own:

```sh
mkdir -p /tmp/hc-dev/config
printf '[server]\nhost = "127.0.0.1"\nport = 8080\n\n[broker]\nhost = "127.0.0.1"\nport = 1883\n' \
  > /tmp/hc-dev/config/homecore.toml
cargo run -p homecore -- --home /tmp/hc-dev
```

The `[broker] host = "127.0.0.1"` line is not optional. With no config at all,
the broker binds `0.0.0.0`, and core refuses to start an embedded broker on a
non-loopback address with no `[[broker.clients]]` credentials (the startup
check in `hc-broker`; `HC_ALLOW_ANONYMOUS_REMOTE_BROKER=1` overrides it, which
you don't want here). Change the ports if another homeCore is already running
on this machine.

Core writes data to `/tmp/hc-dev/data/` and logs to `/tmp/hc-dev/logs/`.

On first run it creates any missing subdirectories and prints a temporary admin
password.  Watch for two things:

1. The startup banner with the generated admin password — copy it
2. `INFO homeCore API server starting addr="0.0.0.0:8080"` — server is ready

Leave this running. Server logs appear here as you interact with the API.

To restart after making code changes: press `Ctrl-C`, then run the same command again.
State persists across restarts unless you wipe the data directory (see "Resetting" below).

**Run from a specific installation directory:**

```sh
cd /opt/homecore
./bin/homecore
# or from anywhere:
HOMECORE_HOME=/opt/homecore /opt/homecore/bin/homecore
homecore --home /opt/homecore
```

**Throwaway state during development** (`HOMECORE_HOME` does what `--home`
does; either needs the config above):

```sh
HOMECORE_HOME=/tmp/hc-dev cargo run -p homecore
# or
cargo run -p homecore -- --home /tmp/hc-dev
```

**Another config file** (same base directory):

```sh
cargo run -p homecore -- --home /tmp/hc-dev --config /path/to/custom.toml
# or
HOMECORE_CONFIG=/path/to/custom.toml cargo run -p homecore -- --home /tmp/hc-dev
```

---

### Terminal 2: a plugin with a stand-in device

Start this after the server is up. The template plugin registers a light that
exists only in the plugin, so nothing real is touched:

```sh
cp plugins/hc-plugin-template/config/config.toml.example /tmp/hc-dev/template.toml
cargo run -p hc-plugin-template -- /tmp/hc-dev/template.toml
```

You should see it connect and register `template_light_1`. Leave it running.
Press `Ctrl-C` to stop it; its device goes offline. `plugins/hc-captest` is
the other plugin that needs no hardware: one capability action of each kind.

---

### Terminal 3 — your working terminal (API calls)

This is where you send commands and inspect state. First, log in and save your token:

```sh
TOKEN=$(curl -s -X POST http://localhost:8080/api/v1/auth/login \
  -H "Content-Type: application/json" \
  -d '{"username":"admin","password":"PASTE_PASSWORD_HERE"}' | jq -r .token)

# Confirm it worked
echo $TOKEN
```

Then use any of the curl commands from the sections below. The `$TOKEN` variable only lives in this terminal — if you open a new tab you'll need to re-run the login command.

**Tip:** save the password in a throwaway file so you don't have to copy it each session:

```sh
echo 'export HC_PASS="PASTE_PASSWORD_HERE"' > /tmp/hc-dev.env
```

Then each session just run:
```sh
source /tmp/hc-dev.env
TOKEN=$(curl -s -X POST http://localhost:8080/api/v1/auth/login \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"admin\",\"password\":\"$HC_PASS\"}" | jq -r .token)
```

---

### Optional: Terminal 4 — live event stream

In a fourth terminal, connect to the WebSocket to watch events in real time as you interact:

```sh
# Install once if needed
cargo install websocat

# Watch all events
source /tmp/hc-dev.env
TOKEN=$(curl -s -X POST http://localhost:8080/api/v1/auth/login \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"admin\",\"password\":\"$HC_PASS\"}" | jq -r .token)

websocat "ws://localhost:8080/api/v1/events/stream?token=$TOKEN"

# Watch only rule fires and scene activations
websocat "ws://localhost:8080/api/v1/events/stream?token=$TOKEN&type=rule_fired,scene_activated"

# Watch only events for one device
websocat "ws://localhost:8080/api/v1/events/stream?token=$TOKEN&device_id=zwave_23"
```

Every rule firing, device state change, and scene activation will print here immediately.
`MqttMessage` events (raw MQTT traffic) are suppressed by default — only actionable events appear.

See **Event stream reference** below for the full list of event types and their enriched fields.

---

### Typical dev loop

1. Make a code change in your editor
2. Press `Ctrl-C` in Terminal 1 to stop the server
3. `cargo run -p homecore -- --home /tmp/hc-dev` to recompile and restart (changed crates only recompile)
4. Re-login in Terminal 3 if your token expired (tokens survive server restarts if you kept the same `jwt_secret`)
5. Test the change with `curl` in Terminal 3
6. Check Terminal 1 logs for any errors or tracing output
7. Repeat

If you only changed a library crate and want to verify it compiles before restarting the server, run `cargo check --workspace` without stopping anything.

---

### Resetting to a clean state mid-session

```sh
# Stop the server (Ctrl-C in Terminal 1)
# Stop the plugin (Ctrl-C in Terminal 2)

# Wipe all state (device registry, rules, users, history)
rm -rf /tmp/hc-dev/data

# Restart: a new admin password will be printed
cargo run -p homecore -- --home /tmp/hc-dev
```

---

## Workspace layout (crate dependency order)

Understanding the dependency chain matters when you change a lower crate — everything above it needs a recompile.

```
crate            depends on (hc-* only)
hc-types         nothing; also hc-time, hc-notify, hc-web-admin
hc-auth          hc-types (JWT, passwords, users)
hc-broker        hc-types (embedded MQTT broker)
hc-mqtt-client   hc-types
hc-topic-map     hc-types
hc-influx        hc-types
hc-logging       hc-types, hc-time
hc-scripting     hc-types, hc-time (Rhai runtime)
hc-state         hc-types, hc-auth (redb registry, SQLite history)
hc-api-types     hc-auth
hc-config        hc-types, hc-influx, hc-logging, hc-notify
hc-core          hc-types, hc-time, hc-notify, hc-scripting, hc-state,
                 hc-topic-map, hc-mqtt-client (rules, scheduler, state bridge)
hc-api           hc-core and most of the above, plus hc-config,
                 hc-api-types, hc-web-admin (axum HTTP/WS server)
hc-cli           hc-auth, hc-api-types
homecore         the server binary: wires everything together

sdk/rust         (crate plugin-sdk-rs) hc-types, hc-logging, hc-time
plugins/hc-*     plugin-sdk-rs (every Rust plugin)
```

`cargo metadata --no-deps --format-version 1` gives the current list.

**Rule of thumb:** if you only change `hc-api`, only `hc-api` and `homecore` recompile. If you change `hc-types`, everything recompiles, the SDK and every plugin included.

## Current integration notes

- Device ids are `<instance>.<local id>` and their topics `homecore/devices/<instance>/<local id>/…`
  (`hc_types::device_id`; plan in `claude-notes/plans/plugin_identity.md`). Build ids with the SDK
  helpers. Core's own devices are `core.<local id>` (`core.mode_night`), a profile's
  `<profile instance>.<local id>`; an id without an instance is refused wherever a device id is
  required.
- A device's `state/partial` updates only the top-level attributes it carries. A `null` is
  stored as a null (the device can't read that value now; the key stays). To take names out
  of the stored state, a partial lists them in its envelope: `{"_hc": {"remove": ["old"]}}`
  (Rust SDK `removal_patch`). homeCore 0.3.6 and earlier removed the key on a null, as a JSON merge patch does.
- `hc-hue` compacts Hue sensor facets onto the primary motion device when possible. That now
  includes `grouped_motion` and `grouped_light_level`, so Hue eventstream updates for grouped
  motion sensors should patch the existing compacted sensor state instead of forcing a full
  bridge refresh.
- The live log WebSocket endpoint is only attached when `[logging.stream].enabled = true`.
  Clients should not assume `/api/v1/logs/stream` is always available.
- **Broker connections and the deny list (0.1.133).** `GET /api/v1/broker/connections`
  lists who is connected to the embedded broker (client id, login, peer address and
  port, since when), the last 200 closed connections with why, and the client ids
  being knocked off. It is built from rumqttd's log (`hc_broker::connections`):
  hc-logging keeps `rumqttd::server::broker=info` and `rumqttd::router::routing=info`
  at the global gate whatever the level, so don't filter those out with a reload
  either. `POST /api/v1/broker/deny` refuses logins by client id and/or address for
  a while (audited as `broker.deny_added`); it is checked at login, so a connection
  already up stays up until it next reconnects, it never refuses `internal.core`, it
  only works when the broker asks for logins, and a restart clears it.
- **Heartbeat after a device change, SDK 0.6.22** (py 0.5.21, js 0.4.20, .NET
  0.4.19). Besides the regular beat, a plugin sends one 2 s after the last
  change to its set of registered devices (5 s after the first of a burst at the
  latest), so `device_count` and the orphan check do not work from a count up to
  a minute old. Same message, same path; none once the plugin is stopping.
- **Stopping heartbeat, SDK 0.6.22** (py 0.5.21, js 0.4.20, .NET 0.4.19). A
  stopping plugin's last heartbeat carries `"stopping": true` and is sent
  first, before its devices' and its own `offline`. `PluginHeartbeat.stopping`
  (absent = false): the copy is dropped from `plugin_identity::Instances` at
  once (`leave`), and the beat does not refresh `last_heartbeat` or bring an
  offline plugin back. While another copy is within its window
  (`plugin_identity::Copies`, 10 s at most), the state bridge does not apply
  that plugin's device `offline`s and the registry keeps the plugin active at
  its `offline`. A lone copy, and a plain `offline` (older SDK, Last Will), are
  handled as before.
- **Plugin health, 0.1.133.** Heartbeats may carry `instance_id`, `pid`,
  `connects`, `replaced`, `dropped_commands` and `diagnostics`; core shows them on
  the plugin as `instance`. Two overlapping `instance_id`s are `duplicate_instance`
  (failing). A heartbeating plugin none of whose devices has been heard from in
  30 minutes (`[alerts] plugin_silent_after_mins`) while homeCore sent them commands
  is `silent` (degraded; failing at 3 commands). Restarts core makes for a
  knocked-off plugin show as `health.remediation` with whether the knock-offs stopped.

---

## Essential cargo commands

```sh
# Check the whole workspace compiles (no output binary — fastest feedback loop)
cargo check --workspace

# Check a single crate only
cargo check -p hc-core

# Build without running
cargo build --workspace

# Run the server against a throwaway home (debug: slower binary, faster compile)
cargo run -p homecore -- --home /tmp/hc-dev

# Run the server (release: faster binary, slow compile, use for perf testing)
cargo run -p homecore --release -- --home /tmp/hc-dev

# Run a plugin with no hardware behind it
cargo run -p hc-plugin-template -- /tmp/hc-dev/template.toml
```

---

## Running tests

```sh
# Run all tests in the workspace
cargo test --workspace

# Run tests for one crate only (fast — skips unrelated crates)
cargo test -p hc-auth
cargo test -p hc-core
cargo test -p hc-api
cargo test -p hc-topic-map
cargo test -p plugin-sdk-rs
cargo test -p hc-wled

# Run a specific test by name (partial match works)
cargo test -p hc-core repeat_until
cargo test -p hc-auth expired_token

# Run only unit tests (skip integration tests)
cargo test --lib -p hc-core

# Run only the integration test
cargo test -p homecore --test integration_test

# Show test output even when tests pass (useful for debugging)
cargo test -p hc-core -- --nocapture

# Run tests single-threaded (avoids port conflicts if tests bind sockets)
cargo test --workspace -- --test-threads=1
```

`cargo test --workspace` covers the server, every crate, the Rust SDK and
every Rust plugin.

---

## Iterating quickly on a single crate

When actively editing a crate, use `cargo check -p <crate>` in a loop rather than `cargo build`. It gives compiler errors in ~1–2s vs 10–30s for a full build.

If you have `cargo-watch` installed (`cargo install cargo-watch`), it re-checks on every file save:

```sh
# Re-check hc-core on every save
cargo watch -x "check -p hc-core"

# Re-run tests for hc-api on every save
cargo watch -x "test -p hc-api"
```

---

## Logging

homeCore uses `tracing` for structured logging throughout every crate. The logging system is config-driven — all settings live in `[logging]` sections of `homecore.toml`. Three independent outputs can run simultaneously, each with its own format and level filter.

### Outputs at a glance

| Output | Default | Use for |
|--------|---------|---------|
| **stderr** | enabled, pretty | Interactive development, systemd journal |
| **file** | disabled | Persistent logs, post-mortem analysis |
| **syslog** | disabled | Centralised log aggregation (Graylog, Loki, rsyslog, etc.) |

---

### Quick start — changing the log level

The fastest way during development is the `RUST_LOG` environment variable (takes precedence over config):

```sh
# Default: info and above from all crates
cargo run -p homecore -- --home /tmp/hc-dev

# Debug from the rule engine only, info everywhere else
RUST_LOG=info,hc_core=debug cargo run -p homecore -- --home /tmp/hc-dev

# Debug from multiple crates
RUST_LOG=info,hc_core=debug,hc_mqtt_client=debug cargo run -p homecore -- --home /tmp/hc-dev

# Everything (very noisy — includes MQTT frame-level and broker internals)
RUST_LOG=trace cargo run -p homecore -- --home /tmp/hc-dev

# Silence everything except errors
RUST_LOG=error cargo run -p homecore -- --home /tmp/hc-dev

# Rule engine internals specifically
RUST_LOG=info,hc_core::engine=debug,hc_core::executor=debug cargo run -p homecore -- --home /tmp/hc-dev
```

For a persistent change that survives restarts without setting env vars, use `[logging.targets]` in `homecore.toml` (see below).

---

### Full configuration reference

All logging config lives under the `[logging]` top-level section in `config/homecore.toml`.

#### `[logging]` — global defaults

```toml
[logging]
# Global default log level applied to all crates unless overridden.
# Values: error | warn | info | debug | trace
level = "info"

# Timestamp display mode for all log outputs (stderr, file, rules file, syslog).
# "local" — local system timezone with UTC offset  (default)
#           e.g. 2026-03-25T09:32:00.123-05:00
# "utc"   — UTC with Z suffix
#           e.g. 2026-03-25T14:32:00.123Z
time_display = "local"
```

Applies uniformly to every active output channel — there is no per-output timezone override.
Syslog RFC 3164 has no timezone field in its timestamp, so "local" vs "utc" controls only which
clock is read; the format stays `MMM DD HH:MM:SS`.

#### `[logging.targets]` — per-crate level overrides

```toml
[logging.targets]
# Keys are Rust target names (crate name with hyphens replaced by underscores).
# Values are log levels: error | warn | info | debug | trace
#
# These are equivalent to RUST_LOG directives but set permanently in config.
# RUST_LOG env var still works and takes highest precedence on top of these.

hc_core        = "debug"    # rule engine, scheduler, state bridge, action executor
hc_api         = "info"     # HTTP/WebSocket handlers
hc_auth        = "warn"     # JWT, password hashing
hc_state       = "info"     # redb device registry, SQLite history
hc_mqtt_client = "debug"    # MQTT connection, topic routing
hc_broker      = "warn"     # embedded rumqttd broker (very noisy at debug)
hc_topic_map   = "debug"    # ecosystem profile matching and transforms
hc_notify      = "info"     # email/Pushover notification channels
hc_scripting   = "warn"     # Rhai script execution

# Module-level granularity is also supported:
# hc_core__engine   = "debug"   # just the rule engine evaluation loop
# hc_core__executor = "debug"   # just the action executor
```

#### `[logging.stderr]` — console output

```toml
[logging.stderr]
# Whether to emit logs to stderr. Disable only if you want file/syslog exclusively.
enabled = true

# Output format.
# "pretty"  — human-readable, multi-line, coloured (default; best for dev)
# "compact" — single line per event, coloured
# "json"    — machine-readable JSON (one object per line)
format = "pretty"

# Emit ANSI colour codes.
# Set false when piping output to systemd journal, Docker logs, or any
# collector that doesn't strip escape codes.
ansi = true
```

#### `[logging.file]` — rolling log file

```toml
[logging.file]
# Enable rolling file output. Off by default.
enabled = false

# Directory where log files are written.
# Created automatically at startup if it doesn't exist.
dir = "/var/log/homecore"

# Log file name prefix.
# Active file:          <prefix>.log                   (always uncompressed)
# Time rotation:        <prefix>.<period>.log[.gz]
# Size rotation (same period): <prefix>.<period>.<N>.log[.gz]
# Period formats:  2026-03-27 (daily)  2026-03-27_14 (hourly)  2026-W13 (weekly)
# "never" strategy uses a full timestamp: 2026-03-27T142501
prefix = "homecore"

# When to rotate based on time — "whichever comes first" with max_size_mb.
# "daily"  — rotate at midnight (default)
# "hourly" — rotate at the top of each hour
# "weekly" — rotate on Monday at midnight
# "never"  — no time-based rotation; size-only (requires max_size_mb > 0)
rotation = "daily"

# Rotate when the active file exceeds this size (in MB).
# Combined with rotation as "time OR size, whichever comes first".
# Set to 0 to disable size-based rotation and rely on time only.
max_size_mb = 100

# Gzip-compress rotated files in a background thread immediately after rotation.
# The active log is always left uncompressed for easy tail/grep.
compress = true

# Output format for file logs.
# "json"    — recommended for files; structured, parseable by log aggregators
# "compact" — single line per event, no colour
# "pretty"  — human-readable, no colour
format = "json"
```

#### `[logging.syslog]` — remote syslog server

```toml
[logging.syslog]
# Enable remote syslog output. Off by default.
enabled = false

# Transport protocol.
# "udp" — fire-and-forget, no back-pressure, recommended for most setups
# "tcp" — reliable delivery; uses RFC 6587 octet-counting framing
transport = "udp"

# Remote syslog server address.
host = "192.168.1.100"
port = 514

# Syslog wire protocol.
# "rfc5424" — modern IETF syslog (default); structured data, app name, msgid
# "rfc3164" — classic BSD syslog; wider compatibility with older receivers
protocol = "rfc5424"

# Syslog facility to use. Controls how the remote server categorises messages.
# Names: kern | user | mail | daemon | auth | syslog | lpr | news |
#        uucp | cron | authpriv | ftp | local0 | local1 | ... | local7
facility = "daemon"

# Application name field in the syslog message.
app_name = "homecore"

# Level override for syslog only.
# Useful to send only warnings and above to the remote server while keeping
# debug-level output in the local file.
# If omitted, uses the global [logging].level.
level = "warn"
```

---

### Common configuration recipes

**Development — verbose rule engine, quiet broker:**
```toml
[logging]
level = "info"

[logging.targets]
hc_core        = "debug"
hc_mqtt_client = "debug"
hc_broker      = "warn"

[logging.stderr]
enabled = true
format  = "pretty"
ansi    = true
```

**Production — structured file + remote syslog warnings:**
```toml
[logging]
level = "info"

[logging.stderr]
enabled = false   # no console output when running as a systemd service

[logging.file]
enabled  = true
dir      = "/var/log/homecore"
rotation = "daily"
format   = "json"

[logging.syslog]
enabled   = true
transport = "udp"
host      = "192.168.1.50"
port      = 514
protocol  = "rfc5424"
facility  = "daemon"
level     = "warn"   # only warnings+ go to the remote server
```

**Systemd service — journal-friendly:**
```toml
[logging.stderr]
enabled = true
format  = "compact"
ansi    = false   # systemd journal doesn't need ANSI codes
```

**Log aggregator (Grafana Loki, Graylog, Datadog) via file:**
```toml
[logging.file]
enabled  = true
dir      = "/var/log/homecore"
format   = "json"   # JSON is required for structured field extraction
rotation = "hourly"
```

---

### Log target names (quick reference)

| Crate | Log target | Covers |
|-------|-----------|--------|
| `hc-core` | `hc_core` | Rule engine, scheduler, state bridge, action executor |
| `hc-api` | `hc_api` | HTTP handlers, WebSocket stream, auth middleware |
| `hc-auth` | `hc_auth` | JWT issuance/validation, password hashing |
| `hc-state` | `hc_state` | Device registry (redb), time-series history (SQLite) |
| `hc-mqtt-client` | `hc_mqtt_client` | MQTT connection, subscriptions, topic routing to event bus |
| `hc-broker` | `hc_broker` | Embedded rumqttd broker internals |
| `hc-topic-map` | `hc_topic_map` | Ecosystem profile matching, payload transforms |
| `hc-notify` | `hc_notify` | Email and Pushover notification channels |
| `hc-scripting` | `hc_scripting` | Rhai script execution |

Sub-module targets can be used for finer control, e.g.:

```toml
[logging.targets]
"hc_core::engine"   = "debug"   # rule evaluation loop only
"hc_core::executor" = "debug"   # action execution only
"hc_core::bridge"   = "debug"   # MQTT↔EventBus state bridge only
```

---

### Implementation notes

- **`RUST_LOG` always wins**: env var directives are appended last and override config values. Use it for one-off debugging without editing the TOML.
- **File writer is non-blocking**: log writes go to a background thread via a bounded channel. They never stall the tokio async executor even under heavy I/O.
- **Syslog is best-effort**: UDP drops silently if the server is unreachable; TCP blocks only if the kernel send buffer is full. For UDP (the default), log calls are effectively fire-and-forget.
- **All outputs are independent**: enabling syslog doesn't affect stderr or file output in any way. Each has its own filter and format.
- **Zero changes to application code**: all crates use `tracing::info!()`, `debug!()`, etc. unchanged. The subscriber config in `hc-logging` handles where those events go.

---

## Device list pagination (`GET /devices`)

All list endpoints that can grow large support optional pagination via `?limit=` and `?offset=`.
The response always includes an `X-Total-Count` header with the total item count before pagination.

```sh
# First page of 50 devices
curl -s "http://localhost:8080/api/v1/devices?limit=50&offset=0" \
  -H "Authorization: Bearer $TOKEN" | jq length
# X-Total-Count: 142  ← total in DB regardless of limit/offset

# Second page
curl -s "http://localhost:8080/api/v1/devices?limit=50&offset=50" \
  -H "Authorization: Bearer $TOKEN"

# Omit limit/offset to get all (backwards compatible)
curl -s "http://localhost:8080/api/v1/devices" \
  -H "Authorization: Bearer $TOKEN"
```

Same parameters work on `GET /automations`. For automations, `X-Total-Count` reflects the
post-filter total (after `?tag=`, `?trigger=`, `?stale=` etc. are applied):

```sh
# All door-alert rules, paginated
curl -s "http://localhost:8080/api/v1/automations?tag=door-alerts&limit=10&offset=0" \
  -H "Authorization: Bearer $TOKEN"
# X-Total-Count: 5  ← total door-alert rules
```

---

## Device bulk operations (`PATCH /devices`, `DELETE /devices`)

### Bulk area assignment

Assign the same area to multiple devices in one call:

```sh
curl -s -X PATCH http://localhost:8080/api/v1/devices \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"ids": ["yolink_door_01", "yolink_door_02", "zwave_23"], "area": "garage"}' | jq
# { "updated": 3, "not_found": [] }

# Clear area (set to null)
curl -s -X PATCH http://localhost:8080/api/v1/devices \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"ids": ["old_device_01"], "area": null}' | jq
```

Response fields:
- `updated` — count of devices successfully updated
- `not_found` — IDs that didn't exist in the device registry

### Bulk delete

Delete multiple devices with a single call. Each deletion cascades the same way as
`DELETE /devices/{id}` — rule file references are replaced with `DELETED:` placeholders
and affected rules are disabled:

```sh
curl -s -X DELETE http://localhost:8080/api/v1/devices \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"ids": ["old_sensor_01", "old_sensor_02"]}' | jq
# {
#   "deleted": 2,
#   "not_found": [],
#   "affected_rules": ["Morning lights", "Away mode check"]
# }
```

Response fields:
- `deleted` — count of devices removed from the registry
- `not_found` — IDs that didn't exist
- `affected_rules` — de-duplicated list of rule names that had references nullified

---

## Device history API (`GET /devices/{id}/history`)

Returns time-series state change records for a device, stored in `data/history.db`.

### Query parameters

| Parameter | Type | Default | Description |
|---|---|---|---|
| `from` | ISO-8601 UTC | 24 hours ago | Start of window (inclusive) |
| `to` | ISO-8601 UTC | now | End of window (inclusive) |
| `attribute` | string | — | Filter to a single attribute name |
| `limit` | integer | 500 | Max entries returned (capped at 5 000) |

### Examples

```sh
# Last 24 hours, all attributes (default)
curl -s "http://localhost:8080/api/v1/devices/DEVICE_ID/history" \
  -H "Authorization: Bearer $TOKEN" | jq

# Last 7 days
curl -s "http://localhost:8080/api/v1/devices/DEVICE_ID/history?from=$(date -u -d '7 days ago' +%Y-%m-%dT%H:%M:%SZ)&to=$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  -H "Authorization: Bearer $TOKEN" | jq

# Specific attribute only (e.g. just the on/off history)
curl -s "http://localhost:8080/api/v1/devices/DEVICE_ID/history?attribute=on" \
  -H "Authorization: Bearer $TOKEN" | jq

# Specific attribute, last 48 hours, up to 2000 entries
curl -s "http://localhost:8080/api/v1/devices/DEVICE_ID/history?attribute=humidity&limit=2000&from=$(date -u -d '48 hours ago' +%Y-%m-%dT%H:%M:%SZ)" \
  -H "Authorization: Bearer $TOKEN" | jq
```

### Response shape

```json
[
  { "attribute": "on",    "value": true,  "recorded_at": "2026-03-24T07:05:00Z" },
  { "attribute": "on",    "value": false, "recorded_at": "2026-03-24T06:12:00Z" },
  { "attribute": "power_w", "value": 12.4, "recorded_at": "2026-03-24T06:12:00Z" }
]
```

Results are ordered newest-first. Every attribute change is a separate row.

### Notes

- History is appended on every `DeviceStateChanged` event; each changed attribute gets its own row.
- The `from`/`to` window uses `recorded_at` (UTC). Pass RFC-3339 format: `2026-03-24T00:00:00Z`.
- Use `?attribute=on` to plot a single boolean or numeric sensor without noise from other attributes.
- The 5 000 row cap prevents accidental large transfers; use a narrower time window if you need more.

---

## State database — resetting between runs

The server writes two databases under `data/` in the base directory (current
working directory by default):

- `data/state.redb` — device registry, rules, users, scenes, areas
- `data/history.db` — SQLite time-series history

To start completely fresh (wipes all stored data including the admin account):

```sh
rm -rf data/
```

The server recreates the directory and both files on next start, and prints a new admin password.

To wipe only one:
```sh
rm data/state.redb   # clears devices, rules, users; keeps history
rm data/history.db   # clears time-series only
```

The integration test creates and deletes its own temp files at `/tmp/hc-test-{port}.redb` and `/tmp/hc-test-{port}.db` automatically. If a test crashes mid-run, clean them up with:

```sh
rm -f /tmp/hc-test-*.redb /tmp/hc-test-*.db
```

---

## Token management during manual testing

The login token stored in `$TOKEN` only lives in your terminal session. When you open a new terminal or the variable expires, re-run:

```sh
TOKEN=$(curl -s -X POST http://localhost:8080/api/v1/auth/login \
  -H "Content-Type: application/json" \
  -d '{"username":"admin","password":"YOUR_PASSWORD"}' | jq -r .token)
```

To avoid re-typing the password, store it in a local env file (don't commit this):

```sh
# .env.dev (add to .gitignore)
export HC_ADMIN_PASS="AbCdEfGh12345678"
```

Then:
```sh
source .env.dev
TOKEN=$(curl -s -X POST http://localhost:8080/api/v1/auth/login \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"admin\",\"password\":\"$HC_ADMIN_PASS\"}" | jq -r .token)
```

---

## Scope-based access control

Every protected API route enforces a scope before the handler body runs.  The scope check is a zero-cost Axum extractor: if the JWT lacks the required scope the request is rejected with HTTP 403 before any database or MQTT work happens.

### Roles and their scopes

| Role       | Scopes granted |
|------------|----------------|
| `Admin`    | All scopes including `users:write`, `plugins:write` |
| `User`     | All read + write scopes except `users:write`, `plugins:write`, `areas:write` |
| `ReadOnly` | All `*:read` scopes only |

### Scope → endpoint mapping

| Scope               | Endpoints |
|---------------------|-----------|
| `devices:read`      | `GET /devices`, `GET /devices/{id}`, `GET /devices/{id}/history`, `GET /events`, `GET /devices/{id}/uses` (with `automations:read`) |
| `devices:write`     | `PATCH /devices/{id}/state`, `POST /devices/{id}/replace-with` and its `/preview` (with `automations:write` and `scenes:write`) |
| `automations:read`  | `GET /automations`, `GET /automations/{id}`, `POST /automations/{id}/test`, `GET /automations/export`, `GET /automations/groups`, `GET /automations/groups/{id}`, `GET /automations/{id}/history` |
| `automations:write` | `POST /automations`, `PUT /automations/{id}`, `PATCH /automations/{id}`, `PATCH /automations`, `DELETE /automations/{id}`, `POST /automations/import`, `POST /automations/{id}/clone`, `POST /automations/groups`, `PATCH /automations/groups/{id}`, `DELETE /automations/groups/{id}`, `POST /automations/groups/{id}/enable`, `POST /automations/groups/{id}/disable` |
| `areas:read`        | `GET /areas` |
| `areas:write`       | `POST /areas`, `PUT /areas/{id}/devices` |
| `scenes:read`       | `GET /scenes` |
| `scenes:write`      | `POST /scenes`, `POST /scenes/{id}/activate` |
| `plugins:read`      | `GET /plugins` |
| `plugins:write`     | `DELETE /plugins/{id}` |

Public routes (`/health`, `/auth/login`, `/webhooks/{path}`, `/events/stream`) require no token.

### How it works in code

`auth_middleware.rs` defines a `scope_extractor!` macro that generates a typed guard for each scope.  Adding the guard as a handler parameter is all that's needed:

```rust
// Requires "devices:read" — 403 if the token lacks this scope
pub async fn list_devices(State(s): State<AppState>, _: DevicesRead) -> impl IntoResponse {
    // ...
}
```

The `require_auth` middleware runs first (validates the JWT, injects `Claims` into extensions).  The scope extractor runs next (reads claims from extensions, checks the scope).

### Creating users for different roles (curl)

```sh
# Create a read-only reporting user
curl -s -X POST http://localhost:8080/api/v1/auth/users \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"username":"dashboard","password":"secret","role":"ReadOnly"}' | jq

# Create an automation-managing user (User role — can read/write automations but not manage users)
curl -s -X POST http://localhost:8080/api/v1/auth/users \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"username":"automation-mgr","password":"secret","role":"User"}' | jq
```

### Testing scope enforcement

```sh
# Get a ReadOnly token
RO_TOKEN=$(curl -s -X POST http://localhost:8080/api/v1/auth/login \
  -H "Content-Type: application/json" \
  -d '{"username":"dashboard","password":"secret"}' | jq -r .token)

# This succeeds (devices:read is granted to ReadOnly)
curl -s -H "Authorization: Bearer $RO_TOKEN" http://localhost:8080/api/v1/devices | jq

# This returns 403 (devices:write not granted to ReadOnly)
curl -s -X PATCH http://localhost:8080/api/v1/devices/light.living_room/state \
  -H "Authorization: Bearer $RO_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"on":true}'
# → {"error":"scope 'devices:write' required"}
```

---

## Broker authentication and TLS

The embedded MQTT broker (rumqttd) supports password authentication and TLS.
Both are opt-in and configured entirely in `config/homecore.toml`.

---

### Password authentication

When one or more `[[broker.clients]]` entries are present the broker switches
from open-access to credential-required mode.  Every MQTT client — including
the internal homeCore core process and every plugin — must authenticate with
`username = client_id` and the matching password.

#### Minimal authenticated setup

```toml
# config/homecore.toml

[broker]
host = "0.0.0.0"
port = 1883

# Internal core client — always required when auth is enabled.
[[broker.clients]]
id       = "internal.core"
password = "a-strong-random-password"
allow_pub = ["homecore/#"]
allow_sub = ["homecore/#"]

# One entry per plugin.
[[broker.clients]]
id       = "plugin.zigbee"
password = "zigbee-plugin-password"
allow_pub = ["homecore/devices/zigbee/+/state", "homecore/plugins/zigbee/+"]
allow_sub = ["homecore/devices/zigbee/+/cmd"]

[[broker.clients]]
id       = "plugin.wled"
password = "wled-plugin-password"
allow_pub = ["homecore/devices/+/state", "homecore/plugins/wled/+"]
allow_sub = ["homecore/devices/+/cmd"]
```

The `allow_pub` / `allow_sub` fields of a `[[broker.clients]]` entry are
**not** checked by the embedded broker; they are exported to Mosquitto's ACL
file. Plugins homeCore installs don't need an entry at all, and their topics
**are** checked on both brokers, per plugin (its branch
`homecore/devices/<instance>/…`), never per device: see "MQTT ACL model" in
`CLAUDE.md`, `hc_api::topic_access` and `hc_api::mosquitto_logins`.

#### Plugin config when auth is enabled

In the plugin's own config file set the password:

```toml
[homecore]
plugin_id   = "plugin.wled"
broker_host = "127.0.0.1"
broker_port = 1883
password    = "wled-plugin-password"   # must match [[broker.clients]] entry
```

For the Rust plugin SDK:
```rust
PluginConfig {
    plugin_id:   "plugin.wled".into(),
    broker_host: "127.0.0.1".into(),
    broker_port: 1883,
    password:    "wled-plugin-password".into(),
}
```

#### What happens when auth is disabled (no `[[broker.clients]]`)

If `clients` is empty the broker allows any client to connect without
credentials — suitable for local development and trusted networks.  This
is the default.

---

### TLS

Set `tls_port`, `cert_path`, and `key_path` to open a second listener that
requires TLS.  The plain-text port remains open alongside it.

```toml
[broker]
host      = "0.0.0.0"
port      = 1883       # plain-text (keep for local plugins on localhost)
tls_port  = 8883       # TLS (use for remote plugins or across untrusted networks)
cert_path = "/etc/homecore/broker.crt"
key_path  = "/etc/homecore/broker.key"
```

If the certificate or key file does not exist at startup the TLS listener is
skipped with a warning and only the plain-text port is opened.

#### Generating a self-signed certificate (development)

```sh
openssl req -x509 -newkey rsa:4096 \
  -keyout /etc/homecore/broker.key \
  -out    /etc/homecore/broker.crt \
  -days   3650 \
  -nodes \
  -subj   "/CN=homecore-broker"
```

For a named host (so clients can verify the hostname):
```sh
openssl req -x509 -newkey rsa:4096 \
  -keyout broker.key \
  -out    broker.crt \
  -days   365 -nodes \
  -subj   "/CN=homecore.local" \
  -addext "subjectAltName=DNS:homecore.local,IP:192.168.1.10"
```

#### Production: Let's Encrypt / ACME

Use `certbot` or `acme.sh` to obtain a signed certificate:
```sh
certbot certonly --standalone -d homecore.yourdomain.com
# cert:  /etc/letsencrypt/live/homecore.yourdomain.com/fullchain.pem
# key:   /etc/letsencrypt/live/homecore.yourdomain.com/privkey.pem
```

Then set in config:
```toml
cert_path = "/etc/letsencrypt/live/homecore.yourdomain.com/fullchain.pem"
key_path  = "/etc/letsencrypt/live/homecore.yourdomain.com/privkey.pem"
```

#### Combined auth + TLS example

```toml
[broker]
host      = "0.0.0.0"
port      = 1883
tls_port  = 8883
cert_path = "/etc/homecore/broker.crt"
key_path  = "/etc/homecore/broker.key"

[[broker.clients]]
id       = "internal.core"
password = "strong-internal-password"
allow_pub = ["homecore/#"]
allow_sub = ["homecore/#"]

[[broker.clients]]
id       = "plugin.zigbee"
password = "zigbee-secret"
allow_pub = ["homecore/devices/zigbee/+/state", "homecore/plugins/zigbee/+"]
allow_sub = ["homecore/devices/zigbee/+/cmd"]
```

---

### Topic ACL limitation

The embedded broker (vendored rumqttd) checks every publish, subscription and
will of a login homeCore makes (plugins, runtimes, device logins) through
`hc_api::topic_access` once it asks for logins; it does **not** check
`[[broker.clients]]` entries (`internal.core`, scripts), which may use any
topic.

The `allow_pub` / `allow_sub` fields serve two purposes:
1. Self-documenting config — makes the intended access pattern clear
2. Convertible to an external broker config (Mosquitto) that _does_
   enforce topic ACL when strict isolation is required

For strict topic ACL in a production deployment, generate a Mosquitto
configuration from your `homecore.toml` and run homeCore against it:
```bash
hc-cli broker generate-mosquitto-config \
  --config /etc/homecore/homecore.toml \
  --out-dir ./mosquitto-config
```

Then set:
```toml
[broker]
external_url = "mqtt://mosquitto-host:1883"
```

A runnable compose file lives at `docker/docker-compose.external-broker.yml`.
Full design and rollout plan: <https://homecore.io/docs/administration/broker>.

---

## Broken rules and device deletion cascading

### Broken rule files

homeCore never fails to start because of a broken rule file.  If a `.toml` file
in `rules/` fails to parse, the loader creates a disabled **stub rule** in its
place:

- `enabled: false`
- `error: "parse error: ..."` — the full parse error message
- `name: "{filename} [BROKEN]"`
- Stable UUID derived from the file path (same across reloads)
- `trigger: ManualTrigger` — the stub can never fire

The broken stub appears in `GET /automations` so you can see what failed.
Fix the TOML file and save — the hot-reload watcher replaces the stub with the
corrected rule within 200 ms.

Duplicate IDs across rule files follow the same pattern: the second occurrence
is stubbed with `error: "duplicate rule ID ..."` and a fresh random UUID.

```sh
# Find all broken/errored rules
curl -s http://localhost:8080/api/v1/automations -H "Authorization: Bearer $TOKEN" \
  | jq '[.[] | select(.error != null) | {name, error, enabled}]'
```

### Device deletion cascading

When you delete a device (`DELETE /api/v1/devices/{id}`), homeCore automatically
scans all rule files and patches any rules that reference that device:

1. Every `device_id` occurrence in triggers, conditions, and actions is replaced
   with `"DELETED:{original_id}"`.
2. The rule is set to `enabled: false`.
3. `error: "references deleted device: {id}"` is written into the rule file.
4. The patched file is written back to disk (hot-reload picks it up immediately).

The response is `200 OK` with a summary:

```json
{ "deleted": true, "affected_rules": ["wled_deck_off_at_sunrise", "porch_light_on"] }
```

If no rules referenced the device, `affected_rules` is an empty array and the
behavior is unchanged from before.

**To re-enable a rule after replacing a deleted device:** point everything the
device left behind at the new one with `POST /devices/{old_id}/replace-with`
(below), or only the rules with `POST /automations/repoint`.

Since 0.3.28 the delete also cleans the other places that named the device,
reported in the answer's `cleaned` (`hc_api::device_replace::clean_up_removed`):

| Place | What happens |
|---|---|
| Scene | Loses its entry for the device (`left_empty` when it set nothing else). |
| Alert rule | Loses the device. One that watched only it keeps `DELETED:{id}`, is turned off, and says why in its new `error` field (`turned_off`). |
| Alert ignore | Removed. |
| Helper group | Loses the member; with none left it reads off (`left_empty`). |
| Helper threshold | `source_device_id` becomes `DELETED:{id}`; it keeps its last state. |
| Rotation | Left alone; `replace-with` moves it. |

This runs for `DELETE /devices/{id}` and the bulk `DELETE /devices` (there
`cleaned` is keyed by device id). It does **not** run when a plugin
unregisters a device or is uninstalled: those devices can come back, and a
scene cannot get its entry back. Automations are still turned off on every
kind of removal, as before.

```sh
# List rules disabled due to deleted devices
curl -s http://localhost:8080/api/v1/automations -H "Authorization: Bearer $TOKEN" \
  | jq '[.[] | select(.error | strings | startswith("references deleted")) | {name, error}]'
```

---

## What uses a device, and using another in its place

Code: `hc_core::device_uses` (finding and rewriting, pure) and
`hc_api::device_replace` (stores, events, audit). Contract: `openapi.yaml`.

```sh
# Every place that names it (also works for an id that is gone)
curl -s $API/devices/yolink.door1/uses -H "Authorization: Bearer $TOKEN" | jq

# What using zigbee.door2 instead would change; changes nothing
curl -s -X POST $API/devices/yolink.door1/replace-with/preview \
  -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"to":"zigbee.door2","take_name":true,"take_room":true}' | jq

# Do it
curl -s -X POST $API/devices/yolink.door1/replace-with \
  -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"to":"zigbee.door2","take_name":true,"take_room":true}' | jq
```

- **Where a device is named.** Automations (the resolver's field list,
  `rule_resolver::visit_device_refs_mut`, plus modes), scenes (`states`
  keys), alert rules (`device_ids`, `mode`), alert ignores (`device_id`),
  helper groups (`member_ids`, by id or canonical name) and thresholds
  (`source_device_id`), rotations (`device_id`). A new place that names a
  device belongs in `device_uses::uses_of`, a `replace_in_*` and a
  `remove_from_*`.
- **Never rewritten:** Rhai scripts and expressions, MQTT topics, other
  text. `device_uses::mentions` finds the exact id in them (in a topic also
  as `instance/local_id`) and they are listed as `by_hand`.
- **Plugins' own settings** (0.3.29, `hc_api::plugin_references`). homeCore
  never reads them. A plugin that keeps other plugins' device ids declares
  two actions by well-known ids, `device_references` and
  `replace_device_reference`, and core asks over the management channel:
  every running plugin whose last manifest declares them, all at once, under
  one time limit (3 s to list, 5 s for a dry run, 10 s to replace). Nothing
  in core or the app names a plugin. The answers are `plugins` on `uses`,
  the preview, the result and both deletes; `count` stays core's own places
  (the app's `/ui/devices/replaced` waits for `count == 0`), with
  `plugin_count` beside it.
  - A plugin that is not `active`, answers with an error or is too slow is
    `asked: false` with a `reason`, and on a replacement also an entry in
    `failed` (`step: plugin`). It never stops the rest. Core keeps a stopped
    plugin's last manifest only in memory, so one that has not run since
    core started is not known and not listed.
  - The plugin step runs last, with the new device as it then is
    (`describe_device`: the device JSON plus `schema`), so a plugin judges
    it after `take_name` and `take_room`.
  - Permissions: the replace action is sent only when the caller passes
    `plugin_access::may_run` for the role the plugin declared. Otherwise the
    places are only listed, as `not_allowed`. Listing is not gated by the
    plugin's role: whoever may read a device's uses sees them.
  - Deleting asks before the device goes and changes nothing in a plugin.
  - A switch a plugin sets `on` of, that is on, is turned off before a
    person's delete (`delete_safely`): single, bulk and helper deletes.
    The delete holds the device on the publish handle
    (`PublishHandle::hold`, counted, so two deletes of one device keep it
    shut until both end), and `publish_command`, `publish` and
    `publish_json` refuse a held device's `cmd` topic with `DeviceLeaving`:
    every command leaves through them, so the API (409), a rule or script
    step (fails, reason in its history), a scene (`not_sent`) and a
    rotation (409, left where it was) cannot turn it back on between the
    off and the delete. Only `publish_command_held`, the delete's own off,
    gets through. An ordinary command pays one atomic load
    (`PublishHandle::leaving`). Not covered: another broker client writing
    the `cmd` topic itself, and a publish step to a profile device's native
    topic. Off must be reported within 5 s and hold 400 ms. Unconfirmed is
    409 `may_still_be_on` unless `may_stay_on`; a bulk delete keeps those
    and deletes the rest. Only `on` is commanded. A plugin not asked does
    not hold a delete up. Audit: `device.turned_off_for_delete`.
  - Which plugins declare the contract is kept in
    `plugin_device_references.json` beside the state db
    (`plugin_references::Remembered`), so a plugin that has not run since
    homeCore started is named as not asked. Dropped on uninstall.
  - A replacement's own dry run and its real run ask each plugin once: one
    that did not answer the dry run is not waited for again. The app's
    follow-up asks `uses?plugins=false`.
  - `DELETE /modes/{id}` answers 200 with `plugins` when a plugin's
    settings follow the mode, else 204 as before.
  - The two actions are left out of the manifest served to clients
    (`plugin_references::hide_from_clients`, on `GET /plugins`,
    `/plugins/{id}`, `/plugins/{id}/capabilities`, and `plugin_capabilities`
    events on the stream and in the event log), so no page, terminal
    or assistant offers them to a person. Core's own record keeps them.
  - Plugins that implement it: hc-thermostat (sensors and switch),
    hc-matter (bridge: shared devices), hc-espresense (the mode a time of
    day follows). Tests answer as a plugin through
    `ManagementRpc::answered_by`.
- **Compatibility** comes from what is used, not from device types:
  `device_uses::needs_of` reads automations with the vocabulary check's own
  walk (`vocabulary_check::walk_touches` / `asked`), plus scenes, rotations,
  alert rules and helpers, and `compatibility` looks each need up on the new
  device. `missing` and `read_only` block until `accept_missing`, except
  a command the old device's own schema did not take either (a scene that
  sets a sensor's `open`): listed with `blocks: false`.
- **The room.** With `take_room` the new device takes the old one's room
  and the old one leaves it, when a person put it there (`area_override`).
  A room the plugin reports (`area`) cannot be overridden to "none", so the
  old device stays in it. An old device in no room gives none, which is
  also what a second call finds.
- **No transaction.** Rules are files, the rest are separate tables. The
  handler runs steps in a fixed order (automations first, to ids, names
  last), each moving only what still names the old device, so a failed step
  is reported in `failed` and the same request finishes it. The name step
  is three writes ordered so canonical names never collide;
  `device_uses::taken_names` works from the devices as they are, so it too
  can be run again.
- **One way.** No two-way exchange, no undo, history stays with the old
  device, attributes are not renamed.
- `POST /automations/repoint` is unchanged (rules and rotations only);
  hc-tui uses it.
- Audit: `device.replaced` about the old device, written by the handler (not
  the route layer) with the whole change list.

---

## Orphaned devices (`GET /devices/orphaned`)

An **orphaned** device is one homeCore still holds a registration and retained
state for, but whose owning plugin no longer manages it — a Hue grouped light
after `publish_grouped_lights` is turned off, say, or an Ecowitt sensor the
plugin stopped publishing.

This is nastier than a deleted device, because **nothing fails**:

- Plugins subscribe to command topics **per-device** (the device's `cmd`, `homecore/devices/<instance>/<local id>/cmd`),
  only for devices they registered. There is no wildcard subscription. So a
  command published for an orphan has **no subscriber** and the broker drops it.
  The plugin never sees it; no error is raised anywhere; the rule engine still
  records the action as `fired: success`.
- Its state is **frozen** at whatever it last was — forever — and rule conditions
  keep reading that frozen value as truth.

The two combine into a silent deadlock. A toggle pair built on a frozen
attribute wedges permanently:

```
Btn1 "On"  — condition: light.on == false  → turn on    ← can NEVER pass
Btn1 "Off" — condition: light.on == true   → turn off   ← ALWAYS passes
```

If the orphan's `on` is frozen `true`, the "On" rule can never fire and the
"Off" rule fires on every press — while its command evaporates at the broker.
The button appears dead, and every layer reports success. One such keypad ran
this way from May to July: `GET /automations/{id}/history` showed the "On" rule
`condition_failed` **9 times out of 9**, never once firing.

### Finding them

```sh
curl -s http://localhost:8080/api/v1/devices/orphaned -H "Authorization: Bearer $TOKEN" | jq
```

Detection is a **count comparison, not a staleness threshold**. Every
management-capable plugin self-reports `device_count`; if core holds more
devices for that plugin than the plugin claims, the difference is exactly the
orphan count.

Thresholding on `last_seen` age is the obvious approach and it is **wrong**:
plugins that publish only on change leave healthy devices cold for months (a
wall switch nobody flips is not orphaned), so an age rule fires on precisely
the quiet devices operators care least about, and the noise gets it ignored.

Identifying *which* devices are orphaned is necessarily heuristic — plugins
report a count, not an id list — so the `orphan_count` least-recently-seen
devices come back as `suspects`. In practice orphans sit months behind their
siblings and the ranking is unambiguous.

The same check by hand, useful when the endpoint isn't deployed yet:

```sh
# per plugin: what it claims vs what core holds
paste <(curl -s .../plugins  | jq -r '.[] | "\(.plugin_id)\t\(.device_count)"') \
      <(curl -s .../devices  | jq -r 'group_by(.plugin_id)[] | "\(.[0].plugin_id)\t\(length)"')
```

### Why `reconcile_devices` does not clean them up

The SDK's cross-restart reconcile computes `stale = known − live`, where `known`
comes from its persisted `.published-device-ids.json` (a sibling of the plugin's
`config.toml`). Devices registered **before that persistence mechanism existed**
were never written to that file, so `known == live` and the stale set is empty.

Such devices are **structurally invisible** to reconcile — the "cleanup stale
devices" plugin action will never remove them, and logs nothing when it doesn't.
The only fix is an explicit `DELETE /devices/{id}`.

Check `affected_rules` in the delete response before assuming it was harmless;
an empty list means no automation referenced the orphan.

---

## Working with rules during development

Rules are the core of homeCore — they define what happens when a device changes state, a webhook fires, or a time trigger fires. Rules are pure JSON data: you create, inspect, and modify them through the API while the server is running. No code changes or restarts needed.

---

### How rules work (the data model)

Every rule has three parts:

```
trigger    — what event causes the rule to be evaluated
conditions — optional checks that must ALL be true (AND logic) — can be empty []
actions    — what to do, run in sequence by default
```

The complete flow when a rule fires:

```
A plugin publishes a device's state to MQTT
  → hc-mqtt-client picks it up, emits DeviceStateChanged on the internal event bus
  → RuleEngine checks every enabled rule's trigger against the event
  → Matching rules sorted by priority (highest first)
  → For each match: evaluate conditions (reads device state from DB, checks time, runs scripts)
  → If all conditions pass: execute actions (MQTT publish, HTTP call, delay, etc.)
  → RuleFired event emitted onto the bus → appears in GET /events and WS stream
```

Key source files:
- **Types** (the data model): `crates/hc-types/src/rule.rs`
- **Trigger matching**: `crates/hc-core/src/engine.rs` — `trigger_matches()`
- **Condition evaluation**: `crates/hc-core/src/engine.rs` — `evaluate_one()`
- **Action execution**: `crates/hc-core/src/executor.rs` — `run_single_action()`
- **Storage**: `crates/hc-state/src/rule_store.rs` (redb)

Rules are loaded from redb on startup and held in an `Arc<RwLock<Vec<Rule>>>`. The API writes to both redb and the live handle simultaneously — rules take effect immediately with no restart.

---

### Display current rules

```sh
# List all rules (id, name, enabled, priority, trigger summary)
curl -s http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" | jq

# Get one rule in full detail (replace RULE_ID)
curl -s http://localhost:8080/api/v1/automations/RULE_ID \
  -H "Authorization: Bearer $TOKEN" | jq

# Show only enabled rules
curl -s http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" | jq '[.[] | select(.enabled == true)]'

# Show rule names and IDs only (compact view)
curl -s http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" | jq '[.[] | {id, name, enabled, priority}]'
```

---

### Add a rule

`POST /api/v1/automations` — the server assigns the `id`. The response contains the full rule including the generated UUID.

```sh
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "My rule",
    "enabled": true,
    "priority": 10,
    "trigger": { ... },
    "conditions": [],
    "actions": [ ... ]
  }' | jq
```

Save the returned `id` — you need it to update or delete the rule:

```sh
RULE_ID=$(curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{ ... }' | jq -r .id)

echo $RULE_ID
```

---

### Update a rule

**Full replace** (`PUT`) — replaces the entire rule. You must include all fields.

```sh
curl -s -X PUT http://localhost:8080/api/v1/automations/RULE_ID \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Updated name",
    "enabled": true,
    "priority": 20,
    "trigger": { ... },
    "conditions": [],
    "actions": [ ... ]
  }' | jq
```

**Partial update** (`PATCH`) — change only `enabled` and/or `priority`.

```sh
# Disable a rule
curl -s -X PATCH http://localhost:8080/api/v1/automations/RULE_ID \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": false}'

# Re-enable and raise priority
curl -s -X PATCH http://localhost:8080/api/v1/automations/RULE_ID \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": true, "priority": 99}'
```

---

### Delete a rule

```sh
curl -s -X DELETE http://localhost:8080/api/v1/automations/RULE_ID \
  -H "Authorization: Bearer $TOKEN"
```

---

### Dry-run a rule (test without executing)

Evaluates the trigger and conditions and returns what actions *would* fire — nothing is actually executed. Useful when writing a new rule to confirm the logic is correct before enabling it.

```sh
curl -s -X POST http://localhost:8080/api/v1/automations/RULE_ID/test \
  -H "Authorization: Bearer $TOKEN" | jq
```

Response includes per-condition detail: `actual`, `expected`, `elapsed_ms`, and a human-readable `reason` on failure.

---

### Rule fire history (`GET /automations/{id}/history`)

The engine records the last **20 evaluations** for every rule in an in-memory ring buffer — regardless of whether the rule fired or conditions blocked it. This is the fastest way to debug why a rule "isn't firing."

```sh
curl -s http://localhost:8080/api/v1/automations/RULE_ID/history \
  -H "Authorization: Bearer $TOKEN" | jq
```

Each entry is a full step-by-step execution trace:

| Field | Description |
|---|---|
| `timestamp` | When the evaluation attempt occurred |
| `trigger_type` | Trigger variant that matched (e.g. `DeviceStateChanged`) |
| `trigger_context` | `device_id`, `attribute`, `value`, `prev_value` from the triggering event |
| `outcome` | Overall result — see outcome types below |
| `conditions[]` | Per-condition results in evaluation order (stops at first failure) |
| `actions[]` | Per-action results for top-level actions (only present when `outcome.type = "fired"`) |
| `eval_ms` | Milliseconds spent evaluating conditions |

**Outcome types** (`outcome.type`):

| Type | Meaning |
|---|---|
| `fired` | All conditions passed, actions dispatched |
| `condition_failed` | A condition blocked execution; `at_index` and `reason` identify which |
| `cooldown` | Rule fired too recently; `remaining_secs` shows how long until it can fire again |
| `paused` | Rule is paused via `PauseRule` action |
| `required_expression_failed` | `required_expression` Rhai gate returned `false` |
| `trigger_gate_failed` | `trigger_condition` Rhai gate returned `false` |

**Condition trace fields** (each entry in `conditions[]`):

| Field | Description |
|---|---|
| `condition_type` | `device_state`, `time_window`, `time_elapsed`, `script_expression`, `not`, `and`, `or`, `xor`, `private_boolean_is` |
| `passed` | Whether this condition passed |
| `actual` | Value read at evaluation time |
| `expected` | Value or constraint from the rule definition |
| `reason` | Human-readable summary, e.g. `"open == false (actual: true) → FAIL"` |

**Action trace fields** (each entry in `actions[]`):

| Field | Description |
|---|---|
| `index` | Zero-based position in the top-level action list |
| `action_type` | `SetDeviceState`, `CallService`, `Delay`, etc. |
| `description` | Target/content summary, e.g. `"GET http://…"` or `"lutron_21 ← {\"on\":true}"` |
| `outcome.status` | `ok` or `error` (with `message` on error) |
| `duration_ms` | Wall-clock time including nested work (loops, waits) |

**Example response (condition failure):**

```json
[
  {
    "timestamp": "2026-03-27T15:40:00Z",
    "trigger_type": "DeviceStateChanged",
    "trigger_context": {
      "device_id": "yolink_xxx",
      "attribute": "open",
      "value": false
    },
    "outcome": {
      "ConditionFailed": {
        "at_index": 0,
        "reason": "now 02:15:00 within [12:00:00, 23:59:00] → FAIL"
      }
    },
    "conditions": [
      {
        "condition_type": "time_window",
        "passed": false,
        "actual": "02:15:00",
        "expected": "12:00:00-23:59:00",
        "reason": "now 02:15:00 within [12:00:00, 23:59:00] → FAIL"
      }
    ],
    "actions": [],
    "eval_ms": 0
  }
]
```

**Example response (successful fire with action trace):**

```json
[
  {
    "timestamp": "2026-03-27T14:30:00Z",
    "trigger_type": "DeviceStateChanged",
    "trigger_context": {
      "device_id": "yolink_xxx",
      "attribute": "open",
      "value": false
    },
    "outcome": "Fired",
    "conditions": [
      {
        "condition_type": "time_window",
        "passed": true,
        "actual": "14:30:00",
        "expected": "12:00:00-23:59:00",
        "reason": "now 14:30:00 within [12:00:00, 23:59:00] → pass"
      }
    ],
    "actions": [
      {
        "index": 0,
        "action_type": "CallService",
        "description": "GET http://192.168.1.200:5005/Bathroom/favorite/0",
        "outcome": {
          "status": "ok"
        },
        "duration_ms": 142
      }
    ],
    "eval_ms": 1
  }
]
```

Entries are returned oldest-first. The buffer clears on restart — it is purely diagnostic, not persisted.

> **Note:** Fired entries appear in the buffer only after all actions complete (so `actions[]` is fully populated). Entries for blocked evaluations (condition_failed, cooldown, etc.) appear immediately.

**Interpreting results:**
- `outcome.type = "condition_failed"` → trigger fires but a condition blocks it; `reason` shows the exact mismatch. Use `POST /automations/{id}/test` for a fresh dry-run.
- No entries at all → the trigger has never matched since restart. Check `device_id` and `attribute` in the trigger.
- `outcome.type = "cooldown"` → rule fired recently; `remaining_secs` shows when it will be eligible again.
- `actions[].outcome.status = "error"` → an action failed; `message` has the error detail.

---

### Export and import rules

Good for backing up rules, copying them between sessions, or sharing a rule set.

```sh
# Export all rules to a file
curl -s http://localhost:8080/api/v1/automations/export \
  -H "Authorization: Bearer $TOKEN" > rules-backup.json

# Import rules from a file (adds them — does not replace existing rules)
curl -s -X POST http://localhost:8080/api/v1/automations/import \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d @rules-backup.json | jq
```

For scenes, see **Scene export and import** below.

### Rule priority validation

`priority` is validated on `POST /automations` and `PUT /automations/{id}`. Values outside **[-1000, 1000]** are rejected with `422 Unprocessable Entity`:

```json
{ "error": "priority must be between -1000 and 1000" }
```

The list returned by `GET /automations` is always sorted by priority descending (highest first). Pass `?sort=priority` to make this explicit — it is the default and produces the same result.

---

### Rule tags

Tags are optional string labels on a rule. They enable filtering and bulk operations without having to know individual rule IDs — useful once you have dozens of rules.

**Adding tags to a rule (TOML):**

```toml
id       = "..."
name     = "Deck door open alert"
enabled  = true
priority = 10
tags     = ["deck", "door-alerts"]

[trigger]
type      = "device_state_changed"
device_id = "yolink_deck_door"
attribute = "open"
```

**Adding tags via the API** — include `"tags"` in any `PUT` or `POST` body:

```sh
curl -s -X PUT http://localhost:8080/api/v1/automations/RULE_ID \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Deck door open alert",
    "enabled": true,
    "priority": 10,
    "tags": [
      "deck",
      "door-alerts"
    ],
    "trigger": {
      "DeviceStateChanged": {
        "device_id": "yolink_deck_door",
        "attribute": "open"
      }
    },
    "conditions": [],
    "actions": [
      {
        "action": {
          "Notify": {
            "channel": "telegram",
            "message": "Deck door is open"
          }
        },
        "enabled": true
      }
    ]
  }' | jq
```

**Filter the automations list by tag:**

```sh
# List only deck rules
curl -s "http://localhost:8080/api/v1/automations?tag=deck" \
  -H "Authorization: Bearer $TOKEN" | jq

# Count door-alert rules
curl -s "http://localhost:8080/api/v1/automations?tag=door-alerts" \
  -H "Authorization: Bearer $TOKEN" | jq length
```

**Bulk enable/disable by tag:**

```sh
# Vacation mode — disable all "vacation-sensitive" rules at once
curl -s -X PATCH "http://localhost:8080/api/v1/automations?tag=vacation-sensitive" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": false}' | jq .updated

# Re-enable them when you're home
curl -s -X PATCH "http://localhost:8080/api/v1/automations?tag=vacation-sensitive" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": true}' | jq .updated

# Disable ALL rules (no tag filter = all rules)
curl -s -X PATCH http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": false}'
```

The bulk `PATCH` response is `{ "updated": N, "rules": [...] }` where `rules` contains the full updated rule objects.

**Bulk patch by explicit ID list** — when `ids` is present in the body, `?tag=` is ignored:

```sh
curl -s -X PATCH http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"ids": ["UUID1", "UUID2", "UUID3"], "enabled": false}' | jq .updated
```

**Design note:** Tags are free-form strings. There are no pre-defined categories. Suggested conventions:
- Area groups: `"deck"`, `"garage"`, `"bedroom"`
- Functional groups: `"door-alerts"`, `"morning-routine"`, `"vacation"`
- Maintenance: `"disabled-pending-fix"`, `"seasonal"`

---

### Automation list filters

`GET /automations` accepts the following query parameters (combinable):

| Parameter | Example | Behaviour |
|---|---|---|
| `tag` | `?tag=deck` | Only rules containing this tag |
| `trigger` | `?trigger=device_state_changed` | Only rules with this trigger type |
| `device_id` | `?device_id=yolink_abc123` | Only rules that reference this device (trigger, conditions, or actions) |
| `stale` | `?stale=true` | Only rules with an `error` field set (broken / references deleted device) |

```sh
# All rules that fire on a specific device
curl -s "http://localhost:8080/api/v1/automations?device_id=yolink_d88b4c01000e82eb" \
  -H "Authorization: Bearer $TOKEN" | jq '.[].name'

# All time-of-day rules
curl -s "http://localhost:8080/api/v1/automations?trigger=time_of_day" \
  -H "Authorization: Bearer $TOKEN" | jq '.[].name'

# Broken rules only
curl -s "http://localhost:8080/api/v1/automations?stale=true" \
  -H "Authorization: Bearer $TOKEN" | jq '.[] | {name, error}'

# Combine: deck tag + device filter
curl -s "http://localhost:8080/api/v1/automations?tag=deck&device_id=yolink_abc123" \
  -H "Authorization: Bearer $TOKEN" | jq
```

Valid `trigger` values: `device_state_changed` `mqtt_message` `time_of_day` `sun_event` `webhook_received` `manual_trigger` `custom_event` `system_started` `cron`

---

### Clone a rule (`POST /automations/{id}/clone`)

Duplicates an existing rule with a new UUID. The clone is disabled by default.

```sh
curl -s -X POST http://localhost:8080/api/v1/automations/RULE_ID/clone \
  -H "Authorization: Bearer $TOKEN" | jq '{id, name, enabled}'
# → { "id": "new-uuid", "name": "Copy of Original Name", "enabled": false }
```

Use case: create a variant of an existing rule (e.g. a second door-alert for a different threshold) without re-entering all the trigger/condition/action JSON.

---

### Rule groups

Rule groups are named bundles of rule IDs that can be enabled or disabled together with a single API call. Unlike tags (which are stored on each rule), groups are stored in `rules/groups.json` and reference rules by UUID.

A rule can belong to multiple groups. Groups do not affect rule evaluation order or priorities.

**CRUD:**

```sh
# List all groups
curl -s http://localhost:8080/api/v1/automations/groups \
  -H "Authorization: Bearer $TOKEN" | jq

# Create a group
curl -s -X POST http://localhost:8080/api/v1/automations/groups \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "id": "",
    "name": "Vacation Mode",
    "description": "Rules to pause while away",
    "rule_ids": ["UUID1", "UUID2", "UUID3"]
  }' | jq

# Get a group
curl -s http://localhost:8080/api/v1/automations/groups/GROUP_ID \
  -H "Authorization: Bearer $TOKEN" | jq

# Update group metadata (name, description, or rule_ids)
curl -s -X PATCH http://localhost:8080/api/v1/automations/groups/GROUP_ID \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"rule_ids": ["UUID1", "UUID2", "UUID4"]}' | jq

# Delete a group (does not affect the rules themselves)
curl -s -X DELETE http://localhost:8080/api/v1/automations/groups/GROUP_ID \
  -H "Authorization: Bearer $TOKEN"
```

**Enable / disable all rules in a group:**

```sh
# Disable (leave for vacation)
curl -s -X POST http://localhost:8080/api/v1/automations/groups/GROUP_ID/disable \
  -H "Authorization: Bearer $TOKEN" | jq .updated

# Re-enable on return
curl -s -X POST http://localhost:8080/api/v1/automations/groups/GROUP_ID/enable \
  -H "Authorization: Bearer $TOKEN" | jq .updated
```

Response: `{ "enabled": true, "updated": N, "rules": [...] }` where `rules` contains the full updated rule objects.

**Groups vs. tags — when to use each:**

| | Tags | Groups |
|---|---|---|
| Stored in | Each rule file | `rules/groups.json` |
| Survives rule rename | Yes | Yes (by UUID) |
| One rule, many groups | Yes | Yes |
| Bulk toggle via API | `PATCH /automations?tag=X` | `POST /automations/groups/ID/enable` |
| Best for | Open-ended labelling | Named presets (vacation mode, maintenance) |

---

### Worked example — device-state rule with condition

This is the most common rule pattern during development: watch the virtual light for a state change, check a condition, and react.

**Goal:** when `light.virtual_01` turns on, if its `brightness_pct` is above 80, publish an MQTT event and log a notification.

**Step 1 — create the rule:**

```sh
RULE_ID=$(curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Bright light alert",
    "enabled": true,
    "priority": 10,
    "trigger": {
      "DeviceStateChanged": {
        "device_id": "light.virtual_01",
        "attribute": "on"
      }
    },
    "conditions": [
      {
        "DeviceState": {
          "device_id": "light.virtual_01",
          "attribute": "brightness_pct",
          "op": "Gt",
          "value": 80
        }
      }
    ],
    "actions": [
      {
        "action": {
          "FireEvent": {
            "event_type": "bright_light_alert",
            "payload": {
              "device": "light.virtual_01",
              "reason": "brightness_pct > 80"
            }
          }
        },
        "enabled": true
      },
      {
        "action": {
          "Notify": {
            "channel": "log",
            "message": "Virtual light is very bright!"
          }
        },
        "enabled": true
      }
    ]
  }' | jq -r .id)

echo "Created rule: $RULE_ID"
```

**Step 2 — confirm it was stored:**

```sh
curl -s http://localhost:8080/api/v1/automations/$RULE_ID \
  -H "Authorization: Bearer $TOKEN" | jq
```

**Step 3 — dry-run it (no execution):**

```sh
curl -s -X POST http://localhost:8080/api/v1/automations/$RULE_ID/test \
  -H "Authorization: Bearer $TOKEN" | jq
```

**Step 4 — trigger it for real:**

In Terminal 4 (WebSocket), watch for the event:
```sh
websocat "ws://localhost:8080/api/v1/events/stream?token=$TOKEN"
```

Then send a command that satisfies the condition — `on: true` and `brightness_pct > 80`:
```sh
curl -s -X PATCH http://localhost:8080/api/v1/devices/light.virtual_01/state \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"on": true, "brightness_pct": 86}'
```

You should see this sequence of events in the WebSocket stream:
1. `device_state_changed` — the light's state updated
2. `rule_fired` — "Bright light alert" matched and executed

And in the server terminal (Terminal 1):
```
INFO  hc_core::engine  Rule firing rule_name="Bright light alert"
INFO  hc_core::executor  NOTIFY: Virtual light is very bright!
```

**Step 5 — verify in the event log:**

```sh
curl -s "http://localhost:8080/api/v1/events?type=rule_fired" \
  -H "Authorization: Bearer $TOKEN" | jq
```

---

### Worked example — webhook trigger

Use this pattern when an external service (cloud automation, script, button device, CI pipeline, etc.) needs to fire a homeCore rule. The webhook URL is **public** — no JWT required. The `path` segment acts as the shared secret between the caller and homeCore.

**Goal:** when a POST arrives at `/api/v1/webhooks/front-door-bell`, flash the living room light twice.

**Step 1 — pick a path (your "secret"):**

The path can be any URL-safe string. Treat it like a password — something unguessable, not `test` or `doorbell`.

```sh
WEBHOOK_PATH="front-door-bell-a3f9c2"
```

**Step 2 — create the rule:**

```sh
RULE_ID=$(curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Doorbell flash",
    "enabled": true,
    "priority": 10,
    "trigger": {
      "WebhookReceived": {
        "path": "front-door-bell-a3f9c2"
      }
    },
    "conditions": [],
    "actions": [
      {
        "action": {
          "SetDeviceState": {
            "device_id": "light.living_room_main",
            "state": {
              "on": true,
              "brightness_pct": 100
            }
          }
        },
        "enabled": true
      },
      {
        "action": {
          "Delay": {
            "duration_secs": 1
          }
        },
        "enabled": true
      },
      {
        "action": {
          "SetDeviceState": {
            "device_id": "light.living_room_main",
            "state": {
              "on": false
            }
          }
        },
        "enabled": true
      },
      {
        "action": {
          "Delay": {
            "duration_secs": 1
          }
        },
        "enabled": true
      },
      {
        "action": {
          "SetDeviceState": {
            "device_id": "light.living_room_main",
            "state": {
              "on": true,
              "brightness_pct": 70
            }
          }
        },
        "enabled": true
      }
    ]
  }' | jq -r .id)

echo "Created rule: $RULE_ID"
```

**Step 3 — fire the webhook (no auth header needed):**

```sh
curl -s -X POST http://localhost:8080/api/v1/webhooks/front-door-bell-a3f9c2 \
  -H "Content-Type: application/json" \
  -d '{"source": "ring-doorbell-cloud"}'
```

Expected response:
```json
{ "status": "accepted", "path": "front-door-bell-a3f9c2" }
```

The `202 accepted` response is immediate — homeCore fires the rule asynchronously. The body you send is available in the event payload as `body`.

**Step 4 — watch it fire:**

In the WebSocket terminal:
```sh
websocat "ws://localhost:8080/api/v1/events/stream?token=$TOKEN"
```

You should see:
1. `rule_fired` — "Doorbell flash" matched and executed

**Step 5 — read the body and query params in rules:**

The request body is available as `trigger_value()` in Rhai scripts and conditions.
Query-string parameters (e.g. `?token=abc&action=arm`) are available as `trigger_extra()`.

```toml
# ScriptExpression condition — only proceed if body identifies the caller
[[conditions]]
type   = "script_expression"
script = 'trigger_value()["source"] == "ring-doorbell-cloud"'

# ScriptExpression condition — validate a shared secret passed as a query param
[[conditions]]
type   = "script_expression"
script = 'trigger_extra()["token"] == "my-secret-key"'
```

In a `RunScript` action you have the same access:

```toml
[[actions]]
type   = "run_script"
script = '''
  let body   = trigger_value();
  let params = trigger_extra();
  let action = params["action"];
  if action == "arm" {
      set_device_state("switch_alarm", #{ "on": true });
  }
'''
```

**Sending a webhook with a body and query params:**

```sh
curl -s -X POST \
  "http://localhost:8080/api/v1/webhooks/front-door-bell-a3f9c2?token=my-secret-key" \
  -H "Content-Type: application/json" \
  -d '{"source":"ring-doorbell-cloud","event":"motion"}'
```

**Security note:**

The path is the only required authentication mechanism. For extra security, also check a query-param token in a `ScriptExpression` condition — callers that don't supply the correct token will fail the condition and the rule will not fire. Keep paths long and random; rotate by creating a new rule and deleting the old one.

---

### Worked example — CustomEvent trigger (rule chaining / fan-out)

`Trigger::CustomEvent` fires when a `FireEvent` action emits a matching `event_type` on the internal bus. Use this pattern to collapse duplicate action lists into a single "scene" rule that multiple trigger rules call.

**Problem:** 8 keypad buttons each need to run the same Lutron scene. Without CustomEvent you'd copy the scene logic into every keypad rule — 8 identical action lists.

**Solution:** one "scene" rule reacts to a custom event; each keypad rule fires the event.

**Step 1 — create the scene rule** (reacts to a custom event):

```sh
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Scene: Evening Deck",
    "enabled": true,
    "priority": 10,
    "tags": [
      "deck",
      "scenes"
    ],
    "trigger": {
      "CustomEvent": {
        "event_type": "scene_evening_deck"
      }
    },
    "conditions": [],
    "actions": [
      {
        "action": {
          "SetDeviceState": {
            "device_id": "lutron_scene_deck_evening",
            "state": {
              "activate": true
            }
          }
        },
        "enabled": true
      },
      {
        "action": {
          "SetDeviceState": {
            "device_id": "wled_deck_strip",
            "state": {
              "on": true,
              "brightness_pct": 24
            }
          }
        },
        "enabled": true
      }
    ]
  }' | jq
```

**Step 2 — each keypad button fires the event** (one of N identical trigger rules):

```sh
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Keypad: Deck button 3 → Evening",
    "enabled": true,
    "priority": 20,
    "tags": [
      "keypad",
      "deck"
    ],
    "trigger": {
      "DeviceStateChanged": {
        "device_id": "keypad_deck",
        "attribute": "button_3",
        "to": true
      }
    },
    "conditions": [],
    "actions": [
      {
        "action": {
          "FireEvent": {
            "event_type": "scene_evening_deck",
            "payload": {
              "source": "keypad_deck_button_3"
            }
          }
        },
        "enabled": true
      }
    ]
  }' | jq
```

Now buttons 1–8, a webhook, a time trigger, or any other source can activate the scene by firing `scene_evening_deck` — without duplicating the Lutron + WLED action list.

**How it works under the hood:**

`FireEvent` publishes to two places simultaneously:
1. `homecore/events/scene_evening_deck` on MQTT (external subscribers, event log)
2. `Event::Custom { event_type: "scene_evening_deck" }` on the internal EventBus (zero-latency, same process)

The `CustomEvent` trigger listens to the internal bus path — no MQTT round-trip through the broker.

**TOML example** (for the scene rule):

```toml
id       = ""
name     = "Scene: Evening Deck"
enabled  = true
priority = 10
tags     = ["deck", "scenes"]

[trigger]
type       = "custom_event"
event_type = "scene_evening_deck"

[[actions]]
type      = "set_device_state"
device_id = "lutron_scene_deck_evening"
state     = { activate = true }

[[actions]]
type      = "set_device_state"
device_id = "wled_deck_strip"
state     = { on = true, brightness_pct = 24 }
```

**Testing:** fire the event manually via the API:

```sh
# Trigger the scene rule directly (no need for a physical keypad press)
curl -s -X POST http://localhost:8080/api/v1/webhooks/test-scene \
  -H "Content-Type: application/json" \
  -d '{}'
# — or — fire via the event bus using a ManualTrigger rule that emits the event
```

---

### Worked example — CallService (outbound HTTP)

Use `CallService` when a rule needs to reach out to an external service — a Slack webhook, a REST API, a cloud bridge, etc.

**Basic POST (fire-and-forget):**

```json
{
  "CallService": {
    "url": "https://hooks.slack.com/services/XXX/YYY/ZZZ",
    "method": "POST",
    "body": {
      "text": "Front door opened!"
    }
  }
}
```

**With timeout and retries:**

```json
{
  "CallService": {
    "url": "https://api.example.com/notify",
    "method": "POST",
    "body": {
      "event": "motion_detected",
      "zone": "driveway"
    },
    "timeout_ms": 5000,
    "retries": 2
  }
}
```

`retries: 2` means up to 3 total attempts. Retries happen only on network errors and 5xx responses — a 4xx fails immediately without retrying. Backoff between attempts: 500 ms → 1 000 ms → 2 000 ms (capped at 4 000 ms).

**Using the response body in a follow-up rule (`response_event`):**

When `response_event` is set, the response JSON is published to `homecore/events/{name}` after a successful call. A second rule can react to it via `Trigger::MqttMessage`.

```sh
# Rule 1 — call the API and forward the response
RULE_ID=$(curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Fetch weather on sunrise",
    "enabled": true,
    "priority": 10,
    "trigger": {
      "SunEvent": {
        "event": "Sunrise",
        "offset_minutes": 0
      }
    },
    "conditions": [],
    "actions": [
      {
        "action": {
          "CallService": {
            "url": "http://api.example.com/weather/current",
            "method": "GET",
            "body": null,
            "timeout_ms": 8000,
            "retries": 1,
            "response_event": "weather_fetched"
          }
        },
        "enabled": true
      }
    ]
  }' | jq -r .id)

# Rule 2 — react to the response body
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Log weather response",
    "enabled": true,
    "priority": 5,
    "trigger": {
      "MqttMessage": {
        "topic_pattern": "homecore/events/weather_fetched"
      }
    },
    "conditions": [],
    "actions": [
      {
        "action": {
          "Notify": {
            "channel": "log",
            "message": "Weather data received"
          }
        },
        "enabled": true
      }
    ]
  }' | jq
```

The `response_event` body is the raw parsed JSON from the HTTP response, available to the second rule's conditions via `ScriptExpression`.

**Shared HTTP client note:**

All `CallService` actions in the process share a single `reqwest::Client` (initialised once at startup). This means connection pooling is automatic — repeated calls to the same host reuse existing TCP connections.

---

### Trigger type reference

| `type` value | Required fields | When it fires |
|---|---|---|
| `DeviceStateChanged` | `device_id`; optional `attribute`; optional `to` | Any MQTT state publish for that device. Add `attribute` to narrow to one field (e.g. `"on"`). Add `to` to require a specific new value. |
| `MqttMessage` | `topic_pattern` | Raw MQTT message on a matching topic. Supports `+` (one level) and `#` (rest of path). |
| `TimeOfDay` | `time` (HH:MM), `days` (array of day names) | Scheduler fires at the given local time on specified days. Caught up on restart — see below. |
| `SunEvent` | `event` (`"sunrise"` or `"sunset"`), `offset_minutes` | Computed locally from lat/lon in `config/homecore.toml`. Caught up on restart — see below. |
| `WebhookReceived` | `path` | POST to `/api/v1/webhooks/{path}`. **No auth required.** The path acts as the shared secret. Request body (JSON) is forwarded as `body` in the event payload and accessible in `ScriptExpression` conditions via `event.body`. |
| `ManualTrigger` | — | Never fires automatically — only via the `/test` endpoint. |
| `CustomEvent` | `event_type` | Fires when a `FireEvent` action emits the matching `event_type` on the internal bus. Enables clean rule chaining: one rule fires an event, one or more rules react to it — no MQTT round-trip. See worked example above. |
| `SystemStarted` | — | Fires **once** immediately after the rule engine finishes pre-populating its device cache on startup. Use this to catch state that changed while homeCore was not running (e.g. a door left open across a restart). Pair with `DeviceState` conditions to guard the action. See startup gap pattern below. |
| `Cron` | `expression` | Fires on a repeating cron schedule using a **6-field expression**: `{sec} {min} {hour} {dom} {month} {dow}`. Evaluated in local wall-clock time. Invalid expressions are caught at startup — the rule is disabled and its `error` field is set. See cron section below. |
| `DeviceAvailabilityChanged` | `device_id`; optional `to` (bool) | Fires when a device comes online (`true`) or goes offline (`false`). Omit `to` to fire on both directions. See worked example below. |

### Condition type reference

All conditions AND together — every one must pass.

All conditions AND together — every one must pass.

| `type` value | Fields | What it checks |
|---|---|---|
| `DeviceState` | `device_id`, `attribute`, `op`, `value` | Current value of a device attribute in the DB. Ops: `Eq` `Ne` `Gt` `Gte` `Lt` `Lte` |
| `TimeWindow` | `start`, `end` (HH:MM) | Is the current wall-clock time within the window? Handles midnight wrap. |
| `TimeElapsed` | `device_id`, `attribute`, `duration_secs` | Has the attribute been in its current value for at least `duration_secs` seconds? Reads from an in-memory per-attribute timestamp cache — zero I/O. Pre-populated from `last_seen` at startup (conservative baseline). See below for door-open alert pattern. |
| `ScriptExpression` | `script` | Rhai expression — must return `true` or `false`. |
| `Not` | `condition` | Inverts the result of the wrapped condition. Useful for "device is NOT in state X" without a ScriptExpression. Nesting is supported (double-negation valid but unusual). |

### Action type reference

Actions run in sequence. Use `Parallel` to run a group concurrently.

Every action supports an optional `enabled` field (default `true`). Set `enabled = false` to disable a specific action without removing it — the executor skips it and records a `Skipped` entry in the action trace. See [Per-action disable toggle](#per-action-disable-toggle) below.

| `type` value | Key fields | What it does |
|---|---|---|
| `SetDeviceState` | `device_id`, `state` | Publishes to `homecore/devices/<instance>/<local id>/cmd` — device plugin applies it. |
| `SetDeviceStatePerMode` | `device_id`, `modes`, `default_state?` | Applies a different state depending on which mode is active. First matching mode wins; falls back to `default_state` if none match. See [Action: SetDeviceStatePerMode](#action-setdevicestatepermode). |
| `PublishMqtt` | `topic`, `payload`, `retain` | Raw MQTT publish. |
| `CallService` | `url`, `method`, `body`, `timeout_ms?`, `retries?`, `response_event?` | Outbound HTTP request. Methods: `GET POST PUT PATCH DELETE`. `timeout_ms` defaults to 10 000. `retries` retries on network errors and 5xx only (4xx fails immediately); backoff: 500 ms → 1 000 ms → 2 000 ms → 4 000 ms. If `response_event` is set, the response body (JSON) is published to `homecore/events/{response_event}` so downstream rules can react to it. |
| `FireEvent` | `event_type`, `payload` | Publishes to `homecore/events/{event_type}` on MQTT **and** emits directly to the internal EventBus. Any rule with `Trigger::CustomEvent { event_type }` reacts instantly (same process, no broker round-trip). Visible in the WS event stream and event log. |
| `RunScript` | `script` | Sandboxed Rhai script. |
| `Notify` | `channel`, `message`, `title?`, `picture_from?` | Delivers via the named channel in `[notify]` config. `title` defaults to `"homeCore Alert"`. `picture_from` names a device with a `snapshot` attribute and a `take_snapshot` action (a camera): a fresh picture is asked for, waited for up to 8 s (else its newest is sent), and attached — a Telegram photo, a Pushover attachment (up to 5 MB), an email attachment; a channel that can't send pictures sends the words. Returns a warning (not an error) if the channel is missing or delivery fails, so the rule sequence continues. |
| `Delay` | `duration_secs` | Non-blocking pause. Use between actions in a sequence. |
| `Parallel` | `actions` | Runs all listed actions concurrently, waits for all to finish. |
| `RepeatUntil` | `condition`, `actions`, `max_iterations?`, `interval_ms?` | Loops until a Rhai condition is true. Default max 100 iterations. |
| `PingHost` | `host`, `count?`, `timeout_ms?`, `then_actions?`, `else_actions?`, `response_event?` | ICMP ping via system `ping` binary. Runs `then_actions` on success, `else_actions` on failure. Optionally fires a `Custom` event with `{host, reachable, rtt_ms}`. See [Action: PingHost](#action-pinghost). |
| `CaptureDeviceState` | `key`, `device_ids` | Snapshot current state of listed devices under a named key. Persists across firings. See [Action: CaptureDeviceState / RestoreDeviceState](#action-capturedevicestate--restoredevicestate). |
| `RestoreDeviceState` | `key` | Re-publish device states saved by `CaptureDeviceState`. See [Action: CaptureDeviceState / RestoreDeviceState](#action-capturedevicestate--restoredevicestate). |
| `RoomOff` | `room` | Turn every light in the room off, first saving how they were when at least one is on. See [Action: RoomOn / RoomOff](#action-roomon--roomoff). |
| `RoomOn` | `room` | Bring the room's lights back as Room off saved them (scenes first), or every light fully on when nothing is saved. See [Action: RoomOn / RoomOff](#action-roomon--roomoff). |
| `PlayFromRotation` | `rotation_id`, `device_id?` | Play a rotation's choice for now — the next one, or the one this hour/day/week already has — on its device, or on `device_id`. Choices the device no longer offers are skipped, and so are those whose `only_when` (modes, times, days) doesn't hold now. See `GET /rotations`. |
| `AdvanceRotation` | `rotation_id` | Move a rotation on without playing ("skip this one"); the next use plays the new choice. |
| `FadeDevice` | `device_id`, `target`, `duration_secs`, `steps?` | Gradually interpolate numeric attributes (`brightness_pct`, `color_temp`, …) to target over `duration_secs`. Non-numeric fields pass through unchanged. See [Action: FadeDevice](#action-fadedevice). |
| `DelayPerMode` | `modes`, `default_secs?` | Delay for a duration that depends on the active mode. First matching mode wins. `duration_secs = 0` skips the delay. See [Action: DelayPerMode](#action-delaypermode). |
| `SetHubVariable` | `name`, `value`, `op?` | Write a cross-rule hub variable. Fires `hub_variable_changed` event. Supports all `VariableOp` operators. See [Hub Variables](#hub-variables). |
| `ActivateScenePerMode` | `modes`, `default_scene_id?` | Activate a different scene depending on which mode is active. See [Action: ActivateScenePerMode](#action-activatescenepermode). |
| `StopRuleChain` | — | Stops further rules from being evaluated for the current event. Rules with lower priority than the firing rule are skipped. Use on a high-priority rule to make it exclusive. See below. |

#### Per-action disable toggle

Every `[[actions]]` entry accepts an `enabled` field (default `true`). Setting it to `false` causes the executor to skip that action and record a `Skipped` outcome in the fire history trace. The action is visible in the rule definition and trace — useful for temporarily turning off a single step without restructuring the rule.

```toml
[[actions]]
type      = "set_device_state"
device_id = "light_desk"
state     = { on = true, brightness_pct = 80 }
# enabled = true  ← default; omitting is the same as true

[[actions]]
enabled   = false                   # ← this action is skipped
type      = "notify"
channel   = "telegram"
message   = "Desk light turned on"

[[actions]]
type          = "delay"
duration_secs = 5
```

The `Skipped` trace entry appears alongside `Ok` / `Error` in `GET /api/v1/automations/{id}/history`, so you can confirm the skip happened without running the action.

### Scheduler catch-up on restart

**Problem:** The scheduler polls every minute. If homeCore restarts after a `SunEvent` or `TimeOfDay` trigger has already fired for the day, that trigger is silently lost — the rule won't run until the next occurrence (next day for most solar rules).

**Solution:** On startup, the scheduler walks all enabled rules and fires any `SunEvent` or `TimeOfDay` trigger whose computed time falls within a configurable catch-up window ending at `now`.

**Configuration:**

```toml
# homecore.toml (and homecore.dev.toml)
[scheduler]
catchup_window_minutes = 15   # default; set 0 to disable
```

**Behaviour:**

- On startup, the window `(now − catchup_window_minutes, now]` is checked once.
- Any rule whose trigger time falls inside that window fires immediately (same `scheduler_tick` event as normal).
- `SunEvent` triggers are evaluated against today's computed solar time using the configured lat/lon.
- `TimeOfDay` triggers additionally check the `days` array — a trigger set for weekdays-only won't fire on a weekend.
- If the window crosses midnight (e.g. a 15-min window starting at 23:52), both sides are handled correctly.
- `DeviceStateChanged`, `MqttMessage`, `WebhookReceived`, `CustomEvent`, and `ManualTrigger` are **not** caught up — only time-based triggers.
- `Cron` triggers **are** caught up — any firing within the window fires immediately.
- For state that may have changed while homeCore was offline, use `Trigger::SystemStarted` instead — see startup gap pattern below.

**Example:** sunrise is at 06:42. homeCore restarts at 06:50. With `catchup_window_minutes = 15`, the window is `[06:35, 06:50]`. Sunrise (06:42) falls inside → the deck-off rule fires immediately on startup rather than being skipped until tomorrow.

---

### Cron trigger — `Trigger::Cron`

Fires a rule on a repeating schedule using a **6-field cron expression** evaluated in local wall-clock time.

```
{second} {minute} {hour} {day-of-month} {month} {day-of-week}
```

The **second field is required** — this distinguishes Cron from `TimeOfDay`.  For most automations you want the second to be `0`.  Named day-of-week values (`Mon`, `Tue`, … `Sun`) and month names (`Jan` … `Dec`) are accepted.  Ranges (`Mon-Fri`), lists (`Mon,Wed,Fri`), and step values (`*/15`) are all supported.

#### Expression quick reference

| Pattern | Expression | Notes |
|---|---|---|
| Every day at 09:30 | `0 30 9 * * *` | |
| Every 15 minutes | `0 */15 * * * *` | fires at :00 :15 :30 :45 |
| Every hour on the hour | `0 0 * * * *` | |
| Weekdays at 08:00 | `0 0 8 * * Mon-Fri` | range syntax |
| Weekdays at 17:30 | `0 30 17 * * Mon-Fri` | |
| Saturday and Sunday at 10:00 | `0 0 10 * * Sat,Sun` | list syntax |
| First of each month at midnight | `0 0 0 1 * *` | |
| Every 10 minutes, weekdays only | `0 */10 * * * Mon-Fri` | combined step + range |
| Twice a day (08:00 and 20:00) | `0 0 8,20 * * *` | list in hour field |
| Every 5 minutes between 06:00–22:00 | use TimeWindow condition | see below |

#### Basic example — daily notification

```toml
id      = ""
name    = "Daily Morning Status"
enabled = true
priority = 10
tags    = ["daily", "notifications"]

[trigger]
type       = "cron"
expression = "0 0 7 * * *"   # 07:00 every day, local time

[[actions]]
type    = "notify"
channel = "telegram"
message = "Good morning — homeCore daily check"
```

#### Example — weekday evening scene

```toml
id      = ""
name    = "Weekday Evening Lights On"
enabled = true
priority = 20
tags    = ["lighting", "schedule"]

[trigger]
type       = "cron"
expression = "0 0 18 * * Mon-Fri"   # 18:00 Mon–Fri

[[actions]]
type      = "set_device_state"
device_id = "light_living_room"
state     = { "on" = true, "brightness_pct" = 80 }
```

#### Example — periodic check with conditions

Cron rules run conditions just like any other trigger.  Use a `TimeWindow` condition to restrict a high-frequency cron to certain hours, or `DeviceState` to make it conditional on current state.

```toml
id      = ""
name    = "Night Light Check (every 30 min)"
enabled = true
priority = 5
tags    = ["lighting"]

# Every 30 minutes, all day
[trigger]
type       = "cron"
expression = "0 */30 * * * *"

# Only act between 22:00 and 06:00
[[conditions]]
type  = "time_window"
start = "22:00"
end   = "06:00"

# Only if the hallway light is still on
[[conditions]]
type      = "device_state"
device_id = "light_hallway"
attribute = "on"
op        = "eq"
value     = true

[[actions]]
type      = "set_device_state"
device_id = "light_hallway"
state     = { "on" = false }
```

#### Example — monthly report (1st of month)

```toml
id      = ""
name    = "Monthly Energy Report"
enabled = true
priority = 1

[trigger]
type       = "cron"
expression = "0 0 8 1 * *"   # 1st of each month at 08:00

[[actions]]
type    = "call_service"
url     = "http://localhost:9000/reports/monthly"
method  = "POST"
body    = {}
```

#### Creating a Cron rule via REST

```sh
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "id": "00000000-0000-0000-0000-000000000000",
    "name": "Hourly sensor check",
    "enabled": true,
    "priority": 5,
    "tags": [
      "monitoring"
    ],
    "trigger": {
      "Cron": {
        "expression": "0 0 * * * *"
      }
    },
    "conditions": [],
    "actions": [
      {
        "action": {
          "CallService": {
            "url": "http://localhost:9000/health",
            "method": "GET",
            "body": {}
          }
        },
        "enabled": true
      }
    ]
  }' | jq '{id, name}'
```

Filter all cron rules:

```sh
curl -s "http://localhost:8080/api/v1/automations?trigger=cron" \
  -H "Authorization: Bearer $TOKEN" | jq '.[].name'
```

#### Cron vs TimeOfDay — when to use which

| Need | Use |
|---|---|
| Simple daily time, specific days of week | `TimeOfDay` — simpler TOML, clearer intent |
| Every N minutes | `Cron` — TimeOfDay can't do sub-hour |
| Multiple times per day | `Cron` with list (`0 0 8,12,18 * * *`) |
| First of month, day-of-month patterns | `Cron` |
| Weekday vs weekend differentiation | Either — Cron has cleaner range syntax |

#### Behaviour notes

- The scheduler ticks once per minute; Cron is evaluated on each tick (same loop as `TimeOfDay` and `SunEvent`).
- **Catch-up on restart:** any Cron firing within `catchup_window_minutes` of the restart time fires immediately.
- **Invalid expressions** log a `WARN` at evaluation time and the rule never fires.  The rule is not automatically disabled — fix the expression and the rule recovers on the next tick.
- All Cron expressions use local wall-clock time (same timezone as the `TimeOfDay` trigger).

#### Debugging cron rules

Check if a cron rule has fired recently:

```sh
# View last 20 evaluations (conditions passed/failed, timing)
curl -s http://localhost:8080/api/v1/automations/<ID>/history \
  -H "Authorization: Bearer $TOKEN" | jq '.[] | {timestamp, conditions_passed, actions_ran, eval_ms}'
```

Check for stale/errored cron rules:

```sh
curl -s "http://localhost:8080/api/v1/automations?trigger=cron&stale=true" \
  -H "Authorization: Bearer $TOKEN" | jq '.[].error'
```

---

### Condition negation — `Condition::Not`

Wraps any condition and inverts its result.  Useful for expressing "NOT in state X" without a `ScriptExpression`.

All conditions in a rule AND together.  `Not` lets you express negative constraints in the same declarative style as positive ones — no Rhai required.

#### TOML syntax

```toml
[[conditions]]
type = "not"

[conditions.condition]
# any condition type goes here
type      = "device_state"
device_id = "switch_vacation"
attribute = "on"
op        = "eq"
value     = true
```

Note the TOML indentation: `[conditions.condition]` is a **table** (singular), not an array entry — it's the wrapped condition object, not a list.

#### Example — only fire when vacation mode is OFF

```toml
id      = ""
name    = "Evening Lights (skip when on vacation)"
enabled = true
priority = 20

[trigger]
type       = "cron"
expression = "0 0 18 * * *"

# Only proceed when the vacation switch is OFF
[[conditions]]
type = "not"

[conditions.condition]
type      = "device_state"
device_id = "switch_vacation"
attribute = "on"
op        = "eq"
value     = true

[[actions]]
type      = "set_device_state"
device_id = "light_living_room"
state     = { "on" = true, "brightness_pct" = 70 }
```

#### Example — fire only OUTSIDE a time window

`TimeWindow` passes when the current time is *inside* the window.  Negate it to restrict a rule to *outside* a window — for example, suppress a notification during sleep hours.

```toml
[[conditions]]
type = "not"

[conditions.condition]
type  = "time_window"
start = "22:00"
end   = "08:00"
```

This rule only proceeds between 08:00 and 22:00.  The `TimeWindow` condition would normally pass during 22:00–08:00; `Not` flips it.

#### Example — combining multiple Not conditions

All conditions still AND together.  Here a cron rule fires only when the door has been closed for at most 5 minutes (not yet elapsed) AND the house is occupied:

```toml
[trigger]
type       = "cron"
expression = "0 */5 * * * *"   # every 5 minutes

# Door must have been CLOSED recently (< 5 min since attribute last changed)
# i.e. NOT elapsed 300 seconds — catch it in the first polling window
[[conditions]]
type = "not"

[conditions.condition]
type          = "time_elapsed"
device_id     = "yolink_front_door"
attribute     = "open"
duration_secs = 300

# And the house is not in away mode
[[conditions]]
type = "not"

[conditions.condition]
type      = "device_state"
device_id = "switch_away_mode"
attribute = "on"
op        = "eq"
value     = true
```

#### JSON API format

```json
{
  "Not": {
    "condition": {
      "DeviceState": {
        "device_id": "switch_vacation",
        "attribute": "on",
        "op": "eq",
        "value": true
      }
    }
  }
}
```

Full rule via REST:

```sh
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "id": "00000000-0000-0000-0000-000000000000",
    "name": "Motion alert (not during sleep hours)",
    "enabled": true,
    "priority": 10,
    "tags": [
      "security"
    ],
    "trigger": {
      "DeviceStateChanged": {
        "device_id": "hue_motion_hallway",
        "attribute": "motion",
        "to": true
      }
    },
    "conditions": [
      {
        "Not": {
          "condition": {
            "TimeWindow": {
              "start": "22:00",
              "end": "07:00"
            }
          }
        }
      }
    ],
    "actions": [
      {
        "action": {
          "Notify": {
            "channel": "telegram",
            "message": "Motion detected in hallway"
          }
        },
        "enabled": true
      }
    ]
  }' | jq '{id, name}'
```

#### Dry-run test with Not conditions

`POST /automations/{id}/test` correctly evaluates and inverts `Not` conditions.  The `passed` field in the response reflects the final (negated) result; `actual` shows the inner condition's value.

```sh
curl -s -X POST http://localhost:8080/api/v1/automations/<ID>/test \
  -H "Authorization: Bearer $TOKEN" | jq '.conditions'
```

```json
[
  {
    "condition": { "Not": { "condition": { "DeviceState": { ... } } } },
    "passed": true,
    "actual": null,
    "expected": null,
    "elapsed_ms": null,
    "reason": null
  }
]
```

#### `Not` vs `ScriptExpression` — when to use which

| Pattern | Recommended approach |
|---|---|
| Device attribute NOT equal to a value | `Not` wrapping `DeviceState` with `op=eq` |
| NOT inside a time window | `Not` wrapping `TimeWindow` |
| Device state has NOT been stable long enough | `Not` wrapping `TimeElapsed` |
| Multiple negations combined | Multiple `Not` conditions (AND logic) |
| Complex boolean logic (`A AND (B OR C)`) | `ScriptExpression` |
| Negating a Rhai expression directly | `ScriptExpression` — `!some_fn()` |

#### Notes

- Nesting is supported: `Not` can wrap another `Not` (double-negation, passes through unchanged).
- The inner condition is evaluated at the same point in the rule lifecycle — the device cache snapshot is shared.
- Log output shows `rule.condition: Not  inner=false  result=true` at debug level.

---

### Startup gap — `Trigger::SystemStarted`

**Problem:** `DeviceStateChanged` only fires when a device state *changes*. If a door is left open when homeCore restarts, the open-door alert rules never trigger — there is no change event, just retained state that was already there.

**Solution:** `Trigger::SystemStarted` fires once immediately after the rule engine finishes pre-populating its device cache (before any events are processed). Pair it with `DeviceState` conditions to guard the action — the trigger fires for every `SystemStarted` rule, so the conditions are what make it selective.

**TOML pattern:**

```toml
id = ""
name     = "Startup Check - Garage Deck Door Open"
enabled  = true
priority = 5
tags     = ["door-alerts", "startup"]

[trigger]
type = "system_started"

[[conditions]]
type      = "device_state"
device_id = "yolink_d88b4c01000e82eb"
attribute = "open"
op        = "eq"
value     = true

[[actions]]
type    = "notify"
channel = "telegram"
message = "Garage deck door was open when homeCore started"
```

**Rules to pair:** each `door_alert_*.toml` rule covers the ongoing case (door open → 10+ min → alert on each heartbeat); the matching `startup_check_*.toml` rule covers the cold-start gap. Together they ensure an open door is never silently missed regardless of when homeCore last restarted.

**Timing:** the `system_started` event is published to the internal bus after the device cache is pre-populated but before any MQTT events arrive. This means `DeviceState` conditions read from the freshly-populated cache — the same values that were persisted before the last shutdown.

---

### `RepeatUntil` + `TimeElapsed` — "wait until condition, then act"

Two patterns exist for "do something after N minutes". Pick based on whether you need a persistent delay (survives restarts) or an in-process polling loop.

---

#### Pattern A — `TimeElapsed` condition (event-driven, preferred for device state)

**Use when:** you want to check *after* a state change whether enough time has passed. Requires an event to re-evaluate — the rule does not loop itself.

**How it works:**
1. A `DeviceStateChanged` trigger fires when the device state changes.
2. A `TimeElapsed` condition checks if the attribute has been in its current value for at least N seconds. Returns false until the threshold is reached.
3. Subsequent events (e.g. YoLink heartbeats, ~15-30 min) re-trigger the rule. The first evaluation after the threshold passes fires the actions.

```toml
[trigger]
type      = "device_state_changed"
device_id = "yolink_abc123"
attribute = "open"
to        = true

[[conditions]]
type      = "device_state"
device_id = "yolink_abc123"
attribute = "open"
op        = "eq"
value     = true

[[conditions]]
type          = "time_elapsed"
device_id     = "yolink_abc123"
attribute     = "open"
duration_secs = 600   # 10 minutes

[[actions]]
type    = "notify"
channel = "telegram"
message = "Door has been open for 10+ minutes"
```

**Tradeoffs:**
- Zero timers, zero goroutines — purely reactive.
- Alert fires at the *next event after* the threshold, not exactly at the threshold.
- For YoLink door sensors (heartbeat ~15-30 min), the alert may arrive up to 30 min late.
- Does not survive restarts by itself — combine with a `SystemStarted` rule if needed.

---

#### Pattern B — `RepeatUntil` with `Delay` (in-process countdown)

**Use when:** you need the action to fire at an exact time (not just "eventually"), or there is no periodic heartbeat to drive re-evaluation.

**How it works:** The rule fires immediately on trigger. A `Delay` + loop waits for the condition to become true (or times out). Because the entire loop runs inside a single tokio task, it does not survive process restarts.

```toml
[trigger]
type      = "device_state_changed"
device_id = "yolink_abc123"
attribute = "open"
to        = true

[[actions]]
type           = "repeat_until"
# Stop when the door closes or after 20 iterations (100 min)
condition      = 'device_state("yolink_abc123")["open"] == false'
max_iterations = 20
interval_ms    = 300000   # 5 minutes

  [[actions.actions]]
  type    = "notify"
  channel = "telegram"
  message = "Door still open — check again in 5 minutes"
```

> **Warning:** `RepeatUntil` conditions do not have access to `device_state()` by default — they run in a plain `ScriptRuntime`. The example above uses a `RunScript` action inside the loop to do the actual state check. See the RepeatUntil section below for details.

**Tradeoffs:**
- Fires exactly at each interval.
- Blocked by process restart — if homeCore restarts while the loop is running, the loop is lost.
- More complex to write correctly (off-by-one on `max_iterations`, no `device_state()` in condition).
- Best for short-lived loops (≤ 30 min) or cases where exact timing matters.

---

#### Which to use?

| Situation | Recommended |
|---|---|
| Door / sensor open > N minutes, heartbeat-driven device | `TimeElapsed` condition |
| Need exact timing (fire at T+10:00, not T+15-30) | `RepeatUntil` + `Delay` |
| State may persist across homeCore restarts | `SystemStarted` + `DeviceState` condition |
| Repeating reminder every N minutes until resolved | `RepeatUntil` with notification inside loop |

---

### Per-rule cooldown — `cooldown_secs`

Chatty sensors can generate dozens of state-change events per minute. Without a cooldown, every event evaluates and potentially fires the rule. `cooldown_secs` adds a mandatory quiet period after each fire.

**TOML:**

```toml
[rule]
id           = "..."
name         = "Motion sensor alert"
enabled      = true
priority     = 10
cooldown_secs = 300   # only fire once every 5 minutes at most

[rule.trigger]
type      = "device_state_changed"
device_id = "yolink_motion_hall"
attribute = "motion"

[[rule.actions]]
type    = "notify"
channel = "telegram"
message = "Hall motion detected"
```

**Behaviour:**
- After the rule fires, `cooldown_secs` is enforced in-memory (resets on restart).
- The cooldown is checked *before* conditions are evaluated — the rule is skipped entirely while cooling down.
- Debug log: `rule.cooldown: skipping — within cooldown window  elapsed_secs=47  cooldown_secs=300`
- Omit the field (or set to `null`) to disable cooldown.

**Gotcha:** cooldown state is in-memory only. A process restart clears all cooldowns. For persistent rate-limiting, use a `TimeElapsed` condition instead.

---

### Device availability trigger — `Trigger::DeviceAvailabilityChanged`

Fires when a device transitions between online and offline. Useful for "alert me when a sensor disappears" rules that previously required polling.

**TOML — alert when a sensor goes offline:**

```toml
[rule]
id       = "..."
name     = "Hall motion sensor offline alert"
enabled  = true
priority = 5

[rule.trigger]
type      = "device_availability_changed"
device_id = "yolink_motion_hall"
to        = false   # only fires on offline transition; omit to fire on both

[[rule.actions]]
type    = "notify"
channel = "telegram"
message = "⚠ Hall motion sensor went offline"
```

**TOML — alert when a sensor comes back online:**

```toml
[rule.trigger]
type      = "device_availability_changed"
device_id = "yolink_motion_hall"
to        = true
```

**Fields:**

| Field | Required | Description |
|---|---|---|
| `device_id` | yes | Device ID to watch |
| `to` | no | `true` = online only, `false` = offline only, omit = both directions |

**Notes:**
- Availability changes arrive from the `homecore/devices/<instance>/<local id>/availability` MQTT topic (`"online"` / `"offline"`).
- This trigger fires on the **transition** — it will not fire again for the same direction unless the device first transitions the other way.
- The WS event stream emits `device_availability_changed` events you can monitor independently.

---

### Exclusive rules — `Action::StopRuleChain`

Normally, multiple rules can match the same event (evaluated in priority order, all firing). `StopRuleChain` makes a high-priority rule *exclusive* — once it fires, no lower-priority rules are evaluated for that event.

**TOML:**

```toml
[rule]
id       = "..."
name     = "Night mode motion — dim only"
enabled  = true
priority = 100   # higher than the daytime rule below

[rule.trigger]
type      = "device_state_changed"
device_id = "zwave_motion_hall"
attribute = "motion"
to        = true

[[rule.conditions]]
type      = "device_state"
device_id = "switch_night_mode"
attribute = "on"
op        = "Eq"
value     = true

[[rule.actions]]
type      = "set_device_state"
device_id = "light.hall"
state     = { brightness_pct = 12, on = true }

[[rule.actions]]
type = "stop_rule_chain"   # prevents the daytime rule from also firing
```

```toml
[rule]
id       = "..."
name     = "Daytime motion — full brightness"
enabled  = true
priority = 50   # lower priority — skipped when StopRuleChain fires above

[rule.trigger]
type      = "device_state_changed"
device_id = "zwave_motion_hall"
attribute = "motion"
to        = true

[[rule.actions]]
type      = "set_device_state"
device_id = "light.hall"
state     = { brightness_pct = 100, on = true }
```

**Notes:**
- `stop_rule_chain` is the last action that matters in a sequence — place it last for clarity (other actions before it still run).
- The stop applies to the current event only — the next event evaluates all rules from scratch.
- Log: `rule.trigger: StopRuleChain — halting further rule evaluation for this event`

---

## Advanced rule engine features

The following optional fields extend the rule engine beyond the minimal
trigger / condition / action skeleton. All are optional with safe defaults,
so existing rules keep working unchanged.

---

### New triggers

#### `button_event` — physical button push/hold/double-tap/release

Button events arrive as `DeviceStateChanged` with an attribute named after the event type (`pushed`, `held`, `double_tapped`, `released`) carrying the button number as the value.

```toml
[rule.trigger]
type          = "button_event"
device_id     = "lutron_pico_42"
event         = "pushed"          # pushed | held | double_tapped | released
button_number = 1                 # omit to fire for any button number
```

#### `numeric_threshold` — edge-triggered numeric crossing

Fires only on the crossing edge (e.g. temperature going from ≤80 → >80), not on every change. `Above`/`Below` fire whenever the value satisfies the condition; `CrossesAbove`/`CrossesBelow` fire only on the transition.

```toml
[rule.trigger]
type      = "numeric_threshold"
device_id = "temperature_sensor_attic"
attribute = "temperature"
op        = "CrossesAbove"   # Above | Below | CrossesAbove | CrossesBelow
value     = 80.0
# for_duration_secs = 300    # optional: must stay crossed for N seconds
```

#### `periodic` — simple repeating interval

Fires repeatedly on an interval. The scheduler tracks last-fire time and fires immediately on startup if the period has elapsed since the last run.

```toml
[rule.trigger]
type    = "periodic"
every_n = 15
unit    = "minutes"   # minutes | hours | days | weeks
```

---

### Extended `device_state_changed` trigger

```toml
[rule.trigger]
type              = "device_state_changed"
device_id         = "door_sensor_front"       # primary device
device_ids        = ["door_sensor_back"]      # additional devices (OR logic)
attribute         = "open"
to                = true
from              = false          # only if previous value was false
not_from          = true           # only if previous value was NOT true
not_to            = false          # only if new value is NOT false
for_duration_secs = 300            # must hold the new value for 5 min before firing
```

All filter fields are optional and can be combined. `device_ids` extends the primary `device_id` — the trigger fires if **any** device in the union changes.

---

### New conditions

#### `and` / `or` / `xor`

Logical grouping with short-circuit evaluation.

```toml
[[rule.conditions]]
type = "and"               # or | xor
[[rule.conditions.conditions]]
type      = "device_state"
device_id = "switch_night_mode"
attribute = "on"
op        = "Eq"
value     = true
[[rule.conditions.conditions]]
type      = "time_window"
start     = "22:00:00"
end       = "06:00:00"
```

- `and` — all sub-conditions must pass (short-circuit: stops at first failure)
- `or` — at least one sub-condition must pass (short-circuit: stops at first success)
- `xor` — exactly one sub-condition must pass

#### `private_boolean_is`

Check a rule-local named boolean (set by `SetPrivateBoolean` actions). Useful for stateful rules that track internal state across firings.

```toml
[[rule.conditions]]
type  = "private_boolean_is"
name  = "already_notified"
value = false
```

---

### Rule-level gates

#### `required_expression` — pre-trigger Rhai gate

Evaluated before the trigger is processed. If false, the rule is skipped entirely regardless of conditions. Useful for transition-specific rules.

```toml
[rule]
# Only fire when transitioning from Away to Home mode
required_expression = 'device_state("switch_away_mode")["on"] == true && trigger_value() == false'
cancel_on_false     = true   # cancel any in-flight cancellable delays when this returns false
```

#### `trigger_condition` — per-event Rhai gate

Evaluated after the trigger event fires but before the main conditions list. If false, this specific event is skipped (other events still evaluate normally).

```toml
[rule]
trigger_condition = 'trigger_value() != trigger_prev_value()'
```

**Rhai trigger functions** (available in both gates and `RunScript`):
- `trigger_device()` → `String` — device_id that triggered the rule
- `trigger_attribute()` → `String` — attribute that changed
- `trigger_value()` → `Dynamic` — new attribute value; for webhook triggers this is the **request body**
- `trigger_prev_value()` → `Dynamic` — previous attribute value
- `trigger_event_type()` → `String` — event type string
- `trigger_extra()` → `Dynamic` — auxiliary context; for **webhook triggers** this is a map of query-string parameters (e.g. `trigger_extra()["token"]`); `()` (unit) for all other trigger types
- `trigger_label()` → `String` — user-defined label from `rule.trigger_label`, or `""`. Useful for naming multi-device triggers or making conditions more readable: `trigger_label() == "motion_hallway"`

#### `log_events` / `log_triggers` / `log_actions`

Per-rule verbose logging controls (all default false):

```toml
[rule]
log_events   = true   # log every trigger event that reaches this rule
log_triggers = true   # log when rule fires/skips with reason
log_actions  = true   # log each action as it executes
```

---

### Rule-local variables

Initial values defined on the rule, persisted in-memory across firings (reset on restart/reload):

```toml
[rule.variables]
count     = 0
last_mode = "away"
threshold = 75.0
```

Access in Rhai:
```javascript
let n = rule_var("count");
```

Set via `set_variable` action (see below).

---

### New actions

#### `set_variable` — read/write rule-local variables

```toml
[[rule.actions]]
type     = "set_variable"
name     = "count"
op       = "Set"         # Set | Add | Subtract | Multiply | Divide | Toggle | Append | Clear
value    = 1.0           # omit for Toggle and Clear
```

`Toggle` flips a boolean variable. `Append` appends to a string. `Clear` resets to `null`.

#### `set_private_boolean` — named boolean flag

```toml
[[rule.actions]]
type  = "set_private_boolean"
name  = "already_notified"
value = true
```

Private booleans are readable in conditions via `PrivateBooleanIs`. Scoped per rule.

#### `exit_rule` — stop executing this rule's actions immediately

```toml
[[rule.actions]]
type = "exit_rule"
```

Subsequent actions in the sequence are skipped. Does not affect other rules.

#### `pause_rule` / `resume_rule` — runtime enable/disable

```toml
[[rule.actions]]
type    = "pause_rule"
rule_id = "550e8400-e29b-41d4-a716-446655440000"   # omit to pause current rule
```

```toml
[[rule.actions]]
type    = "resume_rule"
rule_id = "550e8400-e29b-41d4-a716-446655440000"
```

Paused rules skip execution but remain enabled. Pause state is in-memory (clears on restart).

#### `cancel_delays` — cancel a specific cancellable delay

```toml
[[rule.actions]]
type       = "cancel_delays"
cancel_key = "my_delay"   # matches the cancel_key on the Delay action
```

#### `cancel_rule_timers` — cancel all cancellable delays for a rule

```toml
[[rule.actions]]
type    = "cancel_rule_timers"
rule_id = "550e8400-e29b-41d4-a716-446655440000"   # omit for current rule
```

#### `run_rule_actions` — invoke another rule's actions inline

Executes the target rule's action list directly (skips trigger/condition evaluation). Useful for sharing action sequences across multiple rules. Max recursion depth: 10.

```toml
[[rule.actions]]
type    = "run_rule_actions"
rule_id = "550e8400-e29b-41d4-a716-446655440000"
```

#### `repeat_while` — pre-condition loop

Checks condition first; body only runs when condition is true. Useful for "while light is on, keep adjusting".

```toml
[[rule.actions]]
type           = "repeat_while"
condition      = 'device_state("light.office")["on"] == true'
max_iterations = 20
interval_ms    = 5000

[[rule.actions.actions]]
type      = "set_device_state"
device_id = "light.office"
state     = { brightness_pct = 40 }
```

#### `repeat_count` — fixed-count loop

```toml
[[rule.actions]]
type     = "repeat_count"
count    = 3
delay_ms = 500    # optional delay between iterations

[[rule.actions.actions]]
type    = "notify"
channel = "pushover"
message = "Alert! ({{iteration}})"
```

#### `wait_for_event` — suspend until a bus event matches

```toml
[[rule.actions]]
type       = "wait_for_event"
event_type = "device_state_changed"
device_id  = "door_sensor_front"      # optional filter
attribute  = "open"                   # optional filter
value      = false                    # optional filter
timeout_ms = 30000                    # optional; if omitted, waits indefinitely
```

Execution resumes when a matching event arrives or the timeout elapses.

#### `wait_for_expression` — suspend until a Rhai expression is true

```toml
[[rule.actions]]
type       = "wait_for_expression"
expression = 'device_state("door_sensor_front")["open"] == false'
poll_ms    = 1000     # how often to re-evaluate (default 1000)
timeout_ms = 60000    # give up after 60s if still false
```

#### Cancellable `delay`

Any `delay` action can be made cancellable with a named key:

```toml
[[rule.actions]]
type          = "delay"
duration_secs = 300     # 5 minutes
cancelable    = true
cancel_key    = "motion_off_delay"   # referenced by cancel_delays action

[[rule.actions]]
type      = "set_device_state"
device_id = "light.hall"
state     = { on = false }
```

If `CancelDelays { cancel_key: "motion_off_delay" }` fires before the timer expires, the delay is skipped and the `set_device_state` never runs.

#### `log_message` — emit a log line from a rule

```toml
[[rule.actions]]
type    = "log_message"
level   = "info"     # trace | debug | info | warn | error
message = "Office motion detected, turning on lights"
```

#### `comment` — inline documentation

```toml
[[rule.actions]]
type = "comment"
text = "--- Motion-triggered lighting sequence ---"
```

No effect; purely for readability in the TOML file.

---

### Extended `conditional` — else-if chains

```toml
[[rule.actions]]
type      = "conditional"
condition = 'device_state("switch_mode")["on"] == true'

[[rule.actions.then_actions]]
type    = "notify"
channel = "pushover"
message = "Night mode active"

[[rule.actions.else_if]]
condition = 'current_hour() < 12'
[[rule.actions.else_if.actions]]
type    = "notify"
channel = "pushover"
message = "Morning mode active"

[[rule.actions.else_actions]]
type    = "notify"
channel = "pushover"
message = "Default mode active"
```

---

### Scene export and import

Mirror of the rule export/import, useful for backing up or migrating scene definitions independently of the full backup zip.

```sh
# Export all scenes
curl -s http://localhost:8080/api/v1/scenes/export \
  -H "Authorization: Bearer $TOKEN" > scenes-backup.json

# Import scenes (fresh UUIDs are assigned — no duplicate-ID conflicts)
curl -s -X POST http://localhost:8080/api/v1/scenes/import \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d @scenes-backup.json | jq
# → { "imported": 12 }
```

**Notes:**
- `GET /scenes/export` — returns all scenes as a JSON array. Requires `scenes:read` scope.
- `POST /scenes/import` — accepts a JSON array of scene objects. Each scene receives a new UUID; the `id` field in the input is ignored. Requires `scenes:write` scope.
- Importing does not delete or overwrite existing scenes — it is purely additive.

---

## Notification system (`hc-notify`)

Rules send notifications via the `Notify` action.  Each channel is configured once in `homecore.toml` and referenced by name in rules.  A failed delivery logs a warning but never aborts the rule's remaining actions.

---

### `Notify` action fields

| Field | Required | Default | Description |
|---|---|---|---|
| `channel` | yes | — | Name of the configured channel to use |
| `message` | yes | — | Body text of the notification |
| `title` | no | `"homeCore Alert"` | Subject line / push title |

```json
{
  "Notify": {
    "channel": "phone",
    "title":   "Motion detected",
    "message": "Front door sensor triggered at 22:15"
  }
}
```

Multiple `Notify` actions in a single rule deliver to multiple channels in sequence:

```json
{ "Notify": { "channel": "phone",  "title": "Alert", "message": "Door open" } },
{ "Notify": { "channel": "alerts", "title": "Alert", "message": "Door open" } }
```

---

### Email (`type = "email"`)

Uses SMTP with STARTTLS (port 587, default) or implicit TLS (port 465).  Multiple recipients are supported — each receives a separate email.

#### Config fields

| Field | Required | Default | Description |
|---|---|---|---|
| `name` | yes | — | Channel name used in rules |
| `type` | yes | — | Must be `"email"` |
| `smtp_host` | yes | — | SMTP server hostname |
| `smtp_port` | no | `587` | SMTP port |
| `username` | yes | — | SMTP auth username (usually your email address) |
| `password` | yes | — | SMTP auth password |
| `from` | yes | — | Envelope From address (e.g. `"homeCore <hc@example.com>"`) |
| `to` | yes | — | Array of recipient addresses |
| `starttls` | no | `true` | `true` = STARTTLS (port 587); `false` = implicit TLS (port 465) |

#### Gmail setup

Gmail requires an **App Password** — your regular login password will be rejected.

1. Enable 2-Step Verification on your Google account.
2. Go to **Google Account → Security → App Passwords**.
3. Create a new app password (name it "homeCore").
4. Use that 16-character password in the config.

```toml
[[notify.channels]]
name      = "gmail"
type      = "email"
smtp_host = "smtp.gmail.com"
smtp_port = 587
username  = "you@gmail.com"
password  = "abcd efgh ijkl mnop"   # 16-char app password, spaces optional
from      = "homeCore <you@gmail.com>"
to        = ["you@gmail.com"]
starttls  = true
```

#### Outlook / Microsoft 365

```toml
[[notify.channels]]
name      = "outlook"
type      = "email"
smtp_host = "smtp.office365.com"
smtp_port = 587
username  = "you@outlook.com"
password  = "your-password"
from      = "homeCore <you@outlook.com>"
to        = ["you@outlook.com"]
starttls  = true
```

#### Generic SMTP (Mailgun, SendGrid, self-hosted)

```toml
[[notify.channels]]
name      = "mailgun"
type      = "email"
smtp_host = "smtp.mailgun.org"
smtp_port = 587
username  = "postmaster@mg.yourdomain.com"
password  = "your-mailgun-smtp-password"
from      = "homeCore <homecore@mg.yourdomain.com>"
to        = ["ops@yourdomain.com"]
starttls  = true
```

#### Port 465 (implicit TLS)

Some providers or self-hosted servers only support port 465.  Set `starttls = false`:

```toml
[[notify.channels]]
name      = "smtps"
type      = "email"
smtp_host = "mail.yourdomain.com"
smtp_port = 465
username  = "homecore@yourdomain.com"
password  = "password"
from      = "homeCore <homecore@yourdomain.com>"
to        = ["admin@yourdomain.com"]
starttls  = false
```

#### Multiple recipients

```toml
[[notify.channels]]
name = "family"
type = "email"
# ... smtp fields ...
to   = ["alice@example.com", "bob@example.com", "carol@example.com"]
```

Each address receives a separate SMTP transaction.

---

### Pushover (`type = "pushover"`)

Delivers push notifications to iOS and Android via the [Pushover](https://pushover.net) service (one-time $5 per platform).

#### Prerequisites

1. Create a Pushover account at <https://pushover.net>.
2. Install the Pushover app on your phone.
3. Note your **User Key** from the Pushover dashboard.
4. Create an application at <https://pushover.net/apps/build> — note the **API Token**.

#### Config fields

| Field | Required | Default | Description |
|---|---|---|---|
| `name` | yes | — | Channel name used in rules |
| `type` | yes | — | Must be `"pushover"` |
| `api_token` | yes | — | Application API token from pushover.net/apps |
| `user_key` | yes | — | Your user or group key from pushover.net |
| `device` | no | all devices | Target a specific device name; omit for all |
| `priority` | no | `0` | `-2` silent, `-1` quiet, `0` normal, `1` high, `2` emergency |

#### Basic config

```toml
[[notify.channels]]
name      = "phone"
type      = "pushover"
api_token = "azGDORePK8gMaC0QOYAMyEEuzJnyUi"   # from pushover.net/apps
user_key  = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG"   # from pushover.net dashboard
```

#### Target a specific device

Get your device name from the Pushover app (Settings → Device Name):

```toml
[[notify.channels]]
name      = "iphone"
type      = "pushover"
api_token = "azGDORePK8gMaC0QOYAMyEEuzJnyUi"
user_key  = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG"
device    = "Johns-iPhone"
```

#### Priority levels

| Value | Behaviour |
|---|---|
| `-2` | No notification, no sound — message stored silently |
| `-1` | Quiet — delivered without sound or vibration |
| `0` | Normal — uses the device's default notification settings |
| `1` | High — bypasses the user's quiet hours |
| `2` | Emergency — repeats every 30 s until acknowledged (requires `expire` and `retry` fields via Pushover API directly) |

```toml
# High-priority channel for critical alerts (bypasses quiet hours)
[[notify.channels]]
name      = "urgent"
type      = "pushover"
api_token = "azGDORePK8gMaC0QOYAMyEEuzJnyUi"
user_key  = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG"
priority  = 1

# Silent channel for informational logging to phone
[[notify.channels]]
name      = "silent-log"
type      = "pushover"
api_token = "azGDORePK8gMaC0QOYAMyEEuzJnyUi"
user_key  = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG"
priority  = -2
```

---

### Full config example

A realistic `homecore.toml` notify section with multiple channels for different urgency levels:

```toml
# Pushover — urgent alerts to phone (bypasses quiet hours)
[[notify.channels]]
name      = "urgent"
type      = "pushover"
api_token = "azGDORePK8gMaC0QOYAMyEEuzJnyUi"
user_key  = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG"
priority  = 1

# Pushover — normal alerts to phone
[[notify.channels]]
name      = "phone"
type      = "pushover"
api_token = "azGDORePK8gMaC0QOYAMyEEuzJnyUi"
user_key  = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG"
priority  = 0

# Email — daily summary / non-urgent notifications
[[notify.channels]]
name      = "email"
type      = "email"
smtp_host = "smtp.gmail.com"
smtp_port = 587
username  = "homecore@gmail.com"
password  = "app-password-here"
from      = "homeCore <homecore@gmail.com>"
to        = ["you@gmail.com"]
starttls  = true
```

Rules then target the right channel by urgency:

```json
// Security alert — send to urgent Pushover (bypasses quiet hours)
{ "Notify": { "channel": "urgent", "title": "Security alert", "message": "Window sensor triggered" } }

// Routine status — send email, no phone buzz
{ "Notify": { "channel": "email", "title": "Daily summary", "message": "All devices online." } }
```

---

### Worked example — door left open for 10 minutes

This uses a `TimeOfDay` condition so the rule only fires during sleeping hours, combined with `Delay` + a re-check pattern using `RepeatUntil`:

```sh
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Door left open at night",
    "enabled": true,
    "priority": 20,
    "trigger": {
      "DeviceStateChanged": {
        "device_id": "sensor.front_door"
      }
    },
    "conditions": [
      {
        "DeviceState": {
          "device_id": "sensor.front_door",
          "attribute": "open",
          "op": "Eq",
          "value": true
        }
      },
      {
        "TimeWindow": {
          "start": "22:00:00",
          "end": "07:00:00"
        }
      }
    ],
    "actions": [
      {
        "action": {
          "Delay": {
            "duration_secs": 600
          }
        },
        "enabled": true
      },
      {
        "action": {
          "Notify": {
            "channel": "urgent",
            "title": "Front door still open",
            "message": "The front door has been open for 10 minutes"
          }
        },
        "enabled": true
      },
      {
        "action": {
          "Notify": {
            "channel": "email",
            "title": "Front door still open",
            "message": "The front door has been open for 10 minutes"
          }
        },
        "enabled": true
      }
    ]
  }' | jq
```

---

### Worked example — temperature alert with multi-channel delivery

```sh
curl -s -X POST http://localhost:8080/api/v1/automations \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "High temperature alert",
    "enabled": true,
    "priority": 10,
    "trigger": {
      "DeviceStateChanged": {
        "device_id": "sensor.outdoor_weather"
      }
    },
    "conditions": [
      {
        "DeviceState": {
          "device_id": "sensor.outdoor_weather",
          "attribute": "temperature",
          "op": "Gt",
          "value": 35
        }
      }
    ],
    "actions": [
      {
        "action": {
          "Parallel": {
            "actions": [
              {
                "Notify": {
                  "channel": "phone",
                  "title": "High temperature",
                  "message": "Outdoor temp exceeded 35°C"
                }
              },
              {
                "Notify": {
                  "channel": "email",
                  "title": "High temperature",
                  "message": "Outdoor temp exceeded 35°C"
                }
              }
            ]
          }
        },
        "enabled": true
      }
    ]
  }' | jq
```

The `Parallel` wrapper sends both notifications concurrently instead of waiting for each in sequence.

---

### Troubleshooting

**Channel not found warning in logs:**
```
WARN hc_core::executor channel="phone" Notify action fired but no NotificationService configured
```
→ No `[[notify.channels]]` entries in `homecore.toml`, or the server was started before the config was saved.  Restart the server after editing the config.

**Channel name mismatch:**
```
WARN hc_core::executor channel="Phone" Notification failed error=Notification channel 'Phone' not configured
```
→ Channel names are case-sensitive.  The `name` in config and in the rule must match exactly.

**Gmail authentication failure:**
→ You are using your Google account password instead of an App Password.  See the Gmail setup instructions above.  Also check that the account has 2-Step Verification enabled (required for App Passwords).

**Pushover 400 error:**
→ The `api_token` or `user_key` is wrong.  Verify both at <https://pushover.net>.  The API token comes from your application page; the user key comes from the main dashboard.

**SMTP connection refused:**
→ Check `smtp_host` and `smtp_port`.  Firewalls sometimes block port 587 on home networks — try port 465 with `starttls = false`, or confirm with your ISP/provider.

---

### Adding a new notification provider

1. Create `crates/hc-notify/src/<name>.rs`:
   - Define a `<Name>Config` struct with `#[derive(Deserialize)]`
   - Define a `<Name>Channel` struct
   - Implement `NotifyChannel` (one async `send(&self, title, message)` method)

2. Add a variant to `ProviderConfig` in `crates/hc-notify/src/lib.rs`:
   ```rust
   #[derive(Deserialize)]
   #[serde(tag = "type", rename_all = "lowercase")]
   pub enum ProviderConfig {
       Email(EmailConfig),
       Pushover(PushoverConfig),
       Slack(SlackConfig),     // ← new
   }
   ```

3. Add a build arm in `NotificationService::from_configs`:
   ```rust
   ProviderConfig::Slack(sc) => {
       info!(channel = %name, "Registered Slack notification channel");
       svc.register(name, SlackChannel::new(sc));
   }
   ```

4. Add `pub mod <name>;` and re-export from `lib.rs`.

That's it — config, executor, and rule engine need no changes.

---

## Rule vocabulary (`GET /automations/vocabulary`)

An endpoint that describes *the software*, not the house. Every client that
edits rules used to carry a hand-written table of what core accepts, and a
hand-written mirror always cracks — a client asserting its *own* table had 18
triggers measured the mirror, not the thing mirrored.

| Endpoint | Committed snapshot | Regenerate |
|---|---|---|
| `/automations/vocabulary` | `docs/rule-vocabulary.json` | `UPDATE_VOCABULARY=1 cargo test -p hc-types --features schema` |

Read-only, needs only `automations:read`, and contains no device data. A
snapshot test fails the build when the served document and the committed file
disagree, so the snapshot cannot quietly fall behind.

**Rules are reflected, not declared.** `Trigger`, `Condition` and `Action` are
Rust enums, so `hc_types::vocabulary::Vocabulary::derive()` reads the variants
and their fields straight out of the types through schemars. Add a variant and
it appears with no help from anybody.

(Core used to serve a second one, `/dashboards/vocabulary`, for the widget
configs of server-stored dashboards. Dashboards, skins and the asset store left
core with the Flutter client that used them; the current app keeps pages,
themes and images in its own server.)

## Event stream reference (`GET /api/v1/events/stream`)

The WebSocket event stream at `/api/v1/events/stream` emits structured JSON events in real time.
Authenticate via `?token=<JWT>`. IP-whitelisted clients may omit the token.

### Query parameters

| Parameter | Example | Effect |
|---|---|---|
| `token` | `?token=eyJ…` | JWT auth (required unless IP-whitelisted) |
| `type` | `?type=rule_fired,device_state_changed` | Comma-separated allow-list of event type names. Empty = all non-suppressed events. |
| `device_id` | `?device_id=zwave_23` | Only events whose `device_id` matches. |

### Suppressed events

`MqttMessage` (raw MQTT traffic) is suppressed by default — it fires for every MQTT packet and
carries no actionable information for API consumers.  Request it explicitly with
`?type=mqtt_message` if you need raw MQTT visibility.

### Event type reference

| `type` field | Description | Key fields |
|---|---|---|
| `device_state_changed` | A device attribute changed | `device_id`, `previous`, `current`, **`changed`** (list of changed attribute keys) |
| `device_availability_changed` | Device came online or offline | `device_id`, `available` |
| `rule_fired` | An automation rule completed its actions | `rule_id`, `rule_name`, **`trigger_type`**, **`action_count`** |
| `scene_activated` | A scene was activated | `scene_id`, `scene_name` |
| `plugin_registered` | A plugin registered with the broker | `plugin_id` |
| `plugin_offline` | A plugin stopped responding | `plugin_id` |
| `device_name_changed` | Device display name was updated | `device_id`, `previous_name`, `current_name` |
| `device_schema_changed` | Device's *declaration* changed — what it says it reports and accepts, not what it is reporting | `device_id`, `attributes`, `actions` |
| `custom` | A rule fired a `FireEvent` action | `event_type`, `payload` |
| `system_alert` | System-level warning or error | `severity` (info/warning/error/critical), `message` |

### Enriched fields

**`device_state_changed`** includes a `changed` array — the attribute keys whose values actually
changed.  Use it instead of diffing `previous` vs `current` manually:

```json
{
  "DeviceStateChanged": {
    "timestamp": "2026-03-25T15:04:05Z",
    "device_id": "yolink_door_01",
    "previous": {
      "open": false,
      "battery_pct": 90
    },
    "current": {
      "open": true,
      "battery_pct": 90
    },
    "changed": [
      "open"
    ]
  }
}
```

**`rule_fired`** includes `trigger_type` (what caused it) and `action_count` (how many actions ran):

```json
{
  "RuleFired": {
    "timestamp": "2026-03-25T15:04:05Z",
    "rule_id": "3f2d…",
    "rule_name": "OH-1 door left open alert",
    "trigger_type": "DeviceStateChanged",
    "action_count": 1
  }
}
```

### Common filter recipes

```sh
# Only rule firings
websocat "…/events/stream?token=$TOKEN&type=rule_fired"

# Device state changes for one device
websocat "…/events/stream?token=$TOKEN&type=device_state_changed&device_id=zwave_23"

# Availability changes (monitor offline sensors)
websocat "…/events/stream?token=$TOKEN&type=device_availability_changed"

# Custom events fired by rule chains
websocat "…/events/stream?token=$TOKEN&type=custom"

# Raw MQTT traffic (diagnostic — high volume)
websocat "…/events/stream?token=$TOKEN&type=mqtt_message"
```

---

## Where each feature lives

When Claude (or you) adds a new feature, here is where each piece typically goes:

| What you're adding | Where to edit |
|---|---|
| New event variant | `crates/hc-types/src/event.rs` + update `event_type_name()` in `hc-api/src/event_log.rs` and `event_device_id()` if device-scoped |
| New trigger type | `crates/hc-types/src/rule.rs` (enum), `crates/hc-core/src/engine.rs` (matching), `crates/hc-core/src/scheduler.rs` (if time-based) |
| New condition type | `crates/hc-types/src/rule.rs` (enum), `crates/hc-core/src/engine.rs` (`eval_condition`) |
| New action type | `crates/hc-types/src/rule.rs` (enum), `crates/hc-core/src/executor.rs` (`run_single_action`) |
| New REST endpoint | `crates/hc-api/src/handlers.rs` (handler fn), `crates/hc-api/src/lib.rs` (route registration) |
| New auth endpoint | `crates/hc-api/src/auth_handlers.rs` + route in `lib.rs` |
| New stored entity | `crates/hc-state/src/rule_store.rs` or a new `*_store.rs` file, exposed via `StateStore` in `lib.rs` |
| New device capability | No code change — capability schema is defined by the plugin at registration time |
| Config change | `config/homecore.toml` schema + parsing struct in `homecore/src/main.rs` |
| New notification provider | `crates/hc-notify/src/<name>.rs` + variant in `ProviderConfig` + build arm in `NotificationService::from_configs` |

---

## Adding a new REST endpoint — checklist

1. Write the handler function in `crates/hc-api/src/handlers.rs` (or `auth_handlers.rs` for auth routes).
2. Register the route in `crates/hc-api/src/lib.rs` — in `public` if no auth needed, `protected` otherwise.
3. If it needs a new `StateStore` method, add it to the appropriate `*_store.rs` file and expose it from `StateStore` in `crates/hc-state/src/lib.rs`.
4. **Document it in `docs/openapi.yaml`.** Path, methods, params, request/response
   shapes, status codes, and the scope the guard requires. This step used to be
   missing from this checklist, and the spec drifted to documenting 39 of 89
   routes before anyone noticed — a spec that lags the server is worse than none,
   because people trust it. Verify parity afterwards:

   ```bash
   # every route registered in the router
   perl -0777 -ne 'while (/\.route\(\s*"([^"]+)"/gs) { print "$1\n" }' \
     crates/hc-api/src/lib.rs | sed -E 's/:([a-zA-Z_]+)/{\1}/g' | sort -u

   # every path documented in the spec (and confirms the YAML still parses)
   yq eval '.paths | keys | .[]' docs/openapi.yaml | sort -u
   ```

   The two lists should be identical. `yq` doubles as the syntax check — the
   spec was silently unparseable for a while (an unquoted `description:` value
   containing `": "` reads as a nested mapping), so *always* run it.
5. Run `cargo check -p hc-api` to verify it compiles.
6. Test it manually with `curl`.

---

## Adding a new action type — checklist

1. Add the variant to `Action` in `crates/hc-types/src/rule.rs`.
2. Add a match arm in `run_single_action` in `crates/hc-core/src/executor.rs`,
   plus its arms in `action_description` and `action_type_name` there.
3. Add at least one unit test in `executor.rs` — see the existing `RepeatUntil` and `Delay` tests as templates.
4. Add an example to `crates/hc-core/tests/rule_corpus/` and a row to the
   action table above.
5. Regenerate `docs/rule-vocabulary.json`:
   `UPDATE_VOCABULARY=1 cargo test -p hc-types --features schema`, and add the
   variant to the `Action` schema in `docs/openapi.yaml`.
6. Run `cargo test -p hc-core` to verify.

---

## Writing a new test

### Unit test (inside a crate)

Add a `#[cfg(test)] mod tests { ... }` block at the bottom of the relevant `.rs` file. Use `#[test]` for sync tests and `#[tokio::test]` for async tests.

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn my_sync_test() {
        assert_eq!(1 + 1, 2);
    }

    #[tokio::test]
    async fn my_async_test() {
        // async code here
    }
}
```

### Integration test

Integration tests live in `homecore/tests/`. The existing `integration_test.rs` is the reference. Key pattern:

- Call `free_port()` to get a random available port — prevents conflicts when tests run in parallel.
- Start a `Broker` on that port.
- Create a temp `StateStore` with paths keyed to the port.
- Subscribe to the `EventBus` **before** publishing anything, or you'll miss events.
- Use `tokio::time::timeout` to avoid hanging indefinitely if something breaks.
- Delete the temp DB files in cleanup.

---

## Common compiler errors and fixes

| Error | Cause | Fix |
|---|---|---|
| `the trait Send is not implemented for Engine` | `rhai` added without `sync` feature | Workspace `Cargo.toml`: `rhai = { version = "1", features = ["sync"] }` |
| `use of unresolved module jsonwebtoken` | `jsonwebtoken` not in crate's deps | Add to `[dev-dependencies]` in that crate's `Cargo.toml` |
| `cannot borrow X as mutable because it is behind a shared reference` | Borrowed before taking a mutable slice from the same variable | Assign to an owned local (`String` / `Vec`) before taking references |
| `expected struct Claims, found ()` | `jwt.validate()` returns `Result<Claims>` — missing `?` or `.unwrap()` | Propagate the error with `?` |
| `RecvError::Lagged` in a loop | Broadcast channel consumer fell behind | Add `Err(RecvError::Lagged(_)) => continue` arm to the match |
| Port already in use (integration test) | Stale test DB or previous run still alive | `rm -f /tmp/hc-test-*.redb /tmp/hc-test-*.db` then retry |
| Server starts but data is gone | Wrong `HOMECORE_HOME` set | Check the "homeCore base directory:" line printed at startup |

---

## System status (`GET /system/status`)

`GET /api/v1/system/status` returns a live snapshot of server health. Requires any authenticated role (Admin, User, or ReadOnly). No auth required from whitelisted IPs.

```sh
curl -s http://localhost:8080/api/v1/system/status \
  -H "Authorization: Bearer $TOKEN" | jq
```

Response:

```json
{
  "version":          "0.1.0",
  "uptime_seconds":   3728,
  "started_at":       "2026-03-24T14:00:00Z",
  "rules_total":      35,
  "rules_enabled":    33,
  "devices_total":    87,
  "plugins_active":   5,
  "state_db_bytes":   1048576,
  "history_db_bytes": 52428800
}
```

---

## Telegram notification channel

Add a Telegram bot channel in `homecore.toml`:

```toml
[[notify.channels]]
name      = "telegram"
type      = "telegram"
bot_token = "123456789:ABCDEFGHIJabcdefghij"
chat_id   = "-1001234567890"   # group/channel: negative; personal: positive
# markdown = true              # optional — MarkdownV2 formatting
```

**Getting your chat_id:**
1. Add the bot to your group/channel, or start a DM with it
2. Send any message to it, then call `https://api.telegram.org/bot{TOKEN}/getUpdates`
3. Copy the `chat.id` from the response

**Rule usage** — same as any other channel:

```toml
[[actions]]
type    = "notify"
channel = "telegram"
message = "Front door opened at 22:15"
```

**`channel = "all"`** fans the message to every configured channel simultaneously. Any individual channel failure is logged but does not stop delivery to the others.

---

## `TimeElapsed` condition

Check that a device attribute has not changed for at least N **seconds** — useful for "door open for more than 10 minutes" patterns without a separate timer device.

```toml
[[conditions]]
type          = "time_elapsed"
device_id     = "yolink_abc123_door"
attribute     = "open"
duration_secs = 600   # 10 minutes
```

The elapsed time is measured from the last *observed value change* for that specific attribute, tracked in the rule engine's in-memory cache. On first evaluation after a restart, `DeviceState.last_seen` is used as a conservative baseline (so a 10-minute elapsed condition will be true if the device hasn't been seen in 10+ minutes).

**Typical pattern** — alert if a door stays open too long:

```toml
[trigger]
type      = "device_state_changed"
device_id = "yolink_abc123_door"
attribute = "open"
to        = true

[[conditions]]
type          = "time_elapsed"
device_id     = "yolink_abc123_door"
attribute     = "open"
duration_secs = 600

[[actions]]
type    = "notify"
channel = "telegram"
message = "Deck door has been open for 10+ minutes"
```

Note: `TimeElapsed` is a condition, not a trigger — the rule still needs a trigger to re-evaluate. For a pure "fire after N minutes" pattern, combine with a `RepeatUntil` or use a `TimerManager` timer.

---

## Backup (`POST /system/backup`)

`POST /api/v1/system/backup` creates a zip archive of all persistent state and returns it as a streaming download.  Requires Admin role.

### What's included

| Archive path | Source |
|---|---|
| `state.redb` | redb database — device registry, scenes, areas, users |
| `history.db` | SQLite time-series state history |
| `config/homecore.toml` | Main configuration file (if present) |
| `config/modes.toml` | Modes configuration (if present) |
| `rules/*.toml` | All rule files (sorted alphabetically) |

### Download via curl

```sh
TOKEN="your-jwt-token"
curl -s -X POST http://localhost:8080/api/v1/system/backup \
  -H "Authorization: Bearer $TOKEN" \
  --output homecore-backup-$(date +%Y%m%d).zip
```

The server sets `Content-Disposition: attachment; filename="homecore-backup-{timestamp}.zip"` automatically.

### Restore from backup

1. Stop homeCore.
2. Unzip the archive.
3. Copy files to their configured paths:
   ```sh
   cp state.redb   /path/to/data/state.redb
   cp history.db   /path/to/data/history.db
   cp config/homecore.toml  /path/to/config/homecore.toml
   cp config/modes.toml     /path/to/config/modes.toml
   cp rules/*.toml          /path/to/rules/
   ```
4. Start homeCore.

### Safety notes

- **redb** uses MVCC/copy-on-write — the file copy is always consistent between transactions.  No checkpoint is required before backup.
- **SQLite** history is append-only — the file copy is safe at any point.
- The backup handler reads files directly from disk in a `spawn_blocking` task.  In-flight writes that have not yet been flushed by the OS are included normally.
- Backup does **not** include logs (`logs/`) or plugin binaries — those are ephemeral.

### Automated daily backup (cron example)

```sh
# /etc/cron.d/homecore-backup
0 3 * * * root TOKEN=$(cat /etc/homecore/backup-token) && \
  curl -sfX POST http://localhost:8080/api/v1/system/backup \
    -H "Authorization: Bearer $TOKEN" \
    --output /var/backups/homecore/homecore-$(date +\%Y\%m\%d).zip && \
  find /var/backups/homecore -name "*.zip" -mtime +30 -delete
```

---

## Prometheus metrics (`GET /metrics`)

homeCore exposes a Prometheus-compatible text endpoint at `/api/v1/metrics`.
No authentication is required — Prometheus scrapers cannot set `Authorization`
headers easily.  If you need access control, put homeCore behind a reverse proxy
(Caddy, nginx) and restrict the `/metrics` path there.

### Quick check

```sh
# Raw text output (no auth needed)
curl -s http://localhost:8080/api/v1/metrics

# Pretty-print metric names only
curl -s http://localhost:8080/api/v1/metrics | grep '^homecore_'
```

### Exposed metrics

| Metric | Type | Description |
|---|---|---|
| `homecore_uptime_seconds` | gauge | Seconds since process start |
| `homecore_devices_total` | gauge | Registered devices (timers, switches, modes included) |
| `homecore_rules_total` | gauge | Total automation rules (enabled + disabled) |
| `homecore_rules_enabled_total` | gauge | Enabled automation rules only |
| `homecore_plugins_total` | gauge | Currently registered plugins |
| `homecore_rule_fires_total` | counter | Rule fire events since process start |
| `homecore_device_state_changes_total` | counter | Device state change events since process start |
| `homecore_scene_activations_total` | counter | Scene activations since process start |
| `homecore_events_total{type="…"}` | counter | All internal bus events, broken down by type |

Gauges are refreshed from live state on every scrape.
Counters accumulate since process start and reset on restart.

#### `homecore_events_total` label values

`device_state_changed`, `device_availability_changed`, `rule_fired`,
`scene_activated`, `plugin_registered`, `plugin_offline`,
`device_name_changed`, `device_schema_changed`, `mqtt_message`, `custom`,
`system_alert`

### Prometheus scrape config

Add to your `prometheus.yml`:

```yaml
scrape_configs:
  - job_name: homecore
    static_configs:
      - targets: ['YOUR_HOMECORE_HOST:8080']
    metrics_path: /api/v1/metrics
    scrape_interval: 30s
```

Replace `YOUR_HOMECORE_HOST` with the machine running homeCore (e.g. `192.168.1.10`).

### Grafana dashboard suggestions

A simple dashboard covering the most useful panels:

| Panel | Query | Visualization |
|---|---|---|
| Uptime | `homecore_uptime_seconds` | Stat |
| Devices | `homecore_devices_total` | Stat |
| Rules (enabled / total) | `homecore_rules_enabled_total`, `homecore_rules_total` | Gauge |
| Rule fires / min | `rate(homecore_rule_fires_total[1m]) * 60` | Time series |
| Device changes / min | `rate(homecore_device_state_changes_total[1m]) * 60` | Time series |
| Events breakdown | `rate(homecore_events_total[5m])` | Time series (by `type` label) |

### Running Prometheus + Grafana locally (Docker)

```sh
# prometheus.yml — save to /tmp/prom/prometheus.yml
# (contents: scrape config from above with target: localhost:8080)
mkdir -p /tmp/prom

cat > /tmp/prom/prometheus.yml << 'EOF'
global:
  scrape_interval: 15s
scrape_configs:
  - job_name: homecore
    static_configs:
      - targets: ['host.docker.internal:8080']
    metrics_path: /api/v1/metrics
EOF

# Start Prometheus
docker run -d --name prometheus -p 9090:9090 -v /tmp/prom:/etc/prometheus prom/prometheus

# Start Grafana (default login: admin / admin)
docker run -d --name grafana -p 3000:3000 grafana/grafana

# Open Grafana → Add data source → Prometheus → URL: http://host.docker.internal:9090
```

Once connected, create a dashboard using the queries from the table above.

### Security note

`/api/v1/metrics` is intentionally unauthenticated so Prometheus scrapers work
without token management.  On a home network this is acceptable.  To restrict
access, use a Caddy `basicauth` block or `allow_hosts` directive in front of
the `/api/v1/metrics` path.

---

## Graceful shutdown

homeCore handles **SIGTERM** and **SIGINT** (Ctrl-C) gracefully.  When a signal is received:

1. The rule engine stops accepting new events.
2. Any rule action tasks that are currently executing are allowed to finish (up to 10 seconds).
3. The HTTP/WebSocket server stops accepting new connections and drains in-flight requests.
4. The scheduler wakes from its sleep and exits cleanly.
5. The process returns `0`.

### Configuration

```toml
# homecore.toml
[shutdown]
drain_timeout_secs = 10   # default; how long to wait for in-flight rule actions
```

Increase `drain_timeout_secs` if you have rules with long-running `CallService` or `Delay` actions that should be allowed to complete before the process exits.

### What happens during the drain window

- In-flight rule action tasks keep running.  If a rule action sequence is mid-execution (e.g. in the middle of a `Delay` or waiting for a `CallService` HTTP response), it is given up to `drain_timeout_secs` seconds to complete.
- After the timeout, any remaining tasks are abandoned and the engine force-stops.  A `WARN` log line is emitted with the count of abandoned tasks.
- New events arriving during the drain are ignored — no new rule evaluations are started.
- HTTP connections that are already open are drained normally by axum; new connections are refused.
- MQTT publishing still works during the drain (the publish handle is still alive), so rule actions that call `set_device_state` or `publish_mqtt` can complete successfully.

### Sending a shutdown signal manually

```sh
# Graceful stop by PID
kill -TERM $(pgrep homecore)

# Or press Ctrl-C in the terminal where homecore is running

# Verify clean shutdown in logs:
# INFO Rule engine: shutdown signal received — stopping event loop
# INFO Scheduler: shutdown signal received — stopping
# INFO API server: shutdown signal received — draining connections
# INFO Rule engine stopped
```

### systemd service integration

A proper systemd unit sends SIGTERM and waits for the process to exit.  homeCore handles this natively — no `KillSignal` override needed.

```ini
# /etc/systemd/system/homecore.service
[Unit]
Description=homeCore Home Automation Server
After=network.target
Wants=network-online.target

[Service]
Type=simple
User=homecore
WorkingDirectory=/opt/homecore
ExecStart=/opt/homecore/bin/homecore
Restart=on-failure
RestartSec=5s

# Give homeCore up to 15 seconds to finish in-flight work.
# The 10-second engine drain + a few seconds buffer.
TimeoutStopSec=15

[Install]
WantedBy=multi-user.target
```

```sh
# Install and enable
sudo systemctl daemon-reload
sudo systemctl enable homecore
sudo systemctl start homecore

# Graceful stop
sudo systemctl stop homecore

# Reload after config change (stop + start; rules hot-reload without restart)
sudo systemctl restart homecore

# Tail logs
sudo journalctl -fu homecore
```

### Docker container integration

`docker stop` sends SIGTERM to PID 1 and waits for the container to exit (default 10 seconds, configurable with `--time`).  To ensure homeCore's drain window fits within Docker's timeout, use `--stop-timeout 15`:

```sh
# Start
docker run -d \
  --name homecore \
  --stop-timeout 15 \
  -v /opt/homecore:/data \
  -e HOMECORE_HOME=/data \
  -p 8080:8080 \
  homecore:latest

# Graceful stop (waits up to 15s for in-flight work)
docker stop homecore

# Force-kill immediately (skips drain — avoid in production)
docker kill homecore
```

If using Docker Compose, set `stop_grace_period`:

```yaml
services:
  homecore:
    image: homecore:latest
    stop_grace_period: 15s
    environment:
      HOMECORE_HOME: /data
    volumes:
      - homecore-data:/data
    ports:
      - "8080:8080"
```

### Verifying clean shutdown in logs

A clean shutdown produces this sequence:

```
INFO  Received SIGTERM — initiating graceful shutdown
INFO  Rule engine: shutdown signal received — stopping event loop
INFO  Scheduler: shutdown signal received — stopping
INFO  API server: shutdown signal received — draining connections
INFO  Rule engine stopped
```

If the drain timed out you will see:

```
WARN  Rule engine: shutdown drain timed out — forcing stop  in_flight=2
```

This means two rule action tasks were still running at the 10-second mark.  Common causes: `CallService` with a slow upstream, `Delay` with a duration longer than 10 seconds, or `RepeatUntil` still iterating.  Consider reducing timeouts on external service calls or breaking long `Delay` sequences into smaller chunks if clean shutdown under 10 seconds is required.

### Checking for in-flight tasks in metrics

The Prometheus endpoint is still served during the drain window.  You can monitor in-flight activity before stopping:

```sh
# Watch rule fires and state changes in real time
watch -n1 'curl -s http://localhost:8080/api/v1/metrics | grep homecore_rule'
```

---

## Useful one-liners for manual testing

```sh
# Health check (no auth needed)
curl -s http://localhost:8080/api/v1/health | jq

# System status (uptime, rule/device counts, DB sizes)
curl -s http://localhost:8080/api/v1/system/status -H "Authorization: Bearer $TOKEN" | jq

# List everything
curl -s http://localhost:8080/api/v1/devices     -H "Authorization: Bearer $TOKEN" | jq
curl -s http://localhost:8080/api/v1/automations -H "Authorization: Bearer $TOKEN" | jq
curl -s http://localhost:8080/api/v1/scenes      -H "Authorization: Bearer $TOKEN" | jq
curl -s http://localhost:8080/api/v1/areas       -H "Authorization: Bearer $TOKEN" | jq
curl -s http://localhost:8080/api/v1/plugins     -H "Authorization: Bearer $TOKEN" | jq
curl -s http://localhost:8080/api/v1/events      -H "Authorization: Bearer $TOKEN" | jq

# Filter rules by tag
curl -s "http://localhost:8080/api/v1/automations?tag=deck" -H "Authorization: Bearer $TOKEN" | jq

# Bulk disable a group of rules (e.g. for maintenance)
curl -s -X PATCH "http://localhost:8080/api/v1/automations?tag=door-alerts" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": false}'

# Dry-run a rule without executing it
curl -s -X POST http://localhost:8080/api/v1/automations/RULE_ID/test \
  -H "Authorization: Bearer $TOKEN" | jq

# View last 20 evaluations of a rule (debug why it isn't firing)
curl -s http://localhost:8080/api/v1/automations/RULE_ID/history \
  -H "Authorization: Bearer $TOKEN" | jq

# Fire a webhook (no auth needed — path is the secret)
curl -s -X POST http://localhost:8080/api/v1/webhooks/YOUR_PATH \
  -H "Content-Type: application/json" \
  -d '{"key": "value"}'

# Watch the live event stream (requires websocat: cargo install websocat)
websocat "ws://localhost:8080/api/v1/events/stream?token=$TOKEN"

# Check compiler output on save (requires cargo-watch: cargo install cargo-watch)
cargo watch -x "check --workspace"
```

---

## Polling an HTTP endpoint

The `http-poller` example plugin that used to be described here was removed
with the other pre-monorepo examples. To bring a JSON endpoint into homeCore
as a device, write a small plugin: start from `plugins/hc-plugin-template`
and follow `docs/plugin-development.md`.

---

## Z-Wave (`hc-zwave` plugin)

homeCore integrates Z-Wave via the **`hc-zwave`** plugin, a standalone Rust binary that connects directly to **zwave-js-server** over its native WebSocket API. This gives lower latency and more reliable state than the MQTT bridge approach — events arrive as typed values from the Z-Wave driver rather than passing through an intermediate MQTT layer.

Source: `../hc-zwave/` (separate git repo)

---

### Prerequisites

1. Install and run **ZwaveJS UI** (Docker is easiest). It bundles zwave-js-server on port 3000:

```sh
docker run -d --name zwave-js-ui -p 8091:8091 -p 3000:3000 --device=/dev/ttyUSB0 -v $(pwd)/store:/usr/src/app/store zwavejs/zwave-js-ui:latest
```

2. In the ZwaveJS UI web UI (`http://<host>:8091`), open **Settings → WS Server**:
   - **Enabled**: on (WebSocket server must be running on port 3000)

No MQTT configuration in ZwaveJS UI is required — `hc-zwave` bypasses ZwaveJS UI's MQTT bridge entirely.

---

### Configuration

Copy the example and fill in your values:

```sh
cd ../hc-zwave
cp config/config.toml.example config/config.toml
```

```toml
[homecore]
broker_host = "127.0.0.1"
broker_port = 1883
plugin_id   = "plugin.zwave"
password    = ""               # must match [[mqtt.clients]] in homecore.toml

[server]
url            = "ws://localhost:3000"
schema_version = 32            # clamped to server's advertised min/max automatically
```

---

### Running

```sh
cd ../hc-zwave
cargo build --release
./target/release/hc-zwave              # uses config/config.toml by default
./target/release/hc-zwave /path/to/config.toml   # explicit path
```

Logs go to `logs/hc-zwave.log.<date>` (daily rolling) and stderr.

---

### How it works

**Startup (handshake)**

On connect, `hc-zwave` performs the zwave-js-server three-step handshake:

1. Receives server `version` announcement
2. Sends `set_api_schema` to negotiate schema version
3. Sends `start_listening` — server responds with full Z-Wave state (all nodes + all current values)

For every node in the initial state, `hc-zwave` publishes:
- `homecore/devices/zwave_{nodeId}/state` — full device state (retained)
- `homecore/devices/zwave_{nodeId}/availability` — `online`/`offline` based on node status

**Live events**

| zwave-js-server event | homeCore action |
|---|---|
| `value updated` | `state/partial` publish with translated attribute |
| `node status changed` | `availability` publish (`Alive`/`Awake` → online, `Dead` → offline) |
| `node ready` | Full state republish (handles sleeping battery devices that come online) |
| `node name updated` | `state/partial` with `{"name": "..."}` |
| `node location updated` | `state/partial` with `{"location": "..."}` |
| `node removed` | `availability` offline |

**Commands**

Incoming `homecore/devices/zwave_{nodeId}/cmd` payloads are translated and sent as `node.set_value` WebSocket commands:

```sh
curl -X PATCH http://localhost:8080/api/v1/devices/zwave_5/state -d '{"brightness_pct": 80}'
# → node.set_value: nodeId=5, CC=38, ep=0, property="targetValue", value=79

curl -X PATCH http://localhost:8080/api/v1/devices/zwave_5/state -d '{"locked": true}'
# → node.set_value: nodeId=5, CC=98, ep=0, property="targetMode", value=255
```

**Reconnect**

If the WebSocket connection drops, `hc-zwave` reconnects with exponential backoff (2 s → 60 s max). Full state is republished on every reconnect.

---

### Supported CommandClasses

| CC | Number | homeCore attributes |
|----|--------|---------------------|
| Binary Sensor | 48 | `motion`, `open`, `water_detected`, `smoke`, `co`, `vibration`, `tampered` |
| Binary Switch | 37 | `on` |
| Multilevel Switch / Dimmer | 38 | `brightness_pct` (0–100; Z-Wave 0–99 converted) |
| Multilevel Sensor | 49 | `temperature` (°C), `humidity`, `illuminance` (lux), `uv_index`, `co2`, `pressure` (hPa) |
| Meter | 50 | `power_w`, `energy_kwh`, `voltage`, `current_a` |
| Color Switch | 51 | `color_rgb` |
| Thermostat Mode | 64 | `hvac_mode` (`off`/`heat`/`cool`/`auto`/`fan_only`/`dry`; others keep their own name, e.g. `energy_heat`) |
| Thermostat Operating State | 66 | `hvac_action` |
| Thermostat Setpoint | 67 | `heat_setpoint`, `cool_setpoint` (°C, converted from °F thermostats) |
| Door Lock | 98 | `locked` (0/255 → false/true) |
| Window Covering | 106 | `position`, `tilt_pct` |
| Notification | 113 | `locked`, `open`, `tampered`, `smoke`, `co`, `water_detected` |
| Battery | 128 | `battery_pct`, `battery_low` |

Alias table lives in `src/translator.rs`. To add a new CC, add an `AliasEntry` row to the `ALIAS_TABLE` slice — no other changes needed.

---

### Adding support for a new CC or property

Edit `src/translator.rs` and add one or more entries to `ALIAS_TABLE`:

```rust
// Read-only sensor value
AliasEntry { key: "49/0/Soil moisture", attribute: "soil_moisture", transform: Transform::Identity, is_write: false },

// Writable with separate read/write properties
AliasEntry { key: "38/1/currentValue", attribute: "brightness_ep1", transform: Transform::Identity, is_write: false },
AliasEntry { key: "38/1/targetValue",  attribute: "brightness_ep1", transform: Transform::Identity, is_write: true  },
```

- Set `is_write: true` on the entry that should receive commands (usually `targetValue`).
- Use `Transform::NonzeroBool` for attributes where the raw value is 0/255 (e.g. lock modes).
- Use `Transform::ModeMap` for integer-to-string mode translations — add mappings to the `THERMOSTAT_MODE_FWD_DATA` / `THERMOSTAT_MODE_REV_DATA` tables, or add a new `Transform` variant for other CCs.

To find the exact property names for your device, watch the WebSocket stream:

```sh
websocat ws://localhost:3000
# Then send: {"messageId":"x","command":"start_listening"}
# Watch for "value updated" events and note the property/propertyKey fields
```

---

### Multi-endpoint devices

Devices with multiple logical channels (dual-outlet plugs, thermostats with heating + cooling setpoints) use `ep{N}_` prefixed attribute names:

```rust
AliasEntry { key: "37/1/currentValue", attribute: "ep1_on", transform: Transform::Identity, is_write: false },
AliasEntry { key: "37/1/targetValue",  attribute: "ep1_on", transform: Transform::Identity, is_write: true  },
AliasEntry { key: "37/2/currentValue", attribute: "ep2_on", transform: Transform::Identity, is_write: false },
AliasEntry { key: "37/2/targetValue",  attribute: "ep2_on", transform: Transform::Identity, is_write: true  },
```

This gives device `zwave_5` a state like `{"on": true, "ep1_on": false, "ep2_on": true}`. Commands work identically — PATCH with `{"ep2_on": false}` routes to endpoint 2.

---

### Troubleshooting

**Devices not appearing**
- Confirm ZwaveJS UI WebSocket server is enabled on port 3000
- Check `hc-zwave` logs for connection errors; the handshake logs `"Connected to zwave-js-server"` and `"Received initial Z-Wave state"` on success
- Ensure `plugin_id` in `config/config.toml` matches an `[[mqtt.clients]]` entry in `homecore.toml`

**Attribute shows as raw value instead of canonical name**
- The CC/endpoint/property combination isn't in `ALIAS_TABLE` — add an entry in `src/translator.rs`

**Commands not reaching the device**
- The attribute must have an entry with `is_write: true` in `ALIAS_TABLE`; check `hc-zwave` logs for "No write target for attribute" warnings
- Verify the node is reachable (not dead/asleep) in ZwaveJS UI

**Lock shows wrong value**
- Door Lock (CC 98) uses integer values 0/255; `hc-zwave` applies `Transform::NonzeroBool` automatically. If your lock uses different values, add a custom `AliasEntry` with the appropriate transform.

---

## Roku (`hc-roku` plugin)

homeCore controls Roku streaming players and Roku TVs through the **`hc-roku`** plugin, which speaks Roku's [External Control Protocol](https://developer.roku.com/dev/docs/external-control-api) — a plain-HTTP API every Roku serves on port 8060. Each device registers as one `media_player`.

Source: `../hc-roku/` (separate git repo)

---

### The device setting that breaks everything

> Settings → System → Advanced system settings → Control by mobile apps → **Network access**

Must be `Default` or `Permissive`. Set to **Disabled**, ECP keeps answering `query/device-info` and `query/apps` but returns **HTTP 403** for every `keypress`, `keydown`, `keyup`, `query/icon`, and both TV-channel queries. The symptom is a device that appears online in homeCore, reports what it is playing, and silently ignores every command. The plugin surfaces the 403 with this setting named in the error text — check the plugin log before suspecting anything else.

---

### How it works

There is no push channel in ECP, so all state comes from polling:

- `query/device-info` **every cycle** — the only source of the power state, and the reachability check.
- `query/active-app`, `query/media-player` — only while `power-mode` is `PowerOn`. In standby these return the *last* running app, which would leave `source` reporting Netflix on a TV that has been off for a week.
- `query/tv-active-channel` — only on a Roku TV whose active app is `tvinput.dtv`.
- `query/apps`, `query/tv-channels` — on a slow separate cadence (`app_refresh_interval_secs`, default 1 h); these change when someone installs a channel or re-scans the tuner, not when they press a button.

Poll cadence is `poll_interval_secs` (default 10 s) while on, `standby_poll_interval_secs` (default 60 s) while in standby or unreachable. Full state is published **only when it changes** — ECP answers identically between polls far more often than not.

After a command the plugin waits ~900 ms before re-polling. Roku applies a keypress asynchronously; polling immediately reads the state from *before* the press and publishes a value the next cycle contradicts.

**Discovery** is SSDP (`ST: roku:ecp`, multicast `239.255.255.250:1900`), swept at startup and every `discovery_interval_secs`. Discovered devices are keyed by **serial number**, persisted in the plugin's durable learned-state document, so a Roku that moves to a new DHCP address keeps its homeCore device id — and with it its name, room, and every rule referencing it.

SSDP is link-local: it does not cross a VLAN, and it does not cross a Docker bridge network. Use `manual_hosts` (or `--network host`) for anything multicast can't reach. ECP itself is ordinary unicast HTTP and works either way.

---

### Configuration

`config/config.toml` — on a flat network only `[homecore]` is required; devices discover themselves.

```toml
[homecore]
broker_host = "127.0.0.1"
broker_port = 1883
plugin_id   = "plugin.roku"

[roku]
discovery_enabled          = true
auto_add_discovered        = true
discovery_interval_secs    = 900
poll_interval_secs         = 10    # while powered on
standby_poll_interval_secs = 60    # while in standby / unreachable
app_refresh_interval_secs  = 3600
wake_on_lan                = true
# manual_hosts = ["10.0.20.50"]    # for Rokus SSDP can't reach

# Optional — pin an id, or run with discovery off
#[[devices]]
#host  = "192.168.1.40"
#hc_id = "roku_living_room"
#name  = "Living Room Roku"
#area  = "living_room"
```

---

### State published to homeCore

```json
{
  "state": "playing",
  "on": true,
  "power_mode": "PowerOn",
  "source": "Netflix",
  "app_id": "12",
  "app_name": "Netflix",
  "app_type": "appl",
  "is_tv_input": false,
  "media_position": 38,
  "media_duration": 6496,
  "media_is_live": false,
  "media_format": {
    "container": "hls",
    "video": "mpeg4_10b"
  },
  "available_sources": [
    "Netflix",
    "YouTube",
    "Antenna TV"
  ],
  "available_apps": [
    {
      "Appl": {
        "id": "12",
        "name": "Netflix"
      }
    }
  ],
  "available_inputs": [
    {
      "id": "tvinput.hdmi1",
      "name": "Blu-ray player"
    }
  ],
  "model_name": "Roku Ultra",
  "is_tv": false,
  "device_info": {
    "…": "full query/device-info dump"
  }
}
```

`state` follows the `media_player` device type (`playing | paused | stopped | idle | buffering | unavailable`), mapped from context rather than straight from ECP:

| Situation | `state` |
|---|---|
| `<player state="play">` | `playing` |
| `<player state="pause">` | `paused` |
| `<player state="startup" \| "buffer">` | `buffering` |
| Roku TV tuned to a channel (the tuner bypasses the media player entirely) | `playing` |
| Home screen | `idle` |
| App open, nothing playing | `stopped` |
| Standby — ECP still answers | `stopped`, `on: false` |
| Not reachable at all | `unavailable` + availability `offline` |

Standby is deliberately **not** `unavailable`: ECP answers fine, and a rule waiting on `unavailable` would never see the device come back.

**No `volume` attribute.** ECP exposes VolumeUp/VolumeDown/VolumeMute as key presses and reports no level back, so there is nothing to publish and no slider to bind. Same reason `media_position` is read-only — Roku has no seek.

---

### Commands

Both forms work on `homecore/devices/{hc_id}/cmd`.

**Attributes** (what `PATCH /devices/{id}/state` sends): `on`, `source`, `state`, `tv_channel`, `mute`, `key`, `text`.

**Actions:**

| Group | Actions |
|---|---|
| Power | `power_on`, `power_off`, `power_toggle` |
| Transport | `play`, `pause`, `play_pause`, `stop`, `next`, `previous`, `instant_replay` |
| Navigation | `home`, `back`, `select`, `up`, `down`, `left`, `right`, `info`, `enter`, `backspace`, `find_remote` |
| Volume | `volume_up`, `volume_down`, `mute` — all take `count` |
| Live TV | `channel_up`, `channel_down`, `tune` (`channel: "14.3"`) |
| Apps | `launch_app` (`app`, `content_id`, `media_type`, `params`), `select_source`, `install_app`, `exit_app`, `app_state` |
| Raw input | `key` (`key`, `count`, `hold_ms`), `key_hold`, `key_down`, `key_up`, `text` (`text`, `submit`), `send_input`, `search` |

Two behaviours worth knowing:

- **`play` and `pause` are idempotent.** Roku's `Play` is one key that *toggles*, so sending it to an already-playing stream pauses it. The plugin checks the last polled state and does nothing when the device is already where you asked for — which is what a rule firing twice needs. Use `play_pause` when you actually want a toggle.
- **`stop` sends `Back`.** ECP has no stop; `Back` is what leaves playback on a real remote.
- **`tune` is a deep link** (`/launch/tvinput.dtv?ch=14.3`), not key presses — `ChannelUp`/`ChannelDown` can only step, so they could never reach a requested channel.

`launch_app` accepts a channel **name** as well as an id, resolving exact matches first and then unique prefixes, so `"netflix"` works. An ambiguous prefix is an error rather than a guess.

```sh
# Turn on and open Netflix
curl -X PATCH http://localhost:8080/api/v1/devices/roku_living_room/state \
  -H "Authorization: Bearer $TOKEN" \
  -d '{"on": true, "source": "Netflix"}'

# Deep-link to a title
curl -X POST http://localhost:8080/api/v1/devices/roku_living_room/actions \
  -H "Authorization: Bearer $TOKEN" \
  -d '{"action":"launch_app","app":"Netflix","content_id":"80100172","media_type":"movie"}'

# Type into a focused search box, then submit
curl -X POST http://localhost:8080/api/v1/devices/roku_living_room/actions \
  -H "Authorization: Bearer $TOKEN" \
  -d '{"action":"text","text":"the expanse","submit":true}'
```

Text entry sends one `Lit_` keypress per **character** (`€` is one key, `Lit_%E2%82%AC`, not three), with a configurable `type_delay_ms` gap — Roku's on-screen keyboards drop keys that arrive faster than the UI redraws.

---

### Powering on a TV that is fully off

A Roku TV in full power-off has no network stack, so `POST /keypress/PowerOn` has nothing to arrive at. With `wake_on_lan = true` (default), `power_on` on an unreachable device sends a Wake-on-LAN magic packet to the MAC cached from `device-info` while the device was last online — which is why a device must have been polled successfully at least once before this can work.

Standby (`power-mode` = `Ready`) is different: ECP is still listening and `PowerOn` works normally.

---

### Plugin actions

| Action | Purpose |
|---|---|
| `discover_devices` | Streaming SSDP sweep; registers what it finds |
| `list_devices` | Managed devices with address, serial, source (config vs discovered), reachability |
| `refresh_catalog` | Re-read installed channels, inputs, TV lineup now instead of on the hourly timer |
| `device_info` | Raw `query/device-info` per device — first diagnostic to reach for |
| `send_command` | Run one device command and get a real success/failure (the device `cmd` topic is fire-and-forget) |
| `app_icon` | Channel icon as a data URI |
| `forget_stale_devices` | Unregister discovered devices that no longer answer (admin) |

Device cleanup is deliberately manual. A Roku that is unplugged, or a TV that is fully powered off, is indistinguishable from one that has been thrown away, so the plugin never retires a device on its own while discovery is enabled — `forget_stale_devices` is the explicit escape hatch. Devices listed in `[[devices]]` are never removed. With `discovery_enabled = false` the config *is* the complete inventory, so the plugin reconciles against it at startup like every other plugin.

---

### Troubleshooting

**Device appears online but ignores all commands** — "Control by mobile apps" is Disabled. See above; the plugin log carries the 403 and the fix.

**No devices discovered** — SSDP is link-local. Check the plugin and the Rokus are on the same subnet, and that the container is on host networking. Add each address to `manual_hosts` to bypass discovery entirely.

**A device got a new id after a while** — that only happens if it answered without a serial number (`query/device-info` has neither `serial-number` nor `device-id`), in which case the id is derived from the address. Pin it with a `[[devices]]` entry.

**`media_title` is empty on a streaming app** — expected. Roku reports no title through ECP; `query/media-player` gives position, duration and format only. Live TV is the exception: `program-title` from the tuner fills `media_title`.

**`exit_app` / `app_state` return an error** — both are developer-mode endpoints (Roku OS 13.0+) and are rejected on a retail device.

---

## WLED (`hc-wled` plugin)

homeCore integrates [WLED](https://kno.wled.ge) LED controllers via the **`hc-wled`** plugin, a standalone Rust binary that talks to WLED's JSON HTTP API and WebSocket interface. Each configured WLED device registers as a single `wled_light` device in homeCore.

Source: `../hc-wled/` (separate git repo)

---

### How it works

On startup the plugin fetches `/json/info` for each configured device, registers the device with homeCore (capabilities schema included), then starts a per-device state listener:

- **WebSocket mode** (`ws://{host}/ws`) — used when `info.ws >= 0`. WLED broadcasts the full state JSON to all connected WebSocket clients on every state change. This gives real-time updates with no polling overhead.
- **HTTP poll mode** — fallback when WebSocket is unsupported. Polls `GET /json/state` on a configurable interval (default 30 s).

WebSocket mode auto-falls-back to an HTTP poll on each connection failure, then retries the WebSocket after `poll_interval_secs`.

Commands arrive on `homecore/devices/{hc_id}/cmd`, are translated to a `POST /json/state` body, and a fresh state read is published after each command.

---

### Configuration

`config/config.toml` (not committed — copy and fill in):

```toml
[homecore]
broker_host = "127.0.0.1"
broker_port = 1883
plugin_id   = "plugin.wled"
# password  = ""              # must match [[mqtt.clients]] in homecore.toml

[wled]
poll_interval_secs = 30       # fallback polling when WebSocket unavailable

[[devices]]
host  = "192.168.1.200"       # WLED device IP or hostname
hc_id = "wled_deck"           # stable homeCore device ID
name  = "Deck LED Strip"
area  = "deck"
# poll_interval_secs = 60     # per-device override
```

Add one `[[devices]]` block per WLED controller.

---

### Running

```sh
cd ../hc-wled && cargo run -- config/config.toml
```

Successful startup prints:
```
INFO hc_wled: homeCore MQTT client created host="127.0.0.1" port=1883
INFO hc_wled: Connected to homeCore broker
INFO hc_wled: WLED device online hc_id="wled_deck" ver="0.14.1" leds=144 effects=186 palettes=71 ws=0
INFO hc_wled: Connecting WebSocket url="ws://192.168.1.200/ws"
```

---

### State published to homeCore

```json
{
  "on":             true,
  "brightness_pct": 78.4,
  "transition_ms":  700,
  "color_rgb":      { "r": 255, "g": 170, "b": 0 },
  "effect_id":      5,
  "effect_speed":   180,
  "effect_intensity": 128,
  "palette_id":     10,
  "preset_id":      null
}
```

An abridged example; `plugins/hc-wled/README.md` lists every field.
`color_rgb` is the primary colour of the first segment. `preset_id` is `null`
while no preset is active.

---

### Commands

Send to `homecore/devices/{hc_id}/cmd` as JSON. Fields can be combined:

| Field | Type | Notes |
|-------|------|-------|
| `on` | `bool` | power on/off |
| `brightness_pct` | `0.0–100.0` | converted to WLED's 0–255 |
| `color_rgb` | `{r, g, b}` | primary colour |
| `effect_id` | `int` | effect ID (see WLED effect list) |
| `effect_speed` | `0–255` | |
| `effect_intensity` | `0–255` | |
| `palette_id` | `int` | palette ID |
| `preset_id` | `int` | recall preset by ID |
| `transition_ms` | `int` (ms) | one-shot crossfade time |

`color_rgb`, `effect_id`, `effect_speed`, `effect_intensity` and `palette_id`
apply to `segment` (an id, `"all"` or `"selected"`; segment 0 when left out).
`plugins/hc-wled/README.md` lists every command, including `segments` for
several at once. The 0–255 `brightness`, `preset`, `effect`, `palette` and
`cct` are no longer taken.

**Examples:**

```sh
# Turn on at 80% brightness with a warm-white color
curl -X PATCH http://localhost:8080/api/v1/devices/wled_deck/state \
  -H "Authorization: Bearer $TOKEN" \
  -d '{"on":true,"brightness_pct":80,"color_rgb":{"r":255,"g":180,"b":80}}'

# Activate effect 5 (Breathe) with custom speed
curl -X PATCH http://localhost:8080/api/v1/devices/wled_deck/state \
  -H "Authorization: Bearer $TOKEN" \
  -d '{"on":true,"effect_id":5,"effect_speed":120,"effect_intensity":200}'

# Recall preset 3
curl -X PATCH http://localhost:8080/api/v1/devices/wled_deck/state \
  -H "Authorization: Bearer $TOKEN" \
  -d '{"preset_id":3}'
```

---

### Rule integration

**Turn on deck LEDs when a door opens at night:**

```toml
[trigger]
type      = "device_state_changed"
device_id = "yolink_abc123"
attribute = "open"
to        = true

[[conditions]]
type      = "device_state"
device_id = "mode_night"
attribute = "on"
op        = "eq"
value     = true

[[actions]]
type      = "set_device_state"
device_id = "wled_deck"
state     = { on = true, brightness_pct = 75, color = [255, 140, 40] }
```

**Activate a WLED preset from a rule:**

```toml
[[actions]]
type      = "set_device_state"
device_id = "wled_deck"
state     = { preset = 3 }
```

**Call the WLED API directly for advanced control (multi-segment, playlists):**

```toml
[[actions]]
type   = "call_service"
url    = "http://192.168.1.200/json/state"
method = "POST"
body   = { seg = [{ id = 0, col = [[255,0,0]] }, { id = 1, col = [[0,0,255]] }] }
```

---

### WLED JSON API quick reference

All endpoints are on the WLED device directly (`http://{host}/...`):

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `/json/info` | GET | Device info: name, version, LED count, effect/palette counts |
| `/json/state` | GET | Current state |
| `/json/state` | POST | Set state |
| `/json/eff` | GET | Effect name list (index = effect ID) |
| `/json/pal` | GET | Palette name list (index = palette ID) |
| `/json` | GET | Full object: `{state, info, effects, palettes}` |

**Useful state fields:**

```json
{ "on": true, "bri": 200, "ps": -1,
  "seg": [{ "col": [[255,170,0],[0,0,0],[0,0,0]], "fx": 0, "sx": 128, "ix": 128, "pal": 0 }] }
```

- `bri`: master brightness 0–255
- `ps`: active preset (-1 = none)
- `seg[0].col`: array of three color slots `[[r,g,b], [r,g,b], [r,g,b]]`
- `seg[0].fx`: effect ID
- `seg[0].sx` / `ix`: speed / intensity 0–255
- `seg[0].pal`: palette ID
- `tt`: one-shot transition (POST only, ×100 ms units, e.g. `"tt":5` = 500 ms)
- Add `"v":true` to a POST body to receive the full updated state in the response

---

### Troubleshooting

**Device not appearing in homeCore**
- Confirm WLED is reachable: `curl http://{host}/json/info`
- Check `plugin_id` matches an `[[mqtt.clients]]` entry in `homecore.toml`
- Check `hc-wled` logs for registration errors

**State not updating**
- If WebSocket is shown as unsupported (`ws=-1` in startup log), the plugin falls back to HTTP polling — check `poll_interval_secs` isn't too large
- Some WLED builds on ESP8266 disable WebSocket to save RAM; polling is the only option there

**Commands silently ignored**
- Check `hc-wled` logs for "No recognized fields in WLED command" — the command JSON may use wrong field names
- Verify the device is online (`available: true` in homeCore device state)

---

## What "done" looks like for each phase

Use this as a checklist when finishing a feature before moving on.

- [ ] `cargo check --workspace` — zero errors, zero warnings
- [ ] `cargo test --workspace` — all tests pass
- [ ] New behaviour has at least one unit test
- [ ] Manual `curl` smoke test passes against a running server
- [ ] No `unwrap()` calls on paths that can realistically fail in production
- [ ] Tracing log lines added at `info` for major state changes, `debug` for verbose paths

## Rule Engine Analysis

### What the engine does well

- Simple trigger → condition → action rules are easy to write in TOML.
- `[[conditions]]` blocks provide AND logic out of the box.
- `ScriptExpression` conditions let you embed arbitrary Rhai boolean logic without
  a new Rust type for every predicate.
- `Parallel` and `RepeatUntil` actions cover the most common concurrency patterns.
- Rules are pure data — no recompile to add automations.

### Limitations and workarounds

#### Single trigger per rule

**Limitation:** Each rule has exactly one `[trigger]` block. There is no native
OR-trigger.

**Workaround:** Write one rule per trigger. Give them the same `[[conditions]]`
and `[[actions]]`. Use copy-paste or the API to keep them in sync.

```toml
# Rule 1 — trigger from motion sensor A
[trigger]
type      = "device_state_changed"
device_id = "sensor_a"
attribute = "motion"

# Rule 2 — same logic, trigger from motion sensor B
[trigger]
type      = "device_state_changed"
device_id = "sensor_b"
attribute = "motion"
```

#### Conditions are AND only at the top level

**Limitation:** Multiple `[[conditions]]` entries are always AND-joined.

**Workaround for OR:** Use a single `ScriptExpression` condition:

```toml
[[conditions]]
type   = "script_expression"
script = """
  device_state("sensor_a")["motion"] == true ||
  device_state("sensor_b")["motion"] == true
"""
```

#### No native if/then/else branching in action sequences

**Limitation:** Before `Action::Conditional` was added, an action list had no
way to branch. You needed two separate rules with opposing conditions.

**Solution:** The `Conditional` action (described below) provides inline
if/then/else branching driven by a Rhai expression.

#### `RunScript` was read-only

**Historical note:** The original `RunScript` action could read device state via
`device_state("id")` but could not command devices, send notifications, or call
HTTP endpoints. Scripts were effectively computed values with no side effects.

**Solution:** `RunScript` now collects side effects synchronously inside the Rhai
sandbox and executes them asynchronously after the script returns. See
[Action: RunScript](#action-runscript-with-side-effects).

---

## Complex Rules — How-To Guide

### Decision tree: which action type to use?

```
Need to branch on a condition at runtime?
  └─ Yes → use Action::Conditional

Need to repeat steps until a condition is met?
  └─ Yes → use Action::RepeatUntil

Need device commands + HTTP + notify in a single script?
  └─ Yes → use Action::RunScript with side-effect functions

Need two or more actions to run at the same time?
  └─ Yes → use Action::Parallel

Everything else → use the dedicated action types
  (SetDeviceState, CallService, Notify, Delay, …)
```

### Building OR conditions

```toml
# Multiple devices: fire if either is open
[[conditions]]
type   = "script_expression"
script = """
  device_state("door_front")["open"] == true ||
  device_state("door_back")["open"] == true
"""

# Time range OR another device
[[conditions]]
type   = "script_expression"
script = """
  current_hour() >= 22 ||
  device_state("guest_mode_switch")["on"] == true
"""
```

### Building AND conditions with mixed logic

```toml
# All of these must be true:
[[conditions]]
type   = "script_expression"
script = """
  device_state("presence_home")["occupied"] == true &&
  (current_hour() >= 6 && current_hour() < 23)       &&
  device_state("alarm_panel")["armed"] == false
"""
```

### Nesting Conditional inside Parallel

Actions can be nested arbitrarily. A `Parallel` block may contain `Conditional`
actions; a `Conditional` branch may contain `Parallel` or `RunScript` actions.

---

## Action: Conditional

Evaluates a Rhai boolean expression at runtime and executes one of two action
branches. Equivalent to if/then/else inside a rule's action sequence.

### TOML syntax

```toml
[[actions]]
type      = "conditional"
condition = "<rhai expression returning bool>"

  [[actions.then_actions]]
  type = "…"   # any action type

  [[actions.else_actions]]
  type = "…"   # any action type (optional — omit or leave empty to do nothing)
```

`else_actions` is optional. If omitted the false branch does nothing.

### Available variables in `condition`

All Rhai scripts (conditions and side-effect scripts) have access to:

| Function | Returns | Description |
|---|---|---|
| `device_state("id")` | map | Current attribute map for the device. Returns `{}` if unknown. |
| `current_hour()` | `i64` | Local hour 0–23 |
| `current_minute()` | `i64` | Local minute 0–59 |
| `current_weekday()` | `String` | `"Monday"`, `"Tuesday"`, … |

### Example: morning/afternoon music

```toml
[[actions]]
type      = "conditional"
condition = "current_hour() >= 6 && current_hour() < 12"

  [[actions.then_actions]]
  type   = "call_service"
  url    = "http://192.168.1.200:5005/Bathroom/favorite/1"
  method = "GET"

  [[actions.else_actions]]
  type   = "call_service"
  url    = "http://192.168.1.200:5005/Bathroom/favorite/0"
  method = "GET"
```

### Example: only act if another device is in a certain state

```toml
[[actions]]
type      = "conditional"
condition = 'device_state("presence_home")["occupied"] == true'

  [[actions.then_actions]]
  type    = "notify"
  channel = "pushover"
  message = "Motion detected — someone is home."

  [[actions.else_actions]]
  type    = "notify"
  channel = "pushover"
  message = "Motion detected — house is empty."
```

### Example: nested Conditional (weekday vs. weekend)

```toml
[[actions]]
type      = "conditional"
condition = 'current_weekday() == "Saturday" || current_weekday() == "Sunday"'

  [[actions.then_actions]]
  type      = "conditional"
  condition = "current_hour() >= 9"   # weekend: don't start until 9 AM

    [[actions.then_actions.then_actions]]
    type      = "set_device_state"
    device_id = "coffee_maker"
    [actions.then_actions.then_actions.state]
    on = true

  # else: too early on weekend — do nothing (no else_actions)

  [[actions.else_actions]]
  # weekday: start coffee at 7 AM
  type      = "conditional"
  condition = "current_hour() >= 7"

    [[actions.else_actions.then_actions]]
    type      = "set_device_state"
    device_id = "coffee_maker"
    [actions.else_actions.then_actions.state]
    on = true
```

### Example: cancel a timer only if it's running

```toml
[[actions]]
type      = "conditional"
condition = 'device_state("timer_bathroom")["state"] == "running"'

  [[actions.then_actions]]
  type    = "publish_mqtt"
  topic   = "homecore/devices/timer_bathroom/cmd"
  payload = '{"action":"cancel"}'
  retain  = false
```

---

## Action: RunScript (with side effects)

Executes a Rhai script inside a sandboxed runtime. The script can read device
state, branch on time or device values, and issue commands via side-effect
functions.

### When to use RunScript vs. Conditional

- Use **Conditional** when you have a straightforward if/else with standard
  action types in each branch.
- Use **RunScript** when you need procedural logic — loops, local variables,
  string interpolation, multi-step computations, or you want everything in one
  script block.

### TOML syntax

```toml
[[actions]]
type   = "run_script"
script = """
  # multi-line Rhai script here
"""
```

### Read-only functions (always available)

| Function | Returns | Description |
|---|---|---|
| `device_state("id")` | map | Attribute snapshot. Returns `{}` for unknown devices. |
| `current_hour()` | `i64` | Local hour 0–23 |
| `current_minute()` | `i64` | Local minute 0–59 |
| `current_weekday()` | `String` | `"Monday"`, … , `"Sunday"` |

### Side-effect functions (command devices, notify, HTTP, MQTT)

These are always registered — call them freely in any `RunScript` action.

#### `set_device_state(id, map)`

Publishes a command to `homecore/devices/<instance>/<local id>/cmd`.

```rhai
set_device_state("plug_office", #{ on: true });
set_device_state("light_kitchen", #{ on: true, brightness_pct: 70 });
```

#### `notify(channel, message)`

Sends a notification with the default title `"homeCore Alert"`.

```rhai
notify("pushover", "Motion detected in the back yard.");
```

#### `notify_titled(channel, title, message)`

Sends a notification with a custom title.

```rhai
notify_titled("pushover", "Security Alert", "Front door opened at 2 AM.");
```

#### `http_get(url)`

Issues a fire-and-forget HTTP GET.

```rhai
http_get("http://192.168.1.200:5005/Bathroom/stop");
http_get("http://192.168.1.200:5005/Bathroom/favorite/0");
```

#### `http_post(url, json_body_string)`

Issues a fire-and-forget HTTP POST with a JSON body string.

```rhai
http_post("http://api.example.com/webhook", `{"event":"motion","zone":"front"}`);
```

#### `publish_mqtt(topic, payload)`

Publishes a raw MQTT message.

```rhai
publish_mqtt("homecore/devices/timer_bathroom/cmd", `{"action":"start","duration_secs":300}`);
publish_mqtt("homecore/events/my_custom_event", "fired");
```

### Sandbox limits

The Rhai sandbox enforces the following to prevent runaway scripts:

| Limit | Value |
|---|---|
| Max operations | 100,000 |
| Max call depth | 32 |
| Max string length | 64 KB |
| Max array size | 4,096 entries |
| Max map size | 1,024 entries |

If a script exceeds any limit it returns an error and the rule logs a warning.
The action sequence stops at that point (same behaviour as any other action error).

### Example: time-based branching with device command

```toml
[[actions]]
type   = "run_script"
script = """
  let hour = current_hour();
  if hour >= 6 && hour < 12 {
      http_get("http://192.168.1.200:5005/Bathroom/favorite/1");
  } else if hour >= 12 && hour < 24 {
      http_get("http://192.168.1.200:5005/Bathroom/favorite/0");
  }
  // midnight – 6 AM: no music
"""
```

### Example: multi-device logic with notification

```toml
[[actions]]
type   = "run_script"
script = """
  let lock   = device_state("yolink_front_lock");
  let window = device_state("yolink_office_window");

  if lock["locked"] == false && window["open"] == true {
      notify_titled("pushover", "Security", "Front door unlocked AND office window open.");
      set_device_state("siren_front", #{ on: true });
  } else if lock["locked"] == false {
      notify("pushover", "Front door unlocked.");
  }
"""
```

### Example: cancel timer only if running, then start exhaust fan

```toml
[[actions]]
type   = "run_script"
script = """
  let timer = device_state("timer_bathroom");
  if timer["state"] == "running" {
      publish_mqtt("homecore/devices/timer_bathroom/cmd",
                   `{"action":"cancel"}`);
  }
  set_device_state("lutron_21", #{ on: true });
  http_get("http://192.168.1.200:5005/Bathroom/favorite/1");
"""
```

### Example: weekday-aware morning routine

```toml
[[actions]]
type   = "run_script"
script = """
  let day = current_weekday();
  let is_weekend = day == "Saturday" || day == "Sunday";

  if !is_weekend {
      set_device_state("coffee_maker", #{ on: true });
      set_device_state("light_kitchen", #{ on: true, brightness_pct: 80 });
      notify("pushover", "Good morning! Coffee is brewing.");
  } else {
      // Weekend: just turn on the kitchen light at low brightness
      set_device_state("light_kitchen", #{ on: true, brightness_pct: 31 });
  }
"""
```

---

## Action: RepeatUntil

Polls a Rhai condition in a loop, running a set of actions each iteration until
the condition becomes true (or `max_iterations` is reached).

### TOML syntax

```toml
[[actions]]
type           = "repeat_until"
condition      = "<rhai bool expression>"
max_iterations = 20      # default: 100
interval_ms    = 5000    # delay between iterations, default: 0

  [[actions.actions]]
  type = "…"   # actions to run each iteration
```

### Example: pulse a light until acknowledged

```toml
[[actions]]
type           = "repeat_until"
condition      = 'device_state("ack_button")["pressed"] == true'
max_iterations = 10
interval_ms    = 2000

  [[actions.actions]]
  type      = "set_device_state"
  device_id = "light_alert"
  [actions.actions.state]
  on = true

  [[actions.actions]]
  type          = "delay"
  duration_secs = 1

  [[actions.actions]]
  type      = "set_device_state"
  device_id = "light_alert"
  [actions.actions.state]
  on = false
```

### Note on `condition` context

`RepeatUntil` conditions run in a plain `ScriptRuntime::new()` — they see the
`current_hour/minute/weekday` time helpers but do **not** receive the full device
snapshot (no `device_state()`). If you need to check device state in the
condition use a `RunScript` action instead that loops internally.

---

## Action: Parallel

Runs a list of actions concurrently via `tokio::spawn`. All must succeed; the
first error stops the parallel group and propagates to the rule executor.

### TOML syntax

```toml
[[actions]]
type = "parallel"

  [[actions.actions]]
  type = "…"

  [[actions.actions]]
  type = "…"
```

### Example: announce on multiple channels simultaneously

```toml
[[actions]]
type = "parallel"

  [[actions.actions]]
  type    = "notify"
  channel = "pushover"
  message = "Motion in back yard."

  [[actions.actions]]
  type    = "call_service"
  url     = "http://192.168.1.200:5005/Backyard/say/Motion%20detected"
  method  = "GET"

  [[actions.actions]]
  type      = "set_device_state"
  device_id = "light_backyard"
  [actions.actions.state]
  on = true
```

---

## Action: SetDeviceStatePerMode

Apply a different device state depending on which **mode** is currently active, without writing a `Conditional` chain for every case.

The executor checks the `modes` list in order. The first entry whose mode device reports `on == true` wins and its `state` is applied. If no mode matches, `default_state` is applied (when present). If neither matches, the action is a no-op.

Modes are standard homeCore mode devices — solar modes (`mode_night`, `mode_day`) and any custom boolean modes you define in `config/modes.toml`.

### TOML syntax

```toml
[[actions]]
type      = "set_device_state_per_mode"
device_id = "light_office"

[[actions.modes]]
mode  = "mode_night"
state = { on = true, brightness_pct = 12, color_temp = 2700 }

[[actions.modes]]
mode  = "mode_away"
state = { on = false }

# Optional: used when no mode above is active
[actions.default_state]
on         = true
brightness_pct = 70
color_temp = 4000
```

### Evaluation order

Modes are evaluated top-to-bottom. If two modes are simultaneously active (e.g. a custom `mode_movie` and `mode_night`), put the higher-priority one first.

### Example: desk light brightness by time of day

```toml
[[actions]]
type      = "set_device_state_per_mode"
device_id = "light_desk"

[[actions.modes]]
mode  = "mode_night"
state = { on = true, brightness_pct = 8 }    # dim at night

[actions.default_state]
on         = true
brightness_pct = 100                           # full brightness otherwise
```

### Example: outdoor lights off when away, dim when night, bright otherwise

```toml
[[actions]]
type      = "set_device_state_per_mode"
device_id = "lutron_scene_outdoor_front"

[[actions.modes]]
mode  = "mode_away"
state = { on = false }

[[actions.modes]]
mode  = "mode_night"
state = { activate = true }               # activate a dim Lutron scene

[actions.default_state]
activate = true                           # bright daytime scene
```

### Example: notification volume per mode

```toml
[[actions]]
type      = "set_device_state_per_mode"
device_id = "sonos_kitchen"

[[actions.modes]]
mode  = "mode_night"
state = { volume = 15 }

[[actions.modes]]
mode  = "mode_away"
state = { volume = 0 }

[actions.default_state]
volume = 40
```

### No default (no-op when no mode matches)

If `default_state` is omitted and no mode is active, the action does nothing and logs a debug message. This is useful when you only want to act in specific modes:

```toml
[[actions]]
type      = "set_device_state_per_mode"
device_id = "light_night_light"

[[actions.modes]]
mode  = "mode_night"
state = { on = true, brightness_pct = 2 }
# No default_state — light is only set at night; other times this action is a no-op
```

---

## Action: PingHost

Send ICMP echo requests to a host and branch on whether it responds. Runs the system `ping` binary — no extra dependencies or raw-socket privileges required.

### TOML syntax

```toml
[[actions]]
type       = "ping_host"
host       = "192.168.1.1"
count      = 3          # optional — packets to send, default 1
timeout_ms = 3000       # optional — total wait time, default 3000 ms

# Optional: fire a Custom event with the result so other rules can react
response_event = "router_ping_result"

# Optional: actions to run when host responds
[[actions.then_actions]]
type    = "log_message"
message = "Host is up"

# Optional: actions to run when host does not respond
[[actions.else_actions]]
type    = "notify"
channel = "telegram"
message = "Host unreachable!"
```

`then_actions` and `else_actions` support the full action vocabulary (nested `Conditional`, `Delay`, `SetDeviceState`, etc.).

### `response_event` payload

When `response_event` is set, a `Custom` event is fired on the internal bus **and** published to `homecore/events/{response_event}` with:

```json
{ "host": "192.168.1.1", "reachable": true, "rtt_ms": 0.567 }
```

`rtt_ms` is the average round-trip time parsed from `ping` output. It is omitted when the host is unreachable.

### Example: periodic router health check

```toml
id      = ""
name    = "Router — periodic ping check"
enabled = true
priority = 5

[trigger]
type    = "periodic"
every_n = 5
unit    = "minutes"

[[actions]]
type           = "ping_host"
host           = "192.168.1.1"
count          = 3
timeout_ms     = 5000
response_event = "router_ping"

[[actions.else_actions]]
type    = "notify"
channel = "telegram"
message = "Router 192.168.1.1 is not responding"
```

### Example: presence-like detection via ping

```toml
id      = ""
name    = "Phone presence check"
enabled = true
priority = 5

[trigger]
type    = "periodic"
every_n = 1
unit    = "minutes"

[[actions]]
type  = "ping_host"
host  = "192.168.1.42"    # phone's static DHCP lease

[[actions.then_actions]]
type      = "set_device_state"
device_id = "switch_phone_home"
state     = { on = true }

[[actions.else_actions]]
type      = "set_device_state"
device_id = "switch_phone_home"
state     = { on = false }
```

### Notes

- `timeout_ms` is converted to whole seconds for the `-W` flag (`ping -W N`); minimum 1 s.
- If the `ping` binary is not found (non-Linux system, restricted PATH), the action logs a warning and treats the host as unreachable.
- Ping is not a reliable presence detector — phones go to sleep and stop responding to ICMP. Use a short `count` (1–3) and a `Periodic` trigger with a window that fits your use case.
- For hosts behind a firewall that blocks ICMP, use `CallService` (HTTP check) instead.

---

## Worked Examples

### 1. Bathroom door close — time-based music + exhaust fan + cancel timer

```toml
id       = "ba000001-0010-0010-0010-000000000010"
name     = "Bathroom - Door Close (all-in-one)"
enabled  = true
priority = 10

[trigger]
type      = "device_state_changed"
device_id = "yolink_d88b4c0400064299"
attribute = "open"

[[conditions]]
type      = "device_state"
device_id = "yolink_d88b4c0400064299"
attribute = "open"
op        = "eq"
value     = false

[[actions]]
type   = "run_script"
script = """
  // Cancel any running timer
  let timer = device_state("timer_bathroom");
  if timer["state"] == "running" {
      publish_mqtt("homecore/devices/timer_bathroom/cmd",
                   `{"action":"cancel"}`);
  }

  // Turn on exhaust fan
  set_device_state("lutron_21", #{ on: true });

  // Play music based on time
  let h = current_hour();
  if h >= 6 && h < 12 {
      http_get("http://192.168.1.200:5005/Bathroom/favorite/1");
  } else if h >= 12 {
      http_get("http://192.168.1.200:5005/Bathroom/favorite/0");
  }
  // Midnight–6 AM: exhaust fan on but no music
"""
```

### 2. Arrival home — presence-aware welcome scene

```toml
id       = "home-arrive-001"
name     = "Arrival - Welcome Home"
enabled  = true
priority = 20

[trigger]
type      = "device_state_changed"
device_id = "presence_home"
attribute = "occupied"

[[conditions]]
type      = "device_state"
device_id = "presence_home"
attribute = "occupied"
op        = "eq"
value     = true

[[actions]]
type = "parallel"

  [[actions.actions]]
  type      = "set_device_state"
  device_id = "light_entry"
  [actions.actions.state]
  on         = true
  brightness_pct = 80

  [[actions.actions]]
  type      = "set_device_state"
  device_id = "thermostat_main"
  [actions.actions.state]
  mode   = "home"
  target = 70

[[actions]]
type      = "conditional"
condition = 'current_hour() >= 18 && current_hour() < 23'

  [[actions.then_actions]]
  type    = "notify"
  channel = "pushover"
  message = "Welcome home! Evening scene activated."

  [[actions.else_actions]]
  type    = "notify"
  channel = "pushover"
  message = "Welcome home!"
```

### 3. Security alert — multi-condition with script logic

```toml
id       = "security-alert-001"
name     = "Security - Door Open While Armed"
enabled  = true
priority = 100

[trigger]
type      = "device_state_changed"
device_id = "door_front"
attribute = "open"

[[conditions]]
type   = "script_expression"
script = """
  device_state("door_front")["open"] == true  &&
  device_state("alarm_panel")["armed"] == true
"""

[[actions]]
type   = "run_script"
script = """
  let hour = current_hour();
  let day  = current_weekday();

  notify_titled("pushover",
      "SECURITY ALERT",
      "Front door opened while alarm is armed!");

  // Flash the entry light
  set_device_state("light_entry", #{ on: true, brightness_pct: 100 });
  // The Delay action can be used between RunScript for pausing;
  // for in-script pauses combine with Parallel or separate actions.

  publish_mqtt("homecore/events/security_alert",
               `{"source":"door_front","hour":` + hour + `}`);
"""
```

### 4. Office humidifier — hysteresis control

```toml
# humidifier_on.toml — turn on below 30%
id       = "office-humid-on"
name     = "Office Humidifier ON"
enabled  = true
priority = 5

[trigger]
type      = "device_state_changed"
device_id = "yolink_office_thsensor"
attribute = "humidity"

[[conditions]]
type      = "device_state"
device_id = "yolink_office_thsensor"
attribute = "humidity"
op        = "lt"
value     = 30

[[conditions]]
type      = "device_state"
device_id = "plug_humidifier"
attribute = "on"
op        = "eq"
value     = false

[[actions]]
type      = "set_device_state"
device_id = "plug_humidifier"
[actions.state]
on = true
```

```toml
# humidifier_off.toml — turn off at or above 35%
id       = "office-humid-off"
name     = "Office Humidifier OFF"
enabled  = true
priority = 5

[trigger]
type      = "device_state_changed"
device_id = "yolink_office_thsensor"
attribute = "humidity"

[[conditions]]
type      = "device_state"
device_id = "yolink_office_thsensor"
attribute = "humidity"
op        = "gte"
value     = 35

[[conditions]]
type      = "device_state"
device_id = "plug_humidifier"
attribute = "on"
op        = "eq"
value     = true

[[actions]]
type      = "set_device_state"
device_id = "plug_humidifier"
[actions.state]
on = false
```

---

## Native Device Types

homeCore has two categories of native (core-managed) device types in addition to plugin-managed
devices. Both appear as first-class devices in the state store and are fully visible via
`GET /api/v1/devices`. They accept commands on the standard
`homecore/devices/<instance>/<local id>/cmd` MQTT topic and emit `DeviceStateChanged` events so the rule engine
can trigger on them.

Both are helpers: `plugin_id = "core.glue"`, made with `POST /api/v1/glue` and listed by
`GET /api/v1/glue`.

| `device_type` | Prefix    | Handled by                         |
|---------------|-----------|------------------------------------|
| `timer`       | `timer_`  | `timer_manager::TimerManager`      |
| `switch`      | `switch_` | `glue::GlueManager`                |

The `core.timer` and `core.switch` plugin ids, the `/timers` and `/switches` routes and the
startup migration between them were removed in 0.1.82.

---

### Virtual Switch

A virtual switch is a software-only boolean flag (`on: true/false`) with no physical device
behind it. Use it to represent modes, flags, or states that rules need to read and write —
e.g., "vacation mode", "guest mode", "sleep mode".

#### Creating a switch

```bash
POST /api/v1/glue
Content-Type: application/json

{"type": "switch", "id": "vacation_mode", "name": "Vacation Mode"}
```

This creates a device with `device_id = "switch_vacation_mode"`, `plugin_id = "core.glue"`,
`device_type = "switch"`, and initial state `{"on": false}`. The device is immediately visible
via `GET /api/v1/devices`.

#### Commands

Send commands via `PATCH /api/v1/devices/{id}/state`:

```json
{ "on": true }
{ "on": false }
{ "action": "toggle" }
```

Commands that do not change the current state are silently ignored (no spurious
`DeviceStateChanged` events).

#### Deleting a switch

```bash
DELETE /api/v1/devices/switch_vacation_mode
```

#### Attributes

```json
{ "on": false }
```

#### Rule integration — trigger on switch change

```toml
[trigger]
type      = "device_state_changed"
device_id = "switch_vacation_mode"
attribute = "on"

[[conditions]]
type      = "device_state"
device_id = "switch_vacation_mode"
attribute = "on"
op        = "eq"
value     = true
```

#### Rule integration — read switch in a script condition

```toml
[[conditions]]
type   = "script_expression"
script = 'device_state("switch_vacation_mode")["on"] == true'
```

#### Rule integration — set a switch from an action

```toml
[[actions]]
type      = "set_device_state"
device_id = "switch_vacation_mode"
[actions.state]
on = true
```

Or from a `RunScript` action:

```rhai
set_device_state("switch_vacation_mode", #{ command: "off" });
```

#### Worked example: suppress automation during vacation

```toml
# vacation_lights_off.toml
# Turn off all lights when vacation mode is enabled.

id       = "vacation-lights-off"
name     = "Vacation Mode — Lights Off"
enabled  = true
priority = 50

[trigger]
type      = "device_state_changed"
device_id = "switch_vacation_mode"
attribute = "on"

[[conditions]]
type      = "device_state"
device_id = "switch_vacation_mode"
attribute = "on"
op        = "eq"
value     = true

[[actions]]
type = "parallel"

  [[actions.actions]]
  type      = "set_device_state"
  device_id = "light_living_room"
  [actions.actions.state]
  on = false

  [[actions.actions]]
  type      = "set_device_state"
  device_id = "light_kitchen"
  [actions.actions.state]
  on = false

[[actions]]
type    = "notify"
channel = "pushover"
message = "Vacation mode enabled — all lights turned off."
```

#### Worked example: guest mode suppresses motion alerts

```toml
# motion_alert.toml — only alert when guest mode is OFF

[trigger]
type      = "device_state_changed"
device_id = "sensor_back_yard"
attribute = "motion"

[[conditions]]
type      = "device_state"
device_id = "sensor_back_yard"
attribute = "motion"
op        = "eq"
value     = true

[[conditions]]
type      = "device_state"
device_id = "switch_guest_mode"
attribute = "on"
op        = "eq"
value     = false

[[actions]]
type    = "notify"
channel = "pushover"
message = "Motion in back yard."
```

#### Implementation

| File | Role |
|---|---|
| `crates/hc-core/src/glue/mod.rs` | `GlueManager` — handles a switch's `on`/`off`/`toggle`, persists state, emits `DeviceStateChanged` |
| `crates/hc-api/src/handlers.rs` | `create_glue`, `list_glue`, `update_glue`, `delete_glue` |

---

## Implementation Notes

### Sync/async boundary (Rhai → executor)

Rhai runs synchronously. The executor runs on a Tokio runtime. To bridge them
without blocking the runtime, scripts run inside `tokio::task::spawn_blocking`.

Side effects (MQTT publish, HTTP calls, notifications) cannot be issued directly
from inside `spawn_blocking` because they need `await`. Instead the script
**collects** side effects into an `Arc<Mutex<Vec<ScriptSideEffect>>>` and the
executor drains and executes them after `spawn_blocking` returns.

```
spawn_blocking {
    ScriptRuntime::new_with_devices(snapshot)
        .with_side_effects(buf_clone)  ← registers collectors into Rhai
        .run_action(&script)           ← Rhai runs, side effects queued
}.await

for effect in buf.drain() {
    execute_script_effect(effect).await  ← async execution
}
```

### Recursive `Box::pin` pattern

`Action::Conditional` and nested `Parallel` both call `run_single_action`
recursively, which would produce an infinitely-sized future. `Box::pin` breaks
the cycle by heap-allocating the recursive future:

```rust
for a in branch {
    Box::pin(run_single_action(a, publish.clone(), state.clone(), notify.clone())).await?;
}
```

This matches the existing `RepeatUntil` pattern in the same file.


---

## Plugin Notes — hc-hue

### Device ID types

The Hue bridge registers **multiple homeCore devices per physical light bulb**.
Each physical device produces at minimum:

| Type | device_id pattern | Controllable? |
|------|-------------------|---------------|
| Light | `hue_{bridge}_light_{rid}` | **Yes** — use this in rules/commands |
| Zigbee connectivity | `hue_{bridge}_zigbee_connectivity_{rid}` | No — read-only sensor |
| Device power | `hue_{bridge}_device_power_{rid}` | No — read-only sensor |

**Always use the `light_*` device ID** when writing rules or commands that turn
a light on/off or change brightness. The `zigbee_connectivity_*` and
`device_power_*` IDs are auxiliary sensor devices — sending commands to them
is silently ignored.

To find the correct light device ID:

```sh
curl -s http://localhost:8080/api/v1/devices \
  | jq '[.[] | select(.plugin_id == "plugin.hue" and (.device_id | contains("light_"))) | {id: .device_id, name}] | sort_by(.name)'
```

### Bridge app_key persistence

The Hue bridge requires an **app_key** (username) for all authenticated API
calls (`/clip/v2/resource/light`, `/clip/v2/resource/grouped_light`, etc.).

If the app_key is not configured, `fetch_lights()` / `fetch_grouped_lights()` /
`fetch_scenes()` all return empty, which means:
- No lights, groups, or scenes are registered with homeCore
- No MQTT cmd topics are subscribed
- Commands sent to those devices are silently dropped
- The heartbeat log will show `lights_total=0 groups_total=0 scenes_total=0`

**After pairing**, the app_key is now automatically written to the `[[bridges]]`
section of `config/config.toml` so it survives restarts.

To pair (first time or after a config wipe):
1. Press the link button on the Hue bridge
2. From hc-tui: select the bridge device → send `{"action": "pair_bridge"}`
3. Watch the log for `"Bridge app_key saved to config"` — the key is now persisted

### Grouped lights vs individual lights

Hue "rooms" and "zones" map to `grouped_light` resources in the Hue v2 API.
These appear in homeCore as `hue_{bridge}_group_{grouped_light_rid}` devices.

Commands to group devices support: `on` (bool), `brightness_pct` (0–100).
Advanced fields (color, color temp, effect, gradient) are **not** supported by
the Hue grouped_light endpoint and will be rejected.

To control a group:
```toml
[[actions]]
type      = "set_device_state"
device_id = "hue_001788fffe6841b3_group_f891081e_3da3_49ac_a504_3cfd558b970e"
state     = { on = true }
```

To list all group device IDs:
```sh
curl -s http://localhost:8080/api/v1/devices \
  | jq '[.[] | select(.plugin_id == "plugin.hue" and (.device_id | contains("_group_"))) | {id: .device_id, name}]'
```

---

## Rule engine performance architecture

### Problem (pre-optimization)

Under the original design every rule evaluation incurred:

1. **RwLock held across all I/O** — `rules_guard` was kept alive while iterating conditions, calling `spawn_blocking` for each `DeviceState` condition, and during action execution. This serialized all rule evaluations and hot-reload behind a single lock.
2. **Per-condition `spawn_blocking`** — each `Condition::DeviceState` check called `state.get_device()` which dispatched to the blocking thread pool and opened a `redb` read transaction. A rule with 4 device conditions = 4 thread-pool dispatches + 4 DB transactions.
3. **Redundant device snapshot** — `device_snapshot()` in the executor called `state.list_devices()` (another `spawn_blocking`) for each rule fire, then again inside `ScriptExpression` and `Conditional` evaluations — potentially 3× per rule.
4. **Redundant sort** — `matching.sort_by(priority)` ran on every event even though `load_all()` already returns rules in priority order.

### Solution: DashMap cache + early lock release + single snapshot

```
Event bus
  │
  ▼
handle_event()
  ├── on DeviceStateChanged: update DashMap cache (lock-free concurrent write)
  │
  ├── { let snapshot = rules.read().clone() }   ← RwLock held for <1µs, no I/O
  │
  └── for each matching rule:
        fire_rule(snapshot_from_cache())         ← single HashMap built from DashMap
          ├── evaluate_conditions(device_snapshot)  ← zero I/O, zero spawn_blocking
          └── execute_actions(device_snapshot)      ← threaded to all script sites
```

The steps of one run share that snapshot until a step waits (`Delay`,
`DelayPerMode`, `WaitForEvent`, `WaitForExpression`, `WaitAlertCleared`,
`RunRuleActions`, or steps holding one). After a wait the snapshot is taken
again from the cache, so "wait 10 minutes, then if the door is still open"
asks about the door after the wait, not at the firing.

**DashMap cache** (`Arc<DashMap<String, HashMap<String, JsonValue>>>`):
- Pre-populated at startup from `state.list_devices()`
- Updated on every `DeviceStateChanged` event before rule evaluation
- `Condition::DeviceState` reads directly from cache — no async, no DB, no thread pool

**Early RwLock release**:
```rust
let rules_snapshot: Vec<Rule> = self.rules.read().clone();
// lock dropped here — hot-reload can proceed immediately
for rule in &rules_snapshot { ... }
```

**Single snapshot propagation**: `snapshot_from_cache()` converts DashMap to a plain `HashMap<String, JsonValue>` once per rule fire. This HashMap is passed as a value through:
- `evaluate_conditions` → `evaluate_one` (ScriptExpression uses it directly)
- `execute_actions` → `execute_one` → RunScript, Conditional, RepeatUntil

The `StateStore` parameter was completely removed from `executor.rs` — the executor is now pure in-memory.

### Performance impact (estimated)

| Scenario | Before | After |
|---|---|---|
| Simple rule (1 DeviceState condition) | ~2–5ms (spawn_blocking + redb) | ~10µs (DashMap lookup) |
| Complex rule (4 conditions + script) | ~10–20ms | ~50µs |
| Rule hot-reload under load | Blocked until all evaluations finish | Hot-reload proceeds immediately |
| 50 rules firing simultaneously | Serialized via RwLock | Fully concurrent |

### Files changed

- `crates/hc-core/src/engine.rs` — DashMap field, cache pre-population, early lock release, `snapshot_from_cache()`
- `crates/hc-core/src/executor.rs` — removed `StateStore` param, added `device_snapshot: HashMap<String, JsonValue>` threaded through all call sites
- `core/Cargo.toml` — added `dashmap = "6"` to workspace dependencies
- `crates/hc-core/Cargo.toml` — added `dashmap = { workspace = true }`

---

## Plugin Notes — hc-yolink

### Device name sync

`detect_name_changes()` in `bridge.rs` runs on every poll tick (default 3600s).
It fetches fresh names from the YoLink API and re-registers changed devices with
homeCore.

**Bug fixed (commit d68d632):** In-memory device name was previously updated via
`mem::replace` _before_ calling `register_device`. If the MQTT publish failed,
the in-memory name was permanently set to the new value, so future ticks saw no
diff and the rename was silently lost forever.

**Fix:** Snapshot `(hc_id, device_type, old_name)` first; call `register_device`;
only update `self.devices[idx].info.name` inside the `Ok(_)` branch. Failures
are logged as warnings and retried on the next tick.

**Startup sync:** `try_start()` calls `get_device_list()` and re-registers ALL
devices with current YoLink API names. A plugin restart immediately syncs all
names — no need to wait for the next poll tick.

---

## A schema changing is an event now

`device_schema_changed` fires when a device's *declaration* changes — the
attribute names and action ids it now carries, not its values. Carrying the
names rather than the whole schema lets a client decide whether it cares
before refetching `GET /devices/{id}/schema`.

**Why it had to exist.** Schemas stopped being static the moment plugins
started publishing real ones: a Lutron phantom scene upgrades its own a second
after the bridge connects, once the LED query answers; hc-ecowitt republishes
when a sensor's attribute set changes; hc-hue when an auxiliary device gains a
facet; hc-zwave on rescan. A client that renders controls from the schema —
which is the point of publishing one, and the direction facets are heading —
otherwise shows a scene with no status until somebody reloads the page.

Emitted from both paths that write the schema slot in `state_bridge`: the
`homecore/devices/<instance>/<local id>/schema` topic, and the built-in resolved from a
`device_type` when a type registry is loaded.

**Not emitted for core-owned devices** — glue devices and modes write their
schemas at creation through `glue::upsert_device_with_schema`, which has no
bus, and a device that has just been created is one a client learns about by
the device appearing rather than by its declaration changing. Threading a bus
through three crates to cover that case was not worth it; the boundary is
deliberate.

---

## "How long has it been clear?" has an answer now

`DeviceState.attributes_changed_at` records when each attribute last held a
**different** value.

`last_change.changed_at` never could. It is provenance — `kind`, `source`,
`actor_id`, `correlation_id` answer "what turned that light on?", which is the
most common question in the system and one nothing else answers — so it
advances on every report. Measured: all 178 devices carrying the field had
`changed_at` equal to `last_seen` to the microsecond, so an occupancy sensor
clear since breakfast read as having just changed (#39).

**Per attribute, not per device**, because the question is always about one: a
presence widget asking "clear for how long?" is undone by the same sensor's
battery ticking over.

**Persisted**, so a wall panel that rebooted at 3 am does not report every
sensor in the house as having just changed — the flaw in any client-side
workaround, which can only measure from page load.

Written in `state_bridge` where the diff already exists, before the single
device write, so a report that changed nothing costs nothing extra. The rule
engine seeds its own `attr_changed_at` cache from it now instead of from
`last_seen`, which fixes the same bug for `TimeElapsed`: "no motion for 20
minutes" could not be true until 20 minutes after a restart.

`last_change` is unchanged and still the right field for provenance.

---

## Two ways an attribute goes undeclared

Found by reading the live house back after the September schema work: **82 of
178 devices published at least one attribute their schema did not declare.**
Two causes, one per side.

### A hand-written schema covers the controls and stops

47 of the 82 were hc-hue. Its lights declared `on`, `brightness_pct`,
`color_temp` and `color_xy` while publishing fifteen more — bridge and
resource ids, the `supports_*` flags, the colour-temperature bounds — and its
scenes declared `active` while publishing eight.

`aux_schema::with_published(schema, state)` fills a hand-written schema in from
what the device actually publishes, describing each missing attribute the way
an auxiliary device's is. **The hand-written entries win**: writability and
ranges cannot be inferred from a value. Lights and scenes go through it now, so
it stays correct as Hue adds fields.

### The last two: Lutron and Sonos

Same cause as Hue's, closed the same way but by hand, because for both the
right answer was a considered contract rather than describing whatever turned
up:

- **hc-lutron** — a dimmer's raw `brightness` (the 0-255 twin of
  `brightness_pct`, diagnostic: same fact, protocol units); a keypad's
  `last_button` / `last_button_name`, which is the news a Pico has; `led_N`
  per button that has one, diagnostic.
- **hc-lutron scenes** — a scene with no LED publishes an optimistic `on`
  that nothing confirms. It was deliberately undeclared, which left a value on
  the device nothing could label. It is declared `diagnostic` now, named
  "Last activation (unconfirmed)": present, and plainly not the answer. A
  scene that really reports still declares `on` as a reading.
- **hc-sonos** — the generic media keys (`title`, `artist`, `album`,
  `position_secs`, `duration_secs`) as readings, per
  [[project_media_player_contract]]; their `media_*` twins as diagnostic,
  because two rows for one fact is one too many and the generic name is the
  one to lead with; and the catalogues (`available_*_items`, `group_members`,
  `supported_actions`, `ui_enrichments`, `sonos`) as diagnostic, since a
  favourites list is not what a speaker is for.

### A unit is what the device says it is, not what a table guesses

hc-hue declared `temperature` as `°C` unconditionally while publishing
whichever scale the operator configured — a sensor reporting 71.33 °F was
declared as 71.33 °C (#40). `aux_schema::describe_in` reads the attribute's own
`*_unit` sibling first and falls back to the table, so the declaration follows
the device. The same rule covers anything else that publishes one.

### The last seven

Once the bigger offenders were declared, two small ones were left standing:

- **core.glue timers** — `started_at` (written when a countdown begins) and
  `label` (when one is started with a name). Both diagnostic: a timer's
  reading is its state and what is left of it, not when it began.
- **hc-roku** — the eleven identity fields `insert_device_info` promotes out
  of the nested blob so a rule can ask "is this a TV?" without digging.
  Declared diagnostic, plus the running channel's `app_id`/`app_type`/
  `app_version`, `player_state` and `screensaver_name` as readings.

**Every device in the reference house now declares exactly what it
publishes.**

### Provenance stored as if the device had reported it

The other kind. `_hc.change` is the modern envelope and core strips it;
`origin`, `correlation_id` and `timestamp` are the legacy spelling that
`extract_change_from_state_payload` still recognises — and core read them and
then stored them as attributes. A WLED controller carried a `correlation_id`
in its attribute map: homeCore's own concept, presented as something the strip
had said.

They are stripped now — from the inbound payload **and from what is already
stored**. Stripping only the inbound half was not enough: a partial publish
never removes a key, so a device that picked one up before the fix and
publishes partials, as hc-wled does since 0.1.13, would have carried it
forever. That is exactly what the first deploy showed.

`timestamp` only goes when `origin` is beside it: on its own it is a plausible
reading and a device that publishes one means it.

---

## The rules are a function call now

`plugin_sdk_rs::conformance` holds what used to be a checklist. The evidence
it was the wrong shape: **nine plugins had each hand-written
`every_boolean_names_both_of_its_states`**, two had written
`every_published_attribute_is_declared` under two different names, and two more
had written the action-timeout check. A fourteenth plugin had to rediscover
nine tests it could not see from the documentation.

- `check_device_schema` / `check_device_schema_json` — booleans naming both
  states, enums with options, snake_case names, housekeeping carrying
  `category`, sane ranges, actions with a sentence that names the device, an
  action's `writes` naming a declared attribute.
- `check_manifest` — labels, and `timeout_ms` declared rather than inherited.
- `check_actions_routed(caps, routed)` — both directions; the routed list is
  the one thing the SDK cannot see.
- `check_writables(schema, accepts)` — takes the plugin's dispatcher as a
  closure.
- `check_all` — schema + manifest.

`hc-plugin-template` calls it, so a copied plugin starts conformant. The nine
hand-written copies can retire as each plugin is next touched; there is no
value in a sweep.

Same arrangement as `config_descriptor::missing_schema_coverage`, which has
guarded the config half since before this existed.

---

## Writing a plugin: where the contract is written down

The device schema — what makes a device renderable rather than a row of raw
JSON — is documented in three places, and they are meant to be read in this
order:

1. **`plugins/hc-plugin-template`** — the skeleton, which now declares a
   schema for its demo light with the reasoning in comments. It is what gets
   copied, so it is the highest-leverage place for a convention to live.
2. **[Declaring a device](https://homecore.io/docs/plugins/developing-plugins#declaring-a-device)**
   — the guide: attributes and their fields, both names of a boolean,
   `category`, `primary`, actions, and the three publishing rules (partials
   when something else merges onto the device, never publish a self-changing
   value, read and write the same name).
3. **[Before you release a plugin](https://homecore.io/docs/plugins/developing-plugins#before-you-release-a-plugin)**
   — the checklist. Every line is traceable to a defect in a shipped plugin.

`hc_types::schema` carries the *why* on every field and is worth reading
directly, but it is rustdoc on a core type: invisible from the guide and
invisible to Python, Node and .NET authors, all three of whose SDKs can
publish a device schema.

**One interaction worth knowing:** `DeviceTypeRegistry` exists for the
*topic-mapper* — so a Tasmota or Shelly device with no plugin behind it can
reference a type by name instead of hand-writing JSON Schema
(`config/profiles/examples/device-types.toml`, opt-in by copying it to
`config/profiles/device-types.toml`). But the resolution runs on **every**
registration carrying a `device_type`, plugins included, and writes the same
slot as the plugin's own schema — last write wins (`state_bridge.rs`, the
`device_types` branch). So publish yours after registering, and know that a
plugin re-registering periodically against a core with that file installed
overwrites its own schema each time unless it republishes alongside. No house
in this workspace has the file, so the path is dormant here rather than proven.

### Does the repair action repair the declaration? (audited 2026-09-10)

An operator's *Refresh devices* / *Rescan* is what somebody presses when a
device looks wrong. If schema publication is gated on first sighting, that
button cannot restore a schema core has lost — and core can lose one: an
unregister deletes the device **and** its schema (`state_bridge.rs`), a
restore from an older backup predates it, and a typed registration can
overwrite it. Only restarting the plugin helped, because that is what emptied
the in-memory registry.

| Plugin | Action | Republishes schemas? |
| --- | --- | --- |
| hc-hue | `refresh_devices`, `cleanup_stale_devices` | **Was no** — fixed, see below |
| hc-roku | `discover_devices` | **Yes** — `register()` publishes unconditionally and rediscovery calls it |
| hc-zwave | `rescan_nodes` | **Yes** — `publish_node` always publishes |
| hc-lutron, hc-caseta | (none) | Effectively yes — `register_all_devices` runs on every LIP reconnect |
| hc-sonos | `rediscover_speakers` | **No** — early-returns for a known speaker, refreshing the handle only |
| hc-yolink | `rescan_devices` | **No** — `schema::publish` runs only in the "new device discovered" branch |
| hc-wled | `discover_devices` | **No** — schemas are published once, in the startup registration loop |
| hc-ecowitt | `refresh_sensors` | **Partly** — republishes whenever the reported attribute set changes, so it self-heals on the next reading, but the action does not force it |

hc-hue's fix is `HueRegistry::forget_publications()`, called when a
`RefreshRequest` carries `force_republish` — which both manifest actions set,
because both are things a person pressed. Clearing the seen-sets makes the
next pass re-register and republish everything exactly once; the bindings live
in the same maps and are rebuilt by that pass before anything reads them, and
pruning still works because it runs on what the pass just saw. The periodic
loop is untouched: republishing on every tick would be churn, and an event per
device per tick now that `device_schema_changed` exists.

**All four are done now**, each in the shape its plugin allows:

| Plugin | How |
| --- | --- |
| hc-hue | `forget_publications()` on a `force_republish` refresh — both manifest actions set it |
| hc-yolink | *Rescan devices* runs `sync_inventory_republishing`, which re-asserts every known device's schema. Its description had always promised this |
| hc-sonos | Rediscovering a known speaker republishes its schema, not only the handle. Sonos's schema is static, so a healthy rediscovery costs one publish |
| hc-wled | New `republish_devices` action — schemas were published once, in the startup loop, and no existing action touched devices |
| hc-ecowitt | New `republish_devices` action sets a flag the registry reads once on the gateway's next report. It is a receiver, so there is nothing to describe until the hardware says something |

None of them republishes on the periodic path. Everything published is an
upsert against a retained topic, so running any of these when nothing is wrong
costs a publish per device and changes nothing.

If a fifth plugin needs this, the shape is worth promoting to the SDK's
management protocol — a standard "republish declarations" command every plugin
answers — rather than a sixth bespoke action.

### Every plugin's device_type, audited 2026-09-09

Read off the live house, 184 devices:

| Plugin | Types published | Verdict |
| --- | --- | --- |
| plugin.zwave | ~~`zwave`×9~~ | **Was the protocol, not the device.** Fixed — see below |
| core.mode | ~~none×2~~ | **Registered with no type at all.** Now `mode` |
| plugin.lutron | `light`, `switch`, `fan`, `scene`, `occupancy_sensor`, `keypad`, `pico_remote`, `vcrx` | `vcrx` is a product name; it is a keypad with contact inputs. Left alone — renaming it moves devices in every client that filters by type, and that is the maintainer's call |
| plugin.ecowitt | `temperature_sensor`, `weather_station`, `rain_sensor`, `lightning_sensor`, `gateway` | Descriptive and honest, but three of them are known to no table — they rank alphabetically |
| plugin.caseta | `switch`, `scene`, `pico_remote` | Correct |
| plugin.hue | `light`, `scene`, `motion_sensor`, `bridge` | Correct |
| plugin.yolink | `contact_sensor`, `lock`, `switch`, `temperature_sensor`, `water_sensor`, `vibration_sensor` | Correct |
| plugin.roku, plugin.sonos | `media_player` | Correct |
| plugin.wled | `light` | Correct (it had none until 0.1.13) |
| core.glue | `timer`, `switch` | Correct |

### hc-zwave publishes what the node is, not what the protocol is

Every Z-Wave node registered as `device_type: "zwave"`. A lock, four outlets,
a door sensor and a motion sensor arrived indistinguishable, and it is why
`READING_RANK` had to exist at all.

zwave-js has been sending the answer on every node: `deviceClass.generic` and
`.specific`, filled in once the interview completes. `device_type_for` reads
it, and where the class is not decisive, reads what the node reports instead:

```
node 23  Entry Control / Secure Keypad Door Lock  → lock
node 38  Binary Switch / Binary Power Switch      → switch
node 45  Notification Sensor / Notification Sensor + contact_open → contact_sensor
node 46  Notification Sensor / Notification Sensor + motion       → motion_sensor
node  1  Static Controller / PC Controller        → gateway
```

**Both of those sensors have identical class labels** on the reference
network. Only what they publish separates them — the same principle
presentation is moving to generally: the declaration is richer than the label.

An uninterviewed node has no class, and `device_type_for` returns `None`
rather than guessing. Omitting the field leaves what core already stored
alone, so the registration after the interview fills it in with no special
path. The rename handler stops re-asserting a type for the same reason — it
knows the new name and nothing else, and re-asserting `"zwave"` there is what
used to undo the real type after every rename.

---

### Device types are normalised, not settled

Worth knowing before treating `device_type` as a closed set, because it is not
one:

- **Normalisation** lives in `hc_topic_map::canonical_device_type_name` — five
  alias mappings (`vswitch` → `virtual_switch`, `motion` → `motion_sensor`,
  `shade` → `cover`, …), applied at registration and in hc-api. Everything else
  passes through unchanged.
- **hc-types enumerates nothing.** `readings_for_type` keys off type names to
  rank a device's readings, and an unknown type falls through to `&[]`. Nothing
  anywhere rejects a type name.
- The **catalog** in `device-types.toml` is the closest thing to a definition,
  and it is an opt-in config file aimed at ecosystem profiles.

The live house reports **22 distinct values** across 184 devices, against the
10 the public docs list. `zwave` (9 devices) is a protocol rather than a type —
which is exactly why `READING_RANK` has to exist. `lightning_sensor`,
`rain_sensor`, `weather_station` and `vibration_sensor` are real but unknown to
every table. `vcrx` is a Lutron product name. `keypad` and `pico_remote` are
two names for a button device. Two devices report no type at all.

[[project_device_type_canonical]] identified a canonical taxonomy as the
long-term fix; it has not been built.

---

## Device history: rows in, points out

`GET /devices/{id}/history` had a shape that made a chart pay for everything
the device reports. Measured on one Ecowitt sensor over 24 hours: 303 rows to
draw 117 temperature points, 30 of them battery metadata no chart plots
(issue #31).

Three things now:

- **`attribute=` filters server-side.** It always did — it was simply not in
  `openapi.yaml`, so the one document a client author reads did not mention
  it. That was the actual bug behind "there is no filter".
- **`max_points=` downsamples server-side**, per attribute, by
  largest-triangle-three-buckets (`hc_state::history::downsample`). LTTB keeps
  the point that most changes the line's shape in each bucket, which is why a
  spike survives: this house has a sensor that read 119.5°F once in a day, and
  every-Nth sampling drops exactly that reading. A non-numeric series has no
  shape to reduce — `"playing"`/`"paused"` is transitions and each one matters
  — so it comes back whole.
- **`X-Total-Count` and `X-Truncated`** say how many rows were read and
  whether the read hit its limit, so a client can tell a quiet device from a
  capped query. Silent truncation was the sharper half of the issue: a
  seven-day chart of a chatty device drew one day and looked fine.

`limit` counts **rows read**, `max_points` counts **points returned**. Setting
`max_points` without `limit` reads to the cap rather than the 500-row default:
reducing an already-truncated series would thin what was already cut short.

---

## Ecowitt battery: a percentage, or nothing

Ecowitt reports battery on three unrelated scales and says which in
`battery_kind`. All three were published as `battery` with `unit: "%"`, so the
number's meaning depended on hardware the client could not know about: a
lightning detector reading `2` of `5` rendered as "2%", and a WH31 reading `1`
— which means *replace me* — rendered as "1%". Two false alarms and one right
answer for the wrong reason (issue #33).

`battery::emit` converts what it can and refuses to pretend about the rest:

| kind | published |
| --- | --- |
| Level 0..=max | `battery`, converted to a real percentage |
| Voltage | `battery_volts` |
| Binary | nothing — `battery_low` already says it |
| Unclassified | `battery_raw`, claiming nothing about the scale |

`battery_low` is unchanged on every scale and is the attribute to trust: the
device's own verdict needs no threshold and no knowledge of what a WH31 is.

**Wire change:** `battery` disappears for binary and voltage sensors, and
changes value for level sensors (2 → 40). A rule comparing `battery` numerically
on those sensors was comparing something that had no defined scale; point it at
`battery_low`.

---

## Plugin Notes — hc-wled

### State is published as a partial, and the info fields survive it

A WLED controller has two publishers: the bridge (WebSocket pushes and polls
of on/brightness/colour/effect) and `bridge_info` (a five-minute refresh of
sixteen read-only attributes — LED layout, WiFi signal, catalogue counts).

The bridge published its half as a **full** state, which replaces the retained
document — deleting all sixteen info attributes every time, with the next
refresh putting them back. Every cycle produced a `device_state_changed`
listing sixteen attributes, in both directions, for a controller that had done
nothing. `state_to_json` emits a fixed key set, so the light state is published
as a partial now and says exactly as much.

`uptime_secs` and `device_time` are no longer published at all: both change on
their own, so either one guarantees an event per refresh. Same reasoning as
hc-roku's `uptime`.

### Attribute names are snake_case, like everywhere else

`led.count`, `wifi.rssi`, `effects.count` and the rest were dotted. Nothing in
homeCore treats a dot specially, so they worked — but no other plugin names
attributes that way, and a client humanising `led.count` renders "Led.count".
They are `led_count`, `wifi_rssi`, `effects_count` now. **A rule or dashboard
binding to a dotted name needs updating**; they were all diagnostics, so most
installs will have none.

### Read and write the same name

The schema declared `preset` and the command path took `preset`, while the
device published `preset_id`. Same for `effect`/`effect_id` and
`palette`/`palette_id`. So three attributes were readable under one name and
writable under another, and a client echoing back what it had just read was
silently dropped. The published names are the declared ones now, and the
command path accepts both spellings.

The schema also declares what it had been leaving out — colour, the effect and
palette controls, and the sixteen hardware facts as `diagnostic` — and a WLED
controller registers as a `light`, which it never did before.

---

## Plugin Notes — hc-roku

### `device_info` carries no ticking counters

The full ECP `device-info` map is published as a nested `device_info`
attribute. One field in it, `uptime`, counts seconds — so the object differed
on **every poll**, and every poll became a `device_state_changed` event for a
device that had done nothing. Measured on the reference house: 111 of the last
200 events system-wide were two Rokus reporting that time had passed, and
`uptime` was the only field that differed in 111 of those 111.

`VOLATILE_FIELDS` in `state.rs` is the exclusion list, and a test asserts that
two snapshots differing only in `uptime` produce byte-identical state. Add to
it if Roku ever ships another self-changing field.

The value is not worth the noise: nothing in the plugin reads it, a reboot
already shows as availability dropping, and core records `last_seen` for every
device. hc-hue skips `zigbee_connectivity` state for the same reason.

---

## Plugin Notes — hc-lutron

### Scenes availability

Lutron scene devices are registered with `device_type = "scene"`.

**Bug fixed (commit a3126a4):** Scenes were showing as offline because
`publish_availability(true)` was never called for them.

**Fix:** `publish_availability(true)` is now called for every scene in both:
- `main.rs` startup registration loop
- `bridge.rs` `register_all_devices()` (called on every LIP reconnect)

Scenes have no hardware availability signal so they are always marked online
when the LIP connection is up.

### What each kind declares

Every Lutron device now publishes a `DeviceSchema`, so a client renders its
controls from the declaration rather than guessing from the state it happens to
see.

| Kind | Attributes | Actions |
| --- | --- | --- |
| Dimmer | `on`, `brightness_pct` (0–100 %) | — |
| Switch | `on` | — |
| Fan control | `on`, `speed` (`off`/`low`/`medium`/`medium-high`/`high`), `speed_pct` | — |
| Shade | `position` (0–100 %) | `raise`, `lower`, `stop` |
| Pulsed CCO (`device_type = "scene"`) | none — a momentary output has no resting level, and the Integration Guide says not to query one | `activate` |
| Phantom scene | `phantom_button`, `led_component` and `on` — the last two **only when the scene really reports** | `activate` |
| Keypad / VCRX / Pico | `available_buttons`, one per button | `press_button`, `set_led` (Pico: none) |
| Occupancy group | `occupied` | — |
| Timeclock event | `enabled` (writable) | `execute` |

**A scene's state is its phantom button's LED, and not every phantom button has
one.** RadioRA 2 answers an LED query for an unassigned button with 255, which
is not a state — so for those scenes the `on` this plugin publishes is only
what it optimistically wrote when it pressed the button. A client that cannot
tell the two apart shows a confident toggle for both.

So `on` is declared only for the scenes that genuinely report it. Which ones
those are is *learned*, not configured, and the default is "reports": a phantom
button on the main repeater normally has an LED, and the exception is a scene
tied to a Pico, which has no LEDs at all. The startup LED query settles it
within a second of connect — an explicit 255 ("no LED assigned") is the one
answer that retires a scene's `on` and republishes its schema without it
(retained, so it stays said).

Assuming the other way round — declaring no status until an LED event proved
otherwise — meant every scene in the house went schema-less-for-status for the
second between connecting and the query coming back, on every reconnect.

Every scene also publishes the plumbing behind that, declared `diagnostic`:
`phantom_button` with its initial state, and `led_component` (button + 100)
published once the repeater has actually answered for that scene — a state
publish cannot unsay a key, so naming an LED on the assumption would strand a
stale `led_component` on every Pico-tied scene. So "this scene supports status" is something a client can
*show* — with the LED it rests on — rather than infer from an absent
attribute, and a scene that never reports still names the button to check.

A timeclock event's `enabled` is writable, and both spellings now reach it:
the state said `enabled` while the command wanted `enable`, so a client
echoing back the attribute it had just read was silently ignored. The value is
optimistic — RA2 has no query for an individual event's enabled state, so what
is published is what the plugin last sent.

**The two LED offsets overlap, and the resolution order matters.** Phantom
LEDs are `button + 100`, keypad LEDs are `button + 80`, and both subtractions
land on real phantom button numbers: component 106 is button 6's LED, but
106 − 80 = 26 is a button someone may have a scene on. `scene_for_led` reads
+100 first — that is the offset that applies to a map of main-repeater phantom
buttons — and falls back to +80 only when +100 matches nothing. Trying +80
first (as it did) reported button 6's LED against button 26's scene, and once
the schema is learned from these events it would have declared the wrong scene
able to report.

Declared actions carry no parameters here, so `{"action":"activate"}` and the
hand-written `{"activate":true}` are normalised to the same payload before any
command branch runs — the same for a shade's `raise`/`lower`/`stop`.

---

## Plugin Notes — hc-caseta

### What each kind declares

Caséta declared a Pico's buttons and nothing else — every dimmer, switch, fan,
shade, occupancy sensor and scene published no schema at all.

| Kind | Attributes | Actions |
| --- | --- | --- |
| Dimmer | `on`, `brightness_pct` (0–100 %) | — |
| Switch | `on` | — |
| Fan control | `on`, `speed`, `speed_pct` | — |
| Shade | `position` (0–100 %) | `raise`, `lower`, `stop` |
| Occupancy sensor | `occupied` | — |
| Pico | `available_buttons`, one per button | — (read-only over LIP) |
| Scene | none | `activate` |

**A Caséta scene has nothing to read.** There is no LED reporting anywhere in
Caséta — unlike a RadioRA 2 phantom button, whose LED is what makes its scene
readable — so a scene is purely a trigger, and declaring an `on` would give a
client a toggle over a value nothing will ever confirm.

The fan ladder is the same Maestro table hc-lutron uses, and the same test
holds it to it: every speed offered is one `translate_command` accepts.

---

## Device schema — which attributes are the point of the device

`AttributeSchema.category` says what a reading is *for* when it is not what the
device exists to report: `diagnostic` for health and identity (battery, RSSI,
firmware, ip, model, a `*_unit` sibling), `config` for a setting that shapes
behaviour. **Absent means primary**, so a client leads with what carries no
category.

The field has been on the schema and read by both clients for a while —
hc-web-lit skips diagnostic and config attributes when building controls,
Flutter demotes them through `isDiagnostic` — but until now **no plugin set
it**, so a lock's battery was declared exactly as primary as whether it was
locked, and clients kept a hardcoded list of names to demote instead
(hc-web-lit's `UNDECLARED_HOUSEKEEPING`, filed as homeCore#28).

### Enum options carry a label and an icon

`AttributeSchema.options` accepts two forms in the same list: a bare value, or
`{value, label, icon}`. It closes a gap attributes had against action
parameters — `ParamSpec.options` has carried `value` + `label` since actions
existed, so a thermostat's `medium-high` reached every client as
`medium-high` and each one prettified it alone. Booleans were better served
than enums, since `BoolStates` names both states of a `bool` and enums had no
equivalent.

`icon` is a semantic name, not a font codepoint — the same convention
`DeviceAction.icon` uses.

**An option carrying neither extra serialises back as the plain string it came
in as**, so a schema that declares nothing new puts nothing new on the wire and
existing clients are unaffected. That guarantee is pinned by a test. It also
means the *clients must be updated before any plugin declares a label*: today
Flutter does `(json['options'] as List?)?.cast<String>()` and hc-web-lit types
it `string[]`, and both would fail on the object form.

Plugin-side authoring:

```rust
AttributeOption::new("cool").labelled("Cooling").icon("snowflake")
```

Twelve enum attributes exist to be upgraded when the clients are ready:
hc-thermostat's mode, hc-isy's fan mode and operating state, hc-roku's source,
the glue `select` type, and the fan speed ladders in hc-lutron and hc-caseta.

### Which reading leads

`category` demotes what is not the point of the device. `DeviceSchema.primary`
ranks what is left: an ordered list of attribute names, most important first,
so a client with one row to fill knows which reading to lead with.

**Derived from the device's own type, not declared per plugin.**
`DeviceSchema::fill_primary(device_type)` is applied by the API when it serves
a schema (`GET /devices/{id}/schema` and `?include_schema=true`), so a
temperature sensor leads with `temperature` then `humidity` without any plugin
saying so. A plugin that knows better sets `primary` itself and keeps it.

Order: the type's own readings first (`readings_for_type`), then whatever is
left by `READING_RANK` — presence and safety before measurement, so a Z-Wave
multi-sensor whose type is only `zwave` still leads with `motion` rather than
`temperature` — then the remainder alphabetically. That last sort is
load-bearing: `attributes` is a `HashMap`, so an unsorted tail would reorder
itself between reads and a client would show a different headline each refresh.

The lexicon lives in `hc_types::AttributeCategory::for_name` — one list, in the
crate that defines the field, rather than one per plugin. Plugins that build
attributes from a name call it:

| Plugin | Where |
| --- | --- |
| hc-zwave | `describe()` — every node attribute, including `name` and `location` |
| hc-ecowitt | `describe()` — plus `units.*` / `customserver.*` as `config` |
| hc-yolink | the shared `battery()` helper, across all six kinds that report one |
| hc-isy | `unit` on a generic sensor, set locally — the lexicon does not claim a bare `unit`, since a thermostat could have a writable one |

A plugin that knows something the lexicon cannot still sets the category
itself; the lexicon only holds names whose meaning is fixed across every
integration.

Two of those plugin-local judgements, both found by reading the live house
rather than the code:

- **hc-yolink hand-declares its attributes**, so nothing asked the lexicon
  until every declared attribute did. A temperature sensor ranked
  `temperature_unit` beside its temperature, as primary as the reading it
  qualifies.
- **hc-zwave's `cc{n}_{property}` names are unmapped values by definition** —
  `cc114_manufacturerid` is identity, `cc112_3` is a configuration parameter
  nobody named. Surfacing them is right; ranking them beside the reading a node
  exists for is not. A live switch ranked
  `[on, cc112_19, cc112_3, cc114_manufacturerid]`.

---

## Core — DeviceState device_type field

Added `device_type: Option<String>` to `DeviceState` in `hc-types`
(commit 4572de2). Populated from the `device_type` field in plugin registration
JSON. Uses `#[serde(default)]` so old records deserialize as `None`.

**Known values:**
- `"scene"` — Lutron scenes, Hue scenes
- `"light"`, `"switch"`, `"cover"`, `"occupancy_sensor"`, `"keypad"`, `"pico_remote"` — Lutron
- `"timeclock_event"` — Lutron timeclock events
- `"light"`, `"light_color"` — Hue plugin devices

**Usage:** `GET /api/v1/devices` — check the `device_type` field to filter or
categorize devices. The hc-web Devices page excludes `device_type == "scene"`;
the Scenes page includes them alongside native HC scenes.

---

## Plugin Notes — hc-hue (auxiliary devices)

Lights and groups have declared themselves since the schema existed; the
sensors never did. A Hue motion sensor publishes motion, temperature,
illuminance and battery and declared none of it.

`aux_schema.rs` derives the schema from what the device actually published,
the way hc-ecowitt and hc-zwave do — because `compact_motion_facets` merges
several Hue resources (motion, temperature, light_level, device_power) onto one
homeCore device, so what a given device reports depends on the bridge's model
and this plugin's config. A hand-listed schema per resource type would be wrong
for every compacted device.

Published after the aux loop, once every resource that compacts onto a device
has been seen, and only when the attribute set changes
(`HueRegistry::aux_schema_changed`). Devices that already own a declared
schema — lights, groups, scenes, the bridge — are skipped, so a compacted
facet never overwrites a light's schema.

Everything is read-only: a sensor's settings go through the accessory command
path, not an attribute write.

---

## Plugin Notes — hc-hue (the bridge)

The bridge was the last device in the house declaring nothing — the aux
publisher skips anything that owns a declared schema, and a bridge was in that
set without having one.

`translator::bridge_schema()` declares `online` (with both state names),
`pairing_status`, and — as diagnostics — `integration_state`, `host` and the
`summary` blob. Its two actions are `refresh` and `pair_bridge`, the payloads
`parse_homecore_command` really dispatches, with a test holding the
declaration to them.

**It declares its own `primary`**: `["online", "pairing_status"]`. Core's
`fill_primary` ranks what no table names alphabetically, which would have led
with `integration_state` — the API's word for what `pairing_status` says in a
person's. This is the case the "a plugin that knows better sets it" escape
hatch exists for.

---

## Plugin Notes — hc-hue (scenes)

### Unified activate payload

`{"activate": true}` is now accepted by hc-hue as an alternative to
`{"action": "activate_scene"}` (commit c1b99e4). This allows plugin scenes
to be activated from hc-web using the same code path as Lutron scenes.

`{"action": "activate"}` is accepted too, and `activate` is the id the scene
schema *declares* — the same one hc-lutron declares, so a client has one
action for "run this scene" whatever runs it. `activate_scene` keeps working
for the rules and clients that send it.

### Scene schema

A Hue scene declares the `activate` action and, when the bridge reports it,
a read-only `active`.

Hue reports scene `status.active` as a string enum
(`"inactive" | "static" | "dynamic_palette"`) and this plugin flattens it to a
bool, so `active` is declared `Bool` — declaring the enum would describe a
value nothing publishes. Whether a scene reports at all is not a guess:
`fetch_scenes` either found `status` on the resource or it did not, and
`RegisteredScene.reports_status` remembers what the published schema claimed,
so a scene whose answer changes republishes rather than leaving a client with
a state row that never fills in.

---

## hc-web Notes

Tech stack: Flutter 3.41.5 · Dart 3.11.3 · Riverpod 2.x · go_router 13.x
Binary at `~/flutter/bin/flutter` (not in PATH).

Build & deploy:
```sh
cd <workspace>/clients/hc-web
~/flutter/bin/flutter build web --release
```
Caddy serves `build/web` directly — no restart needed. Hard-refresh browser
(Ctrl+Shift+R) to bypass cache.

### Scenes (commit a1e99ae)

The Scenes page aggregates two sources:
1. **Native HC scenes** — from `GET /api/v1/scenes`
2. **Plugin scenes** — devices from `devicesProvider` where `deviceType == "scene"`

Plugin scenes (Lutron, Hue) activate via
`PATCH /devices/{id}/state {"activate": true}`. They show a "Plugin scene"
label, have no editor, and cannot be deleted from the UI.

`DeviceState.deviceType` is read from the `device_type` field in the API
response and preserved through WebSocket copy-constructors.

### Dashboard (commit b37dc34)

Recent Events panel removed — the dedicated Events page covers this.
WebSocket toast notifications for `rule_fired` and `scene_activated` are kept.

### Auth reload fix (commit b37dc34)

Router redirect changed from:
```dart
final isLoggedIn = ref.read(authProvider).valueOrNull ?? false;
```
to:
```dart
final isLoggedIn = await ref.read(authProvider.future);
```

This waits for the token check in SharedPreferences before deciding to redirect,
preventing a spurious redirect to `/login` on hard reload.

A `_RouterNotifier` (`ChangeNotifier` wrapping `authProvider`) is passed as
`refreshListenable` so the router re-evaluates after login/logout.

### Nav bar on device detail (commit b37dc34)

`/devices/:id` and `/devices/:id/history` routes were outside the `ShellRoute`,
hiding the nav bar. Moved inside so the nav bar stays visible on detail pages.

### Back/cancel navigation (commit b37dc34)

All list→detail and list→editor navigation uses `context.push()` instead of
`context.go()`, giving a proper back stack. Editor AppBars have an explicit
**Cancel** button (`context.pop()`). After save, editors call `context.pop()`
instead of `context.go('/scenes')` / `context.go('/automations')`.

### Modes display fix (commit a5f3a44)

`GET /api/v1/modes` returns each item as:
```json
{ "config": { "id": "...", "kind": "...", ... }, "state": { "attributes": { "on": ..., ... } } }
```

`ModeState.fromJson` was reading from a flat top-level object. Fixed to read
`id`/`kind`/offsets from `config` and `on`/solar times from `state.attributes`.

### Devices page — table view with column sort/filter (Phase B, 2026-03-28)

The Devices page is a table-only view (no list/toggle). All filtering happens
via column header dropdowns — no chip list.

**Columns:** availability (icon), type (icon), Name, Area, State, Plugin, Control

**`_TableFilter` state:**
```dart
const _sentinel = Object();

class _TableFilter {
  final String search;
  final String sortCol;   // 'name' | 'area' | 'state' | 'plugin'
  final bool sortAsc;
  final String? areaFilter;
  final String? pluginFilter;
  final String? statusFilter; // 'online' | 'offline' | 'on' | 'off'

  _TableFilter copyWith({
    String? search, String? sortCol, bool? sortAsc,
    Object? areaFilter  = _sentinel,
    Object? pluginFilter = _sentinel,
    Object? statusFilter = _sentinel,
  }) { ... }   // _sentinel distinguishes "not provided" from "explicitly null"
}
```

**`_ColHeader` widget:** `PopupMenuButton<int>` (index-based to decouple labels
from raw values). 3-state sort: tap header to cycle asc→desc→reset. Active
filter shows value in `cs.primary` with a × clear button replacing the label.

Column widths: avail 24 · icon 24 · area 110 · state 100 · plugin 72 · control 52

### Device CRUD (Phase B, 2026-03-28)

Device detail page gains edit and delete from the AppBar:

**Edit** — pencil icon → `_EditDeviceDialog` (AlertDialog):
- Name: `TextFormField` with validator
- Area: `Autocomplete<String>` populated from existing device areas
- On save: `PATCH /api/v1/devices/:id` with `{ "name": ..., "area": ... }`

**Delete** — "Danger Zone" section at page bottom:
- Confirmation AlertDialog before proceeding
- `DELETE /api/v1/devices/:id` — nullifies device refs in rules, disables affected rules
- On success: `devicesProvider.notifier.deleteDevice(id)` removes from in-memory state, then `context.pop()`

`DevicesNotifier` additions:
```dart
Future<void> updateDevice(String id, Map<String, dynamic> body) async {
  final raw = await ref.read(devicesApiProvider).updateDevice(id, body);
  final updated = DeviceState.fromJson(raw);
  state = AsyncData(state.valueOrNull!.map((d) => d.id == id ? updated : d).toList());
}
Future<void> deleteDevice(String id) async {
  await ref.read(devicesApiProvider).deleteDevice(id);
  state = AsyncData(state.valueOrNull!.where((d) => d.id != id).toList());
}
```

### Custom branding (2026-03-28)

Logo asset at `assets/images/logo.png` (512×512 transparent PNG). Displayed in
`NavigationRail.leading` via `Image.asset('assets/images/logo.png', width: 56, height: 56)`.

`pubspec.yaml` must declare the assets directory:
```yaml
flutter:
  uses-material-design: true
  assets:
    - assets/images/
```

Web icon variants also updated: `web/favicon.png` (32×32), `web/icons/Icon-192.png`,
`web/icons/Icon-512.png`, and maskable variants (`#1a1a2e` background, 78% safe zone).

---

## Docker / Containerization (2026-03-28)

homeCore ships with a complete Docker setup for production deployment. All files
live at the `homeCore/` workspace root (not inside the `core/` repo).

### Monolith container

**`Dockerfile`** — 4-stage build:
1. `rust-builder` — builds homecore binary + all 7 plugin binaries
2. `flutter-builder` — builds hc-web Flutter web app
3. `caddy-source` — pulls Caddy binary from `caddy:2-alpine`
4. `runtime` — `debian:bookworm-slim`; copies all binaries + web assets

Exposes 80 (HTTP), 443 (HTTPS), 1883 (MQTT).
Volumes: `/opt/homecore/config`, `/opt/homecore/data`, `/opt/homecore/rules`, `/opt/homecore/logs`

**`.dockerignore`** — critical exclusions:
- `**/target/` — Rust build artifacts
- `plugins/hc-matter/third_party/` — Matter SDK is ~10 GB

**`docker-compose.yml`** — named volumes + environment variable placeholders.

```bash
docker compose build
docker compose up -d
```

### Support files (`docker/`)

**`Caddyfile`** — Caddy is the public-facing reverse proxy; homecore binds to
`127.0.0.1:8080` (loopback only). Caddyfile uses `{$VAR:default}` env var syntax.

Proxied paths: `/api/*`, `/auth/*`, `/health`, `/metrics`, `/webhooks/*` → `localhost:8080`
SPA routing: `try_files {path} /index.html`
Caddy handles WebSocket upgrades automatically (no extra directives needed).

**`supervisord.conf`** — manages two programs:
- `[program:caddy]` priority 10 — `caddy run --config /etc/caddy/Caddyfile --adapter caddyfile`
- `[program:homecore]` priority 20 — homecore manages its own plugin subprocesses internally

**`entrypoint.sh`** — first-run bootstrap:
1. Creates `/opt/homecore/{config,data,rules,logs}` if absent
2. Generates `HOMECORE_JWT_SECRET` if unset (prints warning to logs)
3. Runs `envsubst` on `homecore.prod.toml` template → `config/homecore.toml`
4. Copies `docker/plugin-configs/*.toml` → `config/plugin-configs/` on first run only
5. `exec supervisord -n`

**`homecore.prod.toml`** — production template:
- `server.host = "127.0.0.1"` — loopback only
- `auth.whitelist = ["127.0.0.1/32", "::1/128"]` — Caddy health checks bypass JWT
- All 7 plugins defined, all `enabled = false` by default
- `logging.stderr.ansi = false` — clean output for Docker log aggregators

### Plugin config templates (`docker/plugin-configs/`)

One TOML per plugin. All use `broker_host = "127.0.0.1"`. Copied to the config
volume on first run by `entrypoint.sh`; edit the volume copy to enable plugins.

| File | Plugin ID | Key fields |
|------|-----------|-----------|
| `hc-hue.toml` | `plugin.hue` | `[[bridges]]` with bridge_id, host, app_key |
| `hc-yolink.toml` | `plugin.yolink` | mode (cloud/local), credentials |
| `hc-lutron.toml` | `plugin.lutron` | host, port 23, username, password |
| `hc-sonos.toml` | `plugin.sonos` | SSDP discovery or manual_hosts |
| `hc-zwave.toml` | `plugin.zwave` | ws:// URL of zwave-js-server |
| `hc-wled.toml` | `plugin.wled` | `[[devices]]` per WLED controller |
| `hc-isy.toml` | `plugin.isy` | host, port, username, password, tls |

### Plugin distribution

Plugins are **not** container images. They ship as signed `.tar.zst` artifacts
in the plugin registry: a `plugin.toml` manifest plus the binary, ed25519-signed,
indexed at `https://homecore.io/registry/index.json`.

Core downloads the artifact, verifies it against the public key in its
`[registry]` config, unpacks it to `$HOMECORE_HOME/plugins/<id>/<version>/`
(staged then atomically renamed, so a live upgrade does not hit ETXTBSY, and
previous versions are kept for rollback), seeds
`plugins/<id>/data/config/<id>.toml` with generated MQTT credentials (the
plugin's own folder since 0.3.26; `config/plugins/<id>.toml` before, and
still for a plugin placed on a runtime), and records the
install in `config/plugins/managed.toml`. `PluginManager` then runs it as a
supervised child process with exponential backoff.

Users install with Plugins → Add in the web UI. Tagging `v<version>` in a plugin
repo publishes it: the shared release workflow builds a static musl binary,
packages the `.tar.zst`, attaches it to the GitHub Release, notifies the registry
repo, and polls the *served* index until the entry appears — so a green release
means an installable plugin rather than just a successful build.

`plugins/Dockerfile.plugin` and `plugins/docker-compose.plugins.yml` used to
describe running each plugin as its own container with `network_mode: host`.
Both are gone, along with the per-plugin Dockerfiles and the per-plugin GHCR
images. The SDK still supports a plugin on another host — point `broker_host` /
`broker_port` in its `[homecore]` block at core's broker — but core cannot
install, upgrade or supervise a plugin it did not launch.

### Environment variables

| Variable | Default | Purpose |
|----------|---------|---------|
| `HOMECORE_JWT_SECRET` | "" (auto-gen) | JWT signing key; auto-generated with log warning if empty |
| `HOMECORE_LAT` | `0.0` | Latitude for solar mode triggers |
| `HOMECORE_LON` | `0.0` | Longitude for solar mode triggers |
| `HOMECORE_TZ` | `America/Chicago` | Timezone for scheduler and log timestamps |
| `TZ` | `America/Chicago` | Container system timezone |
| `HOMECORE_DOMAIN` | `_` | Caddy site address; `_` = any host, plain HTTP |
| `RUST_LOG` | `info` | Rust log level for homecore + plugins |

---

## ISY/IoX (`hc-isy` plugin)

homeCore integrates Universal Devices ISY994i, eisy, and Polisy controllers via the **`hc-isy`** plugin. The ISY is a local home automation hub that manages Insteon, Z-Wave, Zigbee, and X10 devices; `hc-isy` bridges its full device inventory into homeCore.

Source: `../hc-isy/` (separate git repo)

### Communication

- **REST API** (`HTTP GET /rest/*`, XML responses) — used for initial node load, status poll, and all outbound commands.
- **WebSocket** (`ws://{host}/rest/subscribe`, protocol `ISYSUB`) — used for real-time state-change events; push-based, no polling.
- **Authentication** — HTTP Basic auth on both REST and WebSocket.

### Config (`config/config.toml`)

```toml
[homecore]
broker_host = "127.0.0.1"
broker_port = 1883
plugin_id   = "plugin.isy"
password    = ""          # match [[mqtt.clients]] entry if broker auth is on

[isy]
host     = "192.168.1.50"   # ISY IP or hostname
port     = 80               # 80 = HTTP (default); 443 = TLS
username = "admin"
password = "admin"          # ISY Admin Console credentials
tls      = false            # true = HTTPS/WSS (self-signed certs accepted)
```

### Device type detection

Auto-detected from ISY node `type` code (Insteon category) and `ST` property UOM:

| ISY node | homeCore `device_type` |
|---|---|
| Dimmable light, keypad dimmer (UOM 51, cat 1) | `light` |
| Relay/switch, outlet module (UOM 78, cat 2) | `switch` |
| Door/window sensors | `contact_sensor` |
| Motion sensors | `motion_sensor` |
| Moisture sensors | `water_sensor` |
| Unclassified binary sensors | `binary_sensor` |
| Temperature, humidity, power, voltage, … | `sensor` |
| Deadbolt / Z-Wave lock (UOM 11) | `lock` |
| Garage door, shade, motor (UOM 97, cat 14) | `cover` |
| Insteon FanLinc (cat 1.46) | `fan` |
| Insteon thermostat (cat 5) | `thermostat` |
| ISY scenes / Insteon node groups | `scene` |

### Device IDs

`isy_{normalized_address}` where the ISY address has spaces and colons replaced with underscores and lowercased:

- Insteon `"13 A6 99 1"` → `isy_13_a6_99_1`
- Scene   `"00:3C:89:AB:00:00"` → `isy_00_3c_89_ab_00_00`

### State attributes

| Type | Attributes |
|---|---|
| `light` | `on: bool`, `brightness_pct: 0–100` |
| `switch` | `on: bool` |
| `contact_sensor` | `open: bool` |
| `motion_sensor` | `motion: bool` |
| `water_sensor` | `water_detected: bool` |
| `binary_sensor` | fallback only: `on: bool`, `device_class: motion\|opening\|moisture` (when detectable) |
| `sensor` | one reading under the shared name its UOM gives it (`temperature` °C, `humidity`, `illuminance` lux, `power_w`, …), else `value` |
| `lock` | `locked: bool` |
| `cover` | `position: 0–100` |
| `fan` | `on: bool`, `speed: off\|low\|medium\|high`, `speed_pct: 0–100` |
| `thermostat` | `temperature` (°C), `humidity`, `heat_setpoint`, `cool_setpoint` (°C), `hvac_mode: off\|heat\|cool\|auto\|fan_only`, `fan_mode: auto\|on`, `hvac_action: idle\|heating\|cooling\|fan` |
| `scene` | `on: bool` |

`plugins/hc-isy/README.md` has the conversions (UOM, Insteon 0–255 levels,
°F thermostats).

### Commands

```json
// Light
{"on": true}                          → DON at the last level seen (plain DON before one is known)
{"brightness_pct": 80}                → DON/204
{"brightness_pct": 0}                 → DOF
{"on": false}                         → DOF

// Switch / Scene
{"on": true}                          → DON
{"on": false}                         → DOF

// Fan
{"speed": "low"}                      → DON/63
{"speed": "medium"}                   → DON/127
{"speed": "high"}                     → DON/255
{"on": false}                         → DOF

// Lock
{"locked": true}                      → LOCK
{"locked": false}                     → UNLOCK

// Cover
{"position": 50}                      → DON/127
{"position": 100}                     → DON/255
{"position": 0}                       → DOF

// Thermostat (all fields optional; each triggers a separate REST command).
// Setpoints are °C, written back in the thermostat's own degrees and precision.
{"heat_setpoint": 20, "cool_setpoint": 24.5, "hvac_mode": "auto"}
  → CLISPH/68, CLISPC/76, CLIMD/3   (on a whole-degree °F thermostat)
```

### ISY Programs (future)

ISY programs can be executed via `send_raw_node_command` or future `run_program` action support. The current plugin handles only physical nodes and scenes.

### Logs

Rolling daily logs in `logs/hc-isy.log.<date>`. Debug level in file, info on stderr.

---

## Trigger Label (`trigger_label`)

An optional `trigger_label` field on a rule lets you give the trigger a human-readable name accessible in Rhai conditions and action scripts via `trigger_label()`.

```toml
id            = "..."
name          = "Multi-Motion Hallway Light"
trigger_label = "motion_hallway"

[trigger]
type       = "device_state_changed"
device_ids = ["motion_hall_1", "motion_hall_2", "motion_hall_3"]
attribute  = "motion"
to         = "active"
```

```rhai
// In a Conditional action or required_expression:
if trigger_label() == "motion_hallway" {
    set_device_state("light_hall", #{ on: true, brightness_pct: 80 });
}
```

The label is also recorded in the fire history `trigger_context` for diagnostics. If `trigger_label` is not set, `trigger_label()` returns `""`.

---

## Action: CaptureDeviceState / RestoreDeviceState

Save and restore the current state of one or more devices. The snapshot persists across rule firings (until replaced or the engine restarts), so you can capture in one firing and restore in a later one.

### Typical pattern

```toml
# Rule: "Movie Mode On" — capture lights then dim them
[[actions]]
type       = "capture_device_state"
key        = "pre_movie"
device_ids = ["light_living", "light_hall", "light_kitchen"]

[[actions]]
type      = "set_device_state"
device_id = "light_living"
[actions.state]
on         = true
brightness_pct = 8

# Rule: "Movie Mode Off" — restore saved state
[[actions]]
type = "restore_device_state"
key  = "pre_movie"
```

### Fields

| Field | Required | Description |
|---|---|---|
| `key` | ✓ | Rule-local name for this snapshot. |
| `device_ids` | ✓ (capture only) | List of device IDs to capture. |

**Notes:**
- Capture keys are scoped to the rule — two rules can use the same key name without conflict.
- If a device in `device_ids` is not in the cache at capture time, it is silently skipped.
- `RestoreDeviceState` warns at log level if the key has never been captured; it does not error.
- Captured state is the full attribute map — restoring sends the entire map as a command.

---

## Action: RoomOn / RoomOff

Turn every light in a room off and back on again the way it was. The same
thing runs behind `POST /areas/{id}/off` and `POST /areas/{id}/on`; the code is
`crates/hc-core/src/room_lights.rs`.

```ron
RuleAction(action: RoomOff(room: "Living Room")),
RuleAction(action: Delay(duration_secs: 7200)),
RuleAction(action: RoomOn(room: "living_room")),
```

`room` is the room's id, its slug, one of its aliases or its name in any case.
A room that can't be found logs a warning and the rule carries on.

**A room's lights** are the devices in it (by `area_override`, else `area`)
whose `device_type` is `light`, plus switches whose `ui_hint` is `light`. Hue
room and zone groups (`group`) and scenes are not lights.

**Room off** turns every light off. First, if at least one is on, it saves the
room's lights, replacing whatever was saved before: for each light whether it
was on, and the `brightness_pct` and one colour it was showing (`color_mode`
decides; otherwise `color_temp` before `color_xy`), each only when the light
reported it and its schema marks it writable. It also saves the room's scene
devices that report `active: true`. When every light is already off, the
earlier saving is kept.

**Room on** with something saved activates the saved scenes
(`{"action": "activate"}`), then sends each light that was on its saved
settings with `"on": true`, except lights a re-activated scene covers. A Hue
room scene covers the Hue lights on its bridge whose `room_rid` is the scene's
`group_rid`; a zone scene covers the `light_ids` of the zone's group device,
which exists only when hc-hue publishes grouped lights. When coverage can't be
told (another plugin's scene, an unpublished zone), every saved light is sent
after the scenes. Lights saved as off are left alone. With nothing saved,
every light goes on at `brightness_pct: 100` (or just `"on": true` where
brightness isn't writable).

The saving is per room in redb (`room_lights` table), survives a restart, and
stays after Room on. Deleting a room deletes it; merging a room folds it into
the other room's. `GET /areas/{id}/saved-lights` shows it.

Both raise `room_lights_changed` with the room, the lights and scenes
commanded, `snapshot_saved`, `snapshot_used` and `source` (`rule` or `api`).

---

## Action: FadeDevice

Gradually transition one or more numeric device attributes to target values over `duration_secs` seconds. Non-numeric target fields are applied unchanged on every intermediate step.

### TOML syntax

```toml
[[actions]]
type          = "fade_device"
device_id     = "light_living"
duration_secs = 30          # total fade time
steps         = 30          # optional — default = duration_secs (1 per second), clamped 2–100

[actions.target]
on         = true           # non-numeric: sent on every step
brightness_pct = 100        # interpolated: 0 → 100 over 30 steps
```

### Fields

| Field | Required | Default | Description |
|---|---|---|---|
| `device_id` | ✓ | — | Device to fade. |
| `target` | ✓ | — | Target state object. Numeric fields are interpolated; others pass through. |
| `duration_secs` | ✓ | — | Total fade duration in seconds. |
| `steps` | | `duration_secs` | Number of intermediate publishes (clamped to 2–100). |

### How interpolation works

1. Read current attribute values from the live device cache at action start.
2. If the attribute is missing from cache, start interpolation from the target value (instant jump).
3. Publish `steps` states at equal intervals, linearly interpolating each numeric attribute.
4. Non-numeric fields (e.g. `on = true`) are included unchanged on every step.
5. The final step always equals the exact target values.

### Examples

**Sunrise simulation — 10-minute fade from dim warm to bright cool:**
```toml
[[actions]]
type          = "fade_device"
device_id     = "light_bedroom"
duration_secs = 600
steps         = 60

[actions.target]
on         = true
brightness_pct = 100
color_temp = 6500
```

**Fade out over 5 seconds:**
```toml
[[actions]]
type          = "fade_device"
device_id     = "light_hall"
duration_secs = 5
steps         = 10

[actions.target]
on         = true
brightness_pct = 0
```

**Note:** `FadeDevice` is sequential — the next action only starts after the fade finishes. Use `Parallel` if you need to fade multiple devices simultaneously:

```toml
[[actions]]
type = "parallel"

[[actions.actions]]
type          = "fade_device"
device_id     = "light_living"
duration_secs = 10
[actions.actions.target]
brightness_pct = 50

[[actions.actions]]
type          = "fade_device"
device_id     = "light_dining"
duration_secs = 10
[actions.actions.target]
brightness_pct = 31
```

---

## Action: DelayPerMode

Delay the action sequence for a duration that depends on which mode is currently active. The first matching mode entry wins; `default_secs` is used when nothing matches.

```toml
[[actions]]
type         = "delay_per_mode"
default_secs = 60          # used if no mode matches

[[actions.modes]]
mode          = "mode_night"
duration_secs = 300         # 5 min at night

[[actions.modes]]
mode          = "mode_away"
duration_secs = 0           # skip delay when away
```

| Field | Required | Description |
|---|---|---|
| `modes` | ✓ | Ordered list of `{mode, duration_secs}` entries. |
| `default_secs` | | Fallback duration if no mode matches. Omit to skip when nothing matches. |

`duration_secs = 0` skips the delay entirely — useful for suppressing a notification wait in Away mode.

---

## Hub Variables

Hub variables are cross-rule global key-value pairs. Unlike `rule.variables` (per-rule), hub variables are readable and writable by any rule and persist for the engine session (reset on restart).

### Writing

```toml
[[actions]]
type  = "set_hub_variable"
name  = "alarm_state"
value = "armed"

# Increment a counter:
[[actions]]
type  = "set_hub_variable"
name  = "motion_count"
op    = "add"
value = 1
```

Supported `op` values: `set` (default), `add`, `subtract`, `multiply`, `divide`, `toggle`.

### Reading in Rhai

```rhai
// In ScriptExpression condition or RunScript:
let state = hub_var("alarm_state");   // returns () if unset
if state == "armed" {
    notify("telegram", "Armed!");
}
```

### Condition

```toml
[[conditions]]
type  = "hub_variable"
name  = "alarm_state"
op    = "eq"
value = "armed"
```

### Trigger

```toml
[trigger]
type = "hub_variable_changed"
name = "alarm_state"      # optional — omit to fire on ANY hub var change
```

The trigger fires synchronously after `SetHubVariable` updates the store, so a rule that sets a hub var and another that watches it form a reliable chain.

### Stale reference detection

```
GET /api/v1/automations/stale-refs
```

Returns rules that reference device IDs not currently in the device registry:

```json
[
  {
    "rule_id":          "abc...",
    "rule_name":        "Motion Hall",
    "stale_device_ids": ["yolink_old_abc", "light_deleted"]
  }
]
```

Useful after device renames, replacements, or plugin re-registrations.

---

## Action: ActivateScenePerMode

Activate a different scene depending on which mode is currently active. Equivalent to `SetDeviceStatePerMode` but for named scenes.

```toml
[[actions]]
type             = "activate_scene_per_mode"
default_scene_id = "00000000-0000-0000-0000-000000000099"   # optional

[[actions.modes]]
mode     = "mode_night"
scene_id = "11111111-0000-0000-0000-000000000001"

[[actions.modes]]
mode     = "mode_away"
scene_id = "22222222-0000-0000-0000-000000000002"
```

| Field | Required | Description |
|---|---|---|
| `modes` | ✓ | Ordered list of `{mode, scene_id}` entries. First active mode wins. |
| `default_scene_id` | | Scene to activate when no mode matches. |

The action reads the scene from the state store, publishes each device's target state to its `cmd` topic, and emits a `SceneActivated` event (same as `POST /scenes/{id}/activate`).

---

## Calendar / iCal triggers (item 54)

Load `.ics` calendar files (holidays, events, etc.) from a directory and fire automation rules when a calendar event starts.

### Directory layout

```
config/calendars/
  us_holidays.ics          ← loaded on startup, hot-reloaded on change
  us_holidays.meta.json    ← sidecar: source URL, fetch timestamp, refresh interval
  personal.ics
```

Auto-created at startup: `{base_dir}/config/calendars/`.

### homecore.toml config

```toml
[calendars]
dir            = "config/calendars"   # default; absolute or relative to base_dir
expansion_days = 400                  # days forward to expand recurring events (default 400)
```

### Trigger: CalendarEvent

```toml
[trigger]
type           = "calendar_event"
calendar_id    = "us_holidays"   # optional — stem of .ics filename (omit = any calendar)
title_contains = "Holiday"       # optional — case-insensitive substring of event summary
offset_minutes = -30             # optional — fire 30 min before event start (default 0)
```

| Field | Required | Description |
|---|---|---|
| `calendar_id` | | Stem of the `.ics` file to match. Omit to match any loaded calendar. |
| `title_contains` | | Case-insensitive substring match on event summary. |
| `offset_minutes` | | Minutes before (negative) or after (positive) event start. Default 0. |

The scheduler checks once per minute. A rule fires when `event.start + offset_minutes` falls in the current minute window.

### RRULE support

Recurring events are expanded over the configured `expansion_days` window by
the `rrule` crate (RFC 5545):

- Every frequency — `DAILY`, `WEEKLY` (with `INTERVAL=2` for every other
  week), `MONTHLY` (by date or `BYDAY=2TU` for the second Tuesday), `YEARLY`,
  and finer — with `INTERVAL`, `BYDAY`, `BYMONTHDAY`, `BYMONTH`, `BYSETPOS`,
  `COUNT` and `UNTIL` (a date-only `UNTIL` includes that day).
- `RDATE` adds occurrences; `EXDATE` removes them.
- A single occurrence moved or cancelled — a `VEVENT` with the same `UID` and a
  `RECURRENCE-ID` — replaces that occurrence; `STATUS:CANCELLED` drops it.
- Times are read in their own zone (`TZID`); a floating time, or an all-day
  date, in the house's zone (`[location].timezone`). Expansion happens in that
  zone, so a weekly 07:00 stays 07:00 across a change of clocks. An all-day
  event starts at the house's midnight.
- An occurrence still under way when the calendar is read is kept, so
  `CalendarActive` holds for the whole of an all-day event.
- At most 2000 occurrences per series in the window; a rule that can't be read
  keeps only its first occurrence, with a warning in the log.

### Calendar API

```
GET    /api/v1/calendars                  list all loaded calendars
POST   /api/v1/calendars/fetch            fetch ICS from URL and save to disk
DELETE /api/v1/calendars/:id              remove .ics + meta sidecar, warn on referencing rules
GET    /api/v1/calendars/:id/events       list upcoming events (from/to/limit query params)
```

**POST /api/v1/calendars/fetch body:**

```json
{
  "url":           "https://www.calendarlabs.com/ical-calendar/ics/76/US_Holidays.ics",
  "name":          "us_holidays",   // optional — derived from URL stem if absent
  "refresh_hours": 168              // optional — auto-refresh interval (hours)
}
```

**Response:**

```json
{ "calendar_id": "us_holidays", "event_count": 52, "saved_path": ".../.../us_holidays.ics" }
```

Fetched files are saved to the calendar directory alongside a `.meta.json` sidecar. On the next startup (or directory hot-reload) the file is read from disk — no repeated network calls needed.

**Auto-refresh:** When `refresh_hours` is set in the meta sidecar, a background task checks every 15 minutes and re-fetches calendars whose last fetch is older than the interval.

### Example rule

```toml
# Fire 30 minutes before any US holiday starts
id      = "..."
name    = "Pre-holiday Lighting"
enabled = true

[trigger]
type           = "calendar_event"
calendar_id    = "us_holidays"
offset_minutes = -30

[[actions]]
type      = "set_device_state"
device_id = "light_living_room"

[actions.state]
on         = true
brightness_pct = 80
color_temp = 2700
```

### Sidecar format (`.meta.json`)

```json
{
  "source_url":    "https://www.calendarlabs.com/...",
  "fetched_at":    "2026-03-28T14:00:00Z",
  "refresh_hours": 168
}
```

Drop a hand-crafted `.ics` in the directory with no sidecar and it loads fine — the sidecar is only written when using the fetch API.

---

## Hub Mode System (item 56)

Modes are named boolean devices (`plugin_id = "core.mode"`) managed by `ModeManager`.  Solar modes (`mode_night`) flip automatically at sunrise/sunset; manual modes respond to commands.

### `Trigger::ModeChanged`

Fires when any mode's `on` attribute changes.  Matched against the `mode_changed` Custom event emitted by `ModeManager`.

```toml
[trigger]
type    = "mode_changed"
mode_id = "mode_night"   # optional — omit to fire on any mode change
to      = true           # optional — only fire when the mode turns on
```

### `Condition::ModeIs`

Passes when the named mode device reports the expected `on` state.

```toml
[[conditions]]
type    = "mode_is"
mode_id = "mode_night"
on      = true
```

### `Action::SetMode`

Turns a manual mode on, off, or toggles it.  Publishes `{"action":"on|off|toggle"}` to the mode device's cmd topic.

```toml
[[actions]]
type    = "set_mode"
mode_id = "mode_away"
command = "on"          # "on" | "off" | "toggle"
```

**Note:** Solar modes ignore `SetMode` commands — they are driven by solar events only.  Use `PATCH /api/v1/modes/{id}/offset` to adjust timing.

---

## Rule run mode (item 59)

Controls what happens when a rule is triggered while its previous actions are still executing.

```toml
# In rule TOML — default is "parallel" (omit field to keep current behavior)
run_mode = "parallel"          # concurrent — no limit (default)
run_mode = "single"            # skip if already running
run_mode = "restart"           # cancel in-flight delays and restart
run_mode = { type = "queued", max_queue = 5 }  # queue up to N, drop if full
```

| Mode | Behaviour |
|---|---|
| `parallel` | Multiple concurrent executions — current default |
| `single` | New trigger skipped if any actions are still running; records `Skipped` outcome in history |
| `restart` | All pending cancellable delays for this rule are cancelled; then the new execution starts fresh |
| `queued` | Executions are allowed up to `max_queue` concurrent; additional triggers are skipped |

The `Skipped` outcome appears in the rule fire history:

```json
{
  "Skipped": {
    "reason": "single: already in-flight"
  }
}
```

---

## Battery alerts (`Trigger::DeviceBatteryLow` / `Recovered`)

Core synthesizes `device.battery_low` and `device.battery_recovered` events
from `DeviceStateChanged` updates that touch a battery attribute
(`battery_pct`; the retired `battery` and `battery_level` are still read). Hysteresis is enforced in
the watcher (`hc-core/src/battery_watcher.rs`) and persisted in
`hc-state`'s `battery_state` redb table, so a restart while a device is
already low does not re-emit on the next reading.

### Configuration (`homecore.toml`)

```toml
[battery]
threshold_pct       = 20.0      # latch at or below this percent
recover_band_pct    = 5.0       # clear at threshold + recover_band
# notify_channel      = "all"   # optional — fires hc-notify on each edge
# notify_on_recovered = false   # opt-in for recovery notifications
```

`GET /api/v1/system/battery_settings` returns the current values for the
admin UI. The hero tile in hc-web-leptos reads from this endpoint, so
its low-count and click-through filter always match the watcher.

### Identifying the device in a rule action

The trigger fires with the device's id and current battery percentage
embedded in the event. **Action params don't yet support template
substitution** (e.g. you can't write
`Notify { message: "Battery low: {{event.device_id}}" }`). Until that
lands, use `RunScript` and Rhai's built-in `trigger_device()`:

```ron
trigger: DeviceBatteryLow(device_id: None),
actions: [
    RuleAction(action: RunScript(script: r#"
        let id = trigger_device();
        let dev = device_state(id);
        notify("all", "Battery low",
            "Battery low: " + dev["name"] + " at " + dev["attributes"]["battery_pct"] + "%");
    "#)),
]
```

A reference rule lives at `core/rules/examples/battery_low_notify.ron`.

### When to use each path

| Want | Use |
|---|---|
| One-line "send me a notification on any low battery" | `[battery] notify_channel = "..."` in homecore.toml |
| Custom message, multiple channels, conditional logic | `Trigger::DeviceBatteryLow` rule with `RunScript` |
| Non-notification reaction (e.g. set a hub variable, fire a scene) | Rule with any action; identify the device via `trigger_device()` |
