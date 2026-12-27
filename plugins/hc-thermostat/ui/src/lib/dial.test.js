import { describe, expect, it } from 'vitest';
import { arcPath, at, dayLine, pointAt, runBars, runsOf, scaleOf, split, thin } from './dial.js';

describe('the dial', () => {
	it('keeps a room scale and stretches for what is outside it', () => {
		expect(scaleOf([20, 22])).toEqual({ lo: 10, hi: 30 });
		expect(scaleOf([0.5, 7.8])).toEqual({ lo: -5, hi: 30 });
		expect(scaleOf([35.2, undefined, null])).toEqual({ lo: 10, hi: 41 });
		expect(scaleOf([])).toEqual({ lo: 10, hi: 30 });
	});
	it('places a value on the scale, held at its ends', () => {
		const s = { lo: 10, hi: 30 };
		expect(at(20, s)).toBe(0.5);
		expect(at(5, s)).toBe(0);
		expect(at(99, s)).toBe(1);
		expect(at(undefined, s)).toBeNull();
		expect(at('20', s)).toBeNull();
	});
	it('starts lower left, tops out in the middle, ends lower right', () => {
		const a = pointAt(0);
		const m = pointAt(0.5);
		const b = pointAt(1);
		expect(a.x).toBeLessThan(60);
		expect(a.y).toBeGreaterThan(60);
		expect(m).toEqual({ x: 60, y: 12 });
		expect(b.x).toBeGreaterThan(60);
		expect(b.y).toBe(a.y);
	});
	it('draws an arc either way round and nothing for no distance', () => {
		expect(arcPath(0.2, 0.6)).toBe(arcPath(0.6, 0.2));
		expect(arcPath(0, 1)).toMatch(/ 0 1 1 /); // the long way
		expect(arcPath(0.4, 0.5)).toMatch(/ 0 0 1 /);
		expect(arcPath(0.5, 0.5)).toBe('');
		expect(arcPath(null, 0.5)).toBe('');
	});
	it('splits a reading into number and unit', () => {
		expect(split('70.5°F')).toEqual({ n: '70.5', unit: '°F' });
		expect(split('-3°')).toEqual({ n: '-3', unit: '°' });
		expect(split('No reading')).toEqual({ n: 'No reading', unit: '' });
	});
});

describe('the day line', () => {
	const from = Date.parse('2026-01-01T00:00:00Z');
	const to = from + 86400000;
	const iso = (h) => new Date(from + h * 3600000).toISOString();
	it('draws history rows across the box and reports the range', () => {
		const d = dayLine(
			[
				{ at: iso(0), value: 20 },
				{ at: iso(12), value: 22 },
				{ at: to, v: 21 }
			],
			{ from, to, width: 300, height: 56 }
		);
		expect(d.line.startsWith('M0,')).toBe(true);
		expect(d.line).toContain('L150,');
		expect(d.line).toContain('L300,');
		expect(d.low).toBe(20);
		expect(d.high).toBe(22);
		expect(d.area.endsWith('Z')).toBe(true);
	});
	it('leaves out what is outside the day or not a number', () => {
		const d = dayLine([{ at: iso(-5), value: 3 }, { at: iso(1), value: 'x' }, { at: iso(2), value: 20 }], { from, to });
		expect(d.count).toBe(1);
		expect(d.line).toBe('');
	});
	it('places the target only when it is in the picture', () => {
		const rows = [{ at: iso(1), value: 20 }, { at: iso(2), value: 22 }];
		expect(dayLine(rows, { from, to, target: 21 }).targetY).toBeGreaterThan(0);
		expect(dayLine(rows, { from, to, target: 5 }).targetY).toBeNull();
	});
	it('keeps a steady room flat', () => {
		const d = dayLine([{ at: iso(1), value: 20 }, { at: iso(2), value: 20.1 }], { from, to, height: 56 });
		const ys = [...d.line.matchAll(/,([\d.]+)/g)].map((m) => +m[1]);
		expect(Math.abs(ys[0] - ys[1])).toBeLessThan(8);
	});
	it('thins a reading a minute to a line, keeping its ends', () => {
		const pts = Array.from({ length: 1440 }, (_, i) => ({ t: from + i * 60000, v: i % 2 ? 21 : 19 }));
		const out = thin(pts, from, to, 100);
		expect(out.length).toBeLessThanOrEqual(100);
		expect(out[0]).toEqual(pts[0]);
		expect(out.at(-1)).toEqual(pts.at(-1));
		expect(out[50].v).toBeCloseTo(20, 0);
		expect(thin(pts.slice(0, 5), from, to, 100)).toHaveLength(5);
		const d = dayLine(pts.map((p) => ({ at: p.t, v: p.v })), { from, to, width: 300 });
		expect(d.low).toBe(19);
		expect(d.high).toBe(21);
		expect(d.line.split('L').length).toBeLessThanOrEqual(120);
	});
	it('finds when it ran', () => {
		const rows = [
			{ at: iso(2), value: 'heating' },
			{ at: iso(3), value: 'idle' },
			{ at: iso(20), value: 'heating' }
		];
		const runs = runsOf(rows, (v) => v === 'heating', from, to);
		expect(runs).toEqual([
			{ from: from + 2 * 3600000, to: from + 3 * 3600000 },
			{ from: from + 20 * 3600000, to }
		]);
		expect(runBars(runs, from, to, 240)).toEqual([
			{ x: 20, w: 10 },
			{ x: 200, w: 40 }
		]);
	});
	it('shades nothing before a first "off", and the whole day only when told', () => {
		expect(runsOf([{ at: iso(4), value: false }], (v) => v === true, from, to)).toEqual([]);
		expect(runsOf([], (v) => v === true, from, to, true)).toEqual([{ from, to }]);
		expect(runsOf([], (v) => v === true, from, to)).toEqual([]);
	});
});
