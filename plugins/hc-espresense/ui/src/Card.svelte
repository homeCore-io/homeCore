<svelte:options
	customElement={{
		tag: 'hc-espresense-card',
		props: {
			host: { type: 'Object' },
			deviceId: { type: 'String', attribute: 'device-id' },
			form: { type: 'String' }
		},
		extend: (C) =>
			class extends C {
				/** A room this plugin watches (its node's devices keep the app's card). */
				static accepts(device) {
					return device?.device_type === 'occupancy_sensor';
				}
			}
	}}
/>

<!-- A room's card: who is in it, and whose room it is now. -->
<script>
	import { adopt } from './lib/espresense.js';

	let { host: hc, deviceId, form = 'standard' } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const dev = $derived(devices.find((d) => d.device_id === deviceId));
	const a = $derived(dev?.attributes ?? {});
	const name = $derived(dev ? hc.devices.label(dev) : '');
	const who = $derived(Array.isArray(a.occupants) ? a.occupants : []);
	const off = $derived(dev?.available === false);
	// Everyone but the one who has the room: only one of them, if two share a name.
	function others(all, name) {
		const i = all.indexOf(name);
		return i < 0 ? all : [...all.slice(0, i), ...all.slice(i + 1)];
	}
	const line = $derived(
		off
			? 'Its node is offline'
			: !who.length
				? 'Empty'
				: a.active_person_name && who.length > 1
					? `${a.active_person_name}’s, with ${others(who, a.active_person_name).join(', ')}`
					: who.join(', ')
	);
</script>

{#if dev}
	<div class="hc-tile {form}" class:lit={who.length > 0} class:off>
		<span class="hc-tile-name">{name}</span>
		<span class="hc-tile-state">{line}</span>
		{#if form === 'large' && a.scene_error}<span class="hc-tile-state bad">{a.scene_error}</span>{/if}
	</div>
{/if}

<style>
	.off {
		opacity: 0.6;
	}
	.bad {
		color: var(--hc-bad, #c0392b);
	}
</style>
