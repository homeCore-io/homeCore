import { describe, expect, it } from 'vitest';
import {
	batteryLow,
	colourName,
	configuredBridge,
	gradientPoints,
	isEcho,
	refreshProblem,
	roomMatches,
	roomsRead,
	roomSelector,
	roomSwitch,
	runStreaming,
	squeeze,
	stepScenes,
	toggleCardRoom,
	wheelKey
} from './hue.js';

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

	it('says when the plugin is already running it', async () => {
		const r = await runStreaming(streaming({ stage: 'busy' }), 'refresh_devices');
		expect(r).toMatchObject({ ok: false, error: 'Already running. Try again when it has finished.' });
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
		expect(configuredBridge([{ host: 'https://10.0.0.6:443/' }], { host: '10.0.0.6' })).toBe(0);
		expect(configuredBridge([{ bridge_id: '', host: '' }], { bridge_id: '', host: '' })).toBe(-1);
	});
});

describe('a room as a device', () => {
	const mom = { id: 'r1', kind: 'room', name: 'Mom & Dad', device_id: 'hue.001788fffe6841b3_3f2a-11' };
	const unpublished = { ...mom, device_id: null };

	it('squeezes a selector as the plugin does', () => {
		expect(squeeze('Mom & Dad')).toBe('mom_dad');
		expect(squeeze('  mom___dad_ ')).toBe('mom_dad');
		expect(roomSelector(mom)).toBe('room:mom_dad');
	});

	it('knows the room by any name the plugin takes', () => {
		for (const s of ['room:mom___dad', 'room:Mom & Dad', 'Mom & Dad', 'mom_dad', '3F2A-11']) expect(roomMatches(s, mom)).toBe(true);
		expect(roomMatches('zone:mom_dad', mom)).toBe(false);
		expect(roomMatches('room:kitchen', mom)).toBe(false);
		expect(roomMatches('9c1d-22', { kind: 'room', name: 'Den', device_id: null, grouped_light_id: '9C1D-22' })).toBe(true);
		// As the plugin: the kind is kept apart, so these are not Mom & Dad.
		for (const s of ['room_mom_dad', 'zone:mom_dad']) expect(roomMatches(s, mom)).toBe(false);
		expect(roomSelector({ kind: 'room', name: 'Den', grouped_light_id: '9c1d-22' })).toBe('9c1d-22');
		expect(roomMatches('', mom)).toBe(false);
		// Unpublished, its grouped light's id is not known.
		expect(roomMatches('3f2a-11', unpublished)).toBe(false);
	});

	it('turns a room on past a skip, naming it only when not every room is', () => {
		expect(roomSwitch({ skip_grouped_lights_for: ['room:mom___dad', 'room:garage'] }, unpublished, true)).toEqual({
			skip_grouped_lights_for: ['room:garage'],
			publish_grouped_lights_for: ['room:mom_dad']
		});
		expect(roomSwitch({ publish_grouped_lights: true, skip_grouped_lights_for: ['Mom & Dad'] }, unpublished, true)).toEqual({
			skip_grouped_lights_for: []
		});
		expect(roomSwitch({ publish_grouped_lights_for: ['room:mom___dad'] }, unpublished, true)).toEqual({});
	});

	it('turns a room off in every form, skipping it when every room is published', () => {
		expect(roomSwitch({ publish_grouped_lights_for: ['room:mom___dad', '3f2a-11', 'Kitchen'] }, mom, false)).toEqual({
			publish_grouped_lights_for: ['Kitchen']
		});
		expect(roomSwitch({ publish_grouped_lights: true, publish_grouped_lights_for: ['mom_dad'] }, mom, false)).toEqual({
			publish_grouped_lights_for: [],
			skip_grouped_lights_for: ['room:mom_dad']
		});
	});
});

describe('a gradient', () => {
	it('offers as many points as the lamp shows', () => {
		expect(gradientPoints(['#111111', '#222222', '#333333'], 5, '#ff8a3d')).toEqual([
			'#111111',
			'#222222',
			'#333333',
			'#333333',
			'#333333'
		]);
		expect(gradientPoints([], 0, '#ff8a3d')).toHaveLength(3);
		expect(gradientPoints([], 7, '#ff8a3d')).toHaveLength(5);
		expect(gradientPoints(['#111111', '#222222'], 2, '#ff8a3d')).toEqual(['#111111', '#222222']);
	});
});

describe('a scenes card', () => {
	it('keeps its last room ticked', () => {
		expect(toggleCardRoom(['a'], 'a')).toEqual(['a']);
		expect(toggleCardRoom(['a', 'b'], 'a')).toEqual(['b']);
		expect(toggleCardRoom(['a'], 'b')).toEqual(['a', 'b']);
	});
});

describe('the rooms read', () => {
	const old = [{ rid: 'r1', bridge_id: 'b1' }];

	it('keeps the old list when a restarted plugin lists none yet', () => {
		expect(roomsRead({ ok: true, data: { rooms: [] } }, old, true)).toEqual({ rooms: old, error: '' });
		expect(roomsRead({ ok: true, data: {} }, old, true)).toEqual({ rooms: old, error: '' });
	});

	it('takes an empty list when there was none before, or no restart', () => {
		expect(roomsRead({ ok: true, data: { rooms: [] } }, [], true)).toEqual({ rooms: [], error: '' });
		expect(roomsRead({ ok: true, data: { rooms: [] } }, old)).toEqual({ rooms: [], error: '' });
	});

	it('takes the new list', () => {
		const list = [{ rid: 'r2', bridge_id: 'b1' }];
		expect(roomsRead({ ok: true, data: { rooms: list } }, old, true)).toEqual({ rooms: list, error: '' });
	});

	it('keeps the old list and says why when the query failed', () => {
		expect(roomsRead({ ok: false, error: 'timed out' }, old, true)).toEqual({ rooms: old, error: 'Could not read the rooms: timed out' });
	});
});

describe('a card config coming back', () => {
	const saved = { name: 'Den', rooms: ['r1'], scenes: [], alloff: true };

	it('is an echo of what the settings saved, whatever its key order', () => {
		expect(isEcho([saved], { alloff: true, scenes: [], rooms: ['r1'], name: 'Den' })).toBe(true);
		expect(isEcho([{ name: 'A' }, saved], { ...saved })).toBe(true);
	});

	it('is not when it says something else', () => {
		expect(isEcho([saved], { ...saved, rooms: ['r2'] })).toBe(false);
		expect(isEcho([saved], { ...saved, extra: 1 })).toBe(false);
		expect(isEcho([], saved)).toBe(false);
		expect(isEcho([{}], undefined)).toBe(true);
	});
});
