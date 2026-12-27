<!-- A Roku drawn as its screen: the channel that is on fills it, with a bar
     for how far through; Home shows the tiles; off is dark with a standby
     light; one that does not answer is crossed. A tap opens the Roku. -->
<script>
	import Tile from './Tile.svelte';
	import { isTv, nowOf, positionNow, stateLine, tint } from './roku.js';

	/** `now`: the clock the position is worked from, ticked by the page. */
	let { hc, device, label = '', room = '', now = Date.now(), onopen } = $props();
	const n = $derived(nowOf(device));
	const where = $derived(n.kind === 'app' ? positionNow(device, now) : null);
	const share = $derived(where?.dur ? Math.min(1, where.pos / where.dur) : null);
	const saver = $derived(device?.attributes?.screensaver_active === true && n.kind !== 'off' && n.kind !== 'offline');
	const words = $derived(saver && !n.playing ? `${stateLine(device, now)} · screensaver` : stateLine(device, now));
</script>

<button class="roku {n.kind}" class:tv={isTv(device)} onclick={() => onopen?.(device)} aria-label={`${label}: ${words}`}>
	<span class="set">
		<!-- style-guard: data — a channel's own color, from roku.js -->
		<span class="glass" style:background={n.kind === 'app' ? tint(n.name) : undefined}>
			{#if n.kind === 'app'}
				<span class="art" class:dim={saver && !n.playing}><Tile {hc} app={n.app} radius={10} /></span>
				{#if n.playing}<span class="eq" aria-hidden="true"><i></i><i></i><i></i></span>{/if}
				{#if n.paused}<span class="tag">Paused</span>{/if}
			{:else if n.kind === 'input'}
				<svg viewBox="0 0 48 48" width="44" height="44" aria-hidden="true"><path d="M10 18h28v10a6 6 0 0 1-6 6H16a6 6 0 0 1-6-6zM18 18v-6M30 18v-6M24 34v6" /></svg>
				<span class="big">{n.name}</span>
				{#if n.live}<span class="tag">{n.live}</span>{/if}
			{:else if n.kind === 'home'}
				<span class="grid" class:dim={saver} aria-hidden="true"><i></i><i></i><i></i><i></i><i></i><i></i></span>
			{:else if n.kind === 'off'}
				<span class="standby" aria-hidden="true"></span>
			{:else}
				<svg viewBox="0 0 48 48" width="44" height="44" aria-hidden="true"><path class="cross" d="M14 14l20 20M34 14L14 34" /></svg>
			{/if}
			{#if share !== null}<span class="bar" aria-hidden="true"><i style:width={`${share * 100}%`}></i></span>{/if}
		</span>
		<span class="stand" aria-hidden="true"></span>
	</span>
	<span class="nm">{label}</span>
	<span class="hc-small">{words}</span>
	{#if room}<span class="hc-small room">{room}</span>{/if}
</button>

<style>
	.roku {
		all: unset;
		box-sizing: border-box;
		cursor: pointer;
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 2px;
		text-align: center;
		min-width: 0;
		padding: var(--space-2);
		border-radius: var(--r-l);
	}
	.roku:hover .glass {
		border-color: var(--line-strong);
	}
	.roku:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	.set {
		width: 100%;
		display: flex;
		flex-direction: column;
		align-items: center;
		margin-bottom: var(--space-2);
	}
	.glass {
		position: relative;
		width: 100%;
		aspect-ratio: 16 / 9;
		box-sizing: border-box;
		border: 3px solid var(--line-strong);
		border-radius: var(--r-m);
		background: var(--bg);
		overflow: hidden;
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		gap: var(--space-1);
		/* White reads on every channel tint, which are data. */
		color: var(--ink-muted);
	}
	.app .glass {
		box-shadow: 0 0 24px -6px var(--state-media);
		border-color: var(--state-media);
	}
	.stand {
		width: 34%;
		height: 6px;
		border-radius: 0 0 var(--r-s) var(--r-s);
		background: var(--line-strong);
	}
	/* A box or stick has no stand: it is the small thing under the picture. */
	.roku:not(.tv) .stand {
		width: 16%;
		height: 8px;
		margin-top: 3px;
		border-radius: var(--r-s);
	}
	.art {
		width: 46%;
		/* style-guard: ok over a channel's own color, which is data, only a dark wash reads */
		filter: drop-shadow(0 4px 10px rgba(0, 0, 0, 0.45));
	}
	.dim {
		opacity: 0.45;
	}
	.big {
		font-weight: 600;
		color: var(--ink);
		font-size: var(--text-small);
	}
	.tag {
		position: absolute;
		top: var(--space-2);
		left: var(--space-2);
		padding: 2px var(--space-2);
		border-radius: var(--r-pill);
		/* style-guard: ok over a channel's own color, which is data, only a dark wash reads */
		background: rgba(0, 0, 0, 0.55);
		color: white;
		font-size: var(--text-small);
	}
	svg {
		fill: none;
		stroke: currentColor;
		stroke-width: 1.8;
		stroke-linecap: round;
		stroke-linejoin: round;
	}
	.cross {
		stroke: var(--state-bad);
	}
	.offline .glass {
		border-style: dashed;
	}
	.standby {
		position: absolute;
		right: var(--space-2);
		bottom: var(--space-2);
		width: 6px;
		height: 6px;
		border-radius: var(--r-pill);
		background: var(--state-bad);
		opacity: 0.8;
	}
	.grid {
		display: grid;
		grid-template-columns: repeat(3, 1fr);
		gap: 6%;
		width: 62%;
	}
	.grid i {
		aspect-ratio: 4 / 3;
		border-radius: var(--r-s);
		background: var(--track-off);
	}
	.grid i:first-child {
		background: var(--state-media);
		opacity: 0.7;
	}
	.bar {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		height: 4px;
		/* style-guard: ok over a channel's own color, which is data, only a dark wash reads */
		background: rgba(0, 0, 0, 0.4);
	}
	.bar i {
		display: block;
		height: 100%;
		background: white;
	}
	.eq {
		position: absolute;
		right: var(--space-2);
		top: var(--space-2);
		display: flex;
		align-items: flex-end;
		gap: 2px;
		height: 14px;
	}
	.eq i {
		width: 3px;
		height: 100%;
		border-radius: var(--r-pill);
		background: white;
		transform-origin: bottom;
		animation: eq 0.9s ease-in-out infinite;
	}
	.eq i:nth-child(2) {
		animation-delay: -0.3s;
	}
	.eq i:nth-child(3) {
		animation-delay: -0.6s;
	}
	.nm {
		font-weight: 600;
		max-width: 100%;
		overflow-wrap: anywhere;
	}
	.room {
		color: var(--ink-muted);
	}
	@keyframes eq {
		50% {
			transform: scaleY(0.3);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.eq i {
			animation: none;
		}
	}
</style>
