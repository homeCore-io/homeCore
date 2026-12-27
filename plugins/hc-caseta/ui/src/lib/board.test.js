import { describe, expect, it } from 'vitest';
import { levelOf, roomsOf, stateWords, turnSeconds } from './board.js';

const dev = (device_id, device_type, room, attributes = {}, more = {}) => ({ device_id, name: device_id, device_type, room, attributes, ...more });

describe('levelOf', () => {
	it('reads a dimmer by its level and a switch as all or nothing', () => {
		expect(levelOf(dev('a', 'light', 'Hall', { on: true, brightness_pct: 40 }))).toBe(0.4);
		expect(levelOf(dev('a', 'light', 'Hall', { on: false, brightness_pct: 40 }))).toBe(0);
		expect(levelOf(dev('a', 'switch', 'Hall', { on: true }))).toBe(1);
	});
	it('reads a fan by its speed and a shade by its opening', () => {
		expect(levelOf(dev('f', 'fan', 'Hall', { on: true, speed_pct: 50 }))).toBe(0.5);
		expect(levelOf(dev('c', 'cover', 'Hall', { position: 25 }))).toBe(0.25);
		expect(levelOf(dev('c', 'cover', 'Hall', { open: true }))).toBe(1);
	});
	it('takes an on load that reports no level, or level 0, as fully on', () => {
		expect(levelOf(dev('a', 'light', 'Hall', { on: true, brightness_pct: 0 }))).toBe(1);
	});
});

describe('stateWords', () => {
	it('says what a person would', () => {
		expect(stateWords(dev('a', 'light', 'Hall', { on: true, brightness_pct: 40 }))).toBe('40%');
		expect(stateWords(dev('a', 'switch', 'Hall', { on: true }))).toBe('On');
		expect(stateWords(dev('a', 'switch', 'Hall', { on: false }))).toBe('Off');
		expect(stateWords(dev('f', 'fan', 'Hall', { on: true, speed: 'medium', speed_pct: 50 }))).toBe('Medium');
		expect(stateWords(dev('c', 'cover', 'Hall', { position: 0 }))).toBe('Closed');
		expect(stateWords(dev('c', 'cover', 'Hall', { position: 30 }))).toBe('30% open');
		expect(stateWords(dev('a', 'light', 'Hall', { on: true }, { available: false }))).toBe('Not answering');
	});
});

describe('roomsOf', () => {
	const devices = [
		dev('2', 'switch', 'Kitchen', { on: true }),
		dev('1', 'light', 'Kitchen', { on: false }),
		dev('3', 'fan', null, { on: true, speed_pct: 100 }),
		dev('4', 'light', 'Attic', { on: true }, { available: false }),
		dev('5', 'occupancy_sensor', 'Kitchen', { occupied: true }),
		dev('6', 'occupancy_sensor', 'Porch', { occupied: true }),
		dev('7', 'scene', 'Kitchen', {})
	];
	it('groups loads by room, the roomless last, and leaves other kinds out', () => {
		const rooms = roomsOf(devices);
		expect(rooms.map((r) => r.name)).toEqual(['Attic', 'Kitchen', '']);
		expect(rooms[1].loads.map((d) => d.device_id)).toEqual(['1', '2']);
	});
	it('counts what is on, not what does not answer', () => {
		const rooms = roomsOf(devices);
		expect(rooms[0].on).toBe(0);
		expect(rooms[1].on).toBe(1);
	});
	it('marks a room its sensor sees someone in, and only rooms with loads', () => {
		const rooms = roomsOf(devices);
		expect(rooms[1].occupied).toBe(true);
		expect(rooms[0].occupied).toBeUndefined();
	});
});

describe('turnSeconds', () => {
	it('is still when off and quicker the faster the fan', () => {
		expect(turnSeconds(0)).toBe(0);
		expect(turnSeconds(1)).toBeLessThan(turnSeconds(0.3));
	});
});
