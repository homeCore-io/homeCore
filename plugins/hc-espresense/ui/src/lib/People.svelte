<!-- The people and things tracked: where each is and how far from the
     nearest node, with Rename, Calibrate (its signal at 1 m, node by node)
     and Stop tracking. -->
<script>
	import { ago, calibrationFrom, calibrationNote, calibrationOk, distance, initials, nearness, personColor, signalsFor } from './espresense.js';

	/** `rows`: the people to show, in order; `none`: nobody is tracked at all. */
	let { p: plugin, hc, rows, none } = $props();
	const canAct = $derived(plugin.canAct);
	const now = $derived(plugin.now);
	const busy = $derived(plugin.busy);
	const nodes = $derived(plugin.nodes);
	const act = (...a) => plugin.act(...a);
	const roomName = (r) => plugin.roomName(r);

	// Renaming and calibrating a person.
	let renaming = $state('');
	let newName = $state('');
	let calibrating = $state('');
	let calValue = $state(-59);
	// The node the person is held beside: picked, or the strongest at first.
	let calRoom = $state('');
	// The nodes' order when the panel opened, kept: rows that swapped as
	// signals moved would put a different node under the finger.
	let calOrder = $state([]);
	const inCalOrder = (signals) =>
		[...signals].sort((a, b) => {
			const i = (s) => (calOrder.includes(s.room) ? calOrder.indexOf(s.room) : calOrder.length);
			return i(a) - i(b);
		});
	function calFrom(p, room) {
		calRoom = room;
		const c = calibrationFrom(p, room);
		if (c) calValue = c.rssi;
	}
	function calibrate(p) {
		if (calibrating === p.id) return (calibrating = '');
		calibrating = p.id;
		calOrder = signalsFor(p, nodes).map((s) => s.room);
		const near = calibrationFrom(p);
		calRoom = near?.room ?? '';
		calValue = near?.rssi ?? p.rssi_at_1m ?? -59;
	}
</script>

<section class="hc-panel">
	<div class="hc-panel-head">
		<h2>People and things tracked{#if rows.length}<span class="count">{rows.length}</span>{/if}</h2>
		<span class="hc-small">Where each one is, and how far from the nearest node</span>
	</div>
	{#if none}
		<div class="hc-empty"><span>Enroll a phone or watch with the button above, or track something from Seen nearby.</span></div>
	{:else}
		<div class="hc-panel-body card-grid">
			{#each rows as p (p.id)}
				{@const near = nearness(p.distance_m)}
				<article class="card person" class:away={!p.home} style:--who={personColor(p.id)}>
					<div class="card-top">
						<span class="avatar">{initials(p.name)}</span>
						<div class="person-name">
							{#if renaming === p.id}
								<input
									class="hc-input"
									bind:value={newName}
									aria-label={`New name for ${p.name}`}
									onkeydown={async (e) => {
										if (e.key === 'Escape') renaming = '';
										if (e.key === 'Enter' && busy !== 'rename' && (await act('rename', 'rename', { id: p.id, name: newName }))) renaming = '';
									}}
								/>
								<span class="acts">
									<button class="hc-btn small go" disabled={busy === 'rename'} onclick={async () => { if (await act('rename', 'rename', { id: p.id, name: newName })) renaming = ''; }}>Save</button>
									<button class="hc-btn small" onclick={() => (renaming = '')}>Cancel</button>
								</span>
							{:else}
								<strong>{p.name}</strong>
								<span class="hc-small">{p.kind}</span>
							{/if}
						</div>
					</div>
					<div class="where">
						<span class="where-room">{p.room ? roomName(p.room) : p.home ? 'Home, no room' : 'Away'}</span>
						<span class="hc-small">heard {ago(p.last_seen, now)}</span>
					</div>
					{#if p.distance_m != null}
						<div class="meter" title="Distance to the nearest node">
							<span class="meter-bar"><span style:width={`${Math.round(near * 100)}%`}></span></span>
							<span class="meter-value">{distance(p.distance_m)}</span>
						</div>
					{/if}
					{#if calibrationNote(p.rssi_at_1m)}<span class="hc-small warn">{calibrationNote(p.rssi_at_1m)}</span>{/if}
					<div class="card-actions">
						{#if canAct}
							<button class="hc-btn small" onclick={() => ((renaming = p.id), (newName = p.name))}>Rename</button>
							<button class="hc-btn small" aria-expanded={calibrating === p.id} onclick={() => calibrate(p)}>{calibrating === p.id ? 'Close' : 'Calibrate'}</button>
							<button
								class="hc-btn small danger"
								onclick={async () => {
									if (await hc.ui.confirm({ title: `Stop tracking ${p.name}?`, body: 'Their device goes from homeCore, and they leave every room’s ranking.', go: 'Stop tracking', danger: true }))
										await act('untrack', 'untrack', { id: p.id });
								}}>Stop tracking</button>
						{/if}
						{#if p.device_id}<button class="hc-btn small" aria-label={`Open ${p.name}`} onclick={() => hc.ui.openDevice(p.device_id)}>Open</button>{/if}
					</div>
				</article>
				{#if calibrating === p.id}
					{@const signals = inCalOrder(signalsFor(p, nodes))}
					{@const cal = calRoom ? calibrationFrom(p, calRoom) : null}
					<div class="hc-panel edit">
						<div class="hc-panel-head"><h3>Calibrate {p.name}</h3></div>
						<p class="lead">
							Hold {p.name} 1 m (about 3 ft) from a node, in the open, for half a minute, and choose that node below.
							Its signal there is saved with every node, so its distance reads true. Signals change by a few dBm from
							one reading to the next; these refresh every few seconds.
						</p>
						<table class="hc-data hc-table cal">
							<thead><tr><th>Node</th><th>1 m from it</th><th>Signal</th><th>Distance now</th><th>Heard</th></tr></thead>
							<tbody>
								{#each signals as s (s.room)}
									<tr class:dim={s.rssi == null}>
										<td>{s.name}{s.online === false ? ' (offline)' : ''}</td>
										<td>
											<input
												type="radio"
												name="cal-node"
												aria-label={`1 m from ${s.name}`}
												checked={calRoom === s.room}
												disabled={s.rssi == null}
												onchange={() => calFrom(p, s.room)}
											/>
										</td>
										<td class="hc-num">{s.rssi != null ? `${s.rssi} dBm` : 'Doesn’t hear it'}</td>
										<td class="hc-num">{s.distance != null ? distance(s.distance) : ''}</td>
										<td>{s.at ? ago(s.at, now) : ''}</td>
									</tr>
								{/each}
							</tbody>
						</table>
						<div class="hc-panel-body edit-body">
							<p class="hc-small">
								{cal ? `1 m from ${roomName(cal.room)}: ${cal.rssi} dBm now.` : 'Choose the node it is held 1 m from.'}
								{p.rssi_at_1m != null ? ` Saved: ${p.rssi_at_1m} dBm.` : ''}
							</p>
							<div class="form-row">
								<label class="hc-field"><span class="hc-label">Signal at 1 m (dBm)</span><input type="number" min="-100" max="0" bind:value={calValue} /></label>
								{#if cal}<button class="hc-btn" onclick={() => calFrom(p, calRoom)}>Use {roomName(cal.room)} now</button>{/if}
								<button class="hc-btn go" disabled={busy === 'cal' || !calibrationOk(calValue)} onclick={async () => { if (calibrationOk(calValue) && (await act('cal', 'calibrate', { id: p.id, rssi_at_1m: calValue }, `${p.name} calibrated.`))) calibrating = ''; }}>Save</button>
								<button class="hc-btn" onclick={() => (calibrating = '')}>Cancel</button>
							</div>
							{#if !calibrationOk(calValue)}<p class="hc-small warn">Give the signal at 1 m, from -100 to -10 dBm.</p>
							{:else if calibrationNote(calValue)}<p class="hc-small warn">{calibrationNote(calValue)}</p>{/if}
						</div>
					</div>
				{/if}
			{/each}
		</div>
	{/if}
</section>

<style>
	/* People */
	.person.away {
		opacity: 0.7;
	}
	.person-name {
		display: grid;
		gap: var(--space-1);
		min-width: 0;
	}
	.person-name strong {
		overflow-wrap: anywhere;
	}
	.where {
		display: grid;
		gap: 2px;
	}
	.where-room {
		font-size: var(--text-section);
		line-height: 28px;
		font-weight: 700;
	}
	.person.away .where-room {
		color: var(--ink-muted);
	}
	tr.dim td {
		opacity: 0.55;
	}
	@media (max-width: 640px) {
		.cal tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
