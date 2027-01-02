# hc-shelly

Local control of the [Shelly Dimmer Gen3](https://shelly-api-docs.shelly.cloud/gen2/Devices/Gen3/ShellyDimmerG3/)
from homeCore. Each configured dimmer appears as a light. The plugin checks
for generation 3 and app `DimmerG3` before controlling channel 0. Other models,
including the Gen1 Dimmer 2, are outside this plugin's scope.

## Run

From the workspace root, copy [the example](config/config.toml.example) and
edit the copy with the homeCore broker credentials and your dimmer's address.

```sh
npm --prefix plugins/hc-shelly/ui run build
cp plugins/hc-shelly/config/config.toml.example plugins/hc-shelly/config/config.toml
cargo run --locked -p hc-shelly -- plugins/hc-shelly/config/config.toml
```

For a supervised install, build with `cargo build --release --locked -p hc-shelly`,
install the binary and config at the paths below, and add this to homecore.toml.
Copy the contents of `ui/dist/` to `ui/` beside the binary for the Overview
and Devices screens. Stop the manual process before starting the supervised
copy. Install one instance for all dimmers.

```toml
[[plugins]]
id = "plugin.shelly"
binary = "/opt/homecore/plugins/hc-shelly/hc-shelly"
config = "/opt/homecore/config/plugins/plugin.shelly.toml"
enabled = true
topics = ["shelly"]
```

Add a `[[shelly.devices]]` row per dimmer. The row's `id` identifies
the configuration entry. The plugin reads the MAC from `Shelly.GetDeviceInfo`
and registers a light such as `shelly.aabbccddeeff` after a successful status
read. Renaming a row preserves history. Replacing hardware gives it a new
identity. Restart the plugin after a replacement and review any rules tied
to the previous MAC. Early test installations using row-based IDs must
update their rules. Device retirement waits until all rows are verified.
Use a reserved IP or hostname with no scheme or path. Set the row's
`password` for devices with admin authentication enabled. Keep the file
private and use a trusted local network. Traffic is unencrypted. Someone on the network
path can read it, forge reported state or alter commands.

## Choose a transport per device

| transport | Device setup | State updates |
| --- | --- | --- |
| `websocket` (default) | Set `host`. The plugin opens `/rpc`. | Push notifications (skipping telemetry-only `light:0` updates) and a refresh after 30 seconds of inactivity. On connection failure, disconnect, or initial `Light.GetStatus` failure, HTTP polling takes over immediately while the plugin probes WebSocket in the background every 30 seconds without blocking HTTP commands. |
| `http` | Set `host`, optionally with a port. | Poll every 5 seconds. |
| `mqtt` | Enable MQTT RPC and RPC notifications on the dimmer. Set `mqtt_topic` to its exact topic prefix. No device host required. | Push notifications (skipping telemetry-only `light:0` updates), refresh on live `online=true`, and a refresh after 30 seconds of inactivity. |
| `udp` | Enable the device's UDP RPC listener. Set `host` and the matching `udp_port` separately. | Poll every 5 seconds. Lost packets can cause timeouts. |

All four [RPC channels](https://shelly-api-docs.shelly.cloud/gen2/General/RPCChannels/)
support commands and readback.

### MQTT setup

By default, the plugin shares its authenticated homeCore SDK connection.
Set a different topic prefix under `shelly/` on each dimmer, for example
`shelly/hall`. Use the same prefix in the row's `mqtt_topic`. Enable MQTT
RPC and RPC notifications. Give the dimmer a device login on homeCore's
broker and keep the plugin's own credentials in `[homecore]`. The plugin
subscribes to `shelly/#` and publishes non-retained requests to
`<prefix>/rpc`. Replies stay under `shelly/`.

For a separate broker, explicitly set `[shelly.mqtt].broker_host` and the
broker credentials. Each dimmer then uses a dedicated client with access
to publish `<prefix>/rpc` and subscribe to `<prefix>/events/rpc`,
`<prefix>/online` and `hc-shelly-<random>/rpc` for replies.

## Control

Send `{"on":true}`, `{"brightness_pct":60}`, both fields together, or
`{"action":"toggle"}` to the device. Brightness accepts whole percentages
from 0 to 100. Zero switches the light off. Include `on` to explicitly select
power for other levels. For a fade use `{"brightness_pct":60,"transition_ms":1500}`.
The plugin sends the duration in seconds to `Light.Set`.

The plugin reads back [Light.GetStatus](https://shelly-api-docs.shelly.cloud/gen2/ComponentsAndServices/Light/)
after each write (preserving homeCore command provenance and correlation) and
when a push notification reports an `output` or `brightness` change (or
`NotifyFullStatus`). It never retries an uncertain write, reports invalid,
rejected, busy, or offline commands via homeCore command results, and raises
actionable per-device notices for unreachable devices, authentication errors,
unsupported models, and WebSocket fallback. A failed session marks the dimmer
offline. Temporary failures retry after five seconds, doubling up to five
minutes. Wrong models and rejected device credentials wait for a config
change or restart. Offline commands are discarded and reported. The first
reading is a full state report. Later reports contain only changed fields.
A successful command also receives a result when nothing changed.

Run `cargo test --locked -p hc-shelly` for loopback protocol and configuration tests.

Built from the in-tree homeCore plugin template. HTTP, authentication and test
code are adapted from [hc-shelly 0.2.0](https://github.com/jashcroft123/hc-shelly/tree/508806dc9a21e03a45e993d9bbb784d9c60151a0)
under the same MIT or Apache-2.0 license.
