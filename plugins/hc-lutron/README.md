# hc-lutron

**Lutron RadioRA 2 in homeCore, through the main repeater.** Lights, fans, shades, keypads with their LEDs, Picos, occupancy and scenes, over the Lutron Integration Protocol (LIP, telnet).

<p align="center"><img src="docs/overview.webp" alt="The Lutron plugin's Overview: every light, switch, fan and shade drawn room by room as it is now" width="860"></p>

[User guide](https://homecore.io/docs/plugins/lutron) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **Lights, switches, fans and shades**, with fades and Lutron's own levels.
- **Keypads as they are on the wall.** Each button and its LED, live. Press a button, or set a light off, on or flashing, from the app or an automation.
- **Button presses as triggers**: press, release, hold and double tap, from keypads, Picos and visor receivers.
- **Scenes and timeclock events** from the repeater, lit when the repeater says they are on.
- **Button names** from the engraving, which the household can change.
- **Import from the repeater's design**, so nobody types integration IDs by hand.
- **Its own screens.** The repeater drawn with its connection, the house's loads room by room, the keypads, a "Lutron scenes" card and an automation step.

## Setup

Install it from the app (**Settings › Plugins › Add a plugin**), then open its
**Settings** tab and set the main repeater's IP and integration
credentials. Add device entries with the integration IDs from RadioRA2
Designer, or from `http://{repeater_ip}/DbXmlInfo.xml`.

Saving credentials restarts the plugin so it logs in with them. Core itself
does not restart and no other plugin is touched — homeCore owns the config
file (`plugins/plugin.lutron/data/config/plugin.lutron.toml`), watches it, and restarts just the
plugin whose file changed.

## Supported device types

| Kind | homeCore device_type | Notes |
|---|---|---|
| `dimmer` | `light` | Brightness 0-100, configurable fade time |
| `switch` | `switch` | On/off relay |
| `shade` | `cover` | Position 0-100 (100 = open), raise/lower/stop |
| `fan_control` | `fan` | Named speeds and a percentage |
| `keypad` | `keypad` | Press/release/hold/double-click events, LED state read/write |
| `pico` | `pico_remote` | Button events (read-only, no LEDs) |
| `occupancy_group` | `occupancy_sensor` | Occupied/vacant |
| `vcrx` | `vcrx` | VCRX receiver with button outputs and CCI contact closure inputs |
| `cco_pulsed` | `scene` | Momentary contact closure output, `activate` only |

## Device ids

Every id is the plugin's instance and a local id built from the repeater's
own numbers, so renaming anything in RadioStar keeps it:

| Kind | Id | Example |
|---|---|---|
| device (dimmer, keypad, Pico, …) | `<instance>.<integration ID>` | `lutron.72` |
| timeclock event | `<instance>.tc_<timeclock ID>_<event index>` | `lutron.tc_1_3` |
| scene | `<instance>.scene_<main repeater ID>_<phantom button>` | `lutron.scene_1_5` |

One instance talks to one main repeater; a second repeater is a second
instance (`lutron-2.72`).

## What devices report and take

The names are homeCore's shared device vocabulary (`hc_types::device_vocabulary`).

| Device | Reports | Takes |
|---|---|---|
| dimmer | `on`, `brightness_pct` (0–100, decimals) | `on`, `brightness_pct`, with optional `transition_ms` |
| switch | `on` | `on` |
| fan | `on`, `speed` (`off`/`low`/`medium`/`medium-high`/`high`), `speed_pct` | `on`, `speed`, `speed_pct`, optional `transition_ms` |
| shade | `position` (0–100, 100 = open) | `position`; actions `raise`, `lower`, `stop` |
| occupancy group | `occupied` | — |
| keypad / VCRX | `button_N`, `button_names`, `last_button`, `last_button_name`, `led_N` (0 off, 1 on, 2 slow flash, 3 rapid) | actions `press_button {button}`, `set_led {button, state}`, `set_button_name {button, name}` |
| VCRX contact inputs | `cci_N_open` (true = contact open) | — |
| scene | `active` | action `activate` |
| timeclock event | `enabled` | `enabled`; action `execute` |

- **`{"on": true}` with no level** turns a dimmer or fan back on at the last
  level the repeater reported (full, if none has been seen since the plugin
  started). `brightness_pct: 0` is off, and a lit dimmer never reports 0 %.
- **Fades:** `transition_ms` beside a level, sent to the repeater to the
  hundredth of a second under a minute (`#OUTPUT,id,1,50,0.5`). The older
  `fade_secs` is still read but is no longer declared.
- **Actions** are sent as `{"action": "set_led", "button": 3, "state": 1}`,
  `{"action": "press_button", "button": 2}`, `{"action": "activate"}`. The key
  forms older automations used (`{"set_led": {…}}`, `{"press_button": 2}`,
  `{"activate": true}`) are still accepted.
- **No longer published:** `brightness` (a 0–255 copy of the level; the 0–255 /
  0–100 guessing on commands is gone too), `occupancy` (same as `occupied`),
  `cci_N` `"open"`/`"closed"` strings (now `cci_N_open`), and a scene's `on`
  (now `active`). They are removed from the retained state at startup.

### Button names

A keypad, Pico or VCRX publishes its buttons as `available_buttons`
(`[{"number": 3, "name": "Outside"}]`), named by what Lutron engraved on them.
A button nobody engraved is named for what it is where its number says so — a
seeTouch's raise/lower rocker (16/18 **Lower**, 17/19 **Raise**), a Pico's 2
**On**, 3 **Favorite**, 4 **Off**, 5 **Raise**, 6 **Lower** — and otherwise
keeps "Button N", for the installer to name. A VCRX's contact inputs 32 and
33 are its **Input 1** and **Input 2**.

The household can give a button its own name with
`{"action": "set_button_name", "button": 3, "name": "Movie"}` (a Pico too); an
empty name goes back to the engraving. Names are kept in the plugin's learned
state, one key per button, so they survive restarts and a reinstall of the
same plugin id. `button_names` says every button's name by number
(`{"1": "Movie", "2": "Dinner"}`): the household's, else the engraving, else
the names above. `available_buttons`, `button_N` and `last_button_name` use the
same names.

## Its screens

The plugin carries its own screens (`ui/`, Svelte custom elements built to
`ui/dist` and served by the plugin; the web app loads them):

| Slot | Element | What it is |
|---|---|---|
| `plugin.page` | `hc-lutron-page` | The main repeater drawn, with whether it is connected and where; every light, switch, fan and shade drawn room by room as it is now; buttons nobody named yet; the scenes, grouped by the room they're in ("House" for none), lit as the repeater lights them, to run; the keypads drawn with their lights and last press; the Picos and visor receivers; a count of everything else with what is on now |
| `device.panel` (keypad) | `hc-lutron-keypad` | The keypad as it is on the wall, lights live (flashing ones flash). Pick a button: press it, or set its light off/on/slow/fast. The last presses ("OH1 Toggle, held"), and the automations that start on that button |
| `device.panel` (pico_remote) | `hc-lutron-pico` | Drawn from the buttons it reports (2-button On/Off, 5-button On/Raise/Favorite/Lower/Off), the last pressed lit; what each button starts; its last press. Sends nothing — a Pico takes no commands |
| `device.panel` (vcrx) | `hc-lutron-vcrx` | Its buttons with their lights, to press; its contact inputs, Open or Closed and since when; its last press |
| `device.card` (keypad) | `hc-lutron-card` | Standard and large: its named buttons with their lights, to press, and its last press. Compact: how many are lit, and its lights |
| `dashboard.card` | `hc-lutron-scenes` | "Lutron scenes": the scenes you choose, in your order, to tap; a grid (large, standard) or one row (compact). Its settings (`hc-lutron-scenes-settings`) tick and drag them into order |
| `rule.step` (keypad, vcrx) | `hc-lutron-step` | *Press a button* or *Set a light*, picked on the keypad drawn; stores `{"action": "press_button", "button": 3}` or `{"action": "set_led", "button": 3, "state": 1}` |

Presses come from homeCore's history of each `button_N`; the one thing the
screens ask the plugin itself is the `status` action (read-only: `connected`,
`since`, `error`, `host`, `port`), for the page's *Connected*.

Build them with `npm ci && npm run build` in `ui/` (`npm test` runs the
step's and the keypad's logic). A plugin run from source serves `ui/dist`; the
release packs it as `ui/`.

## Scenes (phantom buttons)

`[[scenes]]` entries map phantom buttons on the Main Repeater to homeCore devices. Send `{"action": "activate"}` to trigger a scene. LED state is tracked automatically (+100 offset from button component) and published as `active`.

## Its own action

| Action | Role | Answers |
|---|---|---|
| `status` | read-only (also on `/query`) | `connected`, `since`, `error`, `host`, `port` — the telnet session as the bridge loop last knew it |

The streaming `import_design` action behind the settings form's *Import* is
unchanged.

## Notices

Problems are reported as **notices**, shown on the plugin's page. They are state rather than log lines.

| Code | Means |
|---|---|
| `not_configured` | No repeater address or credentials yet. |
| `repeater_unreachable` | The repeater is not answering on the telnet port. Clears on reconnect. |
| `no_devices_configured` | Connected, but no `[[devices]]` entries — nothing to bridge. |
| `devices_skipped` | One or more `[[devices]]` rows have a blank, missing or unknown `kind`. They are skipped (the notice names each row) and the rest load. Clears once every row has a kind. |

## Configuration highlights

- `default_fade_secs`: global fade time for dimmers, also sent with fan speed changes; shades and switches never fade (per-device override with `fade_secs`; per command, `transition_ms`)
- `hold_threshold_ms` — how long a button must be held before a "hold" event fires
- `[[scenes]]`: phantom button mappings with `button_component` and an optional `main_repeater_id` (1 when left out)
