# hc-shelly

Local control of the [Shelly Dimmer Gen3](https://shelly-api-docs.shelly.cloud/gen2/Devices/Gen3/ShellyDimmerG3/)
from homeCore. Each configured dimmer appears as a light. The plugin checks
for generation 3 and app `DimmerG3` before controlling channel 0. Other models,
including the Gen1 Dimmer 2, are outside this plugin's scope.

## Run

From the workspace root, copy [the example](config/config.toml.example) and
edit the copy with the homeCore broker credentials and your dimmer's address.

```sh
cp plugins/hc-shelly/config/config.toml.example plugins/hc-shelly/config/config.toml
cargo run --locked -p hc-shelly -- plugins/hc-shelly/config/config.toml
```

For a supervised install, build with `cargo build --release --locked -p hc-shelly`,
install the binary and config at the paths below, and add this to homecore.toml.
Stop the manual process before starting the supervised copy.

```toml
[[plugins]]
id = "plugin.shelly"
binary = "/opt/homecore/plugins/hc-shelly/hc-shelly"
config = "/opt/homecore/config/plugins/plugin.shelly.toml"
enabled = true
```

Add a `[[shelly.devices]]` row per dimmer. Use a stable local id such as
`hall` to get `shelly.hall`. Changing the id affects rules and history.
Use a reserved IP or hostname with no scheme or path. Set the row's
`password` for devices with admin authentication enabled. Keep the file
private and use a trusted local network. These connections are unencrypted.

## Choose a transport per device

| transport | Device setup | State updates |
| --- | --- | --- |
| `websocket` (default) | Set `host`. The plugin opens `/rpc`. | Push notifications (skipping telemetry-only `light:0` updates) and a refresh after 30 seconds of inactivity. On connection failure, disconnect, or initial `Light.GetStatus` failure, HTTP polling takes over immediately while the plugin probes WebSocket in the background every 30 seconds without blocking HTTP commands. |
| `http` | Set `host`, optionally with a port. | Poll every 5 seconds. |
| `mqtt` | Enable MQTT RPC and RPC notifications on the dimmer. Set `mqtt_topic` to its exact topic prefix and configure `[shelly.mqtt]` for the same broker. No device host required. | Push notifications (skipping telemetry-only `light:0` updates), refresh on live `online=true`, and a refresh after 30 seconds of inactivity. |
| `udp` | Enable the device's UDP RPC listener. Set `host` and the matching `udp_port` separately. | Poll every 5 seconds. Lost packets can cause timeouts. |

All four [RPC channels](https://shelly-api-docs.shelly.cloud/gen2/General/RPCChannels/)
support commands and readback. MQTT opens one client per dimmer (using a 22-byte
client ID within MQTT 3.1.1's 23-byte limit), separate from the homeCore
connection. Allow publishing to `<prefix>/rpc` and subscribing to
`<prefix>/events/rpc`, `<prefix>/online` and the client's
`hc-shelly-<random>/rpc` reply topic. Commands use QoS 0 without retention.

## Control

Send `{"on":true}`, `{"brightness_pct":60}`, both fields together, or
`{"action":"toggle"}` to the device. Brightness accepts whole percentages
from 0 to 100. Include `on` to explicitly select power when adjusting brightness.

The plugin reads back [Light.GetStatus](https://shelly-api-docs.shelly.cloud/gen2/ComponentsAndServices/Light/)
after each write (preserving homeCore command provenance and correlation) and
when a push notification reports an `output` or `brightness` change (or
`NotifyFullStatus`). It never retries an uncertain write, reports invalid,
rejected, busy, or offline commands via homeCore command results, and raises
actionable per-device notices for unreachable devices, authentication errors,
unsupported models, and WebSocket fallback. A failed session marks the dimmer
offline, then reconnects after five seconds; commands arriving while offline
are discarded and reported rather than replayed.

Run `cargo test --locked -p hc-shelly` for loopback protocol and configuration tests.

Built from the in-tree homeCore plugin template. HTTP, authentication and test
code are adapted from [hc-shelly 0.2.0](https://github.com/jashcroft123/hc-shelly/tree/508806dc9a21e03a45e993d9bbb784d9c60151a0)
under the same MIT or Apache-2.0 license.
