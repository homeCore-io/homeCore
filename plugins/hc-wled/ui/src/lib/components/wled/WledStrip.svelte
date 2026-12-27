<!--
	A controller's lights, drawn: its segments end to end as a strip of LEDs in
	the look each has now, glowing at its brightness, with a sweep of light
	while an effect runs. Dark when off; dashed and crossed when it does not
	answer. The exact pattern of an effect is the controller's to make: this is
	its colors and its pace.
-->
<script lang="ts">
	import type { StripPart } from '#lib/strip.js';

	let { parts, dots = 40, gone = false }: { parts: StripPart[]; dots?: number; gone?: boolean } =
		$props();
</script>

<div class="strip" class:gone style:--dots={dots} aria-hidden="true">
	<div class="glow">
		{#each parts as p (p.id)}
			<!-- style-guard: data — the segment's own colors and brightness, from the controller -->
			<span style:flex-grow={p.share} style:background={p.css} style:opacity={p.level}></span>
		{/each}
	</div>
	<div class="leds">
		{#each parts as p (p.id)}
			<span class="part" class:lit={p.lit} style:flex-grow={p.share}>
				<!-- style-guard: data — the segment's own colors and brightness, from the controller -->
				<span class="look" style:background={p.css} style:opacity={p.lit ? 0.35 + p.level * 0.65 : 0}
				></span>
				{#if p.moving}<span class="sweep" style:animation-duration={`${p.seconds}s`}></span>{/if}
			</span>
		{/each}
	</div>
	{#if gone}
		<svg class="cross" viewBox="0 0 24 24" width="22" height="22"><path d="M5 5l14 14M19 5L5 19" /></svg>
	{/if}
</div>

<style>
	.strip {
		position: relative;
		height: 58px;
		display: flex;
		align-items: center;
	}
	/* The light it throws: the same colors, soft and wide, behind the LEDs. */
	.glow {
		position: absolute;
		inset: 8px 0;
		display: flex;
		filter: blur(12px);
		pointer-events: none;
	}
	.glow span,
	.part {
		flex-basis: 0;
		min-width: 0;
	}
	.leds {
		position: relative;
		width: 100%;
		height: 24px;
		display: flex;
		gap: 4px;
		padding: 4px 6px;
		box-sizing: border-box;
		border-radius: var(--r-pill);
		background: var(--track-off);
		border: 1px solid var(--line);
	}
	.part {
		position: relative;
		overflow: hidden;
		border-radius: var(--r-pill);
		/* Each LED a dot: the look shows through a row of round holes. */
		--dot: calc(100cqw / var(--dots));
		/* style-guard: ok a mask is drawn in black and clear, never seen as a color */
		mask-image: radial-gradient(circle at center, #000 0 40%, transparent 47%);
		mask-size: max(5px, var(--dot)) 100%;
		mask-repeat: repeat-x;
		background: var(--surface-2);
	}
	.strip {
		container-type: inline-size;
	}
	.look,
	.sweep {
		position: absolute;
		inset: 0;
	}
	.look {
		transition: opacity 0.4s;
	}
	.sweep {
		width: 45%;
		/* style-guard: ok a pass of light over the controller's own colors, which are data */
		background: linear-gradient(90deg, transparent, rgba(255, 255, 255, 0.75), transparent);
		mix-blend-mode: overlay;
		animation: sweep linear infinite;
	}
	.gone .leds {
		border-style: dashed;
		border-color: var(--state-bad);
		opacity: 0.6;
	}
	.cross {
		position: absolute;
		left: 50%;
		top: 50%;
		translate: -50% -50%;
		fill: none;
		stroke: var(--state-bad);
		stroke-width: 2.2;
		stroke-linecap: round;
	}
	@keyframes sweep {
		from {
			translate: -110% 0;
		}
		to {
			translate: 240% 0;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.sweep {
			animation: none;
			display: none;
		}
	}
</style>
