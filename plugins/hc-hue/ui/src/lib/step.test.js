import { describe, expect, it } from 'vitest';
import { build, firstLook, fitStep, flashKinds, isScene, kindOf, looksOf, sceneNamer, sentence, shownKind, SIGNAL_KINDS } from './step.js';

describe('the Hue step', () => {
	it('knows what it can say, and leaves the rest', () => {
		expect(kindOf({ action: 'activate', scene_id: 'r1' })).toBe('scene');
		expect(kindOf({ on: false, transition_ms: 30000 })).toBe('power');
		expect(kindOf({ on: true, color_temp: 2700, brightness_pct: 40 })).toBe('look');
		expect(kindOf({ action: 'signal', kind: 'on_off', duration_secs: 5 })).toBe('flash');
		expect(kindOf({ raw: { method: 'PUT' } })).toBe(null);
		expect(kindOf({ action: 'refresh' })).toBe(null);
	});

	it('says each in words', () => {
		const name = (rid) => (rid === 'r1' ? 'Savanna sunset' : undefined);
		expect(sentence({ action: 'activate', scene_id: 'r1', transition_ms: 2000 }, name)).toBe(
			'apply “Savanna sunset” in {devices}, fading over 2 s'
		);
		expect(sentence({ on: true, color_temp: 2700, brightness_pct: 40, transition_ms: 5000 })).toBe(
			'set {devices} to warm white at 40 %, fading over 5 s'
		);
		expect(sentence({ on: false, transition_ms: 30000 })).toBe('turn {devices} off, fading over 30 s');
		expect(sentence({ action: 'signal', kind: 'on_off', duration_secs: 5 })).toBe(
			'flash {devices} for 5 s, then put them back'
		);
	});

	it('says a light’s part of a scene as that, not the whole room', () => {
		const name = (rid) => (rid === 'r1' ? 'Relax' : undefined);
		expect(kindOf({ action: 'apply_scene', scene_id: 'r1' })).toBe('scene');
		expect(sentence({ action: 'apply_scene', scene_id: 'r1' }, name)).toBe('set {devices} as in “Relax”');
	});

	it('says an instant fade, and none when the fade is left alone', () => {
		expect(sentence({ on: false, transition_ms: 0 })).toBe('turn {devices} off, instantly');
		expect(sentence({ on: false })).toBe('turn {devices} off');
	});

	it('sets several devices at once as one parallel step', () => {
		expect(build(['a'], { on: true })).toEqual({
			SetDeviceState: { device_id: 'a', state: { on: true }, track_event_value: false }
		});
		expect(build(['a', 'b'], { on: true }).Parallel.actions).toHaveLength(2);
	});
});

describe('a step on a scene device', () => {
	it('is the scene, whatever it sets first', () => {
		expect(kindOf({ transition_ms: 2000 }, 'scene')).toBe('scene');
		expect(kindOf({ brightness_pct: 50 }, 'scene')).toBe('scene');
		expect(kindOf({ dynamic: true }, 'scene')).toBe('scene');
		// On a light the same fade alone is still power.
		expect(kindOf({ transition_ms: 2000 })).toBe('power');
	});

	it('saves every edit as activate', () => {
		expect(fitStep({ transition_ms: 2000 }, 'scene')).toEqual({ transition_ms: 2000, action: 'activate' });
		expect(fitStep({ brightness_pct: 50 }, 'scene')).toEqual({ brightness_pct: 50, action: 'activate' });
		expect(fitStep({ dynamic: true }, 'scene')).toEqual({ dynamic: true, action: 'activate' });
		// Naming no other scene: on a scene device a scene_id would win.
		expect(fitStep({ action: 'apply_scene', scene_id: 'r1' }, 'scene')).toEqual({ action: 'activate' });
		expect(fitStep({ action: 'activate_scene' }, 'scene')).toEqual({ action: 'activate_scene' });
	});

	it('asks a room for the whole scene and a light for its part', () => {
		expect(fitStep({ action: 'apply_scene', scene_id: 'r1', transition_ms: 400 }, 'group')).toEqual({
			action: 'activate',
			scene_id: 'r1',
			transition_ms: 400
		});
		expect(fitStep({ action: 'activate', scene_id: 'r1' }, 'light')).toEqual({ action: 'apply_scene', scene_id: 'r1' });
		expect(fitStep({ on: false }, 'group')).toEqual({ on: false });
		expect(fitStep({ on: true, color_temp: 2700 }, 'light')).toEqual({ on: true, color_temp: 2700 });
	});
});

describe('the scene a step names', () => {
	const relax = { device_id: 'hue.b1_s1', device_type: 'scene', attributes: { resource_id: 'r1' } };
	const lamp = { device_id: 'hue.b1_l1', device_type: 'light', attributes: { resource_id: 'r9' } };
	const name = sceneNamer([lamp, relax], () => 'Relax');

	it('is found by its Hue id or its homeCore device id', () => {
		expect(isScene(relax, 'r1')).toBe(true);
		expect(isScene(relax, 'hue.b1_s1')).toBe(true);
		expect(isScene(relax, 'r2')).toBe(false);
		expect(isScene(relax, undefined)).toBe(false);
		expect(isScene(lamp, 'r9')).toBe(false);
	});

	it('is named either way in the sentence', () => {
		expect(sentence({ action: 'activate', scene_id: 'hue.b1_s1' }, name)).toBe('apply “Relax” in {devices}');
		expect(sentence({ action: 'apply_scene', scene_id: 'r1' }, name)).toBe('set {devices} as in “Relax”');
		expect(sentence({ action: 'activate', scene_id: 'other' }, name)).toBe('apply “a scene” in {devices}');
	});
});

describe('the flashes a step offers', () => {
	const light = (values) => ({ device_type: 'light', attributes: values === undefined ? {} : { signal_values: values } });

	it('are the light’s own signal_values', () => {
		expect(flashKinds(light(['no_signal', 'on_off']))).toEqual(['on_off']);
		expect(flashKinds(light(['alternating', 'on_off_color', 'on_off']))).toEqual(SIGNAL_KINDS);
		expect(flashKinds(light(['no_signal']))).toEqual([]);
	});

	it('are none for a light that says none, all of them for a room', () => {
		expect(flashKinds(light(undefined))).toEqual([]);
		expect(flashKinds({ device_type: 'group', attributes: { signal_values: ['on_off'] } })).toEqual(SIGNAL_KINDS);
		expect(flashKinds(undefined)).toEqual(SIGNAL_KINDS);
	});
});

describe('the sentence of a scene device’s step', () => {
	it('says the scene, not "off", for a fade alone', () => {
		const s = sentence({ transition_ms: 2000 }, () => undefined, 'scene');
		expect(s).not.toMatch(/off/);
		expect(s).toMatch(/2 s/);
	});
});

describe('the looks a step offers', () => {
	const dev = (supports_color_temp, supports_color_xy, device_type = 'light') => ({
		device_type,
		attributes: { supports_color_temp, supports_color_xy }
	});

	it('offers whites and colours only to devices that take them', () => {
		expect(looksOf([dev(true, true)])).toEqual({ white: true, colour: true });
		expect(looksOf([dev(true, false)])).toEqual({ white: true, colour: false });
		expect(looksOf([dev(false, true)])).toEqual({ white: false, colour: true });
		expect(looksOf([dev(false, false)])).toEqual({ white: false, colour: false });
	});

	it('takes a room’s word for its lights, and any of several devices', () => {
		expect(looksOf([dev(true, false, 'group')])).toEqual({ white: true, colour: false });
		expect(looksOf([dev(false, false), dev(false, true)])).toEqual({ white: false, colour: true });
	});

	it('offers both before the devices are known', () => {
		expect(looksOf([])).toEqual({ white: true, colour: true });
		expect(looksOf([undefined])).toEqual({ white: true, colour: true });
	});

	it('starts a look the devices can take', () => {
		expect(firstLook({ white: true, colour: true })).toEqual({ on: true, color_temp: 2700, transition_ms: 2000 });
		const colour = firstLook({ white: false, colour: true });
		expect(colour.color_temp).toBeUndefined();
		expect(colour.color_xy).toEqual({ x: expect.any(Number), y: expect.any(Number) });
		expect(kindOf(colour)).toBe('look');
		expect(firstLook({ white: false, colour: false })).toEqual({ on: true, brightness_pct: 100, transition_ms: 2000 });
	});
});

describe('the kind the editor shows', () => {
	it('stays a look when its colour is left, while the look was picked', () => {
		const left = { on: true, transition_ms: 2000 };
		expect(shownKind(left, 'light', 'look')).toBe('look');
		expect(shownKind(left, 'light', null)).toBe('power');
		expect(shownKind(left, 'light', 'power')).toBe('power');
		expect(shownKind({ action: 'signal', kind: 'on_off' }, 'light', 'look')).toBe('flash');
		expect(shownKind({}, 'scene', null)).toBe('scene');
	});
});
