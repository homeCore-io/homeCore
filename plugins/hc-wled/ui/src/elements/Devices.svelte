<svelte:options customElement={{ tag: 'hc-wled-devices', props: { host: { type: 'Object' } } }} />

<!-- WLED's controllers, on its plugin page's Devices tab. -->
<script lang="ts">
	import type { Host } from '#lib/host.js';
	import WledDevices from '#lib/components/plugins/WledDevices.svelte';
	import { start } from './adopt.js';

	let { host: hc }: { host: Host } = $props();
	const me = $host();
	// Before the screen draws: its parts read the host as they start.
	start(me, hc);
	$effect(() => start(me, hc));
</script>

{#if hc}<WledDevices />{/if}
