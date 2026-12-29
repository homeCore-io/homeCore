// hc-weather's screens. Importing this defines the custom elements its
// manifest names: `hc-weather-page` (plugin.page, the Overview),
// `hc-weather-devices` (plugin.devices, its places), and `hc-weather-sky` with
// `hc-weather-sky-settings` (dashboard.card, "Weather, animated"). Its
// devices have no card of their own: the app's Weather card draws them.
// `hc-weather-full` (app.page) is the Weather page under Everywhere.
import './Page.svelte';
import './Devices.svelte';
import './Sky.svelte';
import './SkySettings.svelte';
import './Weather.svelte';
