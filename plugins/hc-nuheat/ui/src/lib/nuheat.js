// What hc-nuheat's two screens (Overview and Devices) both need: the app's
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

export const show = (hc, v) => (hc?.units ? hc.units.show(v, '°C').text : `${Math.round(v * 10) / 10}°C`);
export const tempOf = (hc, d) => (typeof d?.attributes?.temperature === 'number' ? show(hc, d.attributes.temperature) : '');
/** The number it is set to, in °C, for sorting. */
export const targetC = (d) => (typeof d?.attributes?.setpoint === 'number' ? d.attributes.setpoint : undefined);
export const targetOf = (hc, d) => (targetC(d) === undefined ? '' : show(hc, targetC(d)));
export const offline = (t, d) => d?.available === false;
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
/**
 * Whether it follows its schedule or holds, in words: `time` turns a moment
 * (ms) into the clock time the person reads.
 */
export function scheduleOf(d, time) {
	const a = d?.attributes ?? {};
	if (a.hvac_mode === 'off') return '';
	if (a.schedule_mode === 'auto') return 'Following its schedule';
	if (a.schedule_mode === 'permanent_hold') return 'Holding until someone changes it';
	if (a.schedule_mode === 'hold') {
		const until = Date.parse(a.hold_until ?? '');
		return Number.isFinite(until) ? `Holding until ${time(until)}` : 'Holding until its next scheduled change';
	}
	return '';
}
/** What needs a look on one thermostat: homeCore's alert on it, else the fault NuHeat reports. */
export const noteOf = (alerts, t) => alerts.find((a) => a.device_id === t.device_id)?.reason ?? t.fault ?? '';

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
		.map((d) => ({ t: { device_id: d.device_id, name: label(d), serial: d.attributes?.serial_number ?? null, fault: null }, d }));
	return [...listed, ...rest];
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
