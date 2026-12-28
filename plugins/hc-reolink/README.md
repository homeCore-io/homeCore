# hc-reolink

**Reolink cameras, NVRs and Home Hubs in homeCore.** What each camera sees, its stills, live video, spotlights, sirens and PTZ.

[User guide](https://homecore.io/docs/plugins/reolink) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **Detections as they happen**: motion, person, vehicle, animal, package, and a doorbell's press as a button press.
- **A wall of cameras.** Each camera's newest still, and the last 24 hours of sightings as a row per camera.
- **Live video** through go2rtc, in the app's own player.
- **Spotlights and sirens** as devices of their own, so cards, automations and scenes treat them like any light or siren.
- **PTZ and infrared** from the camera's panel and from automations.
- **Its own screens.** Its page, a camera card and panel, and a "Cameras" card showing several at once.

## Install

Install it from the app: **Settings › Plugins › Add a plugin**. Then add each camera, NVR or Home Hub by its address and login in the plugin's **Settings**. Live video needs [go2rtc](https://github.com/AlexxIT/go2rtc), which the plugin adds its streams to.

## How it works

- **Cameras on their own and NVRs or Home Hubs** alike: each address is
  either. A camera with two lenses (a Duo) is one camera: it joins them into
  one picture.
- **Device ids come from serial numbers**, never names or addresses: a
  camera on its own is `reolink.<serial>`, an NVR's or Home Hub's camera
  `reolink.<nvr serial>_<camera uid>`, and their spotlight and siren
  `…_spotlight`, `…_siren`. A camera is added once its address has said its
  serial (`GetDevInfo`), and an NVR's camera once the NVR lists its uid (it
  leaves it out for a camera that is off).
- **Cameras** are `camera` devices reporting what they see in homeCore's
  shared names: `motion`, `person_detected`, `vehicle_detected`,
  `animal_detected`, `package_detected`. A doorbell's press is a button press
  (`pushed`), so the button trigger reads it.
- **Spotlights** are `light` devices and **sirens** `siren` devices of their
  own, so cards, rules and scenes treat them like any other.
- **A siren** is turned on and off by writing `on`: `{"on": true}` sounds
  it until `{"on": false}`, and the plugin stops it itself after
  `siren_max_secs` (60 s unless changed, 5 to 600) and when the plugin
  stops, so none is left sounding. `on` reads what was asked and taken; where
  a camera pushes its siren's status, that is published as it comes. The
  `sound` action (`times`, 1 to 10) plays it a few times instead, about five
  seconds each, and it reads quiet again after. A siren is offered only when
  the account signed in may use it.
- **PTZ** cameras have `ptz_move` and `goto_preset` actions; `ir_mode` turns
  infrared on or off.
- **Snapshots** are taken when a detection starts and kept in the plugin's
  files folder (`snap/<camera local id>-<ms>.jpg`), the newest few per camera.
- **Live video** is go2rtc's: the plugin adds `reolink_<camera local id>`
  (sub stream, H.264) and `reolink_<camera local id>_hd` (main stream) to it,
  and publishes their names as `stream` and `stream_hd`. It never touches a
  stream without the `reolink_` prefix.

Each address is signed in to once, with one session kept, renewed, and given
back when the plugin stops: a Reolink device allows only a few sessions.
What each camera can do is read from it (`GetAbility`, `GetEvents`), never
guessed.

Detections arrive the moment they happen by Reolink's push (Baichuan, port
9000), with `GetEvents` (or `GetMdState` and `GetAiState` on older firmware)
asked every 30 seconds behind it. With `push = false`, they're asked every
`poll_secs`.

Its screens (`ui/`): a camera card and panel, and a "Cameras" dashboard card
showing several cameras, live through the app's `/video` (go2rtc). The plugin
page's Overview is a wall of each camera's newest still and the last 24 hours
of sightings as a row per camera.

The protocol is Reolink's HTTP API (`/cgi-bin/api.cgi`). No AGPL code is used;
the Python library reolink_aio (MIT) was the reference for its quirks.
