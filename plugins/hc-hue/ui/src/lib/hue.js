// What the screens share: colour arithmetic, a room's scenes, names.

/** Give a shadow root the app's parts (host.theme.sheet) beside its own. */
export function adopt(el, host) {
	const root = el?.shadowRoot;
	if (!root || !host) return;
	const sheet = host.theme.sheet;
	if (!root.adoptedStyleSheets.includes(sheet))
		root.adoptedStyleSheets = [sheet, ...root.adoptedStyleSheets];
}

export const num = (v) => (typeof v === 'number' && Number.isFinite(v) ? v : undefined);

/** Whether a device's battery is low: what homeCore's alerts say
 *  (`host.alerts`), else — on an app without them — homeCore's own line,
 *  20 % unless changed. */
export function batteryLow(d, alerts) {
	if (!d) return false;
	if (alerts) return alerts.some((x) => x.device_id === d.device_id && x.kind === 'low_battery');
	const b = num(d.attributes?.battery_pct);
	return d.attributes?.battery_low === true || (b !== undefined && b <= 20);
}

const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
const hex2 = (v) => Math.round(clamp(v, 0, 1) * 255).toString(16).padStart(2, '0');
const toHex = (r, g, b) => `#${hex2(r)}${hex2(g)}${hex2(b)}`;
const gamma = (c) => (c <= 0.0031308 ? 12.92 * c : 1.055 * Math.pow(c, 1 / 2.4) - 0.055);
const linear = (c) => (c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4));

/** A CIE xy point as the colour a screen draws, at full brightness. */
export function xyToHex(x, y) {
	y = Math.max(y, 0.0001);
	const Y = 1;
	const X = (Y / y) * x;
	const Z = (Y / y) * (1 - x - y);
	let r = X * 1.656492 - Y * 0.354851 - Z * 0.255038;
	let g = -X * 0.707196 + Y * 1.655397 + Z * 0.036152;
	let b = X * 0.051713 - Y * 0.121364 + Z * 1.01153;
	const m = Math.max(r, g, b);
	if (m > 1) [r, g, b] = [r / m, g / m, b / m];
	return toHex(gamma(Math.max(r, 0)), gamma(Math.max(g, 0)), gamma(Math.max(b, 0)));
}

/** A colour from the screen as the xy point a Hue light takes. */
export function hexToXy(hex) {
	const n = parseInt(hex.slice(1), 16);
	const [r, g, b] = [(n >> 16) & 255, (n >> 8) & 255, n & 255].map((c) => linear(c / 255));
	const X = r * 0.664511 + g * 0.154324 + b * 0.162028;
	const Y = r * 0.283881 + g * 0.668433 + b * 0.047685;
	const Z = r * 0.000088 + g * 0.07231 + b * 0.986039;
	const s = X + Y + Z || 1;
	return { x: +(X / s).toFixed(4), y: +(Y / s).toFixed(4) };
}

/** Hue (0–360) and saturation (0–1) as a colour a screen draws. */
export function hsToHex(h, s) {
	const f = (n) => {
		const k = (n + h / 60) % 6;
		return 1 - s * Math.max(0, Math.min(k, 4 - k, 1));
	};
	return toHex(f(5), f(3), f(1));
}

/** The hue and saturation of a colour, for placing it on the wheel. */
export function hexToHs(hex) {
	const n = parseInt(hex.slice(1), 16);
	const [r, g, b] = [(n >> 16) & 255, (n >> 8) & 255, n & 255].map((c) => c / 255);
	const max = Math.max(r, g, b);
	const min = Math.min(r, g, b);
	const d = max - min;
	let h = 0;
	if (d) {
		if (max === r) h = ((g - b) / d) % 6;
		else if (max === g) h = (b - r) / d + 2;
		else h = (r - g) / d + 4;
	}
	return { h: (h * 60 + 360) % 360, s: max ? d / max : 0 };
}

/** A colour in a word or two, for a screen reader: "orange", "pale blue",
 * "white". */
const HUE_WORDS = [
	[15, 'red'],
	[45, 'orange'],
	[70, 'yellow'],
	[160, 'green'],
	[200, 'cyan'],
	[255, 'blue'],
	[290, 'purple'],
	[335, 'pink'],
	[360, 'red']
];
export function colourName(hex) {
	const { h, s } = hexToHs(hex);
	if (s < 0.1) return 'white';
	const word = HUE_WORDS.find(([max]) => h < max)[1];
	return s < 0.4 ? `pale ${word}` : word;
}

/** The wheel's keys: ←/→ turn the hue, ↑/↓ the saturation (Shift for big
 * steps, Page Up and Down too), Home and End the hue's ends. `null` for a
 * key it leaves alone. */
export const WHEEL_STEP = { h: 5, s: 0.05, bigH: 30, bigS: 0.2 };
export function wheelKey(hs, key, big = false) {
	const dh = big ? WHEEL_STEP.bigH : WHEEL_STEP.h;
	const ds = big ? WHEEL_STEP.bigS : WHEEL_STEP.s;
	const turn = (d) => ({ h: (((hs.h + d) % 360) + 360) % 360, s: hs.s });
	const reach = (d) => ({ h: hs.h, s: Math.round(clamp(hs.s + d, 0, 1) * 100) / 100 });
	switch (key) {
		case 'ArrowRight':
			return turn(dh);
		case 'ArrowLeft':
			return turn(-dh);
		case 'ArrowUp':
			return reach(ds);
		case 'ArrowDown':
			return reach(-ds);
		case 'PageUp':
			return reach(WHEEL_STEP.bigS);
		case 'PageDown':
			return reach(-WHEEL_STEP.bigS);
		case 'Home':
			return { h: 0, s: hs.s };
		case 'End':
			return { h: 360 - WHEEL_STEP.h, s: hs.s };
		default:
			return null;
	}
}

/** A white of `kelvin` as a screen draws it. */
export function kelvinToHex(kelvin) {
	const t = clamp(kelvin, 1000, 40000) / 100;
	const r = t <= 66 ? 255 : 329.698727446 * Math.pow(t - 60, -0.1332047592);
	const g = t <= 66 ? 99.4708025861 * Math.log(t) - 161.1195681661 : 288.1221695283 * Math.pow(t - 60, -0.0755148492);
	const b = t >= 66 ? 255 : t <= 19 ? 0 : 138.5177312231 * Math.log(t - 10) - 305.0447927307;
	return toHex(r / 255, g / 255, b / 255);
}

/** Whether a light is showing a white rather than a colour: the plugin
 * says which (`color_mode`). */
export const isWhite = (a) =>
	a?.color_mode ? a.color_mode === 'color_temp' : !a?.supports_color_xy || !a?.color_xy;

/** A white light's white in words: "2700 K", or "white" when it has not
 * said which (never "0 K"). */
export function whiteNow(a) {
	const k = num(a?.color_temp);
	return k && k > 0 ? `${Math.round(k)} K` : 'white';
}

/** A light's swatch: its gradient, colour or white. */
export function swatchOf(a) {
	if (!a?.on) return 'var(--track-off, #cfc8ba)';
	const g =
		a.color_mode !== 'color_temp' && a.color_mode !== 'color' && Array.isArray(a.gradient_points) && a.gradient_points.length > 1
			? a.gradient_points
			: null;
	if (g) return `linear-gradient(180deg, ${g.map((p) => xyToHex(p.x, p.y)).join(', ')})`;
	if (!isWhite(a) && a.color_xy) return xyToHex(a.color_xy.x, a.color_xy.y);
	return num(a.color_temp) ? kelvinToHex(a.color_temp) : '#ffd8a3';
}

/** One colour for a light's glow: its gradient's first point, else its swatch. */
export function glowOf(a) {
	if (!a?.on) return 'transparent';
	const g = a.color_mode === 'gradient' && Array.isArray(a.gradient_points) ? a.gradient_points[0] : null;
	return g ? xyToHex(g.x, g.y) : swatchOf(a);
}

const words = { no_effect: 'None', underwater: 'Underwater' };
/** "candle" → "Candle". */
export const effectName = (e) => words[e] ?? (e ? e[0].toUpperCase() + e.slice(1).replaceAll('_', ' ') : '');

/** The scenes of one Hue room or zone (its rid), in a stable order: the
 * colourful ones first, then whites, each by name. */
export function scenesOf(devices, groupRid) {
	if (!groupRid) return [];
	return devices
		.filter((d) => d.device_type === 'scene' && d.attributes.group_rid === groupRid)
		.sort((a, b) => {
			const pa = (a.attributes.palette ?? []).length > 1 ? 0 : 1;
			const pb = (b.attributes.palette ?? []).length > 1 ? 0 : 1;
			return pa - pb || a.name.localeCompare(b.name);
		});
}

/** Every room and zone the plugin's scenes belong to, by rid. */
export function groupsOf(devices) {
	const by = new Map();
	for (const d of devices) {
		if (d.device_type !== 'scene') continue;
		const rid = d.attributes.group_rid;
		if (!rid || by.has(rid)) continue;
		by.set(rid, { rid, name: d.attributes.group_name ?? 'Room', kind: d.attributes.group_kind ?? 'room' });
	}
	return [...by.values()].sort((a, b) => (a.kind === b.kind ? a.name.localeCompare(b.name) : a.kind === 'room' ? -1 : 1));
}

/** The scene running in a room, if one is. */
export const runningIn = (devices, groupRid) =>
	scenesOf(devices, groupRid).find((s) => s.attributes.active === true);

/** The palette of a scene as a CSS background for a strip of swatches. */
export const paletteOf = (scene) => {
	const p = scene?.attributes?.palette;
	return Array.isArray(p) && p.length ? p : ['#ffd8a3'];
};

/** "3 min ago", from an ISO time, as of `now` (a screen's own clock, so
 * the words move on with it). */
export function ago(iso, now = new Date()) {
	const t = Date.parse(iso ?? '');
	if (!Number.isFinite(t)) return '';
	const s = Math.max(0, (now.getTime() - t) / 1000);
	if (s < 60) return 'just now';
	if (s < 3600) return `${Math.round(s / 60)} min ago`;
	if (s < 86400) return `${Math.round(s / 3600)} h ago`;
	return `${Math.round(s / 86400)} d ago`;
}

/** A fade time for a person: "instantly", "2 s", "1 min". */
export function fadeWords(ms) {
	if (!ms) return 'instantly';
	if (ms < 60000) return `${Math.round(ms / 100) / 10} s`;
	return `${Math.round(ms / 60000)} min`;
}

export const FADES = [0, 400, 2000, 10000, 60000, 600000, 1800000];

/**
 * Run one of the plugin's streaming actions (refresh_devices,
 * unpair_bridge) to its end and say how it went: `{ ok, data, error,
 * items }`. `host.action` returns as soon as the run is accepted, so the
 * error a streaming action ends with never reached the page; this follows
 * the run with `host.stream` and turns its ending into a result. `items`
 * are the run's `item` events by their data (a refresh's bridges, each with
 * its `status` and `error`). Apps without `host.stream` (before 0.1.73) get
 * `host.action`, as before.
 */
export async function runStreaming(host, action, params = {}) {
	if (typeof host?.stream !== 'function') {
		const r = await host.action(action, params);
		return r.ok ? { ok: true, data: r.data, items: [] } : { ok: false, error: r.error, items: [] };
	}
	const items = new Map();
	const run = host.stream(action, params, (e) => {
		if (e.stage !== 'item' || !e.data || typeof e.data !== 'object') return;
		const key = e.data.bridge_id ?? e.data.id ?? items.size;
		items.set(key, { ...(items.get(key) ?? {}), ...e.data });
	});
	const end = await run.done;
	const list = [...items.values()];
	switch (end.stage) {
		case 'complete':
			return { ok: true, data: end.data ?? {}, items: list };
		case 'busy':
			return { ok: false, error: 'Already running. Try again when it has finished.', items: list };
		case 'timeout':
			return { ok: false, error: 'The plugin did not finish in time.', items: list };
		case 'canceled':
			return { ok: false, error: 'Stopped before it finished.', items: list };
		default:
			return { ok: false, error: String(end.message ?? 'It failed.'), items: list };
	}
}

/** What a finished refresh has to say: the bridges that did not answer. */
export function refreshProblem(result) {
	if (!result.ok) return result.error;
	const failed = result.items.filter((i) => i.status === 'error');
	if (failed.length) return failed.map((i) => `${i.name || i.bridge_id}: ${i.error ?? 'did not answer'}`).join('; ');
	const n = Number(result.data?.failed ?? 0);
	return n > 0 ? `${n} bridge${n === 1 ? '' : 's'} did not answer.` : '';
}

/** The scenes an automation step on a `type` device can apply. A smart scene
 * is recalled only through its own device, so a room or light step can't
 * take one; a light takes only the scenes that set it (`apply_scene` sets
 * its part, and a scene without it has none). */
export function stepScenes(scenes, type, deviceId) {
	if (type === 'scene') return scenes;
	const plain = scenes.filter((s) => !s.attributes.smart);
	if (type !== 'light') return plain;
	return plain.filter((s) => Array.isArray(s.attributes.lights) && s.attributes.lights.some((e) => e?.device_id === deviceId));
}

/**
 * What "All off" switches off for the rooms and zones `rids`: each one's own
 * device when it is published as one, else its lights that are on. A zone's
 * lights carry their room's rid (`room_rid`), so its lights come from the
 * plugin's `rooms` query (`light_ids`); a room the query did not list falls
 * back to its lights by `room_rid`.
 */
export function offTargets(devices, rids, rooms = []) {
	const out = new Set();
	for (const rid of rids) {
		const group = devices.find((d) => d.device_type === 'group' && d.attributes.group_rid === rid);
		if (group) {
			out.add(group.device_id);
			continue;
		}
		const room = rooms.find((r) => r.id === rid);
		const ids = Array.isArray(room?.light_ids) ? new Set(room.light_ids) : null;
		for (const d of devices) {
			if (d.device_type !== 'light' || !d.attributes.on) continue;
			if (ids ? ids.has(d.device_id) : d.attributes.room_rid === rid) out.add(d.device_id);
		}
	}
	return [...out];
}

/**
 * The rooms and zones a "Hue scenes" card shows, of `groups` (`groupsOf`):
 * the ones its settings chose, else the first, so a new card shows
 * something. Its settings start from the same, so they say what it shows.
 */
export const cardRooms = (config, groups) =>
	Array.isArray(config?.rooms) && config.rooms.length ? groups.filter((g) => config.rooms.includes(g.rid)) : groups.slice(0, 1);

/**
 * Where bridge `b` (its device's attributes) is in the plugin's settings'
 * `bridges` list, or -1: by its id, whatever the case (Hue says it in
 * capitals, the settings often in small letters), else by its address.
 */
export function configuredBridge(list, b) {
	if (!Array.isArray(list)) return -1;
	const id = String(b?.bridge_id ?? '').toLowerCase();
	// A host as written may carry a scheme, a port or capitals.
	const plain = (h) =>
		String(h ?? '')
			.trim()
			.toLowerCase()
			.replace(/^https?:\/\//, '')
			.replace(/\/$/, '')
			.replace(/:\d+$/, '');
	const host = plain(b?.host);
	const byId = id ? list.findIndex((e) => String(e?.bridge_id ?? '').toLowerCase() === id) : -1;
	if (byId >= 0) return byId;
	return host ? list.findIndex((e) => plain(e?.host) === host) : -1;
}

/**
 * The scenes a "Hue scenes" card shows, from its settings: `null` for all
 * of its rooms' scenes, else the ones ticked — none at all included. A
 * list counts only with `pick` set; without it an empty list means all, as
 * cards saved before `pick` have it.
 */
export function pickedScenes(config) {
	const list = Array.isArray(config?.scenes) ? config.scenes : [];
	if (config?.pick === true) return list;
	return list.length ? list : null;
}

/** A card's settings with one scene of `offered` ticked or unticked. */
export function toggleScene(config, offered, id) {
	const picked = pickedScenes(config);
	const all = picked ?? offered.map((s) => s.device_id);
	const next = all.includes(id) ? all.filter((x) => x !== id) : [...all, id];
	const every = offered.every((s) => next.includes(s.device_id));
	return { ...config, scenes: every ? [] : next, pick: !every };
}

/**
 * Today's motion: the history read when the panel opened, and the motion
 * seen live since, newer than the history's last; from midnight of `now`.
 * Motion that began while the history was being read is in both: the
 * history's time is homeCore's, the live one the browser's, a moment later.
 * A live start within `SAME_MOTION_MS` of the history's last is that one —
 * a Hue sensor holds its motion for about ten seconds, so it can't be a
 * new one.
 */
export const SAME_MOTION_MS = 10_000;
export function motionToday(history, live, now = new Date()) {
	const midnight = new Date(now);
	midnight.setHours(0, 0, 0, 0);
	const from = midnight.getTime();
	const last = history.length ? Date.parse(history[history.length - 1].at) : -Infinity;
	return [...history, ...live.filter((m) => Date.parse(m.at) > last + SAME_MOTION_MS)].filter((m) => Date.parse(m.at) >= from);
}

/**
 * Each of a remote's `buttons`' last press, `{ at, how }` by its name: from
 * the presses history gave when the panel opened and those seen live since
 * (`{ at, value }`, the value as `last_press` says it: "Brighter held"). A
 * button's "down" only starts a press, so it is not one.
 */
export function lastPresses(buttons, ...lists) {
	const out = {};
	for (const p of lists.flat()) {
		const v = String(p?.value ?? '');
		const b = buttons.find((name) => v.startsWith(`${name} `));
		if (!b || v.endsWith(' down')) continue;
		if (!out[b] || Date.parse(p.at) > Date.parse(out[b].at)) out[b] = { at: p.at, how: v.slice(b.length + 1) };
	}
	return out;
}

/**
 * A room selector as the plugin compares it: small letters, each run of
 * anything but letters and digits one `_`, none at the ends. "Mom & Dad"
 * and a saved `mom___dad` are then the same room.
 */
export const squeeze = (s) =>
	String(s ?? '')
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, '_')
		.replace(/^_+|_+$/g, '');

/** The selector the page writes for a room or zone (`rooms` query row). */
// Its grouped light's id where the plugin says it: one room, whatever
// another bridge's room or a zone is called.
export const roomSelector = (r) =>
	typeof r.grouped_light_id === 'string' && r.grouped_light_id ? r.grouped_light_id : `${r.kind}:${squeeze(r.name)}`;

/**
 * Whether `selector`, from the plugin's settings, names room `r` (a `rooms`
 * query row) in any form the plugin takes: its grouped light's resource id
 * (the end of its device id, known while it is published), its name, or
 * `room:`/`zone:` and its name.
 */
export function roomMatches(selector, r) {
	const s = String(selector ?? '')
		.trim()
		.toLowerCase();
	if (!s || !r) return false;
	// Its grouped light's id: said by the plugin (also for a room that is
	// not a device), else read off its device id.
	const id = typeof r.device_id === 'string' ? r.device_id : '';
	const rid =
		typeof r.grouped_light_id === 'string'
			? r.grouped_light_id.toLowerCase()
			: id.includes('_')
				? id.slice(id.lastIndexOf('_') + 1).toLowerCase()
				: '';
	if (rid && s === rid) return true;
	// The plugin's own rule: `room:`/`zone:` must be its kind, the rest its
	// name squeezed; a bare selector is its name squeezed.
	const kinded = /^([^:]*):(.*)$/.exec(s);
	if (kinded) return kinded[1] === r.kind && !!squeeze(kinded[2]) && squeeze(kinded[2]) === squeeze(r.name);
	return !!squeeze(s) && squeeze(s) === squeeze(r.name);
}

/**
 * The settings to patch (only the keys that change) so room `r` is, or is
 * not, a device of its own. The plugin publishes a room when
 * `publish_grouped_lights` (every room) is on or `publish_grouped_lights_for`
 * names it, unless `skip_grouped_lights_for` names it: a skip always wins.
 * So on takes it out of the skips, and names it unless every room is
 * published already; off takes out each name of it, and skips it when every
 * room is published.
 */
export function roomSwitch(hue, r, on) {
	const list = (k) => (Array.isArray(hue?.[k]) ? hue[k] : []);
	const every = hue?.publish_grouped_lights === true;
	const pub = list('publish_grouped_lights_for');
	const skip = list('skip_grouped_lights_for');
	const mine = (s) => roomMatches(s, r);
	const out = {};
	if (on) {
		if (skip.some(mine)) out.skip_grouped_lights_for = skip.filter((s) => !mine(s));
		if (!every && !pub.some(mine)) out.publish_grouped_lights_for = [...pub, roomSelector(r)];
	} else {
		if (pub.some(mine)) out.publish_grouped_lights_for = pub.filter((s) => !mine(s));
		if (every && !skip.some(mine)) out.skip_grouped_lights_for = [...skip, roomSelector(r)];
	}
	return out;
}

/**
 * A gradient's points to offer: the light's own (`have`, as colours), padded
 * with the last to as many as it can show (`gradient_points_capable`), at
 * least two; three when it has not said. Capped at three, a lamp of five
 * offered three while its text said five.
 */
export function gradientPoints(have, capable, fallback) {
	// Hue takes at most five.
	const n = capable > 1 ? Math.min(capable, 5) : 3;
	const base = have.length ? have : [fallback];
	return Array.from({ length: Math.max(have.length, n) }, (_, i) => base[i] ?? base[base.length - 1]);
}

/**
 * A "Hue scenes" card's rooms with `rid` ticked or unticked. The last one
 * stays: with none chosen the card falls back to its first room, so
 * unticking the only one changed nothing anyone could see.
 */
export function toggleCardRoom(rooms, rid) {
	if (!rooms.includes(rid)) return [...rooms, rid];
	return rooms.length > 1 ? rooms.filter((r) => r !== rid) : rooms;
}

/**
 * The page's rooms after the plugin's last answer to `rooms`, and what to
 * say. Just after a restart an answer that lists nothing means the plugin
 * has not synced yet, so the old list stays and nothing is said; with no
 * old list there is nothing to keep, and none is what it has.
 */
export function roomsRead(r, old, restarted = false) {
	if (!r.ok) return { rooms: old, error: `Could not read the rooms: ${r.error}` };
	const list = r.data?.rooms ?? [];
	if (restarted && !list.length && old.length) return { rooms: old, error: '' };
	return { rooms: list, error: '' };
}

// A value as text with its keys in order, so two configs with the same
// settings read the same however they were built.
const settled = (v) =>
	Array.isArray(v)
		? `[${v.map(settled).join(',')}]`
		: v && typeof v === 'object'
			? `{${Object.keys(v)
					.sort()
					.map((k) => `${JSON.stringify(k)}:${settled(v[k])}`)
					.join(',')}}`
			: JSON.stringify(v ?? null);

/**
 * Whether the config handed to a card's settings is one of those they
 * saved (`sent`), coming back. Anything else is another card's, or changed
 * from elsewhere, and the settings' working copy must go.
 */
export const isEcho = (sent, config) => sent.some((s) => settled(s) === settled(config ?? {}));
