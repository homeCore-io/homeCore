# hc-espresense

**Room presence for homeCore from [ESPresense](https://espresense.com) nodes.** Small ESP32 boards, one per room, hear Bluetooth phones, watches and tags and say how far away each one is.

[User guide](https://homecore.io/docs/plugins/espresense) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **Who is in which room**, from the nearest node, steady against walls and brief walk-throughs.
- **Whose room it is.** Rank a room's people and it follows the top one present.
- **Scenes that follow people.** A room runs its scene for whoever's room it is, at this time of day.
- **Times of day** you name (morning, evening, night), as a device automations can read.
- **Setup from the page.** Make a login for each node, enroll phones and watches, calibrate, and tune a node's settings without opening its own page.
- **Its own screens.** A page with the house, its rooms and people live, and a card for a room.

The nodes publish to homeCore's own broker, each signing in with its own
device login. This plugin works out who is in which room and whose room it
is, and it activates that room's homeCore scene for that person. It never
commands another plugin's devices. Scenes do that, so lights, Sonos and
thermostats stay with their own plugins.

## Install

Install it from the app: **Settings › Plugins › Add a plugin**. Its page has everything else: see [Setting up](#setting-up).

## What it adds to homeCore

| Device | Type | What it says |
|---|---|---|
| a node per room (`node_<room>`) | `presence_node` | online, firmware, uptime, free memory, devices heard; its settings (max distance, absorption, receive offset, its own 1 m signal, update by itself) are writable; actions restart, update, enroll, stop enrolling |
| a room per node (`room_<room>`) | `occupancy_sensor` | `occupied`, `occupancy_count`, `occupants`, `active_person` (whose room it is, one of the people tracked) and its name, `active_since`, the last scene and rotation and any problem with them; actions run its scene (and rotation) now, stop following, start following, hold as is, release |
| a person per tracked device (`person_<id>`) | `presence_sensor` | `room` (one of the rooms with a node), `room_name`, `home`, `distance_m` (smoothed, as rooms are compared), `last_seen` (kept once they are away) |
| the time of day (`time_of_day`) | `sensor` | `period` (one of the times of day) and its name |

### In automations

A person's room, whose room it is and the time of day are each a choice
from a list with your names, so an automation picks them instead of typing
them: *when John iPhone's room becomes Living Room (and stays so for 2
minutes)*, *only if Living room: whose room it is is Erin iPhone*, *when the
time of day becomes Evening*. The lists follow the house: a new node, a
newly tracked phone or a changed time of day updates them. Automations keep
the short value (`living_room`, a person's ESPresense id, a time of day's
id), so renaming one breaks none of them.

A room also takes orders, as steps:

- **Run its scene now**: the scene its grid chooses for whose room it is at
  this time of day, whether or not scenes follow its people. Refused, with
  the reason, when there is none.
- **Stop following** / **Start following**: whether its scenes follow its
  people, the same switch as on the page. Started again, it takes its scene
  for who is there.
- **Hold as is** / **Release**: as if changed by hand, the time of day's
  scenes leave it as it is until someone comes or goes.

## Who is where

Each person is in the room of the nearest node that heard them recently.
Another room takes them only when its node is nearer by at least
`switch_margin_m` for `switch_hold_secs`, so someone sitting near a wall
doesn't flicker between two rooms. They leave a room when its node hasn't
heard them for `timeout_secs` and another room's node has. When no node hears
them at all (a phone lying still goes quiet), they stay in the room they were
last in for `stay_secs` more. They are away when no node has heard them for
`away_secs`.

Distances are compared smoothed: each node's median reading over the last
`smoothing_secs` (6 s, about three readings). A phone's signal jumps a metre
or so while it lies still, and someone sitting where two nodes hear them
would otherwise move to the other room on one such reading and back a few
seconds later.

A node stops reporting someone beyond its reach (max distance). When its last
reading was near that reach (80 % of it or more), they walked out of it, so
that reading counts for only `edge_timeout_secs` (5 s), not `timeout_secs`:
leaving a small room with a short reach doesn't hold someone there, or keep
them from the room they walked into, for the whole timeout. A node that
reports someone less often than that (every 7 s, say) gets twice its usual
gap instead, up to three times `edge_timeout_secs`, so someone sitting still
near its reach isn't dropped between two readings. Someone no other node
hears still stays for `stay_secs`, as above.

Walking out of a node's reach, its last reading can be anywhere inside it
(a phone's distance jumps), so the edge rule doesn't always see them go. A
node that usually reports someone every couple of seconds and then goes
quiet for four of those gaps (6 s at least), while another node still hears
them, has stopped hearing them: they move at once, not after `timeout_secs`.

A node is remembered once heard. One unplugged while homeCore restarts
leaves nothing on the broker to say it exists; it is kept and shown offline
until it comes back, or until it is forgotten on the plugin page.

## Whose room it is

Each room can rank its people. The first in the ranking is its primary
person.

- Whoever is in the room first has it. Someone coming in later waits their
  turn.
- When the person who has the room leaves, the best ranked of those still
  there takes it (by rank, then who came in first).
- A person marked "takes the room" takes it on coming in from anyone ranked
  lower.
- With no ranking, the first in has it, then the next.

With "scenes follow" on, the room activates that person's scene when it
changes hands, and the empty-room scene when the last person leaves. For the
first 35 seconds after a start, while it learns who is where, it activates
none.

### A rotation beside the scene

Each choice (a person's, the empty room's, any time or in a period) can also
play a homeCore rotation: music, a playlist, the TV's next pick. Under each
scene in a room's grid, **Also play** picks one. When the choice runs, the
scene goes first and the rotation plays its pick for now once the scene is
done (or at once, with no scene). A rotation with nothing for this time of
day plays nothing, and that's logged as information, not a problem. A
failure shows on the room and on the plugin page.

In a period, a rotation left as "as any time" uses the room's any-time one,
and "nothing" plays none then. When the period changes, a new rotation plays
as a new scene would (by the room's "when the time of day changes" rule).
Whether the room was changed by hand is still judged by its scene alone.

To run an automation when someone arrives, trigger it on their room (their
person device's `room`) instead: the room's page links to a new automation.

Playing a rotation commands its device, so the plugin asks homeCore for the
`devices:command` permission too; until it's granted, rotations fail with a
note saying so.

## Times of day

The page's **Times of day** sets the house's periods: Morning, Evening,
Night, or whatever suits. Each one lasts until the next starts, across
midnight and the week.

- A period starts at a clock time, or at sunrise or sunset with an offset of
  up to 4 hours. Sun times come from homeCore's Day Mode.
- Starts can differ by day of the week: a weekday morning at 06:30 and a
  weekend one at 08:00, say.
- A period can also follow one of homeCore's modes instead: while the mode
  is on, it is the period, whatever the clock says. If several such modes
  are on, the first period in the list wins.

In a room's editor, the scenes are a grid: its people and "Empty" down the
side, "Any time" and each period across. A period's cell can name a scene,
use the room's any-time scene, or leave things as they are.

When the period changes with someone in the room, the room does what its
setting says:

- **Change scenes, unless changed by hand** (the default). The plugin reads
  the room's last scene and its devices. If someone changed a device since
  that scene ran, the room is left as it is until someone comes or goes.
  Small differences, such as a dimmer's rounding, don't count.
- **Always change** to the new period's scene.
- **Leave it**, so the new period's scenes apply when someone next comes in.

For this the plugin asks homeCore for permission to read scenes and devices,
as well as to run scenes.

## Setting up

1. Install the plugin. Its page has everything else.
2. Under **Set up a node**, make a login for each node. The password is
   shown once.
3. Flash ESPresense onto an ESP32 from espresense.com and join it to Wi-Fi.
   On its own page, give it homeCore's address, port 1883, the login, and its
   room. ESPresense always uses topics under `espresense/`, so there is no
   topic to set. Turn off Home Assistant discovery: homeCore doesn't read it,
   and it fills the broker with entries for nothing.
4. Enroll phones and watches from **Enroll a phone or watch**. An Android
   phone sends a beacon from its companion app; track it from **Seen
   nearby**.
5. Under **Rooms**, rank each room's people and choose their scenes.

After a phone or watch is enrolled, the plugin sends its config to the
nodes again 10 seconds later. The node it paired with doesn't always take
the config it sent itself until it reconnects; without this, that node
doesn't recognise the phone until it restarts.

A node can also miss a config sent while it was connected (seen with
ESPresense 5.0.1): it then hears that phone only as an unknown Apple device.
So the plugin checks every online node's configs (`GET /json/configs` on the
node) a minute after it comes online, a minute after any config changes
(enrolled, renamed, calibrated), and every 5 minutes. A node missing one, or
holding an old calibration, is sent the config again; if it still misses it
a minute later, the plugin restarts it (at most once an hour), since a node
takes every config when it reconnects. If even that doesn't help, the
plugin page warns, naming the node and the device, and the node's row in
**Nodes** says which devices it doesn't recognise.

## A node's own settings

Admins can open **Settings** on a node's row: it shows every setting on the
node's own Settings page (scanning, querying, counting, filtering and
calibration), read from the node at the address it reports. Reach,
receiver offset, absorption and the node's beacon level are sent over MQTT
and take effect at once; the rest are saved on the node, which restarts to
take them and misses about 15 seconds. For the quickest room changes, report
each device at most every 2000 ms and smooth the signal over 4000 ms (the
node's defaults are 5000 and 15000).

The plugin reaches a node only at a private IPv4 address, and never reads or
changes its Wi-Fi, broker login or room name: those stay on the node's own
page, which the panel links to.

## Tuning, and its actions

What the page does is also there as actions, for the Assistant and scripts:

| Action | Role | What it does |
|---|---|---|
| `status` | read-only | Nodes (live settings, `unconfirmed`), people (room, distance by node, latest signal by node, calibration), rooms, locator tuning, devices nearby |
| `readings` | read-only | Each person's signal at each node averaged over `window_secs` (default 30, 5 to 300; `id` for one person): avg, min, max, count, distance, last heard; `moves_last_hour`; each node's live and `unconfirmed` settings |
| `calibrate` | user | A phone's signal at 1 m (`id`, `rssi_at_1m`) |
| `node_command` | user | A node's live settings (`max_distance_m`, `rx_offset_rssi`, `absorption`, `tx_ref_rssi`), at once but not saved; or restart, update, enroll |
| `node_settings` / `save_node_settings` | admin | Read or save the node's own Settings page (`max_dist`, `rx_offset_rssi`, …); saving restarts it |

The way to tune a house:

1. **Calibrate each phone:** hold it 1 m from a node, in the open, for half
   a minute, and save that node's average (`readings`) as its signal at 1 m.
2. **Even out the nodes:** boards differ in how well they hear, often by 5
   dB or more, which reads as a node seeming 1.5 times closer or farther
   than it is. With one node as the reference, hold a calibrated phone 1 m
   from each other node; the difference between the average it reads and the
   phone's calibration is that node's receiver offset (`rx_offset_rssi`, + for
   a node that reads weak).
3. **Then reach:** about 3 m per node once the nodes agree.
4. **Keep it:** live settings are lost when a node restarts until they are
   saved on it (`save_node_settings`, or Save and restart on its panel).

A setting sent to a node and not echoed back within 20 s is listed as
`unconfirmed`, and the log says so once: a node can hang and still look
online. Power cycle it and send the setting again.

## Its screens

`ui/` (Svelte custom elements, built to `ui/dist` and served by the plugin):
the plugin page (`hc-espresense-page`: the house with its rooms and people
live, times of day, each room's scene grid, setting up nodes and enrolling
phones), its Devices tab (`hc-espresense-devices`) and a card for a room
(`hc-espresense-card`, on occupancy sensors).

## Settings

```toml
[espresense]
timeout_secs     = 30    # out of a room when its node hasn't heard someone this long
stay_secs        = 120   # heard by no node: kept in their last room this much longer
away_secs        = 300   # not home when no node has heard someone this long
switch_margin_m  = 0.5   # another room's node must be this much nearer to move someone
switch_hold_secs = 5     # and stay nearer this long
edge_timeout_secs = 5    # a last reading near a node's reach counts this long (0: the timeout)
smoothing_secs   = 6     # rooms compared by each node's median over this long (0: latest reading)
distance_step_m  = 0.5   # smaller distance changes aren't published
```

Who is tracked and each room's setup are kept in `.espresense.json` beside
the config.

## MQTT

The package declares `topics = ["espresense"]`. homeCore 0.3.11 and later
then let this plugin, and only it, use `espresense/#`, and the nodes' device
logins may use anything outside `homecore/`. The plugin never sends a node
its Wi-Fi or broker settings.
