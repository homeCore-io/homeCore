# hc-ecowitt

**Ecowitt weather stations in homeCore.** Every sensor the gateway hears becomes a device by itself. Nothing to list by hand.

<p align="center"><img src="docs/overview.webp" alt="The Ecowitt plugin's Overview: the temperature outside, a wind compass, rain totals, sky and air readings, and the gateway" width="860"></p>

[User guide](https://homecore.io/docs/plugins/ecowitt) · [All plugins](https://homecore.io/docs/plugins/overview) · [Release notes](https://homecore.io/docs/release-notes) · [Writing a plugin](../../docs/plugin-development.md)

## What you get

- **The whole station.** Outdoor and indoor readings, wind, rain (tipping bucket and piezo), lightning, soil, leaf wetness, leaks, water level, PM2.5 and CO2, and the extra temperature channels.
- **Two ways to hear the gateway.** It uploads to the plugin, or the plugin polls it. Both publish the same devices, names and units.
- **One set of units.** Readings are published in homeCore's shared units and the app shows each person their own.
- **Batteries** for every sensor, with a warning when one runs low.
- **Sensors that go quiet keep their device**, so a flat battery never costs a room or an automation.
- **Its own screens.** The page above, a station panel, a device card and a weather card for any page.

## Setup

1. Install it from the app (**Settings › Plugins › Add a plugin**) and open its
   **Settings** tab. homeCore records the install itself, so there is no
   `[[plugins]]` block to write; it owns the config file
   (`plugins/plugin.ecowitt/data/config/plugin.ecowitt.toml`) and restarts the plugin when it
   changes.

2. **Let the gateway reach the receiver.** `bind_addr` defaults to `127.0.0.1`,
   so out of the box the plugin only accepts POSTs originating on its own host.
   A gateway is a separate box on your network, so unless you change this its
   uploads are dropped by the kernel — the gateway reports no error, the plugin
   sees no request, and the sensors simply never update. Nothing fails loudly.

   ```toml
   [ecowitt]
   bind_addr = "0.0.0.0"
   allowed_source_ips = ["10.0.0.42"]   # the gateway's IP
   ```

   The loopback default is not an accident: Ecowitt's upload protocol has no
   real authentication (PASSKEY is just the gateway's MAC, in cleartext), so an
   open `0.0.0.0` bind would let any host on the LAN forge weather readings.
   `allowed_source_ips` is what buys that protection back — give the gateway a
   static DHCP lease so the entry doesn't go stale.

   Prefer no inbound listener at all? Set `gateway_ip` and the plugin will poll
   the gateway instead, leaving `bind_addr` on loopback.

3. Configure the Ecowitt gateway's "Customized" upload: Protocol=Ecowitt,
   Server=this machine's IP, Path=/data/report/, Port=8888.

   Or skip it: run `set_custom_server` from the plugin's Actions and it pushes
   its own listen URL into the gateway's settings for you.

4. To let `set_custom_server` write to a console with a web-UI password, set
   `gateway_password`. The console's login has no username.

   **Upgrading:** `gateway_username` was never sent to the console and has
   been removed. Delete it from the config; one that still has it loads and
   the line is ignored.

### In a container

A Docker **bridge** network defeats two of the three paths. Gateway discovery
is a UDP broadcast to `255.255.255.255:45000`, which a bridge does not forward,
and the upload port is inbound — `compose.yml` does not publish `8888`, so
`bind_addr = "0.0.0.0"` alone is not enough there, though it would be on bare
metal. Use host networking, or set `gateway_ip` and let the plugin poll over
ordinary outbound HTTP.

## Data ingestion

- **HTTP POST** (primary) — configure the Ecowitt gateway to POST to this plugin
- **HTTP GET polling** (optional) — plugin polls the gateway's `/get_livedata_info` endpoint

## Supported sensors

All sensors discovered from gateway data are auto-registered: the outdoor
station, the indoor sensor, rain gauges (tipping bucket and piezo), WH31
thermo-hygrometers, WN34 probes, soil moisture and soil EC, leaf wetness, leak
detectors, water level, PM2.5, CO2 and lightning.

### When a sensor goes away

A sensor that stops reporting keeps its device: a flat battery looks the same
as a removed sensor, and the device's room and rules should survive a battery
change. Once an hour the plugin reads the gateway's list of sensor slots
(`/get_sensors_info`). It removes a device only when every slot that could feed
it has had no sensor paired for a whole day, and the device hasn't reported
since the plugin started. Re-pairing a sensor takes minutes, so it never costs
the device. The slots it judges are rain (bucket and piezo), lightning, WH31,
WN34, WN35, leak, PM2.5 and water level. The gateway's own device, the weather
station and the indoor sensor are never removed, nor is anything the gateway's
list doesn't show. Remove one of those by hand in Settings → Devices.

## Names and units

Both ways of hearing the gateway — its upload and the poll — publish **the same
device ids, the same attribute names and the same units**, so an automation
does not care which one is configured. Readings follow homeCore's shared
device vocabulary and are converted in the plugin, whatever the gateway's
display is set to: **°C, hPa, m/s, mm, km, W/m²**. There is no unit setting;
showing °F or inches is the app's job. A value the gateway cannot read (`--`)
is left out, never published as 0.

| Device id | Attributes |
|---|---|
| `ecowitt.gw_<mac>` | the console itself: its address, MAC, firmware and upload settings |
| `ecowitt.weather` | `temperature`, `humidity`, `dewpoint`, `windchill`, `feels_like`, `heat_index` (°C / %), `pressure` (relative), `pressure_absolute` (hPa), `wind_speed`, `wind_speed_avg10m`, `wind_gust`, `wind_gust_daily_max` (m/s), `wind_direction`, `wind_direction_avg10m` (°), `solar_radiation` (W/m²), `uvi`, `vpd` (kPa), `datetime` |
| `ecowitt.indoor` | `temperature`, `humidity` |
| `ecowitt.rain`, `ecowitt.piezo_rain` | `rain_rate_mm_hr` (mm/h), `rain_event_mm`, `rain_hourly_mm`, `rain_24h_mm`, `rain_daily_mm`, `rain_weekly_mm`, `rain_monthly_mm`, `rain_yearly_mm`, `rain_total_mm`; the piezo gauge also `raining` |
| `ecowitt.temp_{n}` (WH31) | `temperature`, `humidity` |
| `ecowitt.tf_{n}` (WN34 probe) | `temperature` |
| `ecowitt.soil_{n}` (WH51) | `soil_moisture_pct`, `soil_moisture_raw` |
| `ecowitt.ec_{n}` (WH52) | `temperature`, `soil_moisture_pct`, `ec` (µS/cm) |
| `ecowitt.leaf_{n}` | `leaf_wetness_pct` |
| `ecowitt.leak_{n}` | `water_detected` |
| `ecowitt.lds_{n}` (WH54) | `air_gap_mm`, `depth_mm` |
| `ecowitt.pm25_{n}` | `pm25`, `pm25_24h`, `pm25_aqi`, `pm25_24h_aqi` (µg/m³) |
| `ecowitt.co2` | `co2`, `co2_24h` (ppm), `pm25`, `pm10`, …, `temperature`, `humidity` |
| `ecowitt.lightning` | `distance_km`, `strike_count`, `last_strike` |

Device ids are `<instance>.<sensor>`: `ecowitt` is the plugin's instance
(a second console gets an instance of its own), and the sensor part is the kind
and, for a multi-channel sensor, its channel. The old `device_prefix` setting
is no longer read; a config that still has it loads, with a warning naming it.

Plus the battery attributes below. Nothing is writable: Ecowitt gateways are
receivers.

## Battery fields

Ecowitt sensors do **not** report a uniform "battery percentage" — the
semantics depend on the sensor family. hc-ecowitt classifies each
incoming value and publishes only what it really is:

| field            | type    | when                                       |
| ---------------- | ------- | ------------------------------------------ |
| `battery_pct`    | f64 %   | a level sensor (0..=5 or 0..=6), converted |
| `voltage`        | f64 V   | a sensor that reports its cell voltage     |
| `battery_low`    | bool    | whenever classified — true when low        |
| `battery_kind`   | string  | `"binary"`, `"voltage"`, or `"level"`      |
| `battery_raw`    | f64     | a value whose scale is unknown             |

A 0/1 flag publishes only `battery_low` — `1` means "replace me", not "1%".
`battery_low` is what rules should trigger off.

Taxonomy (per Ecowitt's family-by-family spec, cross-checked against
[`aioecowitt`](https://github.com/home-assistant-libs/aioecowitt)):

| kind                   | raw range | low when     | sensors                                                |
| ---------------------- | --------- | ------------ | ------------------------------------------------------ |
| **binary**             | 0 or 1    | `>= 1`       | WH25, WH26, WH65, WH31 (`batt1..8`), PM2.5 ch 5–8      |
| **voltage** (AA-class) | volts     | `< 1.2`      | WH40, WH68, WH51 soil, WN34 soil temp, WN35 leaf, LDS  |
| **voltage** (supercap) | volts     | `< 2.4`      | WH80, WH85, WH90, WS90                                 |
| **level** (0..=5)      | 0 to 5    | `<= 1`       | WH57 lightning, PM2.5 ch 1–4, leak detectors           |
| **level** (0..=6)      | 0 to 6    | `<= 1`       | WH45 / CO2 5-in-1                                      |

The poll (`get_livedata_info`) doesn't tag the sensor model in its outdoor
and rain blocks, so the value says which it is, as the upload's key would
have: `0` or `1` a WH65's flag, under 2 V an AA cell, else a supercap. Where
an item carries its own `voltage` (the piezo gauge, soil and leaf sensors),
that is the voltage published. Either way a device publishes the same
battery names polled or pushed.

## Its screens

`ui/` (Svelte custom elements, built to `ui/dist` and served by the plugin):

| Slot | Element | What it is |
|---|---|---|
| `plugin.page` | `hc-ecowitt-page` | Overview: the temperature outside, a wind compass, rain totals, sky and air, the gateway and what it hears, and the receiver's settings |
| `plugin.devices` | `hc-ecowitt-devices` | The Devices tab: every sensor, to search, filter and sort |
| `device.panel` (weather station) | `hc-ecowitt-station` | The station in full |
| `device.card` (weather station) | `hc-ecowitt-card` | The station on Home and in a room |
| `dashboard.card` | `hc-ecowitt-weather` | "Weather now": outside, the wind and the rain, from your station |

```sh
cd ui && npm ci && npm run build
```

## Notices

Problems are reported as **notices**, shown on the plugin's page. They are state rather than log lines — each clears when the condition
stops being true, so the card reflects the gateway's situation now rather than
what it was at startup.

| Code | Means |
|---|---|
| `receiver_unreachable` | Bound to loopback with no poller configured, so nothing can reach it — the silent failure above. |
| `no_reports_received` | No data has arrived since startup: no upload, and no poll that returned readings. |
| `gateway_silent` | Data was arriving (by upload or poll) and then stopped. |
| `gateway_moved` | A different console (another MAC) answers at the gateway's address. The gateway device shows offline and is looked for by MAC; one that is found is followed. |
