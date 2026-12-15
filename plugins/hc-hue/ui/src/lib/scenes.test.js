import { describe, expect, it } from 'vitest';
import { motionToday, offTargets, pickedScenes, toggleScene } from './hue.js';

const light = (id, room_rid, on = true) => ({ device_id: id, device_type: 'light', attributes: { room_rid, on } });

describe('all off', () => {
	const devices = [light('l1', 'kitchen'), light('l2', 'kitchen'), light('l3', 'lounge'), light('l4', 'lounge', false)];

	it('switches off a published room by its own device', () => {
		const group = { device_id: 'g1', device_type: 'group', attributes: { group_rid: 'kitchen' } };
		expect(offTargets([...devices, group], ['kitchen'])).toEqual(['g1']);
	});

	it("switches off an unpublished zone's lights, though they carry their rooms' rid", () => {
		const rooms = [{ id: 'downstairs', kind: 'zone', light_ids: ['l2', 'l3', 'l4'] }];
		expect(offTargets(devices, ['downstairs'], rooms)).toEqual(['l2', 'l3']);
	});

	it('falls back to a room\'s lights by rid when the plugin did not list it', () => {
		expect(offTargets(devices, ['kitchen'], [])).toEqual(['l1', 'l2']);
	});

	it('mixes published and unpublished groups, each light once', () => {
		const group = { device_id: 'g1', device_type: 'group', attributes: { group_rid: 'kitchen' } };
		const rooms = [{ id: 'downstairs', light_ids: ['l1', 'l3'] }, { id: 'lounge', light_ids: ['l3', 'l4'] }];
		expect(offTargets([...devices, group], ['kitchen', 'downstairs', 'lounge'], rooms)).toEqual(['g1', 'l1', 'l3']);
	});
});

describe("a scenes card's choice", () => {
	const offered = [{ device_id: 's1' }, { device_id: 's2' }];

	it('reads an old empty list as all', () => {
		expect(pickedScenes({ scenes: [] })).toBeNull();
		expect(pickedScenes({})).toBeNull();
		expect(pickedScenes({ scenes: ['s1'] })).toEqual(['s1']);
	});

	it('can end with none', () => {
		const one = toggleScene({}, offered, 's1');
		expect(pickedScenes(one)).toEqual(['s2']);
		const none = toggleScene(one, offered, 's2');
		expect(pickedScenes(none)).toEqual([]);
	});

	it('goes back to all once every scene is ticked', () => {
		const none = { scenes: [], pick: true };
		const back = toggleScene(toggleScene(none, offered, 's1'), offered, 's2');
		expect(pickedScenes(back)).toBeNull();
		expect(back.pick).toBe(false);
	});
});

describe("today's motion", () => {
	const now = new Date(2026, 11, 15, 12, 0);
	const at = (h, m = 0) => new Date(2026, 11, 15, h, m).toISOString();

	it('adds motion seen since the panel opened', () => {
		expect(motionToday([{ at: at(9) }], [{ at: at(11) }], now)).toHaveLength(2);
	});

	it('keeps no live motion the history already has', () => {
		expect(motionToday([{ at: at(9) }, { at: at(11) }], [{ at: at(10) }, { at: at(11, 30) }], now)).toEqual([
			{ at: at(9) },
			{ at: at(11) },
			{ at: at(11, 30) }
		]);
	});

	it('drops yesterday once the day turns', () => {
		const yesterday = new Date(2026, 11, 14, 23, 0).toISOString();
		expect(motionToday([{ at: yesterday }], [{ at: at(0, 5) }], now)).toEqual([{ at: at(0, 5) }]);
	});
});
