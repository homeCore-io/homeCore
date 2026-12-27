<!-- The YoLink hub, drawn: a small box with its lights, radio waves while its
     live events are up, and how homeCore reaches it: a network cable for a
     local hub, a cloud for the YoLink cloud. -->
<script>
	let { state = 'idle', mode = 'local', size = 132 } = $props();
</script>

<svg class={['hub', state]} width={size} height={size * 0.8} viewBox="0 0 150 120" fill="none" aria-hidden="true">
	<path class="wave w1" d="M58 30a24 24 0 0 1 34 0" />
	<path class="wave w2" d="M48 20a38 38 0 0 1 54 0" />
	<path class="wave w3" d="M38 10a52 52 0 0 1 74 0" />
	{#if mode === 'cloud'}
		<path class="cloud" d="M118 40a9 9 0 0 1 1.500-17.900 12 12 0 0 1 22.500 3.400 7.500 7.500 0 0 1-1 14.500z" />
		<path class="cable" d="M112 62c10 0 14-8 14-20" stroke-dasharray="3 5" />
	{:else}
		<path class="cable" d="M112 84h14c7 0 10 4 10 10v14" />
		<rect class="plug" x="129" y="104" width="14" height="10" rx="2" />
	{/if}
	<rect class="body" x="36" y="42" width="78" height="62" rx="14" />
	<rect class="shine" x="36" y="42" width="78" height="20" rx="14" />
	<circle class="grille" cx="75" cy="76" r="15" />
	<circle class="ring" cx="75" cy="76" r="8.500" />
	<circle class="led" cx="75" cy="76" r="3.500" />
	<circle class="dot" cx="50" cy="94" r="2" />
	<circle class="dot" cx="58" cy="94" r="2" />
	<path class="feet" d="M52 106v3M98 106v3" />
</svg>

<style>
	.hub {
		flex: none;
		max-width: 100%;
		height: auto;
	}
	.body {
		fill: var(--surface-2);
		stroke: var(--line-strong);
		stroke-width: 1.500;
	}
	.shine {
		fill: var(--tint);
		opacity: 0.5;
	}
	.grille {
		fill: var(--bg);
		stroke: var(--line-strong);
		stroke-width: 1.500;
	}
	.ring {
		stroke: var(--track-off);
		stroke-width: 3;
	}
	.led,
	.dot {
		fill: var(--track-off);
	}
	.feet,
	.cable {
		stroke: var(--ink-muted);
		stroke-width: 2.500;
		stroke-linecap: round;
	}
	.plug {
		fill: var(--bg);
		stroke: var(--ink-muted);
		stroke-width: 1.500;
	}
	.cloud {
		fill: var(--surface-2);
		stroke: var(--ink-muted);
		stroke-width: 1.500;
		stroke-linejoin: round;
	}
	.wave {
		stroke: var(--accent);
		stroke-width: 2.500;
		stroke-linecap: round;
		opacity: 0;
	}
	.good .led,
	.good .dot {
		fill: var(--state-good);
	}
	.good .ring {
		stroke: color-mix(in srgb, var(--state-good) 35%, transparent);
	}
	.good .led {
		animation: led 2.400s ease-in-out infinite;
	}
	.bad .led,
	.bad .dot {
		fill: var(--state-bad);
	}
	.bad .ring {
		stroke: color-mix(in srgb, var(--state-bad) 35%, transparent);
	}
	.good .wave {
		animation: wave 2.400s ease-out infinite;
	}
	.good .w2 {
		animation-delay: 0.300s;
	}
	.good .w3 {
		animation-delay: 0.600s;
	}
	@keyframes wave {
		30% {
			opacity: 0.9;
		}
		100% {
			opacity: 0;
		}
	}
	@keyframes led {
		50% {
			opacity: 0.35;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.wave,
		.led {
			animation: none !important;
		}
		.good .wave {
			opacity: 0.6;
		}
	}
</style>
