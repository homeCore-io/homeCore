<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/img/homecore-wordmark-dark.svg">
    <img src="docs/img/homecore-wordmark.svg" alt="homeCore" width="300">
  </picture>
</p>

<p align="center">
  <strong>Home automation that runs in your house, not in someone's cloud.</strong><br>
  Fast, local, and built to be read: one Rust server, an app the whole household can use, and plugins that bring their own screens.
</p>

<p align="center">
  <a href="https://github.com/homeCore-io/homeCore/actions/workflows/ci.yml"><img src="https://github.com/homeCore-io/homeCore/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/homeCore-io/homeCore/actions/workflows/release.yml"><img src="https://github.com/homeCore-io/homeCore/actions/workflows/release.yml/badge.svg" alt="Release"></a>
  <a href="https://homecore-io.github.io/ci-glance/"><img src="https://img.shields.io/badge/builds-dashboard-blue?style=flat-square" alt="Build dashboard"></a>
</p>

<p align="center">
  <a href="https://homecore.io/docs/getting-started/quickstart">Quick start</a> ·
  <a href="https://homecore.io/docs/plugins/overview">Plugins</a> ·
  <a href="https://homecore.io/docs/rules/overview">Automations</a> ·
  <a href="https://homecore.io/docs/release-notes">Release notes</a> ·
  <a href="https://homecore.io">homecore.io</a>
</p>

<p align="center">
  <img src="docs/img/app-home.webp" alt="homeCore's Home: the weather, every room drawn with its lights as they are, and what is playing" width="900">
</p>

## What it is

homeCore runs your lights, locks, thermostats, cameras, speakers and sensors from one small server in your house.

- **Local first.** Automations run on your hardware. Sunrise and sunset are worked out from your own coordinates. It needs no account and no internet to keep working.
- **Fast.** An automation answers a device in under a millisecond on ordinary hardware. The server is async Rust with no garbage collector, and it runs comfortably on a Raspberry Pi 4.
- **One app for everybody.** The household gets Home and its rooms. Whoever runs the house gets every setting in the same app, on a desktop, a tablet on the wall or a phone.
- **Plugins bring their own screens.** A plugin ships its page, panels and cards with it, so Hue looks like Hue and a Z-Wave network is a map, not a table.
- **Everything is an API.** Whatever the app can do, a script can do over REST or WebSocket, and so can the terminal UI, the command line and an AI assistant.

## A look around

<table>
  <tr>
    <td width="33%"><img src="docs/img/app-room.webp" alt="A room: its lights as sliders, its switches, its scenes and a keypad"><br><sub><b>A room.</b> Its lights, switches, scenes and the keypad on its wall.</sub></td>
    <td width="33%"><img src="docs/img/app-lights.webp" alt="Every light in the house, room by room, in the color it shows"><br><sub><b>Every light,</b> room by room, in the color it shows.</sub></td>
    <td width="33%"><img src="docs/img/app-climate.webp" alt="Thermostats as dials, fans, and temperature sensors with their last day"><br><sub><b>Climate.</b> Thermostats as dials, and each sensor's last day.</sub></td>
  </tr>
  <tr>
    <td><img src="plugins/hc-zwave/docs/overview.webp" alt="The Z-Wave plugin's page: a live map of each device's route to the controller"><br><sub><b>Z-Wave,</b> as a live map of each device's route.</sub></td>
    <td><img src="plugins/hc-hue/docs/overview.webp" alt="The Hue plugin's page: every room with its lights and its scenes as their colors"><br><sub><b>Hue,</b> with every room and its scenes in their colors.</sub></td>
    <td><img src="docs/img/app-devices.webp" alt="Settings, Devices: every device by kind and by plugin, how many answer, and batteries"><br><sub><b>Running the house.</b> Every device, by kind and by plugin.</sub></td>
  </tr>
</table>

## Start it

The quickest way is Docker. There is nothing to clone:

```sh
mkdir homecore && cd homecore
curl -fsSLO https://raw.githubusercontent.com/homeCore-io/docker/main/compose.yml
mkdir homecore-data
docker compose up -d

cat homecore-data/INITIAL_ADMIN_PASSWORD
```

Open `https://<host-ip>:8443`, sign in as `admin` with that password, then go to **Settings › Plugins › Catalog** and install what your hardware needs. The [docker](https://github.com/homeCore-io/docker) repo explains the compose files, host networking for plugins that discover devices, and upgrades. The docs cover [installing without Docker](https://homecore.io/docs/getting-started/installation) and [HTTPS](https://homecore.io/docs/getting-started/https).

### From source

```sh
git clone https://github.com/homeCore-io/homeCore
cd homeCore
cp config/homecore.toml.example config/homecore.toml
cargo run --release -p homecore
```

The API is at `http://localhost:8080` and the MQTT broker at `localhost:1883`. The first run creates an `admin` account, prints its generated password once, and writes it to `INITIAL_ADMIN_PASSWORD` beside the state database (mode `0600`). Delete that file after you sign in; homeCore does not write it again.

This is the server only. The app is [hc-web-svelte](https://github.com/homeCore-io/hc-web-svelte), which runs beside it.

```sh
curl http://localhost:8080/api/v1/health

TOKEN=$(curl -s -X POST http://localhost:8080/api/v1/auth/login \
  -H "Content-Type: application/json" \
  -d '{"username":"admin","password":"<generated-password>"}' | jq -r '.token')

curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/api/v1/devices
wscat -c "ws://localhost:8080/api/v1/events/stream?token=$TOKEN"
```

## What it does

| | |
|---|---|
| **Automations** | 22 trigger types, 16 condition types (with `Not`, `And`, `Or`, `Xor` nesting) and 44 action types, plus Rhai scripts. Written in the app's editor or as RON files that reload when saved. Every run is kept with what it did and why. |
| **Scenes, modes and helpers** | homeCore's own scenes beside the ones your hubs already have. Modes that follow the sun or a switch. Timers and switches to build automations from. Rotations that step through choices. |
| **Alerts** | A battery is low, a door was left open, a bridge stopped answering. Plugins raise their own. Each one can notify you or start an automation. |
| **Plugins** | Separate programs, one per kind of hardware, installed from a signed catalog in the app. Written in Rust, Python, Node.js or .NET. Each signs in to the broker with its own login and may use only its own topics. |
| **Devices over MQTT** | Tasmota, Shelly and anything else that speaks MQTT, with no plugin, through a topic map. |
| **The Assistant** | Ask about the house or tell it what to do in plain words, in the app. It uses the same API you do, as the person asking. |
| **History and metrics** | Every reading over time, charts in the app, Prometheus text at `/metrics`, and optional InfluxDB export. |
| **Backups** | One file with state, history, settings and automations, made on a schedule or by hand, and put back the same way. |
| **People and access** | Eight roles from admin to read only, PINs for wall tablets, API keys, and an audit log of what was changed and by whom. |
| **Calendars and the sun** | `.ics` calendars start automations. Sunrise and sunset come from your location, computed locally. |
| **REST and WebSocket API** | Every route is in [`docs/openapi.yaml`](docs/openapi.yaml), and a test fails the build if the code and the document drift apart. |

## Plugins

Each plugin is its own program. homeCore downloads it from the [signed registry](https://homecore.io/registry/), checks its signature, runs it and restarts it if it stops. Most carry their own screens, which the app loads from the plugin itself.

| Plugin | What it brings in |
|---|---|
| [Shelly](plugins/hc-shelly) | Dimmer Gen3 over WebSocket, HTTP, MQTT or UDP |
| [Hue](plugins/hc-hue) | Philips Hue bridges: lights, rooms, scenes, sensors and switches |
| [Lutron](plugins/hc-lutron) | RadioRA 2 through the main repeater, keypads included |
| [Caséta](plugins/hc-caseta) | Lutron Caséta through the Smart Bridge Pro |
| [Z-Wave](plugins/hc-zwave) | A Z-Wave network through Z-Wave JS, with locks and their codes |
| [Zigbee](https://github.com/homeCore-io/hc-zigbee) | Zigbee through Zigbee2MQTT, built in or your own, with a live map |
| [Matter](https://github.com/homeCore-io/hc-matter) | Matter devices |
| [YoLink](plugins/hc-yolink) | YoLink sensors, locks and plugs, through the local hub or the cloud |
| [WLED](plugins/hc-wled) | WLED controllers, all of it: segments, presets, firmware |
| [ESPHome](https://github.com/homeCore-io/hc-plugins-py) | Boards running ESPHome |
| [ESPresense](plugins/hc-espresense) | Who is in which room, from Bluetooth, and scenes that follow them |
| [Sonos](plugins/hc-sonos) | Speakers, groups and favorites |
| [Roku](plugins/hc-roku) | Players and TVs, with a full remote |
| [Reolink](plugins/hc-reolink) | Cameras, NVRs and Home Hubs, with live video through go2rtc |
| [Ecowitt](plugins/hc-ecowitt) | Weather stations and their sensors |
| [Weather](plugins/hc-weather) | The forecast and official warnings for any place, with no account |
| [Thermostat](plugins/hc-thermostat) | Software thermostats: any sensor running any plug |
| [NuHeat](plugins/hc-nuheat) | NuHeat Signature floor heating |
| [Mysa](plugins/hc-mysa) | Mysa thermostats |
| [ISY](plugins/hc-isy) | Universal Devices ISY and IoX (Insteon) |
| [Assistant](https://github.com/homeCore-io/hc-mcp) | The chat in the app, and an MCP server for AI tools |

### Write your own

Start from [`plugins/hc-plugin-template`](plugins/hc-plugin-template), a working virtual light with its own screens, and read [`docs/plugin-development.md`](docs/plugin-development.md), which is the whole process: devices, actions, settings, alerts, screens and cards, testing and releasing. [`plugins/hc-wled`](plugins/hc-wled) is a complete real one.

The Rust SDK is in this repository at [`sdk/rust`](sdk/rust), and the types a plugin's screens are handed are in [`sdk/ui`](sdk/ui). There are SDKs for [Python](https://github.com/homeCore-io/hc-plugin-sdk-py), [Node.js](https://github.com/homeCore-io/hc-plugin-sdk-js) and [.NET](https://github.com/homeCore-io/hc-plugin-sdk-dotnet) too. Plugins in those languages run in a [plugin runtime](https://homecore.io/docs/plugins/runtimes), on the same machine or another one.

## Ways in

| | |
|---|---|
| [The app](https://github.com/homeCore-io/hc-web-svelte) | For the household and for running the house. Desktop, tablet and phone. |
| [hc-tui](https://github.com/homeCore-io/hc-tui) | The house in a terminal. |
| [hc-cli](https://homecore.io/docs/tools/hc-cli) | The command line, for scripts and for running the server. Built here, in `crates/hc-cli`. |
| [hc-mcp](https://github.com/homeCore-io/hc-mcp) | The Assistant, and an MCP server for other AI tools. |
| [The API](docs/openapi.yaml) | REST and WebSocket, all under `/api/v1`. |

## How it fits together

```
Devices and hubs  (Zigbee, Z-Wave, Wi-Fi, vendor clouds)
        │
        ▼
  Plugins  (separate programs, any language, each with its own screens)
        │  MQTT
        ▼
  The broker  (built into homeCore, or your own Mosquitto)
        │
        ▼
  homeCore
  ├── Automations     triggers → conditions → actions, and Rhai scripts
  ├── State           every device and what it last said (redb)
  ├── History         readings over time (SQLite, optional InfluxDB)
  ├── Scheduler       time, cron, the sun, calendars, delays
  ├── Modes, scenes, timers, switches and rotations
  ├── Plugin supervisor   install, start, restart, settings, alerts
  └── Sign-in         people, roles, API keys, and the broker's logins
        │
        ▼
  REST and WebSocket API
        │
        ▼
  The app, hc-tui, hc-cli, the Assistant, your scripts
```

### In this repository

```
homecore/        the server binary: where everything is wired together
crates/hc-*/     its parts: types, broker, state, automations, API, sign-in, …
sdk/rust/        the Rust plugin SDK (crate plugin-sdk-rs)
sdk/ui/          the types a plugin's screens are handed (@homecore/plugin-ui)
plugins/hc-*/    every Rust plugin, each with its ui/
config/          annotated example settings
docs/            openapi.yaml, plugin-development.md, developer notes
```

The crates are `hc-types` (shared types and what plugins are built against), `hc-broker`, `hc-mqtt-client`, `hc-topic-map`, `hc-core` (automations and managers), `hc-state`, `hc-api`, `hc-api-types`, `hc-auth`, `hc-scripting`, `hc-notify`, `hc-logging`, `hc-influx`, `hc-config`, `hc-time`, `hc-web-admin` and `hc-cli`. The SDK and every Rust plugin are workspace members, so one command checks them all:

```sh
just check        # fmt, clippy and tests across core, the SDK and the plugins
```

## Security

homeCore is built for one household on its own network. These are the places where how you deploy it changes how safe it is. Read them before you open it to anything wider.

### The broker

The broker is built in and listens on `127.0.0.1` by default. Once it asks for logins, every login homeCore makes (plugins, runtimes, device logins) is checked on each publish and subscription: a plugin may use only its own topics and devices, and a device login stays outside `homecore/`. Entries you write yourself under `[[broker.clients]]` are checked at sign-in only.

If you set `[broker].host` to an address other machines can reach, homeCore **refuses to start without broker logins**, because an anonymous broker on the network lets anything publish anything. `HC_ALLOW_ANONYMOUS_REMOTE_BROKER=1` forces it, for a broker on its own VLAN.

The recommended broker for anything beyond one trusted host is an external Mosquitto, where homeCore keeps its own logins and the same topic rules. See the [broker guide](https://homecore.io/docs/administration/broker).

### The API

- Sign-in gives a JWT (HS256) signed with a 32-byte secret made on first start and kept beside the state database (mode `0600`).
- Passwords are hashed with Argon2id (64 MiB, 3 passes, 4 lanes) and a salt each.
- Changing or resetting a password ends every session that person has. A WebSocket that is already open lives until it disconnects.
- Sign-in is limited to 5 tries a minute for each address. Behind a proxy that hides the caller's address this becomes one limit for everybody, so pass the real address through.
- Refresh tokens are used once each, and reuse of an old one ends the session.
- API keys start with `hc_sk_` and are stored hashed.
- What admins change is written to an audit log (`GET /api/v1/audit`), kept for `[auth].audit_retention_days` (365 by default).

### The app

The browser never holds a token. The app's own server signs in to homeCore for you and gives the browser a session cookie that is `HttpOnly` and `SameSite=Strict`, and a request that changes anything must come from the app's own address. It never passes on a request with no credential, so a whitelisted address (below) cannot be borrowed through it.

### `[auth].whitelist` is deprecated

A request from an address in `[auth].whitelist` is an admin with no token at all. It exists for tools on the same machine.

- **List single addresses, never a range.** `192.168.1.0/24` makes every device on that network an admin, including whatever joins it later.
- **It applies to homeCore's own port.** A proxy in front may ask for sign-in while the port behind it is open to the whitelist. Check what is listening, not only what you browse to.

Use `[auth.admin_uds]` in its place: a Unix socket for admins (`/run/homecore/admin.sock`, group `homecore-admin`, mode `0660`) that gives `hc-cli` the same access through file permissions.

### Metrics

`GET /api/v1/metrics` answers only addresses in `[metrics].whitelist`, which is empty by default, so everything gets a `403` until you add your Prometheus server. Unlike the one above, this list grants nothing but the metrics.

```toml
[metrics]
whitelist = ["127.0.0.1/32", "10.0.0.5/32"]
```

### Plugin settings hold secrets

Each installed plugin keeps everything of its own in `plugins/<plugin id>/` under homeCore's home: its program in a folder per version, and in `data/` its settings (`data/config/<plugin id>.toml`), what it saves, and its logs, which an upgrade leaves alone. A plugin listed in homecore.toml by hand, or placed on a plugin runtime, has its settings in `config/plugins/<plugin id>.toml`. Settings hold what the plugin signs in to your hubs with. Keep both folders private on a shared machine. Plugin logs are sent to homeCore for the live log, so a plugin must never log a secret.

### Found a hole?

Report it privately at <https://github.com/homeCore-io/homeCore/security/advisories/new>, not as a public issue.

## Settings

Settings live in `config/homecore.toml`. [`config/homecore.toml.example`](config/homecore.toml.example) is the annotated starting point, and the app's **Settings › Configuration** edits the same file with a form.

```toml
[server]
host = "0.0.0.0"
port = 8080

[broker]
host = "127.0.0.1"
port = 1883

[location]
latitude  = 38.9072
longitude = -77.0369
timezone  = "America/New_York"

[storage]
state_db_path   = "/var/lib/homecore/state.redb"
history_db_path = "/var/lib/homecore/history.db"

# The plugin catalog. Without both, the catalog is unavailable.
[registry]
url        = "https://homecore.io/registry/index.json"
public_key = "<base64 ed25519 key from the registry repo>"
```

Where homeCore looks for its files: `--home`, then `HOMECORE_HOME`, then the current folder. Paths in the file are relative to that unless they start with `/`.

## Documentation

Everything is at **[homecore.io](https://homecore.io)**:

- [Quick start](https://homecore.io/docs/getting-started/quickstart) and [Docker](https://homecore.io/docs/getting-started/docker)
- [Settings reference](https://homecore.io/docs/getting-started/configuration)
- [The app](https://homecore.io/docs/web-ui/overview)
- [Automations](https://homecore.io/docs/rules/overview)
- [Plugins](https://homecore.io/docs/plugins/overview) and [writing one](https://homecore.io/docs/plugins/developing-plugins)
- [Running it](https://homecore.io/docs/administration/users-auth): people, the broker, backups, logs
- [Architecture](https://homecore.io/docs/development/architecture)
- [Release notes](https://homecore.io/docs/release-notes)

## License

MIT or Apache-2.0, at your option. Both texts are in the repository as `LICENSE-MIT` and `LICENSE-APACHE`.
