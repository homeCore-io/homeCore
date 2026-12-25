<!-- What the lock reported, newest first: unlocked with which code, locked by
     itself, by hand, from an automation, a wrong code, a jam. -->
<script>
	import { when } from './zwave.js';

	let { history = null, tick = Date.now() } = $props();
</script>

<div class="history">
	<span class="hc-small">What the lock reported, newest first. Automations can start on any of these, e.g. “when unlocked with code 2”.</span>
	{#if history === null}
		<p class="hc-small">Reading its history…</p>
	{:else if !history.length}
		<div class="hc-panel"><div class="hc-empty"><strong>Nothing yet</strong><span>Each lock and unlock it reports shows here.</span></div></div>
	{:else}
		<div class="hc-panel">
			<ul class="hc-list">
				{#each history.slice(0, 50) as h (`${h.at}|${h.what}`)}
					<li class="hc-item">
						<span class="at hc-small hc-num">{when(h.at, tick)}</span>
						<span class="hc-item-body">{h.what}</span>
						{#if h.how}<span class="hc-small">{h.how}</span>{/if}
					</li>
				{/each}
			</ul>
		</div>
	{/if}
</div>

<style>
	.history {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.at {
		flex: none;
		width: 72px;
	}
</style>
