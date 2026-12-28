# hc-yolink

**YoLink in homeCore, through the local hub or YoLink's cloud.** Leak, door, temperature, motion and vibration sensors, locks, plugs, switches and sirens.

<p align="center"><img src="docs/overview.webp" alt="The YoLink plugin's Overview: how many devices report, the hub drawn with its connection, signal and batteries, and the doors and locks" width="860"></p>

[User guide](https://homecore.io/docs/plugins/yolink) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **Local first.** With a YS1606 hub the plugin talks to it on your network. Without one it uses YoLink's cloud.
- **Events as they happen**, with a full check of every device behind them, so a sensor that goes quiet is noticed.
- **Names and models from the YoLink app.** With a local hub, add the cloud credentials too and a rename in the app follows.
- **Alerts** for a lock that failed, a door left open and a leak sensor's fault. Water, offline and low battery are homeCore's own alerts.
- **"Tell me when"** on a temperature sensor makes a homeCore alert rule.
- **Its own screens.** The hub drawn with its connection, doors and locks, water and climate at a glance, panels for locks and sensors, a "Water" card and an automation step for locks.

## Setup

Install it from the app (**Settings › Plugins › Add a plugin**), then on its **Settings** tab:

1. Local hub (YS1606, recommended): its address, and the Client ID, Client
   Secret and Network ID from the YoLink app (*Local Hub → Local Network →
   Integrations → Local API*).
2. Or YoLink cloud: a UAID and Secret Key (*Account → Advanced Settings →
   Personal Access Credentials*).

`mode` may be left out; the credentials present decide it.

## Supported device types

| YoLink device | homeCore `device_type` |
|---|---|
| LeakSensor | `water_sensor` |
| DoorSensor | `contact_sensor` |
| THSensor (incl. the YS8004 probe) | `temperature_sensor` |
| VibrationSensor | `vibration_sensor` |
| MotionSensor | `motion_sensor` |
| LockV2 (YS7607), Lock (YS7606) | `lock` |
| Outlet / SmartPlug / Switch / MultiOutlet | `switch` |
| Siren | `switch` |

Each device's id is the plugin's instance and the YoLink deviceId:
`yolink.d88b4c01000413df`.

## How it talks to YoLink

- **Event feed (MQTT).** Local: username = client id, password = client
  secret (YoLink's local API allows the secret or a token; the secret never
  expires, so a token renewal never drops the feed). Cloud: username = the
  access token, no password, per Open API V2. "Stream down" is raised when the
  feed drops and cleared on the broker's ConnAck; after a reconnect every
  device is checked (at most once per 10 min).
- **HTTP API.** Tokens are renewed one at a time, with `refresh_token` first;
  a refused token (401, `000103`, `010104`, …) is renewed once and the call
  sent again. Calls time out (5 s connect, 15 s total). A busy radio
  (`000201`) is retried after 1 s and 2 s; a throttle (`020104`, `010301`)
  after 10 s and 20 s. A device the hub already could not reach is tried
  once in each check, not three times, until it answers again.
- **The hub's echoes** of API calls: a read (`<Type>.getState`) is ignored,
  and so is a write (`.setState`, `.setAttributes`) within a minute of
  homeCore's own command to that device. Any other write is a change from
  outside (the YoLink app, a YoLink automation) and is taken as one.
- **The live feed** counts as up once the broker accepts its subscription. A
  feed that stays connected with nothing arriving for three hours (or three
  full refreshes) raises a `feed_quiet` warning: on a local hub that is
  usually a wrong Network ID.
- **No limit is null.** A sensor's own limits of -1000 and 1000 (YoLink's
  "none") are published as null.
- **Devices it can't bridge yet** are logged once and listed on the status
  page (`not_bridged`), not dropped silently.
- **Tasks.** Reports, commands, the hourly check and the silence watcher run
  separately; a 28-device check never holds up a leak report or a lock
  command, and runs beside a rescan or a newly paired device's list read.
  Each device has its own command queue: its commands run in order, and up
  to four devices are commanded at once, so a plug never waits on a slow
  lock. When a device's queue is full the command fails and says so.
- **Startup.** The SDK connection and the event feed are made once; only
  signing in and reading the device list are retried (3 times, a minute
  apart). Leftover devices from an earlier run are cleared at the first
  device list.

## Attributes

Names and units follow homeCore's shared device vocabulary.

| Device | Attributes |
|---|---|
| LeakSensor | `water_detected`, `temperature` (its own, °C), `probe_fault`, `freeze_warning`, `battery_pct`, `battery_low`, `last_seen` |
| DoorSensor | `open`, `battery_pct`, `battery_low`, `last_seen` |
| THSensor | `temperature` (°C), `humidity` (%, not on a temperature-only probe), `temp_limit_low`, `temp_limit_high`, `too_cold`, `too_warm`, `battery_pct`, `battery_low`, `last_seen` |
| VibrationSensor | `vibration`, battery, `last_seen` |
| MotionSensor | `motion`, battery, `last_seen` |
| LockV2 | `locked` (writable), `open` (the door), `auto_lock_secs` (writable), `sound_level` (writable, named 0 mute … 3 high), `last_lock_action`, `last_lock_method`, `last_lock_event`, `last_alert`, `last_alert_at`, `last_alert_source`, battery, `last_seen`, `last_command_error` |
| Lock (v1) | `locked` (writable), the lock history, battery, `last_command_error` |
| Outlet / Switch | `on` (writable), `power_w` (metering plugs only), `last_command_error` |
| MultiOutlet | `on` (writable: any socket on; writing it turns every socket), `usb_on`, `outlet_1_on` … `outlet_4_on` (each writable), `last_command_error` |
| Siren | `on` (writable: sounding when YoLink says `alert`), `alarm` (the same, read-only), `last_command_error` |

- `battery_pct` is YoLink's 0–4 scale × 25; `battery_low` is level ≤ 1 or the
  device's own low-battery flag (core's battery alert follows it).
- `power_w` is YoLink's `power` ÷ 10 (it sends tenths of a watt), published
  only for plugs that meter: YS6602, YS6614, or any plug that has reported a
  non-zero power or an `Outlet.powerReport` (remembered in
  `.yolink-state.json` beside the config). `watt`, `electricity` and the
  power report's samples are undocumented and not published; `energy_kwh` is
  gone.
- `humidity` is not published for YS8004 probes, nor when a sensor sends 0.
- Battery devices are offline after `silent_after_mins` (default 9 h) with
  no report, judged from each report and from `getState`'s `reportAt`;
  nothing is marked online at startup before it is heard from.
- Changes a device reports are marked `external` (source `YoLink`), a hand at
  a lock (`fingerprint`, `button`, `key`, `code`, `card`) `physical`.

Commands: `{"on": bool}`, `{"locked": bool}` (LockV2 `setState` with
`{"state": {"lock": …}}`; v1 `{"state": "lock"|"unlock"}`),
`{"auto_lock_secs": 0-3600}` and `{"sound_level": 0-3}` (LockV2
`setAttributes`). Failures: `last_command_error` and `last_command_failed_at`
(new for every failure, so the same error twice is still seen twice) on the
device, `cmd/result`, and a `plugin_command_result` event.

## Actions

| Action | Who | Does |
|---|---|---|
| `status` | anyone who can see devices | the hub, the feed, and each device's last report, battery level, signal |
| `poll_now` | users | check every device now |
| `rescan_devices` | users | read the device list again and republish registrations and schemas |

## Alerts

`lock_failed` (clears on the next working lock/unlock or after 12 h),
`door_left_open` (clears when it closes), `leak_sensor_fault` (probe fault or
freezing), `sensor_silent` (off by default — core's Offline alert says the
same). Wet, offline and low battery are core's own.

## Notices

| Code | Means |
|---|---|
| `not_configured` | No credentials yet. |
| `hub_unreachable` | Signing in or reading the device list failed at startup. |
| `stream_disconnected` | The event feed is down; cleared when the broker accepts the reconnect. |

## Its screens

`ui/` (Svelte custom elements, built to `ui/dist`, served by the plugin):
the plugin page (Overview draws the hub with its connection, how many devices
report, signal and batteries as bars, the doors and locks, water and climate;
Devices lists everything to search, filter and sort), a device panel for locks, temperature sensors and leak
sensors, a card for locks and temperature probes (room sensors keep the app's
card — the card class's `accepts`), the "Water" dashboard card, and the
automation step on a lock. "Tell me when" on a temperature sensor creates and
edits homeCore alert rules (`/alert-rules`) through `host.fetch`, needing
`automations:write`.

```bash
cd ui && npm ci && npm run build && npm test
```

There is no temperature-unit setting: temperatures are always published in °C,
and the app shows each person's units.
