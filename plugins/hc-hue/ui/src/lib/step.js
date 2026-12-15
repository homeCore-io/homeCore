// The automation step on Hue devices, in words and as homeCore keeps it.
// Pure, so the editor's sentence and the form agree, and tests can say so.
import { effectName, fadeWords, hexToXy } from './hue.js';

const LOOK_KEYS = new Set(['on', 'brightness_pct', 'brightness_step', 'color_temp', 'color_xy', 'effect', 'transition_ms']);

/** What a step does: `scene`, `look`, `flash`, `pulse`, `power` — or null
 * for something this form cannot say (left to the generic form). On a scene
 * device (`type` 'scene') a step without an action is the scene, its fade
 * or brightness: a scene has no look of its own to set. */
export function kindOf(v, type) {
	if (!v || typeof v !== 'object') return null;
	if (type === 'scene' && v.action === undefined) return 'scene';
	if (v.action === 'activate' || v.action === 'activate_scene' || v.action === 'apply_scene') return 'scene';
	if (v.action === 'signal') return 'flash';
	if (v.action === 'breathe') return 'pulse';
	if (v.action !== undefined) return null;
	const keys = Object.keys(v);
	if (!keys.length) return null;
	if (!keys.every((k) => LOOK_KEYS.has(k))) return null;
	if (keys.every((k) => k === 'on' || k === 'transition_ms')) return 'power';
	return 'look';
}

/** The kind the editor shows: what the step reads as, else a scene on a
 * scene device and a look elsewhere. A look left with no colour or
 * brightness (`{on: true, transition_ms}`) reads as on or off; while the
 * person is in the look they `picked`, it stays a look, so the tab does not
 * jump away under them. */
export function shownKind(v, type, picked) {
	const k = kindOf(v, type) ?? (type === 'scene' ? 'scene' : 'look');
	return picked === 'look' && k === 'power' ? 'look' : k;
}

const WHITE_WORDS = [
	[2400, 'candlelight'],
	[3200, 'warm white'],
	[4500, 'neutral white'],
	[5600, 'cool white'],
	[99999, 'daylight']
];
export const whiteWord = (k) => WHITE_WORDS.find(([max]) => k <= max)[1];

const fading = (ms) => (ms === undefined ? '' : ms ? `, fading over ${fadeWords(ms)}` : ', instantly');

/** The step as a sentence, `{devices}` where the devices' names go.
 * `sceneName(rid)` names a scene recalled through a light or room. */
export function sentence(v, sceneName = () => undefined, type) {
	switch (kindOf(v, type)) {
		case 'scene': {
			const named = v.scene_id ? sceneName(v.scene_id) : undefined;
			const what =
				v.action === 'apply_scene'
					? `set {devices} as in “${named ?? 'a scene'}”`
					: v.scene_id
						? `apply “${named ?? 'a scene'}” in {devices}`
						: 'apply {devices}';
			const how = [v.dynamic ? 'its colours moving' : '', v.brightness_pct ? `at ${v.brightness_pct} %` : '']
				.filter(Boolean)
				.join(', ');
			return `${what}${how ? `, ${how}` : ''}${fading(v.transition_ms)}`;
		}
		case 'flash':
			return `flash {devices}${v.kind === 'alternating' ? ' in two colours' : v.colors?.length ? ' in a colour' : ''} for ${fadeWords((v.duration_secs ?? 5) * 1000)}, then put them back`;
		case 'pulse':
			return 'pulse {devices} once';
		case 'power':
			return `turn {devices} ${v.on ? 'on' : 'off'}${fading(v.transition_ms)}`;
		case 'look': {
			const parts = [];
			if (v.effect && v.effect !== 'no_effect') parts.push(`the ${effectName(v.effect).toLowerCase()} effect`);
			else if (v.effect === 'no_effect') parts.push('no effect');
			if (v.color_temp) parts.push(whiteWord(v.color_temp));
			if (v.color_xy) parts.push('a colour');
			if (v.brightness_pct !== undefined) parts.push(`${v.brightness_pct} %`);
			if (v.brightness_step) parts.push(`${Math.abs(v.brightness_step)} % ${v.brightness_step > 0 ? 'brighter' : 'dimmer'}`);
			if (!parts.length) return `turn {devices} on${fading(v.transition_ms)}`;
			const [first, ...rest] = parts;
			const say = rest.length ? `${first} at ${rest.join(', ')}` : first;
			return `set {devices} to ${say}${fading(v.transition_ms)}`;
		}
		default:
			return undefined;
	}
}

/** A scene step as the device it sets takes it: a light its part of the
 * scene (`apply_scene`), a room or zone the whole scene (`activate`), a scene
 * device itself (`activate`, naming no other scene). Without this a fade
 * chosen on a scene device saved a bare `{transition_ms}`, and a light's
 * step kept for a room asked the room for `apply_scene`, which it refuses. */
export function fitStep(state, type) {
	if (kindOf(state, type) !== 'scene') return state;
	if (type === 'scene') {
		const { scene_id: _, ...rest } = state;
		return { ...rest, action: state.action === 'activate_scene' ? 'activate_scene' : 'activate' };
	}
	if (type === 'light') return { ...state, action: 'apply_scene' };
	if (type === 'group') return { ...state, action: 'activate' };
	return state;
}

/** Whether `d` is the scene a step names: `scene_id` is the Hue scene's id
 * (`resource_id`) or, as the generic form saves it, its homeCore device id. */
export const isScene = (d, id) =>
	!!id && d?.device_type === 'scene' && (d.attributes?.resource_id === id || d.device_id === id);

/** `sentence`'s scene namer over `devices`, `label` naming one. */
export const sceneNamer = (devices, label) => (id) => {
	const s = devices.find((d) => isScene(d, id));
	return s ? label(s) : undefined;
};

/** The kinds of flash to offer, in order: a light's own `signal_values`
 * (none when it reports none: it cannot flash), every kind for a room or
 * zone, which reports none of its own. */
export const SIGNAL_KINDS = ['on_off', 'on_off_color', 'alternating'];
export function flashKinds(device) {
	const own = device?.device_type === 'light' ? device.attributes?.signal_values : undefined;
	if (device?.device_type !== 'light') return SIGNAL_KINDS;
	return Array.isArray(own) ? SIGNAL_KINDS.filter((k) => own.includes(k)) : [];
}

/** What a look can set on `targets` (the step's devices): `white` when one
 * of them takes a colour temperature (`supports_color_temp`), `colour` when
 * one takes a colour (`supports_color_xy`); a room or zone says the same of
 * its lights. Before the devices are known, both, so a step is not shown
 * shorter than it is. */
export function looksOf(targets) {
	const known = (targets ?? []).filter(Boolean);
	if (!known.length) return { white: true, colour: true };
	return {
		white: known.some((d) => d.attributes?.supports_color_temp === true),
		colour: known.some((d) => d.attributes?.supports_color_xy === true)
	};
}

/** A new look for devices that can take `looks`: a warm white, else the
 * wheel's orange, else on at a brightness. */
export function firstLook(looks) {
	if (looks.white) return { on: true, color_temp: 2700, transition_ms: 2000 };
	if (looks.colour) return { on: true, color_xy: hexToXy('#ff8a3d'), transition_ms: 2000 };
	return { on: true, brightness_pct: 100, transition_ms: 2000 };
}

/** The step as homeCore keeps it: one SetDeviceState, or a Parallel of
 * them when it sets several devices. */
export function build(ids, state) {
	const one = (id) => ({ SetDeviceState: { device_id: id, state, track_event_value: false } });
	return ids.length === 1 ? one(ids[0]) : { Parallel: { actions: ids.map(one) } };
}
