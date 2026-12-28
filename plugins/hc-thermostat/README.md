# hc-thermostat

**Software thermostats for homeCore.** A temperature sensor switches a plug or switch to hold a room at a temperature. The sensors and the plug can belong to any plugin.

<p align="center"><img src="docs/overview.webp" alt="The Thermostat plugin's Overview: what is heating or cooling, and each thermostat as a dial with its last 24 hours" width="860"></p>

[User guide](https://homecore.io/docs/plugins/thermostat) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **Any sensor, any switch.** A YoLink sensor can run a Z-Wave plug. The thermostat is the logic between them.
- **An AC, a heater or a fan.** An AC or a fan cools (Cool and Off), a heater heats (Heat and Off).
- **It says why.** Each thermostat shows what it is doing and the reason: idle above the target, waiting out a guard, no reading.
- **Safe when things go wrong.** A sensor that goes quiet, a switch that does not answer, or someone flipping the switch by hand is noticed, handled and raised as an alert. Heaters are turned off when the plugin stops.
- **Holds** with one tap, and back to the usual target afterward.
- **Its own screens.** The page above with a dial per thermostat, a thermostat's panel with today's chart, its card and an automation step.

Each thermostat is a `thermostat` device, `<instance>.<id>`
(`thermostat.office_ac`), with a `kind`: AC, heater or fan.

A thermostat's sensors and switch are other plugins' devices, named in the
settings by their full device ids (`yolink.d88b4c01000413df`, `zwave.38`). One
named by anything else (an id without its plugin's instance) is never heard
from: the plugin page says which with a notice, and `set_sensors` and
`set_actuator` refuse it.

## Install

Install it from the app: **Settings › Plugins › Add a plugin**. Then press **Add a thermostat** on its **Devices** tab: choose what it runs, the plug or switch, the sensors and the target.

## Its screens

hc-thermostat carries its own screens (`ui/`, built to `ui/dist`); the app
shows them in place of its generic ones.

- **The plugin page** (Settings › Plugins › Thermostat). **Overview** says what
  is heating or cooling now and draws each thermostat as a dial: the room's
  temperature against its target, what it is doing and why, its switch, today's
  run and the last 24 hours as a chart, with what every thermostat does when
  something goes wrong below. **Devices** lists the thermostats, to search,
  filter and sort, with "+ Add a thermostat" (what it runs →
  the plug or switch, plugs and switches only, ones already used marked → the
  sensors with their readings now → the target → the safety settings for its
  kind → "Add it"). A thermostat in Settings that can't run is shown with why,
  and — for a target that looks like °F — **Make it 68 °F (20 °C)**.
- **A thermostat's panel**: the room in a ring, the target with − and + (half a
  degree Celsius a step, shown in the person's unit), its modes; *Doing now*
  with the reason and the button that helps (Start now anyway, Take over now,
  Send it again, See the alert); one-tap holds and "Back to …"; **Today** — the
  room's temperature against the target band with the times it ran shaded, from
  homeCore's own history of the thermostat; what it reads, what it switches, and
  how it switches, each with a way to change it.
- **Its card** (standard, large, compact) on Home and the rooms; outlined when
  it needs someone (no reading, the switch not answering, a hand flip).
- **The automation step**: Set the target / Set the mode / Hold for a while /
  Back to usual — stored in °C, said in the person's unit.

## How it decides

- **The reading.** Several sensors combine by `aggregation` (average, coldest,
  warmest). A reading counts while it is **current**: from a sensor that is
  online, between −40 and 60 °C, received within `sensor_timeout_secs`
  (default 2 h). A reading's age survives a restart of the plugin.
- **Hysteresis.** `hysteresis` is a °C width split either side of the target:
  with 1, an AC turns on at target + 0.5 and off at target − 0.5.
- **Short-cycle guards.** Once on it stays on `min_on_secs`, once off it stays
  off `min_off_secs`; while a guard holds it, `reason` is `waiting_min_off` /
  `waiting_min_on`. A thermostat added from the page gets its kind's guards
  (AC 3 min / 5 min, heater 2 / 2, fan 1 / 1); an AC with none is a notice.
- **Every on and off is checked.** It is sent at least once (QoS 1) and the
  switch has 30 s to report the state asked for; until then the thermostat is
  not "cooling". Without a confirmation — or with the switch offline — it is
  `actuator_not_responding` (an alert) and is asked again, less often each time.
- **No current reading** (`sensors_stale`): the switch is turned **off**
  (`on_stale = "hold"` leaves it as it is instead) and an alert raised, until a
  reading comes back. A sensor not heard from at all yet gets a grace at start
  (2 min) and when added (15 s) — homeCore's broker forgets retained state when
  homeCore restarts, and a sensor's plugin needs a moment to say it again.
- **Someone flips the switch** while it heats or cools: a manual override. It
  is left alone for `override_secs` (1 h), or until the target or mode changes,
  or `resume` — but never past `max_run_secs`: a switch turned on by hand that
  reaches its longest run is turned off, the override ends, and the
  `max_run_exceeded` alert says so.
- **Off means off, then hands off.** Setting Off sends one OFF; once the switch
  confirms it, the switch is the household's. While the switch still says it
  is on, the OFF is sent again (30 s, 60 s, … then every 10 min) for as long as
  it takes, and the `off_not_confirmed` alert stays up. An Off thermostat is
  never switched at start.
- **Heaters, always.** Turned off after `max_run_secs` without a break (4 h
  unless set; an alert says so, and it starts again when the room reaches its
  target or someone starts it); turned off when the plugin stops (SIGTERM or
  Ctrl-C — homeCore asks before it kills a plugin) or the thermostat is removed.
  Stopping also sends again any OFF a switch hasn't confirmed, whatever it runs.
  A plug with its own auto-off is safer still.
- **Removing** a thermostat, or giving it another switch, turns the switch it
  was running off first.
- **At start** it only listens: learned state, its own retained state, every
  sensor and switch. A sensor or switch the broker kept nothing for (YoLink
  only sends partial updates, which aren't retained) is read from homeCore
  (`GET /api/v1/devices/{id}`) once REST access arrives, and every minute
  until it has spoken, keeping its `last_seen` as the reading's age. Then it
  registers its devices and makes one settling pass that sends each switch
  what it should be.
- **A homeCore restart** loses its own retained state (homeCore's broker keeps
  none), so a hold, a hand-flip override, when the switch last changed (for the
  guards) and today's figures are also kept in learned state whenever they
  change, and taken from there at start when its own retained state is gone.

## What a thermostat reports

| Attribute | |
|---|---|
| `temperature` | the combined current reading, °C; null with none |
| `setpoint` | the usual target, °C (writable) |
| `hvac_mode` | `cool` \| `off` (AC, fan) or `heat` \| `off` (heater) (writable) |
| `hvac_action` | what the switch is **confirmed** doing: `cooling` / `heating` / `idle` / `off` |
| `reason` | why: `cooling`, `heating`, `idle_in_band`, `waiting_min_off`, `waiting_min_on`, `override`, `sensors_stale`, `actuator_not_responding`, `max_run_exceeded`, `no_switch`, `off` |
| `kind` | `ac` \| `heater` \| `fan` |
| `hold_setpoint`, `hold_until` | a hold running, else null |
| `override_until` | a hand-flip override running, else null |
| `sensors_stale` | no current reading |
| `sensor_readings` | `{sensor_id: {temperature, at, stale, online}}` |
| `actuator_state` | the switch as last known (reported, else asked) |
| `actuator_confirmed`, `actuator_online` | the switch said so; it is online |
| `actuator_last_change`, `on_since` | when it last switched; since when it is on |
| `pending_call`, `lockout_until` | what a guard is holding back, and until when |
| `last_command_error` | the last command's refusal, null once one succeeds |
| `run_secs_today`, `cycles_today`, `longest_run_secs_today`, `today_from` | today's figures (completed runs; the screens add a run going on) |
| `hysteresis`, `aggregation`, `sensor_ids`, `sensor_attribute`, `actuator_device_id`, `min_on_secs`, `min_off_secs`, `max_run_secs`, `sensor_timeout_secs`, `on_stale`, `override_secs`, `settled` | its settings |

Nothing changes by itself: a sensor repeating the same value moves its `at`
at most every 5 min.

## Commands

The target and the mode are attribute writes: `{"setpoint": 21.5}`,
`{"hvac_mode": "cool"}`. Everything else is a declared action:

```json
{ "action": "set_setpoint", "value": 21.5 }
{ "action": "set_mode", "value": "cool" }
{ "action": "hold", "setpoint": 19, "for_secs": 7200 }
{ "action": "resume" }
{ "action": "start_now" }
{ "action": "resync" }
{ "action": "set_hysteresis", "value": 1.0 }
{ "action": "set_aggregation", "value": "max" }
{ "action": "set_short_cycle", "min_on_secs": 180, "min_off_secs": 300 }
{ "action": "set_sensors", "sensor_ids": ["yolink.d88b4c01000413df", "yolink.d88b4c01000bbe76"] }
{ "action": "set_actuator", "device_id": "zwave.39" }
{ "action": "recalculate" }
```

- `hold` holds a target for `for_secs` (1 min – 7 days; or `until`, ISO time),
  then goes back to the usual target by itself. `resume` ends a hold or an
  override now. `start_now` skips a short-cycle guard once. `resync` sends the
  switch what it should be even if it seems so already.
- Targets are °C, −40…45; one that looks like °F is refused, not obeyed.
- A mode its kind hasn't got is refused ("An AC only cools …").
- `set_actuator` takes only a plug or switch: a device that reports a boolean
  `on` and isn't a lock, a thermostat or one of its sensors (checked against its
  state; refused if it reports none within 10 s). Custom on/off payloads
  (`actuator_on_cmd` / `actuator_off_cmd`) come from the config file only.
- Every command ends in a `plugin_command_result` event, and a refusal is said
  on the device (`last_command_error`).

Runtime changes are kept in homeCore's learned state for the plugin, not the
config file, and applied over it at start unless the file's entry was edited
since.

## Plugin actions

| Action | Role | |
|---|---|---|
| `status` | read-only | the thermostats that run, and the entries in Settings that can't — why, and the °F fix |
| `get_thermostats` | read-only | each running thermostat's settings |
| `recalculate_all` | user | decide every thermostat now; `force` sends every switch what it should be |
| `add_thermostat` | admin | `config`: `name`, `kind`, `sensor_device_ids`, `setpoint` (°C), `actuator_device_id`; the rest default for its kind. Writes Settings |
| `remove_thermostat` | admin | `id`; its switch off first if it was running it. Writes Settings |
| `fix_entry` | admin | `index`, `id`, `setpoint` (°C): set the target of an entry that can't run. Writes Settings |

homeCore restarts the plugin when its settings file changes, so an edit by hand
takes effect without a reload action (`reload_config` is gone).

## Alerts

| Kind | Default | |
|---|---|---|
| `sensors_stale` | on | no current reading; the switch was turned off (or left, with `on_stale = "hold"`) |
| `actuator_not_responding` | on | the switch didn't confirm, or is offline — with **Send it again** |
| `off_not_confirmed` | on, error | told to turn off and the switch still says it is on; asked again until it obeys — with **Send it again**. Give it a channel under the alert settings to have it sent to a phone |
| `max_run_exceeded` | on | ran its longest run and was turned off (a hand-flip override included) — with **Start it again** |
| `manual_override` | off | switched by hand, left alone until … — with **Take over now** |
| `config_entry_skipped` | on | (about the plugin) an entry in Settings can't run |

"Do something…" on any of them makes an automation that starts on it.

## Settings

```toml
[[thermostat]]
id                  = "office_ac"          # becomes thermostat.office_ac; a-z, 0-9, _ and -, at most 64
name                = "Office AC Thermostat"
kind                = "ac"                 # ac | heater | fan; absent: heat → heater, else ac
sensor_device_ids   = ["yolink.d88b4c01000413df"]
aggregation         = "average"            # average | min | max
setpoint            = 20.0                 # °C (68 °F is 20 °C)
hysteresis          = 1.0                  # °C, split either side (max 5)
mode                = "cool"
actuator_device_id  = "zwave.38"
min_on_secs         = 180                  # max 3600
min_off_secs        = 300
# max_run_secs        = 14400              # absent: 4 h for a heater, none otherwise
# sensor_timeout_secs = 7200
# on_stale            = "off"              # or "hold"
# override_secs       = 3600
```

**An entry that can't run is left out and said** — a missing field, a duplicate
or unusable id, a heater set to cool, Heat or Cool with no sensor, a target
outside −40…45 °C — as a notice and an alert, and on the plugin page. The
others run. A target between 46 and 110 is read as °F and offered as a fix
("68 looks like °F = 20 °C"). Only a file that is not TOML stops the plugin.
Numbers past their maximum are brought down to it (a notice says so).

Edits from the page change only the `[[thermostat]]` list, in place — comments
and the connection settings stay as they were.

## How it switches

A thermostat's switch is another plugin's device, and a plugin may not publish
to another plugin's command topic on either broker. So it switches through
homeCore's REST API, `PATCH /api/v1/devices/{switch}/state` with the on or off
payload (`{"on": true}`, or the entry's `actuator_on_cmd` /
`actuator_off_cmd`), and homeCore checks, records and confirms each command like
any other. It shows in the event log as a command from the API made by the
plugin's key.

The plugin's manifest asks for two scopes: `devices:command`, enough to
command a device but not to rename, move or delete one, and `devices:read`,
to read a sensor the broker kept nothing for. homeCore mints the key after
every start of the plugin and sends it to the plugin; there is nothing to set
up. Until the key has arrived (or if homeCore granted one without
`devices:command`, or refused it), nothing is switched: the last on or off for
each switch is kept, the `api_access_missing` notice says why, and the kept
commands are sent as soon as access arrives. A command homeCore can't take
(the switch unknown, homeCore not answering within 5 s) is logged, and the
thermostat asks again like any switch that didn't confirm, raising
`actuator_not_responding` after 30 s.

Reading the sensors and switches stays on MQTT, which the login homeCore makes
for every plugin allows on both brokers; it needs no `[[broker.clients]]` entry.

## Upgrading from 0.1.17

- New attributes: `kind`, `reason`, `sensor_readings`, `actuator_confirmed`,
  `actuator_online`, `on_since`, `hold_setpoint`, `hold_until`,
  `override_until`, `run_secs_today`, `cycles_today`,
  `longest_run_secs_today`, `today_from`, `max_run_secs`,
  `sensor_timeout_secs`, `on_stale`, `override_secs`.
- `actuator_last_error` is now `last_command_error`; `last_update` is gone.
- `hvac_action` says `cooling`/`heating` only once the switch has confirmed.
- `hvac_mode` offers only its kind's modes; an existing entry without `kind`
  is an AC unless its mode is `heat`.
- No current reading now turns the switch **off** (it used to hold it).
- Off now sends one OFF, then leaves the switch alone; a hand flip while it
  heats or cools is an override for 1 h.
- An entry with a °F target no longer stops the plugin; it is left out and
  offered the fix.
- `reload_config` is gone; `add_thermostat`, `remove_thermostat` and the new
  `fix_entry` are admin actions on the manifest.

## Build

```bash
cargo build -p hc-thermostat          # from core/
cd plugins/hc-thermostat/ui && npm ci && npm run build
cargo test -p hc-thermostat && (cd ui && npm test)
```

A `[[plugins]]` entry for a build of your own:

```toml
[[plugins]]
id      = "plugin.thermostat"
binary  = "target/debug/hc-thermostat"
config  = "config/plugins/plugin.thermostat.toml"
enabled = true
```

## Notices

Shown on the plugin page: `no_thermostats_configured`, one
`config_entry_skipped:<id>` per entry that can't run (with the fix),
`config_value_capped:<id>`, `short_cycle_unguarded:<id>` for an AC with no
guards, and `api_access_missing` while homeCore hasn't granted the API access
it switches with (see How it switches).

## License

Dual-licensed under MIT or Apache-2.0.
