<!-- One thermostat as a dial: the arc is filled up to what it reads now, a
     knob marks what it is set to, and the stretch between the two flows
     toward the knob while it runs. Lit while it heats or cools, dim when it
     is off or not answering. The same drawing in hc-thermostat, hc-nuheat
     and hc-mysa (see lib/dial.js). Every number arrives as text already in
     the person's unit; the places on the arc are 0 to 1. -->
<script>
	import { arcPath, pointAt, split } from './dial.js';

	let { now = '', target = '', nowAt = null, targetAt = null, tone = 'heat', active = false, caption = '', word = '', size = 168 } = $props();

	const R = 48;
	const track = arcPath(0, 1, R);
	const fill = $derived(arcPath(0, Math.max(nowAt ?? 0, 0.004), R));
	const gap = $derived(nowAt === null || targetAt === null ? '' : arcPath(nowAt, targetAt, R));
	const knob = $derived(targetAt === null ? null : pointAt(targetAt, R));
	const tip = $derived(nowAt === null ? null : pointAt(nowAt, R));
	const figure = $derived(split(now));
	const lit = $derived(active && (tone === 'heat' || tone === 'cool'));
</script>

<span class={['dial', tone, { lit, back: targetAt !== null && nowAt !== null && targetAt < nowAt }]} style:--size="{size}px">
	{#if lit && nowAt !== null}
		<svg class="glow" viewBox="0 0 120 120" aria-hidden="true"><path d={fill} /></svg>
	{/if}
	<svg viewBox="0 0 120 120" aria-hidden="true">
		<path class="track" d={track} />
		{#if gap}<path class="gap" d={gap} />{/if}
		{#if nowAt !== null}<path class="fill" d={fill} />{/if}
		{#if tip}<circle class="tip" cx={tip.x} cy={tip.y} r="2.200" />{/if}
		{#if knob}<circle class="knob" cx={knob.x} cy={knob.y} r="5.500" />{/if}
	</svg>
	<span class="mid">
		{#if caption}<span class="cap">{caption}</span>{/if}
		{#if now}
			<span class="now">{figure.n}<small>{figure.unit}</small></span>
		{:else}
			<span class="none">No reading</span>
		{/if}
		{#if word}<span class="word">{word}</span>{:else if target}<span class="word">set to <b>{target}</b></span>{/if}
	</span>
</span>

<style>
	.dial {
		--c: var(--state-on);
		--ci: var(--state-on-ink);
		position: relative;
		display: inline-grid;
		place-items: center;
		width: var(--size);
		/* The arc is open at the bottom: no room kept for what isn't drawn. */
		height: calc(var(--size) * 0.9);
		flex: none;
	}
	.cool {
		--c: var(--state-info);
		--ci: var(--state-info-ink);
	}
	svg {
		position: absolute;
		top: 0;
		left: 0;
		width: var(--size);
		height: var(--size);
		fill: none;
		overflow: visible;
	}
	path {
		stroke-linecap: round;
		stroke-width: 9;
	}
	.track {
		stroke: var(--track-off);
		opacity: 0.55;
	}
	/* Idle: its color, held back. Running: the whole of it. */
	.fill {
		stroke: color-mix(in srgb, var(--c) 72%, var(--track-off));
		transition: stroke 0.4s;
	}
	.lit .fill {
		stroke: var(--c);
	}
	.gap {
		stroke: color-mix(in srgb, var(--c) 70%, transparent);
		stroke-width: 3;
		stroke-dasharray: 1 7;
	}
	.lit .gap {
		stroke: var(--c);
		animation: flow 1.1s linear infinite;
	}
	.lit.back .gap {
		animation-direction: reverse;
	}
	.tip {
		fill: var(--surface);
		opacity: 0.85;
	}
	.knob {
		fill: var(--surface);
		stroke: var(--ci);
		stroke-width: 3;
	}
	.glow {
		filter: blur(7px);
		animation: glow 2.6s ease-in-out infinite;
	}
	.glow path {
		stroke: var(--c);
		stroke-width: 12;
	}
	.off,
	.away {
		--c: var(--track-off);
		--ci: var(--ink-muted);
	}
	.off .fill,
	.away .fill {
		stroke: var(--ink-muted);
		opacity: 0.45;
	}
	.off .gap,
	.away .gap,
	.away .tip {
		display: none;
	}
	.away .track {
		stroke-dasharray: 2 9;
		stroke-width: 5;
		opacity: 1;
	}
	.away .fill {
		display: none;
	}
	.away .knob {
		stroke: var(--state-bad);
	}
	.mid {
		position: relative;
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 1px;
		max-width: 64%;
		margin-top: calc(var(--size) * 0.06);
		text-align: center;
		line-height: 1.15;
	}
	.cap {
		font-size: var(--text-label);
		font-weight: 600;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--ink-muted);
	}
	.now {
		font-size: var(--text-title);
		font-weight: 700;
		letter-spacing: -0.02em;
		color: var(--ink);
		white-space: nowrap;
	}
	.now small {
		font-size: var(--text-note);
		font-weight: 600;
		color: var(--ink-2);
		vertical-align: 0.75em;
		margin-left: 1px;
	}
	.none {
		font-size: var(--text-body);
		font-weight: 600;
		color: var(--ink-muted);
	}
	.word {
		font-size: var(--text-small);
		color: var(--ink-2);
		white-space: nowrap;
	}
	.word b {
		font-weight: 700;
		color: var(--ink);
	}
	.lit .word b {
		color: var(--ci);
	}
	.off .now,
	.away .now {
		color: var(--ink-muted);
	}
	.away .word {
		color: var(--state-bad-ink, var(--state-bad));
		font-weight: 600;
	}
	@keyframes flow {
		from {
			stroke-dashoffset: 8;
		}
		to {
			stroke-dashoffset: 0;
		}
	}
	@keyframes glow {
		0%,
		100% {
			opacity: 0.3;
		}
		50% {
			opacity: 0.8;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.gap,
		.glow {
			animation: none !important;
		}
		.glow {
			opacity: 0.55;
		}
	}
</style>
