// What hc-weather's two screens (Overview and Devices) both need: the app's
// shared parts, the plugin's places joined to their devices, and a few words.
import { LABELS } from './sky.js';

/** The app's shared parts (hc-panel, hc-btn, hc-notice and the rest) in a screen's shadow root. */
export function adopt(el, hc) {
	const root = el?.shadowRoot;
	const sheet = hc?.theme?.sheet;
	if (root && sheet && !root.adoptedStyleSheets.includes(sheet))
		root.adoptedStyleSheets = [sheet, ...root.adoptedStyleSheets];
}

/** The plugin's places: `{ok: true, places}` or `{ok: false, error}`. */
export async function readPlaces(hc) {
	const r = await hc.query('status', {});
	if (!r.ok) return { ok: false, error: r.error || 'it gave no reason' };
	return { ok: true, places: r.data.places ?? [] };
}

/** The four things read for a place, in the order they are shown. */
export const SOURCES = [
	['now', 'The weather now'],
	['forecast', 'Forecast'],
	['air', 'Air quality'],
	['warnings', 'Warnings']
];

/** How many of a place's four readings can't be read. */
export const failingAt = (p) => Object.keys(p?.failing ?? {}).length;

/** The sky in words: "Partly cloudy". */
export function skyName(d) {
	const v = d?.attributes?.condition;
	return typeof v === 'string' ? (LABELS[v] ?? v.replace(/_/g, ' ')) : '';
}

/** A temperature in whole degrees, as the app's Weather card shows it: "56°F". */
export function degText(hc, v) {
	if (typeof v !== 'number' || !Number.isFinite(v)) return '';
	const r = hc?.units ? hc.units.show(v, '°C') : { value: v, unit: '°C' };
	return `${Math.round(r.value)}${r.unit}`;
}

/** "5 min ago", from an ISO time; "Not yet" without one. */
export function agoText(iso, now) {
	const t = Date.parse(iso ?? '');
	if (!Number.isFinite(t)) return 'Not yet';
	const s = Math.max(0, Math.round((now - t) / 1000));
	if (s < 60) return 'Just now';
	if (s < 3600) return `${Math.round(s / 60)} min ago`;
	return `${Math.round(s / 3600)} h ago`;
}
