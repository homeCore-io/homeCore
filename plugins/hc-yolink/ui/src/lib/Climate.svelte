<!-- One temperature sensor on the Overview: what it reads now, its humidity,
     and its line over the last day, with the day's range. The line grows as
     new readings arrive; it is never fetched again. -->
<script>
	import { untrack } from 'svelte';
	import { num, temp } from './yolink.js';
	import { spark } from './overview.js';

	let { hc, name = '', temperature, humidity, points, flag = '', quiet = false, units = 0, onopen } = $props();

	// Readings that arrive while the page is open, after the day that was read.
	let live = $state.raw([]);
	$effect(() => {
		const v = num(temperature);
		if (v === undefined) return;
		untrack(() => (live = [...live.slice(-240), { at: new Date().toISOString(), value: v }]));
	});
	const s = $derived(spark([...(points ?? []), ...live], 240, 48));
	const fmt = (c) => (void units, temp(hc, c));
	const now = $derived(fmt(temperature));
	const range = $derived(s.line && s.lo !== s.hi ? `${fmt(s.lo)} to ${fmt(s.hi)}` : '');
	const damp = $derived(num(humidity));
</script>

<button type="button" class={['climate', { quiet, flagged: !!flag }]} onclick={onopen}>
	<span class="top">
		<span class="name">{name}</span>
		{#if quiet}<span class="flag">Not reporting</span>{:else if flag}<span class="flag">{flag}</span>{/if}
	</span>
	<span class="now">
		<span class="deg">{now}</span>
		{#if damp !== undefined}
			<span class="damp"
				><svg width="11" height="13" viewBox="0 0 12 14" aria-hidden="true"><path d="M6 1c2.200 3 4 5 4 7.500a4 4 0 0 1-8 0C2 6 3.800 4 6 1z" fill="currentColor" /></svg>{Math.round(damp)}%</span
			>
		{/if}
	</span>
	<svg class="line" viewBox="0 0 240 48" preserveAspectRatio="none" role="img" aria-label={range ? `The last day: ${range}` : 'Not enough readings for a line yet'}>
		{#if s.line}
			<path class="fill" d={s.fill} />
			<path class="stroke" d={s.line} vector-effect="non-scaling-stroke" />
		{:else}
			<path class="none" d="M0 24h240" vector-effect="non-scaling-stroke" />
		{/if}
	</svg>
	<span class="hc-small">{points === undefined ? 'Reading the last day' : range ? `Last day: ${range}` : s.line ? 'Steady over the last day' : 'No line yet. It draws as readings arrive.'}</span>
</button>

<style>
	.climate {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		min-width: 0;
		padding: var(--space-3);
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		background: var(--bg);
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.climate:hover {
		border-color: var(--line-strong);
	}
	.top {
		display: flex;
		align-items: baseline;
		justify-content: space-between;
		gap: var(--space-2);
	}
	.name {
		font-weight: 600;
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.flag {
		flex: none;
		font-size: var(--text-small);
		font-weight: 600;
		color: var(--state-bad-ink);
	}
	.now {
		display: flex;
		align-items: baseline;
		flex-wrap: wrap;
		gap: 0 var(--space-3);
	}
	.deg {
		font-size: var(--text-section);
		line-height: 28px;
		font-weight: 700;
		font-variant-numeric: tabular-nums;
	}
	.damp {
		display: inline-flex;
		align-items: center;
		gap: 3px;
		font-size: var(--text-small);
		font-weight: 600;
		color: var(--ink-muted);
	}
	.line {
		margin-top: auto;
		width: 100%;
		height: 48px;
		display: block;
	}
	.stroke {
		fill: none;
		stroke: var(--accent);
		stroke-width: 2;
		stroke-linejoin: round;
		stroke-linecap: round;
	}
	.fill {
		fill: color-mix(in srgb, var(--accent) 14%, transparent);
	}
	.none {
		stroke: var(--line-strong);
		stroke-width: 1.500;
		stroke-dasharray: 4 5;
		fill: none;
	}
	.flagged .stroke {
		stroke: var(--state-bad);
	}
	.flagged .fill {
		fill: color-mix(in srgb, var(--state-bad) 14%, transparent);
	}
	.flagged {
		border-color: var(--state-bad);
	}
	.quiet .deg,
	.quiet .line {
		opacity: 0.45;
	}
</style>
