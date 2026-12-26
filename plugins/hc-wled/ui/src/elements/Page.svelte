<svelte:options customElement={{ tag: 'hc-wled-page', props: { host: { type: 'Object' } } }} />

<!-- WLED's plugin page (Overview): figures, alerts, what spans its controllers, and its settings. -->
<script lang="ts">
	import type { Host } from '#lib/host.js';
	import WledControllers from '#lib/components/plugins/WledControllers.svelte';
	import { start } from './adopt.js';

	let { host: hc }: { host: Host } = $props();
	const me = $host();
	// Before the page draws: its parts read the host as they start.
	start(me, hc);
	$effect(() => start(me, hc));
</script>

{#if hc}<WledControllers />{/if}

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-wled-devices host={hc}></hc-wled-devices>{/if}

