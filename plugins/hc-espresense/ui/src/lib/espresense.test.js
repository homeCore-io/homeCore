import { describe, expect, it } from 'vitest';
import { ago, bySection, calibrationFrom, distance, loginUser, move, nodeAfter, roomsMatching, rulesWords, settingsChanges, settingsDraft, setupOf, signalsFor, toSend, unrank, uptime } from './espresense.js';

const names = { a: 'Alex', s: 'Sam', k: 'Kim' };
const nameOf = (id) => names[id] ?? id;

describe('a room setup', () => {
	it('fills in what the plugin left out', () => {
		expect(setupOf({})).toEqual({ ranks: [], overrides: [], scenes: {}, empty_scene: null, follow: false });
	});

	it('moves a person up and down, and not past the ends', () => {
		expect(move(['a', 's', 'k'], 'k', -1)).toEqual(['a', 'k', 's']);
		expect(move(['a', 's'], 'a', -1)).toEqual(['a', 's']);
		expect(move(['a', 's'], 's', 1)).toEqual(['a', 's']);
	});

	it('drops a person with their override and scene', () => {
		const s = { ranks: ['a', 's'], overrides: ['a'], scenes: { a: 'x', s: 'y' }, empty_scene: null, follow: true };
		expect(unrank(s, 'a')).toEqual({ ranks: ['s'], overrides: [], scenes: { s: 'y' }, empty_scene: null, follow: true });
	});

	it('sends no blank scenes and no override for someone unranked', () => {
		const s = { ranks: ['a'], overrides: ['a', 's'], scenes: { a: 'x', s: '' }, empty_scene: '', follow: true };
		expect(toSend(s)).toEqual({ ranks: ['a'], overrides: ['a'], scenes: { a: 'x' }, empty_scene: null, follow: true });
	});

	it('says its rules in words', () => {
		expect(rulesWords({ ranks: [], overrides: [] }, nameOf)).toMatch(/first has the room/);
		expect(rulesWords({ ranks: ['a', 's'], overrides: [] }, nameOf)).toMatch(/^Alex has the room.*wait their turn/);
		expect(rulesWords({ ranks: ['a', 's'], overrides: ['a'] }, nameOf)).toMatch(/Alex takes it from anyone ranked lower/);
	});
});

describe('words', () => {
	it('says how long ago', () => {
		const now = Date.parse('2026-12-15T12:00:00Z');
		expect(ago('2026-12-15T11:59:58Z', now)).toBe('just now');
		expect(ago('2026-12-15T11:55:00Z', now)).toBe('5 min ago');
		expect(ago(null, now)).toBe('never');
	});

	it('says uptime and distance', () => {
		expect(uptime(3 * 3600 + 20 * 60)).toBe('3 h 20 min');
		expect(uptime(86400 * 2 + 3600 * 4)).toBe('2 days 4 h');
		expect(uptime(42)).toBe('42 s');
		expect(distance(1.24)).toBe('1.2 m');
		expect(distance(1)).toBe('1.0 m');
	});

	it('makes a login user from a room', () => {
		expect(loginUser('Living Room')).toBe('espresense-living-room');
		expect(loginUser('')).toBe('');
	});
});

describe('calibrating', () => {
	it('takes the node it is held beside, not the one heard last', () => {
		const p = {
			signal: {
				office: { rssi: -61.6, at: '2026-12-15T12:00:01Z' },
				kitchen: { rssi: -80, at: '2026-12-15T12:00:05Z' }
			}
		};
		expect(calibrationFrom(p)).toEqual({ room: 'office', rssi: -62 });
		expect(calibrationFrom({ signal: {} })).toBe(null);
	});

	it('takes the node chosen, when one is', () => {
		const p = { signal: { office: { rssi: -50.4, at: 'x' }, bathroom: { rssi: -71, at: 'x' } } };
		expect(calibrationFrom(p, 'bathroom')).toEqual({ room: 'bathroom', rssi: -71 });
		expect(calibrationFrom(p, 'kitchen')).toBe(null);
	});

	it('lists every node, strongest first, the deaf ones last', () => {
		const p = {
			signal: { office: { rssi: -70.2, at: 'a' }, bathroom: { rssi: -55.6, at: 'b' } },
			distances: { bathroom: 0.6, office: 2.8 }
		};
		const nodes = [
			{ room: 'kitchen', name: 'Kitchen', online: true },
			{ room: 'office', name: 'Office', online: true },
			{ room: 'bathroom', name: 'Bathroom', online: true }
		];
		expect(signalsFor(p, nodes).map((r) => [r.room, r.rssi, r.distance])).toEqual([
			['bathroom', -56, 0.6],
			['office', -70, 2.8],
			['kitchen', null, null]
		]);
	});

	it('leaves out a strong signal that is old', () => {
		const p = {
			signal: {
				office: { rssi: -50, at: '2026-12-15T12:00:00Z' },
				kitchen: { rssi: -64, at: '2026-12-15T12:01:00Z' }
			}
		};
		expect(calibrationFrom(p)).toEqual({ room: 'kitchen', rssi: -64 });
	});
});

describe('a node restarting', () => {
	const pending = { kind: 'restart', at: 0, uptime: 600, offline: false };
	it('waits, sees it go, and sees it back', () => {
		expect(nodeAfter(pending, { online: true, uptime_s: 610 }, 5_000)).toEqual({ text: 'Restarting…', tone: 'warn', done: false });
		expect(nodeAfter(pending, { online: false }, 8_000).text).toBe('Offline, restarting');
		expect(nodeAfter({ ...pending, offline: true }, { online: true, uptime_s: 700 }, 20_000).done).toBe(true);
	});
	it('takes a fresh uptime as back, even if offline was missed', () => {
		expect(nodeAfter(pending, { online: true, uptime_s: 4 }, 15_000)).toEqual({ text: 'Back up after the restart', tone: 'good', done: true });
	});
	it('says so when nothing happened', () => {
		expect(nodeAfter(pending, { online: true, uptime_s: 730 }, 130_000)).toEqual({ text: 'No sign it restarted in 2 minutes', tone: 'bad', done: true });
		expect(nodeAfter({ ...pending, kind: 'update' }, { online: true, uptime_s: 730 }, 130_000).text).toBe('No sign it updated in 2 minutes');
	});
});

describe("a node's own settings", () => {
	const fields = [
		{ key: 'exclude', section: 'Filtering', kind: 'words' },
		{ key: 'max_dist', section: 'Filtering', kind: 'number', live: 'max_distance_m' },
		{ key: 'skip_ms', section: 'Filtering', kind: 'int' },
		{ key: 'absorption', section: 'Calibration', kind: 'number', live: 'absorption' }
	];
	const settings = { values: { max_dist: 5, skip_ms: 2000 }, defaults: { max_dist: 16, skip_ms: 5000, absorption: 2.7 } };

	it('shows stored values, and defaults as empty', () => {
		expect(settingsDraft(fields, settings)).toEqual({ exclude: '', max_dist: '5', skip_ms: '2000', absorption: '' });
	});

	it('sends only what changed, live ones over MQTT too', () => {
		const draft = { ...settingsDraft(fields, settings), max_dist: '4', skip_ms: '2000' };
		expect(settingsChanges(fields, settings, draft)).toEqual({ live: { max_distance_m: 4 }, board: { max_dist: 4 }, errors: [], restarts: false });
	});

	it('restarts the node for a setting only its page holds', () => {
		const draft = { ...settingsDraft(fields, settings), skip_ms: '', exclude: ' sonos:  x ' };
		expect(settingsChanges(fields, settings, draft)).toEqual({ live: {}, board: { skip_ms: null, exclude: 'sonos:  x' }, errors: [], restarts: true });
	});

	it('takes numbers and nulls as a number field gives them', () => {
		const draft = { ...settingsDraft(fields, settings), max_dist: 5.5, skip_ms: null };
		expect(settingsChanges(fields, settings, draft)).toEqual({ live: { max_distance_m: 5.5 }, board: { max_dist: 5.5, skip_ms: null }, errors: [], restarts: true });
		expect(settingsChanges(fields, settings, { ...settingsDraft(fields, settings), max_dist: 5 }).board).toEqual({});
	});

	it('puts an emptied live setting back to its default number', () => {
		const draft = { ...settingsDraft(fields, settings), max_dist: '' };
		expect(settingsChanges(fields, settings, draft).live).toEqual({ max_distance_m: 16 });
	});

	it('refuses what it can\'t send', () => {
		const named = fields.map((f) => ({ ...f, label: f.key }));
		const draft = { ...settingsDraft(named, settings), absorption: 'x', max_dist: '' };
		const noDefault = { ...settings, defaults: { skip_ms: 5000 } };
		expect(settingsChanges(named, noDefault, draft).errors).toEqual(['max_dist has no default to go back to; give it a value', 'absorption takes a number']);
	});

	it('groups fields by section in order', () => {
		expect(bySection(fields).map(([s, fs]) => [s, fs.length])).toEqual([['Filtering', 3], ['Calibration', 1]]);
	});
});

describe('finding a room', () => {
	const rooms = [
		{ room: 'office', name: 'Office', present: [{ id: 'a' }] },
		{ room: 'family_room', name: 'Family Room', present: [] }
	];
	it('matches the name or who is in it', () => {
		expect(roomsMatching(rooms, '', nameOf)).toHaveLength(2);
		expect(roomsMatching(rooms, 'fam', nameOf).map((r) => r.room)).toEqual(['family_room']);
		expect(roomsMatching(rooms, 'alex', nameOf).map((r) => r.room)).toEqual(['office']);
	});
});
