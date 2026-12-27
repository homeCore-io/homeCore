<!-- A door, drawn in its frame: shut, or swung open so the light comes
     through. A lock has its bolt on the door: thrown when locked, drawn back
     when not. `quiet` is a sensor that has stopped reporting: nothing is
     claimed about the door. -->
<script>
	let { open = false, lock = null, quiet = false, size = 44 } = $props();
</script>

<svg class={['door', { open: open === true && !quiet, quiet, locked: lock === true, unlocked: lock === false }]} width={size} height={size * 1.2} viewBox="0 0 40 48" fill="none" aria-hidden="true">
	<path class="floor" d="M2 45h36" />
	<rect class="frame" x="7" y="3" width="26" height="42" rx="2" />
	{#if open === true && !quiet}
		<rect class="gap" x="9" y="5" width="22" height="40" />
		<path class="leaf" d="M9 5l13 4.500v36L9 45z" />
		<circle class="knob" cx="18.500" cy="27" r="1.600" />
	{:else}
		<rect class="leaf" x="9" y="5" width="22" height="40" rx="1" />
		{#if lock === null}
			<path class="panel" d="M13 10h14v12H13zM13 27h14v13H13z" />
			<circle class="knob" cx="27" cy="25" r="1.600" />
		{:else}
			<circle class="knob" cx="26" cy="22" r="1.600" />
			<rect class="case" x="20" y="27" width="9" height="8" rx="1.500" />
			<path class="shackle" d={lock === true ? 'M22 27v-2.500a2.500 2.500 0 0 1 5 0V27' : 'M22 27v-2.500a2.500 2.500 0 0 1 5 0v.500'} />
		{/if}
	{/if}
</svg>

<style>
	.door {
		flex: none;
	}
	.floor {
		stroke: var(--line-strong);
		stroke-width: 1.500;
		stroke-linecap: round;
	}
	.frame {
		stroke: var(--line-strong);
		stroke-width: 1.500;
		fill: var(--bg);
	}
	.leaf {
		fill: var(--surface-2);
		stroke: var(--ink-muted);
		stroke-width: 1.500;
		stroke-linejoin: round;
	}
	.panel {
		stroke: var(--line-strong);
		stroke-width: 1;
	}
	.knob {
		fill: var(--ink-muted);
	}
	.gap {
		fill: color-mix(in srgb, var(--accent) 28%, var(--bg));
	}
	.open .leaf {
		fill: color-mix(in srgb, var(--accent) 22%, var(--surface-2));
		stroke: var(--accent);
	}
	.open .frame {
		stroke: var(--accent);
	}
	.open .knob {
		fill: var(--accent);
	}
	.case {
		fill: var(--ink-muted);
	}
	.shackle {
		stroke: var(--ink-muted);
		stroke-width: 1.600;
		stroke-linecap: round;
	}
	.locked .case {
		fill: var(--state-good);
	}
	.locked .shackle {
		stroke: var(--state-good);
	}
	.unlocked .case {
		fill: var(--accent);
	}
	.unlocked .shackle {
		stroke: var(--accent);
	}
	.quiet .leaf {
		stroke-dasharray: 3 3;
		fill: none;
	}
	.quiet .panel,
	.quiet .knob {
		opacity: 0.4;
	}
</style>
