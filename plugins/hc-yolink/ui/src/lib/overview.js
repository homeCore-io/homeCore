// What the Overview draws, worked out from plain values: a sensor's line over
// the last day, how long a door has been the way it is, each battery and each
// device's signal as one mark in a strip. Pure, so it is tested without a page.

import { batteryLow, isDoor, isLeak, isLock, isRelay, isTemp, isVibration, num, quarters, reporting } from './yolink.js';

const round1 = (v) => Math.round(v * 10) / 10;

/**
 * A reading's past as a line in a `width` by `height` box:
 * `{ line, fill, lo, hi, count }`. Many readings are thinned to at most
 * `most` (the mean of each stretch of time), so a sensor that reports every
 * minute draws as lightly as one that reports hourly. Fewer than two
 * readings draw nothing.
 */
export function spark(points, width = 240, height = 48, most = 96) {
	let list = (points ?? []).map((p) => ({ t: Date.parse(p.at), v: num(p.value) })).filter((p) => Number.isFinite(p.t) && p.v !== undefined);
	list.sort((a, b) => a.t - b.t);
	if (list.length < 2) return { line: '', fill: '', lo: list[0]?.v, hi: list[0]?.v, count: list.length };
	const lo = Math.min(...list.map((p) => p.v));
	const hi = Math.max(...list.map((p) => p.v));
	const t0 = list[0].t;
	const span = list.at(-1).t - t0 || 1;
	if (list.length > most) {
		const buckets = new Map();
		for (const p of list) {
			const i = Math.min(most - 1, Math.floor(((p.t - t0) / span) * most));
			const b = buckets.get(i) ?? { t: 0, v: 0, n: 0 };
			b.t += p.t;
			b.v += p.v;
			b.n++;
			buckets.set(i, b);
		}
		const last = list.at(-1);
		list = [...buckets.values()].map((b) => ({ t: b.t / b.n, v: b.v / b.n }));
		// The line ends on the reading shown beside it, not on a mean.
		list.push(last);
	}
	const range = hi - lo;
	const y = (v) => (range ? height - 3 - ((v - lo) / range) * (height - 6) : height / 2);
	const pts = list.map((p) => `${round1(((p.t - t0) / span) * width)},${round1(y(p.v))}`);
	const line = `M${pts.join('L')}`;
	return { line, fill: `${line}L${width},${height}L0,${height}Z`, lo, hi, count: list.length };
}

/**
 * When a true/false reading last became what it is now: the start of the
 * newest run of `current` in its history (oldest first). '' when the history
 * doesn't say (empty, or its newest value isn't the current one).
 */
export function sinceOf(points, current) {
	const list = (points ?? []).filter((p) => typeof p?.value === 'boolean' && p.at);
	if (!list.length || list.at(-1).value !== current) return '';
	let at = list.at(-1).at;
	for (let i = list.length - 2; i >= 0 && list[i].value === current; i--) at = list[i].at;
	return at;
}

/** "for a moment", "for 8 min", "for 3 h", "for 6 d"; '' when it isn't known. */
export function forWords(iso, now = Date.now()) {
	const t = Date.parse(iso ?? '');
	if (!Number.isFinite(t)) return '';
	const s = Math.max(0, (now - t) / 1000);
	if (s < 60) return 'for a moment';
	if (s < 3600) return `for ${Math.round(s / 60)} min`;
	if (s < 86400) return `for ${Math.round(s / 3600)} h`;
	return `for ${Math.round(s / 86400)} d`;
}

/**
 * Every battery as one cell, lowest first: `{ id, name, quarters, tone }`,
 * tone `bad` where homeCore says it is low, `warn` at half or less.
 */
export function batteryCells(devices, alerts, label = (d) => d.name) {
	return devices
		.filter((d) => quarters(d) !== undefined)
		.map((d) => {
			const q = quarters(d);
			return { id: d.device_id, name: label(d), quarters: q, tone: batteryLow(d, alerts) ? 'bad' : q <= 2 ? 'warn' : 'good' };
		})
		.sort((a, b) => a.quarters - b.quarters || (b.tone === 'bad') - (a.tone === 'bad') || a.name.localeCompare(b.name));
}

/** A LoRa signal in dBm as a share of a full bar: -120 is nothing, -60 all of it. */
export function rssiShare(dbm) {
	const v = num(dbm);
	if (v === undefined) return null;
	return Math.max(0.04, Math.min(1, (v + 120) / 60));
}

/**
 * Every measured signal as one bar, weakest first: `{ id, name, rssi, share,
 * tone }` from the plugin's `status` rows. A device with nothing measured is
 * left out (and counted by the caller).
 */
export function signalBars(status, nameOf = (row) => row.name) {
	return (status?.devices ?? [])
		.filter((x) => rssiShare(x.rssi) !== null)
		.map((x) => ({ id: x.device_id, name: nameOf(x), rssi: x.rssi, share: rssiShare(x.rssi), tone: x.signal === 'poor' ? 'bad' : x.signal === 'fair' ? 'warn' : 'good' }))
		.sort((a, b) => a.share - b.share || a.name.localeCompare(b.name));
}

/** The kinds on the hub and how many of each, for the bar: `[{ kind, label, count }]`, none left out but the empty. */
export function kinds(devices) {
	const of = [
		['doors', 'door', isDoor],
		['water', 'leak sensor', (d) => isLeak(d) && !isLock(d)],
		['climate', 'climate', isTemp],
		['locks', 'lock', isLock],
		['plugs', 'plug', isRelay],
		['other', 'other', (d) => isVibration(d)]
	];
	const out = of.map(([kind, label]) => ({ kind, label, count: 0 }));
	for (const d of devices) {
		// Each device counts once, as the first kind it is.
		let i = of.findIndex(([, , is]) => is(d));
		if (i < 0) i = of.length - 1;
		out[i].count++;
	}
	return out.filter((k) => k.count > 0);
}

/** How many of `devices` are reporting. */
export const reportingCount = (devices) => devices.filter(reporting).length;
