<!-- What the lock reported, newest first: locked and unlocked and how, what
     it couldn't do, and the door opening. -->
<script>
	import { when } from './yolink.js';

	let { history = null, tick = Date.now() } = $props();
</script>

<div class="history">
	<span class="hc-small">What the lock reported since homeCore started, newest first. Automations can start on any of these, e.g. “when unlocked by fingerprint”.</span>
	<section class="hc-panel">
		{#if history === null}
			<div class="hc-empty"><span>Reading its history</span></div>
		{:else if !history.length}
			<div class="hc-empty"><strong>Nothing yet</strong><span>Each lock and unlock it reports shows here.</span></div>
		{:else}
			<ul class="hc-list">
				{#each history.slice(0, 60) as h (`${h.at}|${h.what}`)}
					<li class="hc-item">
						<span class="at hc-num">{when(h.at, tick)}</span>
						<span class="hc-item-body" class:bad={h.bad}>{h.what}</span>
						{#if h.how}<span class="hc-small">{h.how}</span>{/if}
					</li>
				{/each}
			</ul>
		{/if}
	</section>
</div>

<style>
	.history {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.hc-panel {
		overflow: hidden;
	}
	.at {
		flex: none;
		width: 76px;
		font-size: var(--text-small);
		color: var(--ink-muted);
	}
	.bad {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
</style>
