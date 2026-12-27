// The thermostat dial and its day line, as arithmetic: apart from the drawing
// so it can be tested. hc-thermostat, hc-nuheat and hc-mysa each carry the
// same copy of this file, Dial.svelte and Tile.svelte (a plugin's screens
// can't import from another's): change all three together.

/** The dial opens at the bottom: its arc runs 270° clockwise from lower left. */
export const SWEEP = 270;
const START = 135;

const num = (v) => (typeof v === 'number' && Number.isFinite(v) ? v : undefined);
const round = (v) => Math.round(v * 10) / 10;

/**
 * The dial's range in °C: 10 to 30 for a room, stretched to hold every value
 * given (a floor at 35, a garage kept at 1) with 5° to spare, so nothing sits
 * at the very end of the arc.
 */
export function scaleOf(values, lo = 10, hi = 30) {
	const vs = (values ?? []).map(num).filter((v) => v !== undefined);
	if (!vs.length) return { lo, hi };
	return { lo: Math.min(lo, Math.floor(Math.min(...vs) - 5)), hi: Math.max(hi, Math.ceil(Math.max(...vs) + 5)) };
}

/** Where a value sits on the scale, 0 to 1; null without a value. */
export function at(v, scale) {
	const n = num(v);
	if (n === undefined || !(scale.hi > scale.lo)) return null;
	return Math.min(1, Math.max(0, (n - scale.lo) / (scale.hi - scale.lo)));
}

/** The point at `frac` (0 to 1) along the arc of radius `r` around `c`,`c`. */
export function pointAt(frac, r = 48, c = 60) {
	const a = ((START + SWEEP * frac) * Math.PI) / 180;
	return { x: round(c + r * Math.cos(a)), y: round(c + r * Math.sin(a)) };
}

/** An SVG path along the arc between two places on it (either order); '' when there is nothing to draw. */
export function arcPath(from, to, r = 48, c = 60) {
	if (from == null || to == null) return '';
	const a = Math.min(from, to);
	const b = Math.max(from, to);
	if (b - a < 0.002) return '';
	const p = pointAt(a, r, c);
	const q = pointAt(b, r, c);
	return `M${p.x} ${p.y}A${r} ${r} 0 ${(b - a) * SWEEP > 180 ? 1 : 0} 1 ${q.x} ${q.y}`;
}

/** "70.5°F" as its number and its unit, for a figure drawn large with a small unit. */
export function split(text) {
	const m = /^\s*(-?[\d.,]+)\s*(.*)$/.exec(String(text ?? ''));
	return m ? { n: m[1], unit: m[2] } : { n: String(text ?? ''), unit: '' };
}

/**
 * No more than `most` points across `from`…`to`: each slice of time becomes
 * the mean of its readings, at their mean time. A reading a minute would
 * otherwise draw as fuzz, not as a line. The first and last stay as they are.
 */
export function thin(pts, from, to, most = 120) {
	if (pts.length <= most) return pts;
	const step = Math.max(1, to - from) / most;
	const out = [];
	let slot = -1;
	let n = 0;
	for (const p of pts) {
		const s = Math.min(most - 1, Math.floor((p.t - from) / step));
		if (s !== slot) {
			out.push({ t: p.t, v: p.v });
			slot = s;
			n = 1;
		} else {
			const last = out.at(-1);
			last.t = (last.t * n + p.t) / (n + 1);
			last.v = (last.v * n + p.v) / (n + 1);
			n++;
		}
	}
	out[0] = { ...pts[0] };
	out[out.length - 1] = { ...pts.at(-1) };
	return out;
}

/**
 * A day of readings as a line: `rows` are history rows (`{at, value}`, oldest
 * first) or points (`{at: ms, v}`), drawn from `from` to `to` (ms) in a
 * `width` by `height` box. Gives the line, the area under it, the lowest and
 * highest reading (°C), and where `target` falls if it is inside the picture.
 */
export function dayLine(rows, { from, to, width = 300, height = 56, target } = {}) {
	const pts = (rows ?? [])
		.map((p) => ({ t: typeof p.at === 'number' ? p.at : Date.parse(p.at), v: num(p.v ?? p.value) }))
		.filter((p) => Number.isFinite(p.t) && p.v !== undefined && p.t >= from && p.t <= to)
		.sort((a, b) => a.t - b.t);
	if (pts.length < 2) return { line: '', area: '', low: pts[0]?.v, high: pts[0]?.v, targetY: null, count: pts.length };
	const low = Math.min(...pts.map((p) => p.v));
	const high = Math.max(...pts.map((p) => p.v));
	const drawn = thin(pts, from, to, Math.max(24, Math.round(width / 2.5)));
	// At least a degree from top to bottom, so a steady room is a flat line and not noise.
	const pad = Math.max(0.5 - (high - low) / 2, (high - low) * 0.12);
	const min = low - pad;
	const max = high + pad;
	const x = (t) => round(((t - from) / Math.max(1, to - from)) * width);
	const y = (v) => round(height - 3 - ((v - min) / (max - min)) * (height - 6));
	const line = `M${drawn.map((p) => `${x(p.t)},${y(p.v)}`).join('L')}`;
	const area = `${line}L${x(drawn.at(-1).t)},${height}L${x(drawn[0].t)},${height}Z`;
	const t = num(target);
	return { line, area, low, high, targetY: t !== undefined && t >= min && t <= max ? y(t) : null, count: pts.length };
}

/**
 * The stretches it was running, from the history of the attribute that says
 * so (`isOn(value)`), clipped to `from`…`to` (ms). What it was before its
 * first row isn't known, so nothing is shaded before one; with no rows at
 * all, `onNow` says whether the whole stretch counts.
 */
export function runsOf(rows, isOn, from, to, onNow = false) {
	const pts = (rows ?? [])
		.map((r) => ({ t: Date.parse(r.at), on: !!isOn(r.value) }))
		.filter((p) => Number.isFinite(p.t) && p.t <= to)
		.sort((a, b) => a.t - b.t);
	if (!pts.length) return onNow ? [{ from, to }] : [];
	const out = [];
	let since = null;
	for (const p of pts) {
		if (p.on && since === null) since = Math.max(p.t, from);
		else if (!p.on && since !== null) {
			if (p.t > from) out.push({ from: since, to: p.t });
			since = null;
		}
	}
	if (since !== null) out.push({ from: since, to });
	return out.filter((r) => r.to > r.from);
}

/** Runs as rectangles' x and width in a `width` wide box. */
export function runBars(runs, from, to, width = 300) {
	const x = (t) => ((t - from) / Math.max(1, to - from)) * width;
	return runs.map((r) => ({ x: round(x(r.from)), w: Math.max(1.5, round(x(r.to) - x(r.from))) }));
}
