<!-- The Z-Wave controller, drawn: a USB stick with its light, and radio waves
     while it is connected. -->
<script>
	let { state = 'idle', size = 96 } = $props();
</script>

<svg class={['stick', state]} width={size} height={size * 0.62} viewBox="0 0 130 80" fill="none" aria-hidden="true">
	<rect class="plug" x="6" y="29" width="26" height="22" rx="2" />
	<path class="pins" d="M12 36h6M12 44h6" />
	<rect class="body" x="30" y="22" width="68" height="36" rx="9" />
	<rect class="shine" x="30" y="22" width="68" height="12" rx="9" />
	<circle class="led" cx="84" cy="40" r="4.500" />
	<path class="wave w1" d="M106 30a14 14 0 0 1 0 20" />
	<path class="wave w2" d="M113 23a24 24 0 0 1 0 34" />
</svg>

<style>
	.stick {
		flex: none;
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
	.plug {
		fill: var(--bg);
		stroke: var(--line-strong);
		stroke-width: 1.500;
	}
	.pins {
		stroke: var(--ink-muted);
		stroke-width: 2;
		stroke-linecap: round;
	}
	.led {
		fill: var(--track-off);
	}
	.wave {
		stroke: var(--accent);
		stroke-width: 2.500;
		stroke-linecap: round;
		opacity: 0;
	}
	.good .led {
		fill: var(--state-good);
		animation: led 2.400s ease-in-out infinite;
	}
	.bad .led {
		fill: var(--state-bad);
	}
	.good .wave {
		animation: wave 2.400s ease-out infinite;
	}
	.good .w2 {
		animation-delay: 0.400s;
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
