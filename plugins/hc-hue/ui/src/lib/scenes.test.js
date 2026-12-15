import { describe, expect, it } from 'vitest';
import { ago, cardRooms, lastPresses, motionToday, offTargets, pickedScenes, toggleScene, whiteNow } from './hue.js';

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

describe('motion seen while the history was read', () => {
	const now = new Date(2026, 11, 15, 12, 0);
	const at = (h, m = 0, s = 0) => new Date(2026, 11, 15, h, m, s).toISOString();

	it('is counted once', () => {
		// The history has it at 11:00:00 by homeCore's clock; the panel saw it
		// begin a moment later by the browser's.
		expect(motionToday([{ at: at(9) }, { at: at(11) }], [{ at: at(11, 0, 2) }], now)).toEqual([{ at: at(9) }, { at: at(11) }]);
	});

	it('still counts a motion after it', () => {
		expect(motionToday([{ at: at(11) }], [{ at: at(11, 0, 2) }, { at: at(11, 1) }], now)).toEqual([{ at: at(11) }, { at: at(11, 1) }]);
	});
});

describe('how long ago', () => {
	it('is told by the clock it is given', () => {
		const pressed = new Date(2026, 11, 15, 11, 0).toISOString();
		expect(ago(pressed, new Date(2026, 11, 15, 11, 0, 20))).toBe('just now');
		expect(ago(pressed, new Date(2026, 11, 15, 11, 10))).toBe('10 min ago');
	});
});

describe('a white light’s state', () => {
	it('says its Kelvin, or white when it has none', () => {
		expect(whiteNow({ color_temp: 2702.4 })).toBe('2702 K');
		expect(whiteNow({ color_temp: 0 })).toBe('white');
		expect(whiteNow({})).toBe('white');
		expect(whiteNow(undefined)).toBe('white');
	});
});

describe('the rooms a scenes card shows', () => {
	const groups = [
		{ rid: 'kitchen', name: 'Kitchen', kind: 'room' },
		{ rid: 'lounge', name: 'Lounge', kind: 'room' }
	];

	it('are the ones its settings chose', () => {
		expect(cardRooms({ rooms: ['lounge'] }, groups).map((g) => g.rid)).toEqual(['lounge']);
	});

	it('are the first when none is chosen, for the card and its settings alike', () => {
		expect(cardRooms({ rooms: [] }, groups).map((g) => g.rid)).toEqual(['kitchen']);
		expect(cardRooms({}, groups).map((g) => g.rid)).toEqual(['kitchen']);
		expect(cardRooms(undefined, [])).toEqual([]);
	});
});

describe('a remote’s last presses', () => {
	const buttons = ['On', 'Brighter', 'Dimmer', 'Off'];

	it('takes each button’s newest press from history and live', () => {
		const history = [
			{ at: '2026-12-15T08:00:00Z', value: 'On pressed' },
			{ at: '2026-12-15T08:05:00Z', value: 'Brighter held' }
		];
		const live = [
			{ at: '2026-12-15T09:00:00Z', value: 'On long pressed' },
			{ at: '2026-12-15T09:01:00Z', value: 'Dimmer pressed' }
		];
		expect(lastPresses(buttons, history, live)).toEqual({
			On: { at: '2026-12-15T09:00:00Z', how: 'long pressed' },
			Brighter: { at: '2026-12-15T08:05:00Z', how: 'held' },
			Dimmer: { at: '2026-12-15T09:01:00Z', how: 'pressed' }
		});
	});

	it('does not count a down, or a press of no button it has', () => {
		const live = [
			{ at: '2026-12-15T09:00:00Z', value: 'Off down' },
			{ at: '2026-12-15T09:00:01Z', value: 'Button 9 pressed' }
		];
		expect(lastPresses(buttons, [], live)).toEqual({});
	});
});
