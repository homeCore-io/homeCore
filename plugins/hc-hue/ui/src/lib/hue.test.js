import { describe, expect, it } from 'vitest';
import { batteryLow, refreshProblem, runStreaming, stepScenes } from './hue.js';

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
