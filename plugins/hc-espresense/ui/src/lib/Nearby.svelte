<!-- Seen nearby: the Bluetooth devices the nodes hear that aren't tracked,
     with Track to give one a room. Not homeCore devices until tracked. -->
<script>
	import { ago, distance, nearness } from './espresense.js';

	/** `rows`: what to show, in order; `none`: nothing is heard at all; `nearest`: the order is nearest first. */
	let { p: plugin, rows, none, nearest } = $props();
	const canAct = $derived(plugin.canAct);
	const now = $derived(plugin.now);
	const busy = $derived(plugin.busy);
	const act = (...a) => plugin.act(...a);
	const roomName = (r) => plugin.roomName(r);

	// Seen nearby can run to dozens: the first few, unless asked for all.
	const NEARBY_SHOWN = 12;
	let allNearby = $state(false);
</script>

<section class="hc-panel">
	<div class="hc-panel-head">
		<h2>Seen nearby{#if rows.length}<span class="count">{rows.length}</span>{/if}</h2>
		{#if rows.length}<span class="hc-small">Bluetooth devices the nodes hear that aren’t tracked{nearest ? ', nearest first' : ''}. Track one to give it a room.</span>{/if}
	</div>
	{#if none}
		<div class="hc-empty"><span>Nothing untracked heard in the last ten minutes.</span></div>
	{:else}
		<table class="hc-data hc-table nearby">
			<thead>
				<tr><th scope="col" data-sort="name">Device</th><th scope="col" data-sort="room">Nearest node</th><th scope="col" data-sort="distance">Distance</th><th scope="col" data-sort="heard">Heard</th>{#if canAct}<th scope="col" class="end"><span class="sr">Track</span></th>{/if}</tr>
			</thead>
			<tbody>
				{#each allNearby ? rows : rows.slice(0, NEARBY_SHOWN) as d (d.id)}
					<tr>
						<td class="dev"><span>{d.name ?? d.kind}</span><code class="hc-small">{d.id}</code></td>
						<td>{roomName(d.room)}</td>
						<td>
							<span class="meter" title="Distance to the nearest node">
								<span class="meter-bar"><span style:width={`${Math.round(nearness(d.distance_m) * 100)}%`}></span></span>
								<span class="meter-value">{distance(d.distance_m)}</span>
							</span>
						</td>
						<td class="heard">{ago(d.last_seen, now)}</td>
						{#if canAct}<td class="end"><button class="hc-btn small" aria-label={`Track ${d.name ?? d.id}`} disabled={busy === 'track'} onclick={() => act('track', 'track', { id: d.id }, `Tracked ${d.name ?? d.id}.`)}>Track</button></td>{/if}
					</tr>
				{/each}
			</tbody>
		</table>
		{#if rows.length > NEARBY_SHOWN}
			<div class="more"><button class="hc-btn small quiet" onclick={() => (allNearby = !allNearby)}>{allNearby ? 'Show fewer' : `Show all ${rows.length}`}</button></div>
		{/if}
	{/if}
</section>

<style>
	.more {
		display: flex;
		justify-content: center;
		padding: var(--space-2) var(--space-4);
		border-top: 1px solid var(--card-line);
	}
	.sr {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip-path: inset(50%);
	}
	.heard {
		font-size: var(--text-small);
		color: var(--ink-muted);
		white-space: nowrap;
	}
	td.dev {
		display: table-cell;
	}
	td.dev > * {
		display: block;
		overflow-wrap: anywhere;
	}
	.nearby .meter {
		max-width: 14rem;
	}
	/* A phone: the kit stacks a table as a card per row; give the cards the
	   panel's inset. */
	@media (max-width: 640px) {
		.nearby tbody tr {
			padding: var(--space-3) var(--space-4);
		}
		td.dev {
			display: block;
		}
	}
</style>
