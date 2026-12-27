<!-- The house as Lutron has it now: a card a room, and in it each light,
     switch, fan and shade drawn as it is. A tap opens the device. -->
<script>
	import { levelOf, stateWords, turnSeconds } from './board.js';

	/** `rooms` from `roomsOf`; `label(d)`; `onopen(d)`. */
	let { rooms = [], label = (d) => d.name, onopen } = $props();
</script>

<div class="board">
	{#each rooms as r (r.name)}
		<section class="room" class:lit={r.on > 0}>
			<header>
				<h3>{r.name || 'No room yet'}</h3>
				{#if r.occupied}<span class="hc-chip here">Someone here</span>{/if}
				<span class="hc-small">{r.on ? `${r.on} of ${r.loads.length} on` : 'All off'}</span>
			</header>
			<div class="loads">
				{#each r.loads as d (d.device_id)}
					{@const level = d.available === false ? 0 : levelOf(d)}
					{@const kind = d.device_type}
					<button class="load" class:on={level > 0} class:gone={d.available === false} onclick={() => onopen?.(d)} aria-label={`${label(d)}: ${stateWords(d)}`}>
						<svg viewBox="0 0 48 48" width="48" height="48" aria-hidden="true">
							{#if kind === 'light'}
								<!-- style-guard: data — the glow is the dimmer's own level -->
								<circle class="glow" cx="24" cy="20" r="19" style:opacity={level * 0.45} />
								<path class="bulb" d="M24 7a12 12 0 0 0-7 21.8V33h14v-4.2A12 12 0 0 0 24 7z" style:fill-opacity={level ? 0.35 + level * 0.65 : 0} />
								<path class="base" d="M19 37h10M20.5 41h7" />
							{:else if kind === 'fan'}
								<g class="blades" style:animation-duration={`${turnSeconds(level)}s`} class:still={level === 0}>
									<path d="M24 24c-2-7 1-14 6-15 4 5 1 12-6 15z" />
									<path d="M24 24c7 2 12 7 10 12-6 1-11-5-10-12z" />
									<path d="M24 24c-5 5-12 6-15 2 2-6 9-8 15-2z" />
								</g>
								<circle class="hubcap" cx="24" cy="24" r="3.4" />
							{:else if kind === 'cover'}
								<rect class="frame" x="9" y="7" width="30" height="34" rx="2" />
								<rect class="shade" x="11" y="9" width="26" height={Math.max(2, 30 * (1 - level))} />
								<path class="base" d="M9 24h30" opacity="0.35" />
							{:else}
								<rect class="frame" x="13" y="5" width="22" height="38" rx="4" />
								<rect class="rocker" x="17" y="9" width="14" height="30" rx="2" />
								<rect class="half" x="17" y={level ? 9 : 24} width="14" height="15" rx="2" />
							{/if}
							{#if d.available === false}<path class="cross" d="M10 10l28 28M38 10L10 38" />{/if}
						</svg>
						<span class="nm">{label(d)}</span>
						<span class="hc-small st">{stateWords(d)}</span>
					</button>
				{/each}
			</div>
		</section>
	{/each}
</div>

<style>
	/* Columns, not a grid: rooms differ in height, and a grid row would
	   stretch a one-light room to match a six-light one. */
	.board {
		columns: 250px;
		column-gap: var(--space-3);
	}
	.room {
		border: 1px solid var(--line);
		border-radius: var(--r-l);
		background: var(--surface-2);
		padding: var(--space-3);
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		min-width: 0;
		break-inside: avoid;
		margin-bottom: var(--space-3);
	}
	.room.lit {
		border-color: var(--state-on);
	}
	header {
		display: flex;
		align-items: baseline;
		flex-wrap: wrap;
		gap: var(--space-1) var(--space-2);
	}
	h3 {
		margin: 0;
		font-size: var(--text-label);
		font-weight: 600;
		flex: 1 1 auto;
	}
	.here {
		color: var(--state-good);
	}
	.loads {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(84px, 1fr));
		gap: var(--space-2);
	}
	.load {
		all: unset;
		box-sizing: border-box;
		cursor: pointer;
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 2px;
		padding: var(--space-2) var(--space-1);
		border-radius: var(--r-m);
		border: 1px solid transparent;
		text-align: center;
		min-width: 0;
		color: var(--ink-muted);
	}
	.load:hover {
		border-color: var(--line-strong);
	}
	.load:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	.load.on {
		background: var(--state-on-bg);
		color: var(--state-on);
	}
	.nm {
		color: var(--ink);
		font-size: var(--text-small);
		font-weight: 600;
		max-width: 100%;
		overflow-wrap: anywhere;
		line-height: 1.25;
	}
	.load.on .st {
		color: var(--state-on-ink);
	}
	.load.gone {
		opacity: 0.6;
	}
	svg {
		fill: none;
		stroke: currentColor;
		stroke-width: 1.6;
		stroke-linecap: round;
		stroke-linejoin: round;
	}
	.glow {
		fill: var(--state-on);
		stroke: none;
	}
	.bulb {
		fill: var(--state-on);
	}
	.blades {
		transform-origin: 24px 24px;
		animation: turn linear infinite;
	}
	.blades.still {
		animation: none;
	}
	.load.on .blades path {
		fill: var(--state-on);
		fill-opacity: 0.45;
	}
	.hubcap {
		fill: var(--surface-2);
	}
	.shade {
		fill: currentColor;
		fill-opacity: 0.35;
		stroke: none;
	}
	.rocker {
		stroke-opacity: 0.5;
	}
	.half {
		fill: currentColor;
		fill-opacity: 0.2;
		stroke: none;
	}
	.load.on .half {
		fill: var(--state-on);
		fill-opacity: 0.8;
	}
	.cross {
		stroke: var(--state-bad);
		stroke-width: 2;
	}
	@keyframes turn {
		to {
			transform: rotate(360deg);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.blades {
			animation: none;
		}
	}
</style>
