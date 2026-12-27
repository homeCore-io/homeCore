// The house as Overview draws it: Lutron's lights and loads room by room,
// each as it is now. Shared, file for file, by hc-lutron and hc-caseta.

/** What Overview draws as a load. */
export const LOADS = ['light', 'switch', 'fan', 'cover'];

const pct = (v) => (typeof v === 'number' && Number.isFinite(v) ? Math.max(0, Math.min(100, v)) : undefined);

/** How far on a load is, 0 to 1: a dimmer's level, a fan's speed, a shade's opening. */
export function levelOf(d) {
	const a = d?.attributes ?? {};
	if (d?.device_type === 'cover') {
		const p = pct(a.position);
		return p !== undefined ? p / 100 : a.open === true ? 1 : 0;
	}
	if (a.on !== true) return 0;
	const p = pct(d.device_type === 'fan' ? a.speed_pct : a.brightness_pct);
	return p === undefined || p === 0 ? 1 : p / 100;
}

/** A load's state in a word or two. */
export function stateWords(d) {
	if (d?.available === false) return 'Not answering';
	const a = d?.attributes ?? {};
	const level = levelOf(d);
	const whole = Math.round(level * 100);
	if (d.device_type === 'cover') return level === 0 ? 'Closed' : level === 1 ? 'Open' : `${whole}% open`;
	if (level === 0) return 'Off';
	if (d.device_type === 'fan') return typeof a.speed === 'string' && a.speed !== 'off' ? a.speed[0].toUpperCase() + a.speed.slice(1) : `${whole}%`;
	return pct(a.brightness_pct) !== undefined && whole < 100 ? `${whole}%` : 'On';
}

/**
 * The loads by room, rooms by name with the roomless last. A room also says
 * whether its occupancy sensor sees someone (`occupied` is undefined when it
 * has none) and how many of its loads are on.
 */
export function roomsOf(devices, label = (d) => d.name ?? d.device_id) {
	const rooms = new Map();
	const room = (name) => {
		const key = name || '';
		if (!rooms.has(key)) rooms.set(key, { name: key, loads: [], occupied: undefined, on: 0 });
		return rooms.get(key);
	};
	for (const d of devices) {
		if (LOADS.includes(d.device_type)) {
			const r = room(d.room);
			r.loads.push(d);
			if (d.available !== false && levelOf(d) > 0) r.on += 1;
		}
	}
	// A sensor only marks a room that has something to draw.
	for (const d of devices) {
		if (d.device_type !== 'occupancy_sensor' || !rooms.has(d.room || '') || !d.room) continue;
		const r = rooms.get(d.room);
		r.occupied = r.occupied === true || d.attributes?.occupied === true;
	}
	const list = [...rooms.values()];
	for (const r of list) r.loads.sort((x, y) => label(x).localeCompare(label(y)) || x.device_id.localeCompare(y.device_id));
	return list.sort((x, y) => (x.name === '' ? 1 : 0) - (y.name === '' ? 1 : 0) || x.name.localeCompare(y.name));
}

/** How fast a fan's blades turn, as seconds a turn; 0 is still. */
export const turnSeconds = (level) => (level <= 0 ? 0 : Math.round((2.6 - 2 * level) * 10) / 10);
