<!-- A Hue bridge, drawn: the square box with its three lights and the round
     button in the middle. `state`: `good` (live), `poll` (answering, asked
     now and then), `pair` (waiting for its button), `bad` (not answering). -->
<script>
	let { state = 'good', size = 84 } = $props();
</script>

<svg class={['bridge', state]} width={size} height={size} viewBox="0 0 96 96" fill="none" aria-hidden="true">
	<rect class="shadow" x="10" y="14" width="76" height="76" rx="20" />
	<rect class="body" x="10" y="8" width="76" height="76" rx="20" />
	<rect class="shine" x="10" y="8" width="76" height="30" rx="20" />
	<circle class="led l1" cx="34" cy="24" r="3" />
	<circle class="led l2" cx="48" cy="24" r="3" />
	<circle class="led l3" cx="62" cy="24" r="3" />
	<circle class="halo" cx="48" cy="54" r="19" />
	<circle class="ring" cx="48" cy="54" r="15" />
	<circle class="button" cx="48" cy="54" r="10" />
</svg>

<style>
	.bridge {
		flex: none;
	}
	.shadow {
		fill: var(--line);
		opacity: 0.6;
	}
	.body {
		fill: var(--surface-2);
		stroke: var(--line-strong);
		stroke-width: 1.500;
	}
	.shine {
		fill: var(--tint);
		opacity: 0.45;
	}
	.led {
		fill: var(--track-off);
	}
	.ring {
		stroke: var(--line-strong);
		stroke-width: 2.500;
	}
	.halo {
		stroke: var(--accent);
		stroke-width: 2;
		opacity: 0;
	}
	.button {
		fill: var(--bg);
		stroke: var(--line);
		stroke-width: 1;
	}
	.good .led,
	.poll .led,
	.pair .l1 {
		fill: var(--accent);
	}
	.good .ring,
	.poll .ring,
	.pair .ring {
		stroke: var(--accent);
	}
	.good .l3 {
		animation: blink 2.400s ease-in-out infinite;
	}
	.good .halo {
		animation: halo 2.400s ease-out infinite;
	}
	.pair .ring {
		animation: blink 1.200s ease-in-out infinite;
	}
	.bad .l1 {
		fill: var(--state-bad);
	}
	.bad .ring {
		stroke: var(--state-bad);
		stroke-dasharray: 4 4;
	}
	@keyframes blink {
		50% {
			opacity: 0.35;
		}
	}
	@keyframes halo {
		0% {
			opacity: 0.7;
			transform: scale(0.8);
		}
		100% {
			opacity: 0;
			transform: scale(1.15);
		}
	}
	.halo {
		transform-origin: 48px 54px;
	}
	@media (prefers-reduced-motion: reduce) {
		.led,
		.ring,
		.halo {
			animation: none !important;
		}
	}
</style>
