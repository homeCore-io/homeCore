// What the Weather page (Weather.svelte) works out from a place's readings:
// pure, so it can be read and tested apart from the drawing.

const num = (v) => (typeof v === 'number' && Number.isFinite(v) ? v : undefined);

/** Where the wind comes from, in words: 334 → "northwest". */
export function compassWord(deg) {
	const d = num(deg);
	if (d === undefined) return '';
	const names = ['north', 'northeast', 'east', 'southeast', 'south', 'southwest', 'west', 'northwest'];
	return names[Math.round((((d % 360) + 360) % 360) / 45) % 8];
}

/** The UV index in the WHO's words. */
export function uvWord(v) {
	const n = num(v);
	if (n === undefined) return '';
	if (n < 3) return 'Low';
	if (n < 6) return 'Moderate';
	if (n < 8) return 'High';
	if (n < 11) return 'Very high';
	return 'Extreme';
}

/** How far along a scale a value is, 0 to 100, for a marker's place. */
export const along = (v, max) => {
	const n = num(v);
	return n === undefined ? 0 : Math.max(0, Math.min(100, (n / max) * 100));
};

/**
 * The next 24 hours as a chart: each hour's place on a 0–100 height (the
 * warmest near the top, the coldest near the bottom), and the line through
 * them as SVG points on a 0–100 by 0–100 box.
 */
export function hoursChart(hours) {
	const list = (Array.isArray(hours) ? hours : []).slice(0, 24);
	const temps = list.map((h) => num(h?.temperature)).filter((t) => t !== undefined);
	if (temps.length < 2) return { hours: [], line: '', area: '', lo: undefined, hi: undefined };
	const lo = Math.min(...temps);
	const hi = Math.max(...temps);
	const span = Math.max(1, hi - lo);
	const step = 100 / list.length;
	const pts = [];
	const out = list.map((h, i) => {
		const t = num(h?.temperature);
		const y = t === undefined ? undefined : 88 - ((t - lo) / span) * 70;
		if (y !== undefined) pts.push([step * (i + 0.5), y]);
		return {
			time: h?.time,
			temperature: t,
			y,
			condition: h?.condition,
			chance: num(h?.precipitation_probability) ?? 0,
			mm: num(h?.precipitation_mm) ?? 0,
			gust: num(h?.wind_gust)
		};
	});
	const line = pts.map(([x, y]) => `${x.toFixed(2)},${y.toFixed(2)}`).join(' ');
	const area = pts.length ? `0,100 0,${pts[0][1].toFixed(2)} ${line} 100,${pts.at(-1)[1].toFixed(2)} 100,100` : '';
	return { hours: out, line, area, lo, hi };
}

/**
 * Seven days as range bars: each day's low and high placed on the week's
 * own span, as a bar's start and width in percent.
 */
export function daysChart(days) {
	const list = (Array.isArray(days) ? days : []).slice(0, 7);
	const lows = list.map((d) => num(d?.low)).filter((t) => t !== undefined);
	const highs = list.map((d) => num(d?.high)).filter((t) => t !== undefined);
	if (!lows.length || !highs.length) return [];
	const lo = Math.min(...lows);
	const span = Math.max(1, Math.max(...highs) - lo);
	return list.map((d) => {
		const l = num(d?.low);
		const h = num(d?.high);
		const from = l === undefined ? 0 : ((l - lo) / span) * 100;
		const to = h === undefined ? 100 : ((h - lo) / span) * 100;
		return {
			time: d?.time,
			low: l,
			high: h,
			condition: d?.condition,
			chance: num(d?.precipitation_probability) ?? 0,
			mm: num(d?.precipitation_mm) ?? 0,
			snow: num(d?.snowfall_mm) ?? 0,
			from,
			width: Math.max(6, to - from)
		};
	});
}

/**
 * A line through past readings (`[{at, value}]`, oldest first) as SVG points
 * on a 0–100 by 0–100 box, and which way it has gone in the last three
 * hours: "Rising", "Falling" or "Steady" (within `steady`).
 */
export function trend(history, steady = 1) {
	const list = (Array.isArray(history) ? history : [])
		.map((h) => ({ t: Date.parse(h?.at ?? ''), v: num(h?.value) }))
		.filter((h) => Number.isFinite(h.t) && h.v !== undefined);
	if (list.length < 2) return { line: '', word: '' };
	const t0 = list[0].t;
	const dt = Math.max(1, list.at(-1).t - t0);
	const lo = Math.min(...list.map((h) => h.v));
	const span = Math.max(steady * 2, Math.max(...list.map((h) => h.v)) - lo);
	const line = list
		.map((h) => `${(((h.t - t0) / dt) * 100).toFixed(2)},${(90 - ((h.v - lo) / span) * 80).toFixed(2)}`)
		.join(' ');
	const last = list.at(-1);
	const before = list.findLast((h) => h.t <= last.t - 3 * 3600_000) ?? list[0];
	const change = last.v - before.v;
	return { line, word: change > steady ? 'Rising' : change < -steady ? 'Falling' : 'Steady' };
}

/**
 * Where the sun is on its way across today, 0 at sunrise to 1 at sunset
 * (clamped), and how long the day is: "8 h 46 min".
 */
export function sunPath(sunrise, sunset, now) {
	const up = Date.parse(sunrise ?? '');
	const down = Date.parse(sunset ?? '');
	if (!Number.isFinite(up) || !Number.isFinite(down) || down <= up) return undefined;
	const mins = Math.round((down - up) / 60_000);
	return {
		at: Math.max(0, Math.min(1, (now - up) / (down - up))),
		up: now >= up && now <= down,
		length: `${Math.floor(mins / 60)} h ${mins % 60} min`
	};
}

/** A frame's age against now, for the map's time strip: "Now", "20 min ago", "1 h 40 min ago". */
export function frameAge(iso, now) {
	const t = Date.parse(iso ?? '');
	if (!Number.isFinite(t)) return '';
	const mins = Math.max(0, Math.round((now - t) / 60_000));
	if (mins < 8) return 'Now';
	if (mins < 60) return `${mins} min ago`;
	return mins % 60 ? `${Math.floor(mins / 60)} h ${mins % 60} min ago` : `${mins / 60} h ago`;
}
