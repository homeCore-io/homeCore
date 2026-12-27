<!-- Lutron's box, drawn: the RA2 main repeater (a wide case with a row of
     lights) or the Caséta Smart Bridge (a small square with one light). Its
     light is green while the session is up, amber while it connects, red
     when it is down. -->
<script>
	/** `kind`: 'repeater' | 'bridge'. `state`: 'up' | 'trying' | 'down'. */
	let { kind = 'repeater', state = 'trying' } = $props();
</script>

<svg class="hub {state}" viewBox="0 0 120 84" width="120" height="84" role="img" aria-label={kind === 'bridge' ? 'Smart Bridge' : 'Main repeater'}>
	{#if state === 'up'}
		<g class="waves">
			<path d="M96 14a14 14 0 0 1 12 12" />
			<path d="M96 6a22 22 0 0 1 20 20" />
		</g>
	{/if}
	{#if kind === 'bridge'}
		<rect class="case" x="30" y="16" width="60" height="56" rx="14" />
		<circle class="ring" cx="60" cy="44" r="13" />
		<circle class="led" cx="60" cy="44" r="5" />
		<path class="cable" d="M60 72v8" />
	{:else}
		<rect class="case" x="8" y="22" width="104" height="46" rx="6" />
		<path class="seam" d="M8 52h104" />
		<circle class="led" cx="24" cy="37" r="4" />
		<circle class="dot" cx="38" cy="37" r="2.5" />
		<circle class="dot" cx="49" cy="37" r="2.5" />
		<circle class="dot" cx="60" cy="37" r="2.5" />
		<rect class="port" x="78" y="57" width="10" height="6" rx="1" />
		<rect class="port" x="92" y="57" width="10" height="6" rx="1" />
		<path class="cable" d="M24 68v10M34 68v10" />
	{/if}
</svg>

<style>
	.hub {
		flex: none;
		fill: none;
		stroke: var(--ink-muted);
		stroke-width: 1.6;
		stroke-linecap: round;
		stroke-linejoin: round;
	}
	.case {
		fill: var(--surface-2);
		stroke: var(--line-strong);
	}
	.seam,
	.ring {
		stroke: var(--line-strong);
	}
	.dot,
	.port {
		fill: var(--track-off);
		stroke: none;
	}
	.led {
		stroke: none;
		fill: var(--ink-muted);
	}
	.up .led {
		fill: var(--state-good);
	}
	.trying .led {
		fill: var(--accent);
		animation: blink 1.2s ease-in-out infinite;
	}
	.down .led {
		fill: var(--state-bad);
	}
	.waves {
		stroke: var(--state-good);
		animation: blink 2.4s ease-in-out infinite;
	}
	@keyframes blink {
		50% {
			opacity: 0.25;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.led,
		.waves {
			animation: none;
		}
	}
</style>
