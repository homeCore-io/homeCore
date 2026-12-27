// What hc-mysa's two screens (Overview and Devices) both need: the app's
// shared parts, the plugin's status, and a thermostat in words.

/** The app's shared parts (hc-panel, hc-btn, hc-state, …) in a screen's shadow root. */
export function adopt(el, hc) {
	const root = el?.shadowRoot;
	const sheet = hc?.theme?.sheet;
	if (root && sheet && !root.adoptedStyleSheets.includes(sheet))
		root.adoptedStyleSheets = [sheet, ...root.adoptedStyleSheets];
}

/** The plugin's `status`: `{ok: true, status}` or `{ok: false, error}`. */
export async function readStatus(hc) {
	const r = await hc.query('status', {});
	if (!r.ok) return { ok: false, error: r.error || 'it gave no reason' };
	if (r.data?.status === 'error') return { ok: false, error: r.data.error || 'it gave no reason' };
	const status = r.data?.result ?? r.data;
	// Anything else that came back (an older plugin, a stand-in) is not a status:
	// said so, instead of read as "not signed in".
	if (typeof status?.linked !== 'boolean') return { ok: false, error: 'what came back was not its status (it does not say whether it is signed in)' };
	return { ok: true, status: { ...status, thermostats: Array.isArray(status.thermostats) ? status.thermostats : [] } };
}

// Whole degrees in °F, as the Mysa app and the thermostat card show them;
// half degrees in °C, Mysa's own steps.
export function show(hc, v) {
	const r = hc?.units ? hc.units.show(v, '°C') : { value: v, unit: '°C' };
	const n = r.unit === '°F' ? Math.round(r.value) : Math.round(r.value * 2) / 2;
	return `${n}${r.unit}`;
}
export const tempOf = (hc, d) => (typeof d?.attributes?.temperature === 'number' ? show(hc, d.attributes.temperature) : '');
/** The number it is set to, in °C, for sorting: the heat side unless it cools. */
export function targetC(d) {
	const a = d?.attributes ?? {};
	if (a.hvac_mode === 'off') return undefined;
	const target = a.hvac_mode === 'cool' ? a.cool_setpoint : a.heat_setpoint;
	return typeof target === 'number' ? target : undefined;
}
export function targetOf(hc, d) {
	const a = d?.attributes ?? {};
	if (a.hvac_mode === 'off') return 'Off';
	if (a.hvac_mode === 'auto' && typeof a.heat_setpoint === 'number' && typeof a.cool_setpoint === 'number')
		return `Heat ${show(hc, a.heat_setpoint)}, cool ${show(hc, a.cool_setpoint)}`;
	const target = targetC(d);
	return target === undefined ? '' : show(hc, target);
}
export const offline = (t, d) => t.connected === false || d?.available === false;
// What it is doing, as a tone and a word: amber heats, blue cools.
const MODES = { heat: 'Heat', cool: 'Cool', auto: 'Auto', dry: 'Dry', fan_only: 'Fan' };
export function doing(t, d) {
	const a = d?.attributes ?? {};
	if (offline(t, d)) return ['bad', 'Offline'];
	if (a.hvac_action === 'heating') return ['on', 'Heating'];
	if (a.hvac_action === 'cooling') return ['info', 'Cooling'];
	if (a.hvac_mode === 'off') return ['off', 'Off'];
	if (a.hvac_action === 'idle') return ['off', 'Idle'];
	return ['off', MODES[a.hvac_mode] ?? 'Idle'];
}
/** What needs a look on one thermostat: homeCore's alert on it, else the plugin's own word. */
export const noteOf = (alerts, t) =>
	alerts.find((a) => a.device_id === t.device_id)?.reason ??
	(t.connected === false ? 'Offline' : t.described === false ? 'Read-only for now' : '');

/**
 * One row per thermostat: the ones the plugin's status lists, each with its
 * homeCore device, then any device homeCore still holds that the status
 * doesn't name (signed out, or not read yet).
 */
export function thermostatRows(status, devices, label) {
	const listed = (status?.thermostats ?? []).map((t) => ({ t, d: devices.find((d) => d.device_id === t.device_id) }));
	const seen = new Set(listed.map((r) => r.t.device_id));
	const rest = devices
		.filter((d) => !seen.has(d.device_id))
		.map((d) => ({ t: { device_id: d.device_id, name: label(d), model: d.model ?? d.attributes?.model ?? null }, d }));
	return [...listed, ...rest];
}

/**
 * How much of a sign-in is left, 0 to 1, from when it was made and when it
 * ends; null when either isn't known.
 */
export function signInLife(linkedAt, relinkDue, now) {
	const from = Date.parse(linkedAt ?? '');
	const to = Date.parse(relinkDue ?? '');
	if (!Number.isFinite(from) || !Number.isFinite(to) || to <= from) return null;
	return Math.min(1, Math.max(0, (to - now) / (to - from)));
}

/** "5 minutes ago", from an ISO time. */
export function ago(iso, now) {
	const at = Date.parse(iso ?? '');
	if (!Number.isFinite(at)) return '';
	const s = Math.max(0, Math.round((now - at) / 1000));
	if (s < 90) return 'Just now';
	const m = Math.round(s / 60);
	if (m < 90) return `${m} minutes ago`;
	const h = Math.round(m / 60);
	if (h < 36) return `${h} hours ago`;
	return `${Math.round(h / 24)} days ago`;
}
