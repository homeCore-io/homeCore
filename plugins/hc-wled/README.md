# hc-wled

**WLED in homeCore, all of it.** Every segment and its look, presets and playlists, nightlight, sync, live data, sound, the controller's own settings, backups and firmware.

<p align="center"><img src="docs/overview.webp" alt="The WLED plugin's Overview: each controller drawn as its LED strip in the colors it shows now" width="860"></p>

[User guide](https://homecore.io/docs/plugins/wled) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **Each strip drawn as it is.** The Overview draws every controller's segments in the colors they show now.
- **Live.** Changes arrive over each controller's WebSocket as they happen, whether made in homeCore, WLED's app, a button or another WLED. A controller without one is polled.
- **Names, not numbers.** Presets, playlists, effects and palettes appear by name in every picker and automation.
- **Commands that are retried** when a controller is slow to answer, as many times as you set.
- **Firmware updates** from the build's own releases, with a backup taken first. They can install themselves at night, one controller at a time.
- **Backups** of presets and settings, kept with the plugin and restorable.
- **Its own screens.** The page above, a controller's panel, a device card, a "Quick presets" card and an automation step.

## Setup

Install it from the app (**Settings › Plugins › Add a plugin**). Controllers on the network
are found by **Look for controllers** (mDNS, `_wled._tcp.local`); one on
another VLAN is added by address. The plugin's page lists them, with the
address it reaches each at, which can be changed there.

homeCore records the install itself, so there is no `[[plugins]]` block to
write. It owns the config file too — `plugins/plugin.wled/data/config/plugin.wled.toml` under
homeCore's home directory — and restarts the plugin when that file changes.

## Published state

Each controller is a `light` device. Shared ideas use homeCore's shared names
and units (`hc_types::device_vocabulary`), converted from WLED's own scales:
`brightness_pct` 0–100 (WLED's `bri` 0–255; any lit level is at least 1 %),
`transition_ms` (WLED's tenths of a second), `color_temp` in kelvin (WLED's
`cct` 0–255 maps onto 1900–10091 K, 32 K a step), `color_rgb` as `{r, g, b}`.
Its state, on every change:

- `on`, `brightness_pct`, `transition_ms` (the controller's own fade)
- `preset_id`, `playlist_id` (none while nothing runs), `main_segment`
- `segments` — every segment, in the words a command takes: `id`, `name`,
  `start`, `stop`, `grouping`, `spacing`, `offset`, `on`, `brightness_pct`,
  `color_temp`, `colors` (`#rrggbb` ×3), `whites`, `effect_id`, `effect_speed`,
  `effect_intensity`, `custom1`–`custom3`, `option1`–`option3`,
  `palette_id`, `selected`, `reverse`, `mirror`, `freeze`, `blend_mode`
- the first segment flat: `color_rgb` (primary), `color2` (background),
  `color3` (each `{r, g, b}`), `color_temp`, `effect_id`, `palette_id`,
  `effect_speed`, `effect_intensity`, …
- `nightlight` (`on`, `duration_min`, `mode`, `target_pct`, `remaining_s`),
  `sync` (`send`, `receive`, `send_groups`, `receive_groups`),
  `live_override`, `live`, `live_source`, `audio_reactive`
- `connection` — `push` (WebSocket) or `poll`

On a slow tick: `presets` and `playlists` by name (each preset with its
colors and effect, each playlist with its steps), `effects` and `palettes`
by name, `power_on_preset_id`, the LED layout (`led_count`,
`led_current_ma` — the LEDs' draw in milliamps as WLED's brightness limiter
estimates it, 0 with the limiter off — and `led_max_current_ma`, its budget),
WiFi, and firmware
(`firmware_build`, `firmware_latest`, `firmware_update_available`,
`firmware_status`). `catalog_storage` says where a client keeps the
effect and palette catalogue (see below).

## Commands

A command to a controller is homeCore's words for WLED's (`src/command.rs`
lists every one): `on` (or `"toggle"`), `brightness_pct`, `transition_ms`
(the fade for this change), `preset_id`, `playlist_id`, `nightlight`,
`sync_send`, `sync_receive`, `live_override`, `audio`; a look for `segment`
(an id, `"all"`, `"selected"`; segment 0 when left out) — `effect_id`,
`palette_id`, `color_rgb`/`color2`/`color3` (`{r, g, b}`), `color_temp`
(kelvin), `segment_brightness_pct`, `effect_speed`, `custom1`… — or for
several at once in `segments`;
`add_segment`, `delete_segment`; `save_preset`, `delete_preset`; and `raw`,
an object passed to WLED as it is.

One spelling each: `preset`, `apply_preset`, `effect`, `palette`, the 0–255
`brightness` and `segment_brightness`, `cct` and `reboot` are no longer taken
(restart with the `restart` action). `transition` and `color`, which meant
what `transition_ms` and `color_rgb` mean, are still taken but never
published.

## Device actions

What a screen or an automation offers each controller: choose an effect or
palette, apply a preset, start a playlist, next in the playlist, save /
rename / delete a preset, save a playlist, the preset at power-on, nightlight, sync, live data,
sound, identify, restart, install firmware.

## Plugin actions

- **Read-only** (anyone who can see devices, through `/plugins/plugin.wled/query`):
  `get_catalog` — each effect with the sliders, options, colors and palette it
  uses, named as WLED names them, and each palette's colors; `firmware_status`;
  `nodes` (WLED-Sync peers).
- **Admins:** `install_firmware_file` (a firmware file sent with the action:
  `POST /plugins/plugin.wled/upload/install_firmware_file`), `get_settings` /
  `apply_settings` (the controller's `cfg.json`,
  secrets hidden), `backup` / `list_backups` / `get_backup` / `restore`,
  `copy_presets`, `copy_preset` (one, or a duplicate), `check_firmware`,
  `add_device` / `update_device` / `remove_device`, `discover_devices`,
  `reboot`.

## Its own screens

`ui/` is WLED's page, a controller's panel and card, the "Quick presets"
card and the automation editor's WLED step. The page's Overview opens with
**The lights now**: each controller drawn as its LED strip, segment by
segment, in the colors it shows, dark when off and crossed out when it is
not answering. They are web components the plugin carries and serves (`with_ui_dir`), which the
app loads; `npm run build` in `ui/` makes `ui/dist`, which the release packs
beside the program. Each controller's schema also names its presets,
playlists, effects and palettes (`options` on `preset_id`, `playlist_id`,
`effect_id`, `palette_id`), so every automation sentence and picker says
“Halloween 1”, not 14.

## Firmware

Each controller says which build it runs and where its firmware comes from
(`release`, `repo`). The plugin looks at that repository's GitHub releases
(every `wled.firmware_check_hours`, 24 by default) for the build's own file,
on the channel chosen (`stable`, `beta`, `nightly`). Installing one backs the
controller up first, sends the file to its `/update`, waits for it to come
back, and checks what it runs. A controller on a build nobody publishes is
never offered one.

## Alerts

| Topic | Severity | On unless turned off |
|---|---|---|
| `firmware_update` | info | no — shown on the System page either way |
| `firmware_updating` | info | yes — for automations to hold off |
| `firmware_update_failed` | error | yes |
| `restarted` | warning | yes — its uptime went back with nobody asking |

## Notices

| Code | Means |
|---|---|
| `no_devices_configured` | No controllers configured yet, so there is nothing to bridge. Clears when one is added. |
| `controllers_without_mac` | Controllers whose `hc_id` isn't their MAC (an id from before 0.3, or a typo); they are not added, and no removed controller is retired, until it is fixed. |

## Configuration

- `[wled] poll_interval_secs` — how long to wait before reconnecting a
  WebSocket, and how often to poll a controller without one
- `[wled] firmware_channel`, `firmware_check_hours`
- `[wled] catalog` — `controller` (read when needed) or `app` (a copy the app
  keeps, refreshed when firmware changes); per controller, `devices[].catalog`
- `[wled] backups_dir` — backups, relative to this file's folder
- `[wled] discovery_hosts` — addresses on other subnets to ask for peers
- `[wled] command_retries` (3, at most 10) and `command_retry_delay_ms` (500,
  doubling each retry up to 10 s) — a command the controller dropped, refused
  the connection for, or answered busy (503) is sent again. A toggle or a
  relative step is sent again only when it never reached the controller.
  Commands to one controller go one at a time, in order.
- `[[devices]]` — `host`, `hc_id`, `name`, optional `area`,
  `poll_interval_secs`, `catalog`. `hc_id` is the controller's full MAC
  (12 hex digits, `20500d54366c`), as `/json/info` reports it; its device id
  in homeCore is the plugin's instance and the MAC (`wled.20500d54366c`).
  `add_device` writes it.

A `previous_id` left in a `[[devices]]` entry by 0.3.x is no longer read;
the plugin names it in a warning, and it can be removed.
