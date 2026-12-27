<!-- homeCore and a maker's cloud, drawn: a house, a cloud, and the line
     between them. The line flows while the account is signed in, and is
     broken when it is not. The same drawing in hc-nuheat and hc-mysa. -->
<script>
	/** good (signed in) | soon (signed in, ending) | bad (not signed in) | idle (not known, or nothing to sign in with) */
	let { state = 'idle', size = 150 } = $props();
</script>

<svg class={['link', state]} width={size} height={size * 0.44} viewBox="0 0 150 66" fill="none" aria-hidden="true">
	<path class="box" d="M8 34 26 18l18 16v20a3 3 0 0 1-3 3H11a3 3 0 0 1-3-3Z" />
	<path class="mark" d="M21 57V44h10v13" />
	{#if state === 'bad'}
		<path class="wire" d="M52 40h17M83 40h17" />
		<path class="cut" d="m72 35 8 10m0-10-8 10" />
	{:else}
		<path class="wire" d="M52 40h48" />
		<path class="flow" d="M52 40h48" />
	{/if}
	<path class="box" d="M112 56a10 10 0 0 1-1.500-19.900A13 13 0 0 1 135.500 33 11.500 11.500 0 0 1 134 56Z" />
	<circle class="led" cx="123" cy="45" r="3.500" />
</svg>

<style>
	.link {
		--c: var(--ink-muted);
		flex: none;
	}
	.good {
		--c: var(--state-good);
	}
	.soon {
		--c: var(--state-on);
	}
	.bad {
		--c: var(--state-bad);
	}
	.box {
		fill: var(--surface-2);
		stroke: var(--line-strong);
		stroke-width: 1.500;
		stroke-linejoin: round;
	}
	.mark {
		stroke: var(--ink-muted);
		stroke-width: 1.500;
		stroke-linejoin: round;
	}
	.wire {
		stroke: var(--track-off);
		stroke-width: 2;
		stroke-linecap: round;
	}
	.flow {
		stroke: var(--c);
		stroke-width: 2.500;
		stroke-linecap: round;
		stroke-dasharray: 2 8;
		opacity: 0;
	}
	.good .flow,
	.soon .flow {
		opacity: 1;
		animation: flow 1.2s linear infinite;
	}
	.cut {
		stroke: var(--c);
		stroke-width: 2;
		stroke-linecap: round;
	}
	.led {
		fill: var(--track-off);
	}
	.good .led,
	.soon .led {
		fill: var(--c);
		animation: led 2.400s ease-in-out infinite;
	}
	.bad .led {
		fill: var(--c);
	}
	@keyframes flow {
		from {
			stroke-dashoffset: 10;
		}
		to {
			stroke-dashoffset: 0;
		}
	}
	@keyframes led {
		50% {
			opacity: 0.35;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.flow,
		.led {
			animation: none !important;
		}
	}
</style>
