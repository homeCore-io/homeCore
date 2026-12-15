import { describe, expect, it } from 'vitest';
import { batteryLow, colourName, configuredBridge, refreshProblem, runStreaming, stepScenes, wheelKey } from './hue.js';

describe('a streaming action', () => {
	const streaming = (end, events = []) => ({
		stream(action, params, onEvent) {
			for (const e of events) onEvent(e);
			return { requestId: 'r1', cancel() {}, done: Promise.resolve(end) };
		}
	});

	it('ends in an error the page can show', async () => {
		const r = await runStreaming(streaming({ stage: 'error', message: 'no such bridge' }), 'unpair_bridge', { bridge_id: 'x' });
		expect(r).toMatchObject({ ok: false, error: 'no such bridge' });
	});

	it('says which bridges a refresh could not read', async () => {
		const r = await runStreaming(
			streaming({ stage: 'complete', data: { bridges: 2, ok: 1, failed: 1 } }, [
				{ stage: 'item', data: { bridge_id: 'b1', name: 'Upstairs', status: 'refreshing' } },
				{ stage: 'item', data: { bridge_id: 'b1', name: 'Upstairs', status: 'error', error: 'timed out' } },
				{ stage: 'item', data: { bridge_id: 'b2', name: 'Down', status: 'ok' } }
			]),
			'refresh_devices'
		);
		expect(r.ok).toBe(true);
		expect(refreshProblem(r)).toBe('Upstairs: timed out');
		expect(refreshProblem({ ok: true, data: { failed: 0 }, items: [] })).toBe('');
	});

	it('falls back to host.action on an older app', async () => {
		const r = await runStreaming({ action: async () => ({ ok: false, error: 'nope' }) }, 'refresh_devices');
		expect(r).toMatchObject({ ok: false, error: 'nope' });
	});
});

describe('a low battery', () => {
	const sensor = (pct) => ({ device_id: 'hue.b1_m1', attributes: { battery_pct: pct } });

	it('is what homeCore’s alerts say', () => {
		const alerts = [{ device_id: 'hue.b1_m1', kind: 'low_battery' }];
		expect(batteryLow(sensor(18), alerts)).toBe(true);
		// Not in Alerts (above the line, or ignored): not low here either.
		expect(batteryLow(sensor(5), [])).toBe(false);
		expect(batteryLow(sensor(5), [{ device_id: 'hue.b1_m1', kind: 'offline' }])).toBe(false);
	});

	it('is homeCore’s own line on an app without alerts', () => {
		expect(batteryLow(sensor(20), undefined)).toBe(true);
		expect(batteryLow(sensor(21), undefined)).toBe(false);
		expect(batteryLow(undefined, undefined)).toBe(false);
	});
});

describe('the scenes a step offers', () => {
	const scene = (id, attrs) => ({ device_id: id, attributes: attrs });
	const relax = scene('s1', { lights: [{ device_id: 'lamp' }, { device_id: 'desk' }] });
	const read = scene('s2', { lights: [{ device_id: 'desk' }] });
	const natural = scene('s3', { smart: true });
	const all = [relax, read, natural];

	it('gives a light only the scenes that set it, never a smart one', () => {
		expect(stepScenes(all, 'light', 'lamp')).toEqual([relax]);
	});
	it('gives a room every plain scene, never a smart one', () => {
		expect(stepScenes(all, 'group', 'room')).toEqual([relax, read]);
	});
});

describe('the colour wheel by keyboard', () => {
	it('turns the hue with ←/→, round the circle', () => {
		expect(wheelKey({ h: 0, s: 0.5 }, 'ArrowRight')).toEqual({ h: 5, s: 0.5 });
		expect(wheelKey({ h: 0, s: 0.5 }, 'ArrowLeft')).toEqual({ h: 355, s: 0.5 });
		expect(wheelKey({ h: 350, s: 0.5 }, 'ArrowRight', true)).toEqual({ h: 20, s: 0.5 });
	});

	it('moves the saturation with ↑/↓, within 0 and 1', () => {
		expect(wheelKey({ h: 90, s: 0.5 }, 'ArrowUp')).toEqual({ h: 90, s: 0.55 });
		expect(wheelKey({ h: 90, s: 0.98 }, 'ArrowUp')).toEqual({ h: 90, s: 1 });
		expect(wheelKey({ h: 90, s: 0.02 }, 'ArrowDown')).toEqual({ h: 90, s: 0 });
		expect(wheelKey({ h: 90, s: 0.5 }, 'PageDown')).toEqual({ h: 90, s: 0.3 });
	});

	it('goes to the hue’s ends with Home and End, and leaves other keys', () => {
		expect(wheelKey({ h: 200, s: 0.7 }, 'Home')).toEqual({ h: 0, s: 0.7 });
		expect(wheelKey({ h: 200, s: 0.7 }, 'End')).toEqual({ h: 355, s: 0.7 });
		expect(wheelKey({ h: 200, s: 0.7 }, 'End', true)).toEqual({ h: 355, s: 0.7 });
		expect(wheelKey({ h: 200, s: 0.7 }, 'Tab')).toBe(null);
		expect(wheelKey({ h: 200, s: 0.7 }, 'Enter')).toBe(null);
	});

	it('names a colour for a screen reader', () => {
		expect(colourName('#ff0000')).toBe('red');
		expect(colourName('#ff8a3d')).toBe('orange');
		expect(colourName('#3e7bfa')).toBe('blue');
		expect(colourName('#ffffff')).toBe('white');
		expect(colourName('#ffd0d0')).toBe('pale red');
	});
});

describe('a bridge in the plugin’s settings', () => {
	const list = [
		{ name: 'Up', bridge_id: 'ecb5fafffe0a1b2c', host: '10.0.0.5' },
		{ name: 'Far', bridge_id: '', host: '192.168.7.2' }
	];

	it('is found by its id, whatever the case', () => {
		expect(configuredBridge(list, { bridge_id: 'ECB5FAFFFE0A1B2C', host: '10.0.0.99' })).toBe(0);
	});

	it('else by its address', () => {
		expect(configuredBridge(list, { bridge_id: '001788fffe000000', host: '192.168.7.2' })).toBe(1);
	});

	it('is not found when neither matches, or there is no list', () => {
		expect(configuredBridge(list, { bridge_id: '001788fffe000000', host: '10.0.0.6' })).toBe(-1);
		expect(configuredBridge(undefined, { bridge_id: 'ecb5fafffe0a1b2c' })).toBe(-1);
		expect(configuredBridge([{ bridge_id: '', host: '' }], { bridge_id: '', host: '' })).toBe(-1);
	});
});
