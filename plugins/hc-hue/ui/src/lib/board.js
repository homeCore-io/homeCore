// The Overview's drawing, worked out from the devices: each light as it is
// right now, the rooms they stand in, and what to say about the house.

import { glowOf, num, paletteOf, scenesOf, swatchOf } from './hue.js';

const byName = (a, b) => String(a.name ?? '').localeCompare(String(b.name ?? ''));

/**
 * One light right now: `state` is `on`, `off` or `gone` (not answering),
 * `pct` its brightness (0 unless on; a light that does not say is at 100),
 * `words` the same for a person, `fill` what to paint it with (a color or a
 * gradient) and `glow` one color for the light it throws.
 */
export function lightLook(d) {
	const a = d?.attributes ?? {};
	if (!d?.available) return { state: 'gone', pct: 0, words: 'Not answering' };
	if (!a.on) return { state: 'off', pct: 0, words: 'Off' };
	const b = num(a.brightness_pct);
	const pct = b === undefined ? 100 : Math.min(100, Math.max(1, Math.round(b)));
	return { state: 'on', pct, words: b === undefined ? 'On' : `${pct}%`, fill: swatchOf(a), glow: glowOf(a) };
}

/**
 * The rooms and zones to draw, each with its lights and scenes:
 * `{ key, id, name, kind, bridge_id, device_id, lights, on, gone, scenes, running }`.
 * `rooms` are the rows of the plugin's `rooms` query, which also say what is
 * in a zone (`light_ids`). A light no row holds is placed by what it says of
 * itself (`room_rid`, `room_name`), so the board is whole before the query
 * answers and when it fails; a light in no room at all comes last, under
 * "Not in a room". A room or zone with no lights is left out. `device_id`
 * is set only when the room is a homeCore device that can be opened.
 */
export function boardOf(devices, rooms = []) {
	const lights = devices.filter((d) => d.device_type === 'light').sort(byName);
	const known = new Set(devices.map((d) => d.device_id));
	const out = [];
	const placed = new Set();
	const add = (row, mine) => {
		if (!mine.length) return;
		const scenes = scenesOf(devices, row.id);
		out.push({
			...row,
			lights: mine,
			on: mine.filter((d) => d.available && d.attributes.on).length,
			gone: mine.filter((d) => !d.available).length,
			scenes,
			running: scenes.find((s) => s.attributes.active === true) ?? null
		});
	};
	const rows = [...rooms].sort((a, b) => (a.kind === b.kind ? byName(a, b) : a.kind === 'zone' ? 1 : -1));
	for (const r of rows) {
		const ids = Array.isArray(r.light_ids) ? new Set(r.light_ids) : null;
		const mine = lights.filter((d) => (ids ? ids.has(d.device_id) : d.attributes.room_rid === r.id));
		// A zone repeats its rooms' lights; only a room places one.
		if (r.kind !== 'zone') for (const d of mine) placed.add(d.device_id);
		add(
			{
				key: `${r.bridge_id ?? ''}:${r.id}`,
				id: r.id,
				name: r.name ?? 'Room',
				kind: r.kind === 'zone' ? 'zone' : 'room',
				bridge_id: r.bridge_id ?? '',
				device_id: typeof r.device_id === 'string' && known.has(r.device_id) ? r.device_id : null
			},
			mine
		);
	}
	// What the query did not place: by the light's own word for its room.
	const own = new Map();
	const loose = [];
	for (const d of lights) {
		if (placed.has(d.device_id)) continue;
		const rid = d.attributes.room_rid;
		if (!rid) {
			loose.push(d);
			continue;
		}
		const key = `${d.attributes.bridge_id ?? ''}:${rid}`;
		if (!own.has(key))
			own.set(key, { key, id: rid, name: d.attributes.room_name ?? 'Room', kind: 'room', bridge_id: d.attributes.bridge_id ?? '', device_id: null, lights: [] });
		own.get(key).lights.push(d);
	}
	const extra = [...own.values()].sort(byName);
	// Rooms before zones still, with the ones found this way among the rooms.
	const firstZone = out.findIndex((r) => r.kind === 'zone');
	const zones = firstZone < 0 ? [] : out.splice(firstZone);
	for (const { lights: mine, ...row } of extra) add(row, mine);
	out.sort((a, b) => byName(a, b));
	out.push(...zones);
	add({ key: 'loose', id: '', name: 'Not in a room', kind: 'loose', bridge_id: '', device_id: null }, loose);
	return out;
}

/** A light's name inside its room's card: "Living Room Floor Lamp" in
 *  Living Room is "Floor Lamp". A name that is only the room's stays. */
export function shortName(name, room) {
	const n = String(name ?? '').trim();
	const r = String(room ?? '').trim();
	if (r && n.length > r.length && n.toLowerCase().startsWith(r.toLowerCase())) {
		const rest = n.slice(r.length).trim();
		if (rest && /^[\s:,]/.test(n.slice(r.length))) return rest;
	}
	return n;
}

/** Up to `n` different colors the lights that are on throw, brightest first:
 *  what a room's card, and the page's top, glow with. */
export function glowsOf(lights, n = 3) {
	const on = lights
		.map((d) => lightLook(d))
		.filter((l) => l.state === 'on')
		.sort((a, b) => b.pct - a.pct);
	return [...new Set(on.map((l) => l.glow))].slice(0, n);
}

/** A scene's palette as one CSS background. */
export function paletteCss(scene) {
	const p = paletteOf(scene);
	return p.length > 1 ? `linear-gradient(135deg, ${p.join(', ')})` : p[0];
}

const list = (names) =>
	names.length <= 1 ? (names[0] ?? '') : names.length === 2 ? `${names[0]} and ${names[1]}` : `${names.slice(0, -1).join(', ')} and ${names[names.length - 1]}`;

/**
 * The page's opening words about the board (`boardOf`): where light is on,
 * what does not answer, and the scenes running. Zones repeat their rooms, so
 * only rooms are named.
 */
export function headline(board) {
	const rooms = board.filter((r) => r.kind !== 'zone');
	if (!rooms.length) return '';
	const parts = [];
	const lit = rooms.filter((r) => r.on > 0).map((r) => r.name);
	if (!lit.length) parts.push('Every light is off.');
	else if (lit.length <= 3) parts.push(`Light is on in ${list(lit)}.`);
	else parts.push(`Light is on in ${lit.length} rooms.`);
	const gone = rooms.reduce((n, r) => n + r.gone, 0);
	if (gone) parts.push(gone === 1 ? 'One light is not answering.' : `${gone} lights are not answering.`);
	// A scene of a zone runs too, and is said with the zone's name.
	const running = board.filter((r) => r.running).map((r) => `${r.running.name} in ${r.name}`);
	if (running.length && running.length <= 2) parts.push(`${list(running)} ${running.length === 1 ? 'is' : 'are'} running.`);
	else if (running.length) parts.push(`${running.length} scenes are running.`);
	return parts.join(' ');
}

/**
 * A sensor or switch right now: `kind` (`motion`, `contact`, `button`),
 * `word` for its state, `active` while it has something to show (motion, an
 * open door), and `gone` when it does not answer.
 */
export function sensorLook(d) {
	const a = d?.attributes ?? {};
	const kind = d?.device_type === 'motion_sensor' ? 'motion' : d?.device_type === 'contact_sensor' ? 'contact' : 'button';
	if (!d?.available) return { kind, word: 'Not answering', active: false, gone: true };
	if (kind === 'motion') {
		if (a.enabled === false) return { kind, word: 'Paused', active: false, gone: false };
		return { kind, word: a.motion === true ? 'Motion now' : 'No motion', active: a.motion === true, gone: false };
	}
	if (kind === 'contact') return { kind, word: a.open === true ? 'Open' : a.open === false ? 'Closed' : 'Not said yet', active: a.open === true, gone: false };
	return { kind, word: typeof a.last_press === 'string' && a.last_press ? a.last_press : 'Not pressed yet', active: false, gone: false };
}
