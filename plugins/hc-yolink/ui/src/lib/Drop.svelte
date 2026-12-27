<!-- A leak sensor, drawn: a drop over the floor. Dry is an outline; wet is
     filled, on a puddle that spreads. `quiet` is a sensor that has stopped
     reporting: nothing is claimed about the water. -->
<script>
	let { wet = false, quiet = false, size = 44 } = $props();
</script>

<svg class={['drop', { wet: wet && !quiet, quiet }]} width={size} height={size * 1.2} viewBox="0 0 40 48" fill="none" aria-hidden="true">
	{#if wet && !quiet}
		<ellipse class="ripple r1" cx="20" cy="41" rx="9" ry="2.500" />
		<ellipse class="ripple r2" cx="20" cy="41" rx="9" ry="2.500" />
		<ellipse class="pool" cx="20" cy="41" rx="12" ry="3.200" />
	{:else}
		<path class="floor" d="M6 42h28" />
	{/if}
	<path class="body" d="M20 5c5.500 7.500 10 12.800 10 18.500a10 10 0 0 1-20 0C10 17.800 14.500 12.500 20 5z" />
	{#if !wet && !quiet}<path class="tick" d="M15.500 23.500l3.200 3.200 5.800-6.200" />{/if}
	{#if wet && !quiet}<path class="glint" d="M15 24a5 5 0 0 0 3.500 4.500" />{/if}
</svg>

<style>
	.drop {
		flex: none;
		overflow: visible;
	}
	.floor {
		stroke: var(--line-strong);
		stroke-width: 1.500;
		stroke-linecap: round;
	}
	.body {
		fill: color-mix(in srgb, var(--state-good) 12%, transparent);
		stroke: var(--state-good);
		stroke-width: 1.800;
		stroke-linejoin: round;
	}
	.tick {
		stroke: var(--state-good);
		stroke-width: 1.800;
		stroke-linecap: round;
		stroke-linejoin: round;
	}
	.wet .body {
		fill: var(--state-bad);
		stroke: var(--state-bad);
		animation: bob 1.600s ease-in-out infinite;
	}
	.glint {
		stroke: var(--surface);
		stroke-width: 1.600;
		stroke-linecap: round;
		opacity: 0.8;
		animation: bob 1.600s ease-in-out infinite;
	}
	.pool {
		fill: color-mix(in srgb, var(--state-bad) 45%, transparent);
	}
	.ripple {
		stroke: var(--state-bad);
		stroke-width: 1.200;
		transform-origin: 20px 41px;
		animation: ripple 1.600s ease-out infinite;
	}
	.r2 {
		animation-delay: 0.800s;
	}
	.quiet .body {
		fill: none;
		stroke: var(--ink-muted);
		stroke-dasharray: 3 3;
	}
	@keyframes ripple {
		from {
			transform: scale(0.6);
			opacity: 0.9;
		}
		to {
			transform: scale(2);
			opacity: 0;
		}
	}
	@keyframes bob {
		50% {
			transform: translateY(-1.500px);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.ripple,
		.wet .body,
		.glint {
			animation: none !important;
		}
		.ripple {
			opacity: 0.5;
			transform: scale(1.5);
		}
	}
</style>
