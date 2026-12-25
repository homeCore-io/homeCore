<!-- A room's scenes as tiles of their colours; the running one is marked,
     and a tap applies it. -->
<script>
	import { SvelteSet } from 'svelte/reactivity';
	import { paletteOf } from './hue.js';

	let { hc, scenes, columns = 2, compact = false, where = false, options = {}, onerror, onstart } = $props();
	// Every scene still being applied: one tap's answer must not un-dim
	// another, and a second tap on the same one sent it again and started a
	// long fade over.
	const busy = new SvelteSet();

	// The error goes to the `onerror` of the tap: a panel moved on to another
	// device hands a new one, which must not hear of the last device's scene.
	// `onstart` lets the panel let go of the last tap's error.
	async function apply(scene) {
		const id = scene.device_id;
		if (busy.has(id)) return;
		const tell = onerror;
		onstart?.();
		busy.add(id);
		const r = await hc.command(id, { action: 'activate', ...options });
		busy.delete(id);
		if (!r.ok) tell?.(r.error);
	}
</script>

<div class="tiles" class:compact style:grid-template-columns={`repeat(${columns}, minmax(0, 1fr))`}>
	{#each scenes as s (s.device_id)}
		<button
			class="scene"
			class:on={s.attributes.active === true}
			class:busy={busy.has(s.device_id)}
			aria-pressed={s.attributes.active === true}
			aria-busy={busy.has(s.device_id)}
			onclick={() => apply(s)}
		>
			<span class="pal">
				{#each paletteOf(s) as c, i (i)}<span style:background={c}></span>{/each}
			</span>
			<b>{hc.devices.label(s)}</b>
			{#if s.attributes.smart}<span class="where">Changes through the day</span>{/if}
			{#if where}<span class="where">{s.attributes.group_name}</span>{/if}
		</button>
	{/each}
</div>

<style>
	.tiles {
		display: grid;
		gap: var(--space-2);
	}
	.scene {
		display: flex;
		flex-direction: column;
		gap: 6px;
		padding: var(--space-2);
		border-radius: var(--r-m);
		border: 1px solid var(--line);
		background: var(--surface);
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
		min-width: 0;
	}
	/* The running scene: lit, so the lit color. */
	.scene.on {
		border-color: var(--state-on);
		box-shadow: inset 0 0 0 1px var(--state-on);
	}
	.scene.busy {
		opacity: 0.6;
	}
	.pal {
		display: flex;
		height: 34px;
		border-radius: var(--r-s);
		overflow: hidden;
	}
	.compact .pal {
		height: 24px;
	}
	.pal span {
		flex: 1;
	}
	b {
		font-size: var(--text-body);
		font-weight: 600;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.compact b {
		font-size: var(--text-small);
	}
	.where {
		font-size: var(--text-label);
		color: var(--ink-muted);
	}
</style>
