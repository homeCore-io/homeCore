# hc-hue

**Philips Hue in homeCore.** Lights, rooms, scenes, sensors and switches from one bridge or several, live.

<p align="center"><img src="docs/overview.webp" alt="The Hue plugin's Overview: how many lights are on, each room with its lights and its scenes as their colors" width="860"></p>

[User guide](https://homecore.io/docs/plugins/hue) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **Every kind of Hue light.** White, color, gradient and Hue's own effects, with each room and zone as a device of its own.
- **Scenes in their colors.** Run one, save a room as a new one, rename or delete it. Smart scenes too.
- **Sensors and switches.** Motion, temperature, light level and contact, and each button on a switch told apart.
- **Live, both ways.** The plugin follows the bridge's event stream, so a change made in the Hue app or at the wall shows within seconds.
- **Several bridges** on one install, paired by pressing the bridge's button.
- **Alerts** when a bridge or a light stops answering, or a software update is waiting.
- **Its own screens.** A page that draws every room as it is now, panels for a light, a room and a sensor, device cards, a "Hue scenes" card and an automation step.

## Setup

Install it from the app (**Settings › Plugins › Add a plugin**), then **Add a
bridge** on its page and press the bridge's button. The app key is kept in
homeCore's learned state, not the config file.

homeCore owns the config file — `plugins/plugin.hue/data/config/plugin.hue.toml` under its
home directory — and watches it, restarting this plugin, and only this plugin,
when it changes.

## How it works

- Speaks the bridge's CLIP v2 API. It reads a bridge in one request
  (`GET /clip/v2/resource`) and follows its event stream; a command is not
  followed by a read while the stream is up.
- Renames and moves made in the Hue app follow within seconds.
- A bridge's address can be changed from its page (kept in learned state as
  `address`, which wins over the config file's `host`).
- Its screens live in `ui/` (Svelte custom elements): the plugin page with
  pairing and every room drawn, light / room / sensor panels, device cards,
  the "Hue scenes" card and the automation step. Built with `npm run build`
  into `ui/dist`, which the plugin serves.

## Notices

The plugin reports its own problems as **notices**, shown on its page. They
are state rather than log lines — each clears when the condition stops being
true.

| Code | Means |
|---|---|
| `bridge_unreachable_{bridge_id}` | That bridge stopped answering. Clears on the next read that works. |

## Configuration highlights

- `eventstream_enabled` — real-time state updates via Hue SSE (default: true)
- `resync_interval_secs` — how often to read every bridge again
- `compact_motion_facets` — collapse sensor sub-devices onto the physical device
- `publish_grouped_lights` — expose every room and zone as a device
- `publish_grouped_lights_for` — only these rooms and zones (e.g. `["room:kitchen"]`); the plugin page sets it

There is no unit setting. Temperatures publish in °C and light levels in lux,
always; the app shows °F from the person's own setting. The old
`[hue.display]` table (`temperature_unit`, `illuminance_display`) is ignored
if a config still has it.

## What it publishes and takes

Names and units are homeCore's shared vocabulary
(`core/crates/hc-types/src/device_vocabulary.rs`); Hue's own scales are
converted inside the plugin.

Device ids are the plugin's instance, the bridge's id and the Hue v2
resource id: `hue.001788fffe6841b3` for the bridge,
`hue.001788fffe6841b3_019f9c7b-e17d-4bf0-86c6-30610690fd62` for a light,
room, scene or sensor (a sensor is its motion, contact or button resource,
with its other resources folded in). Several bridges on one instance never
share an id.

| Device | Publishes | Takes |
|---|---|---|
| Light | `on`, `brightness_pct` (0–100, at least 1 when above zero), `color_temp` (kelvin), `color_temp_min` / `color_temp_max`, `color_xy`, `color_mode`, `effect`, `dynamic_speed` (0–1), `gradient_points` | writes to the same names, plus `transition_ms`; `brightness_pct: 0` is off and any other level turns the light on; actions `identify`, `breathe`, `signal` (`kind`, `duration_secs`) |
| Room / zone | `on`, `brightness_pct`, `supports_color_xy`, `supports_color_temp`, `scene` / `scene_name` (its scene the bridge reports active) | `on`, `brightness_pct`, `color_temp`, `color_xy`, `transition_ms`; actions `activate` (`scene_id` — the Hue scene id or its homeCore device id — `dynamic`, `transition_ms`, `brightness_pct`), `breathe`, `signal`, `save_scene` |
| Scene | `active`, `status`, `palette`, `lights` (per light: `device_id`, `on`, `brightness_pct`, `color_temp`, `color_xy`, `gradient_points`, `effect`, `color_hex`), … | action `activate` (`dynamic`, `transition_ms`, `brightness_pct`), `rename`, `delete` |
| Motion sensor | `motion`, `temperature` (°C), `illuminance` (lux), `battery_pct`, `*_valid` | `enabled`, `motion_sensitivity` |
| Contact sensor | `open` (`true` when open), `tampered` | `enabled` |

Retired, and no longer published or declared: `color_temp_mirek` (and its
`_min` / `_max`), `temperature_c`, `temperature_f`, `temperature_unit`,
`illuminance_raw`, `illuminance_lux`, `illuminance_unit`, `contact_state`.
Still taken quietly from older automations, but not declared:
`color_temp_mirek`, `duration_ms` (as `transition_ms`, or as a signal's length)
and `scene` (as `scene_id`). `effect_speed` is no longer taken — it is WLED's
0–255 speed; Hue's is `dynamic_speed`.

## Testing

Never against a real bridge: a stand-in bridge (a CLIP
v2 emulator with pairing, the event stream and realistic resources) on a
sandbox homeCore, as `core/docs/plugin-development.md` §9 describes.
