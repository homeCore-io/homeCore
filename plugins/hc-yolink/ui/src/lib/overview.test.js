import { describe, expect, it } from 'vitest';
import { batteryCells, forWords, kinds, rssiShare, signalBars, sinceOf, spark } from './overview.js';

const at = (h, m = 0) => `2026-12-27T${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}:00Z`;

describe('a sensor’s line', () => {
	it('draws low readings low and high ones high', () => {
		const s = spark([{ at: at(0), value: 1 }, { at: at(1), value: 3 }, { at: at(2), value: 1 }], 100, 20);
		expect(s.line).toBe('M0,17L50,3L100,17');
		expect(s.fill).toBe('M0,17L50,3L100,17L100,20L0,20Z');
		expect([s.lo, s.hi]).toEqual([1, 3]);
	});
	it('draws nothing from one reading, and a flat line from equal ones', () => {
		expect(spark([{ at: at(0), value: 4 }])).toMatchObject({ line: '', lo: 4, hi: 4 });
		expect(spark([]).line).toBe('');
		expect(spark([{ at: at(0), value: 5 }, { at: at(1), value: 5 }], 100, 20).line).toBe('M0,10L100,10');
	});
	it('thins many readings but keeps the range and the last one', () => {
		const many = Array.from({ length: 600 }, (_, i) => ({ at: new Date(Date.UTC(2026, 11, 27) + i * 60000).toISOString(), value: i === 300 ? 50 : i % 7 }));
		const s = spark(many, 240, 48, 60);
		expect(s.count).toBeLessThanOrEqual(61);
		expect([s.lo, s.hi]).toEqual([0, 50]);
		expect(s.line.endsWith(`240,${48 - 3 - ((599 % 7) / 50) * 42}`.replace(/(\.\d)\d+$/, '$1'))).toBe(true);
	});
	it('sorts readings given newest first, and skips what is not a number', () => {
		const s = spark([{ at: at(2), value: 1 }, { at: at(1), value: 'x' }, { at: at(0), value: '3' }], 100, 20);
		expect(s.line).toBe('M0,3L100,17');
	});
});

describe('how long it has been this way', () => {
	it('finds the start of the newest run', () => {
		const p = [{ at: at(1), value: true }, { at: at(2), value: false }, { at: at(3), value: false }, { at: at(4), value: true }, { at: at(5), value: true }];
		expect(sinceOf(p, true)).toBe(at(4));
		expect(sinceOf(p.slice(0, 3), false)).toBe(at(2));
	});
	it('says nothing when the history does not', () => {
		expect(sinceOf([], true)).toBe('');
		expect(sinceOf(null, false)).toBe('');
		expect(sinceOf([{ at: at(1), value: true }], false)).toBe('');
	});
	it('says it in words', () => {
		const now = Date.parse(at(12));
		expect(forWords('2026-12-27T11:59:30Z', now)).toBe('for a moment');
		expect(forWords(at(11, 52), now)).toBe('for 8 min');
		expect(forWords(at(9), now)).toBe('for 3 h');
		expect(forWords('2026-12-21T12:00:00Z', now)).toBe('for 6 d');
		expect(forWords('', now)).toBe('');
	});
});

describe('the strips', () => {
	const dev = (id, name, battery_pct, extra = {}) => ({ device_id: id, name, device_type: 'contact_sensor', available: true, attributes: { battery_pct, ...extra } });
	it('lines batteries up lowest first, low ones as homeCore says', () => {
		const devices = [dev('a', 'A', 100), dev('b', 'B', 25), dev('c', 'C', 50), { device_id: 'p', name: 'Plug', attributes: {} }];
		const cells = batteryCells(devices, [{ device_id: 'b', kind: 'low_battery' }]);
		expect(cells.map((c) => [c.id, c.quarters, c.tone])).toEqual([
			['b', 1, 'bad'],
			['c', 2, 'warn'],
			['a', 4, 'good']
		]);
		// Without homeCore's alerts, YoLink's own "1 of 4" is low.
		expect(batteryCells(devices, undefined)[0].tone).toBe('bad');
	});
	it('lines signals up weakest first and leaves the unmeasured out', () => {
		const status = { devices: [{ device_id: 'a', name: 'A', rssi: -70, signal: 'good' }, { device_id: 'b', name: 'B', rssi: -110, signal: 'poor' }, { device_id: 'c', name: 'C', rssi: null, signal: 'unknown' }, { device_id: 'd', name: 'D', rssi: -98, signal: 'fair' }] };
		expect(signalBars(status).map((x) => [x.id, x.tone])).toEqual([
			['b', 'bad'],
			['d', 'warn'],
			['a', 'good']
		]);
		expect(signalBars(null)).toEqual([]);
		expect(rssiShare(-60)).toBe(1);
		expect(rssiShare(-90)).toBe(0.5);
		expect(rssiShare(-130)).toBe(0.04);
		expect(rssiShare(undefined)).toBe(null);
	});
	it('counts each device once, by kind', () => {
		const t = (device_type, attributes = {}) => ({ device_id: device_type, name: device_type, device_type, attributes });
		expect(kinds([t('contact_sensor'), t('contact_sensor'), t('water_sensor'), t('lock', { locked: true, open: false }), t('switch'), t('vibration_sensor'), t('siren')])).toEqual([
			{ kind: 'doors', label: 'door', count: 2 },
			{ kind: 'water', label: 'leak sensor', count: 1 },
			{ kind: 'locks', label: 'lock', count: 1 },
			{ kind: 'plugs', label: 'plug', count: 1 },
			{ kind: 'other', label: 'other', count: 2 }
		]);
	});
});
