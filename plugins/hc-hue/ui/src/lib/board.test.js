import { describe, expect, it } from 'vitest';
import { boardOf, glowsOf, headline, lightLook, paletteCss, sensorLook, shortName } from './board.js';

const light = (id, name, attributes = {}, available = true) => ({
	device_id: id,
	name,
	device_type: 'light',
	available,
	attributes: { bridge_id: 'b1', ...attributes }
});
const scene = (id, name, rid, attributes = {}) => ({
	device_id: id,
	name,
	device_type: 'scene',
	available: true,
	attributes: { group_rid: rid, ...attributes }
});

describe('a light right now', () => {
	it('is gone when it does not answer, whatever it last said', () => {
		expect(lightLook(light('l', 'L', { on: true, brightness_pct: 80 }, false))).toEqual({ state: 'gone', pct: 0, words: 'Not answering' });
	});
	it('is off without a color', () => {
		expect(lightLook(light('l', 'L', { on: false, brightness_pct: 80 }))).toEqual({ state: 'off', pct: 0, words: 'Off' });
	});
	it('says its brightness and its white', () => {
		const l = lightLook(light('l', 'L', { on: true, brightness_pct: 22.13, color_mode: 'color_temp', color_temp: 2700 }));
		expect(l).toMatchObject({ state: 'on', pct: 22, words: '22%' });
		expect(l.fill).toMatch(/^#[0-9a-f]{6}$/);
		expect(l.glow).toBe(l.fill);
	});
	it('is fully on when it has no dimmer, and never at 0 while on', () => {
		expect(lightLook(light('l', 'L', { on: true }))).toMatchObject({ pct: 100, words: 'On' });
		expect(lightLook(light('l', 'L', { on: true, brightness_pct: 0.2 }))).toMatchObject({ pct: 1, words: '1%' });
	});
});

describe('the board of rooms', () => {
	const devices = [
		light('a', 'Office Desk', { room_rid: 'r-office', room_name: 'Office', on: true, brightness_pct: 50 }),
		light('b', 'Office Arch', { room_rid: 'r-office', room_name: 'Office' }, false),
		light('c', 'Attic Light', { room_rid: 'r-attic', room_name: 'Attic' }),
		light('d', 'Spare'),
		scene('s1', 'Relax', 'r-office'),
		scene('s2', 'Tropical', 'r-office', { active: true, palette: ['#ff0000', '#00ff00'] }),
		{ device_id: 'g-office', name: 'Office', device_type: 'group', available: true, attributes: { group_rid: 'r-office' } }
	];

	it('places lights by what they say when the plugin has listed no rooms', () => {
		const board = boardOf(devices);
		expect(board.map((r) => [r.name, r.kind, r.lights.map((d) => d.device_id)])).toEqual([
			['Attic', 'room', ['c']],
			['Office', 'room', ['b', 'a']],
			['Not in a room', 'loose', ['d']]
		]);
		const office = board[1];
		expect(office).toMatchObject({ on: 1, gone: 1, device_id: null, key: 'b1:r-office' });
		expect(office.scenes.map((s) => s.name)).toEqual(['Tropical', 'Relax']);
		expect(office.running.name).toBe('Tropical');
	});

	it('uses the plugin rooms, with zones last and only a published room to open', () => {
		const rooms = [
			{ id: 'z-down', kind: 'zone', name: 'Downstairs', bridge_id: 'b1', light_ids: ['a', 'c'], device_id: 'g-zone' },
			{ id: 'r-office', kind: 'room', name: 'Office', bridge_id: 'b1', light_ids: ['a', 'b'], device_id: 'g-office' },
			{ id: 'r-empty', kind: 'room', name: 'Empty', bridge_id: 'b1', light_ids: [] }
		];
		const board = boardOf(devices, rooms);
		expect(board.map((r) => [r.name, r.kind, r.lights.map((d) => d.device_id), r.device_id])).toEqual([
			// Attic was not listed: its light places itself.
			['Attic', 'room', ['c'], null],
			['Office', 'room', ['b', 'a'], 'g-office'],
			['Downstairs', 'zone', ['c', 'a'], null],
			['Not in a room', 'loose', ['d'], null]
		]);
	});

	it('falls back to room_rid for a row without light_ids', () => {
		const board = boardOf(devices, [{ id: 'r-attic', kind: 'room', name: 'Loft', bridge_id: 'b1' }]);
		expect(board.find((r) => r.name === 'Loft').lights.map((d) => d.device_id)).toEqual(['c']);
	});

	it('is empty without lights', () => {
		expect(boardOf([scene('s1', 'Relax', 'r')], [{ id: 'r', kind: 'room', name: 'R', light_ids: [] }])).toEqual([]);
	});
});

describe('names, glows and palettes', () => {
	it('drops the room from a light name', () => {
		expect(shortName('Living Room Floor Lamp', 'Living Room')).toBe('Floor Lamp');
		expect(shortName('Family Room  Floor Lamp', 'family room')).toBe('Floor Lamp');
		expect(shortName('Office', 'Office')).toBe('Office');
		expect(shortName('Officer Lamp', 'Office')).toBe('Officer Lamp');
		expect(shortName('Desk Lamp', 'Office')).toBe('Desk Lamp');
	});
	it('gives the colors of the lights that are on, brightest first, each once', () => {
		const warm = { on: true, color_mode: 'color_temp', color_temp: 2700 };
		const cold = { on: true, color_mode: 'color_temp', color_temp: 6500 };
		const g = glowsOf([
			light('a', 'A', { ...warm, brightness_pct: 20 }),
			light('b', 'B', { ...cold, brightness_pct: 90 }),
			light('c', 'C', { ...warm, brightness_pct: 50 }),
			light('d', 'D', { on: false }),
			light('e', 'E', { ...cold, brightness_pct: 100 }, false)
		]);
		expect(g).toHaveLength(2);
		expect(g[0]).toBe(lightLook(light('b', 'B', cold)).glow);
		expect(glowsOf([light('d', 'D', { on: false })])).toEqual([]);
	});
	it('draws a palette as one background', () => {
		expect(paletteCss(scene('s', 'S', 'r', { palette: ['#ff0000', '#00ff00'] }))).toBe('linear-gradient(135deg, #ff0000, #00ff00)');
		expect(paletteCss(scene('s', 'S', 'r', { palette: ['#ff0000'] }))).toBe('#ff0000');
		expect(paletteCss(scene('s', 'S', 'r'))).toMatch(/^#/);
	});
});

describe('the opening words', () => {
	const room = (name, on, gone = 0, running = null, kind = 'room') => ({ name, kind, on, gone, running });
	it('names the rooms with light on', () => {
		expect(headline([room('Office', 1), room('Attic', 0), room('Den', 2)])).toBe('Light is on in Office and Den.');
		expect(headline([room('A', 1), room('B', 1), room('C', 1)])).toBe('Light is on in A, B and C.');
		expect(headline([room('A', 1), room('B', 1), room('C', 1), room('D', 1)])).toBe('Light is on in 4 rooms.');
	});
	it('says when all is off, what is silent and what runs', () => {
		expect(headline([room('Office', 0)])).toBe('Every light is off.');
		expect(headline([room('Office', 1, 1, { name: 'Relax' }), room('Den', 0, 1)])).toBe(
			'Light is on in Office. 2 lights are not answering. Relax in Office is running.'
		);
		expect(headline([room('Office', 0, 1)])).toBe('Every light is off. One light is not answering.');
	});
	it('does not count a zone as a room', () => {
		expect(headline([room('Office', 1), room('Downstairs', 1, 0, null, 'zone')])).toBe('Light is on in Office.');
		expect(headline([])).toBe('');
	});
});

describe('a sensor or switch right now', () => {
	const dev = (device_type, attributes, available = true) => ({ device_type, attributes, available });
	it('reads motion, a pause and silence', () => {
		expect(sensorLook(dev('motion_sensor', { motion: true }))).toEqual({ kind: 'motion', word: 'Motion now', active: true, gone: false });
		expect(sensorLook(dev('motion_sensor', { motion: false }))).toMatchObject({ word: 'No motion', active: false });
		expect(sensorLook(dev('motion_sensor', { motion: true, enabled: false }))).toMatchObject({ word: 'Paused', active: false });
		expect(sensorLook(dev('motion_sensor', { motion: true }, false))).toMatchObject({ word: 'Not answering', active: false, gone: true });
	});
	it('reads a door and a remote', () => {
		expect(sensorLook(dev('contact_sensor', { open: true }))).toMatchObject({ kind: 'contact', word: 'Open', active: true });
		expect(sensorLook(dev('contact_sensor', {}))).toMatchObject({ word: 'Not said yet' });
		expect(sensorLook(dev('button', { last_press: 'Brighter held' }))).toMatchObject({ kind: 'button', word: 'Brighter held' });
		expect(sensorLook(dev('button', {}))).toMatchObject({ word: 'Not pressed yet' });
	});
});
