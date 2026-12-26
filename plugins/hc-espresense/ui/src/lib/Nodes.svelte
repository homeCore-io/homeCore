<!-- The nodes (one ESP32 per room): whether each is up, its firmware, what
     it hears, and Settings (everything on the node's own Settings page, for
     admins), Restart, Update and Forget. -->
<script>
	import { untrack } from 'svelte';
	import { ago, bySection, distance, failed, listWords, nodeAfter, settingsChanges, settingsDraft, settingsDrift, unconfirmedKeys, uptime } from './espresense.js';

	/** `rows`: the nodes to show, in order; `none`: no node at all; `deviceOf`: homeCore's record of a device. */
	let { p: plugin, hc, rows, none, deviceOf } = $props();
	const admin = $derived(plugin.admin);
	const canAct = $derived(plugin.canAct);
	const now = $derived(plugin.now);
	const busy = $derived(plugin.busy);
	const nodes = $derived(plugin.nodes);
	const rooms = $derived(plugin.rooms);
	const act = (...a) => plugin.act(...a);

	// Nodes asked to restart or update, by room, followed until they're back.
	let nodeWork = $state({});
	let nodeShown = $state({});
	async function nodeDo(n, kind) {
		const pending = { kind, at: Date.now(), uptime: n.uptime_s ?? null, offline: false };
		if (await act('node', 'node_command', { room: n.room, command: { action: kind } })) nodeWork = { ...nodeWork, [n.room]: pending };
	}
	$effect(() => {
		for (const [room, pending] of Object.entries(nodeWork)) {
			const node = nodes.find((x) => x.room === room);
			if (node?.online === false && !pending.offline) pending.offline = true;
			const after = nodeAfter(pending, node, now);
			const shown = untrack(() => nodeShown);
			nodeShown = { ...shown, [room]: { ...after, until: after.done ? now + 15_000 : null } };
			if (after.done) {
				const { [room]: _, ...rest } = untrack(() => nodeWork);
				nodeWork = rest;
			}
		}
	});
	const nodeNote = (room) => {
		const s = nodeShown[room];
		return s && (s.until == null || s.until > now) ? s : null;
	};

	// A node's own settings: everything on its Settings page (admins).
	let tuning = $state('');
	let nodeSet = $state(null);
	let nodeDraft = $state({});
	let nodeSetError = $state('');
	async function tune(n) {
		if (tuning === n.room) return closeTune();
		tuning = n.room;
		nodeSet = null;
		nodeSetError = '';
		const r = await hc.action('node_settings', { room: n.room });
		if (tuning !== n.room) return;
		const e = failed(r);
		if (e) nodeSetError = e;
		else {
			nodeSet = { fields: r.data.fields, settings: r.data.settings };
			nodeDraft = settingsDraft(r.data.fields, r.data.settings);
		}
	}
	function closeTune() {
		tuning = '';
		nodeSet = null;
		nodeSetError = '';
	}
	const nodeChanges = $derived(nodeSet ? settingsChanges(nodeSet.fields, nodeSet.settings, nodeDraft) : null);
	const nodeDrift = $derived(nodeSet ? settingsDrift(nodeSet.fields, nodeSet.settings) : {});
	// Live settings alone changed: they can be used at once without saving.
	const canUseNow = $derived(!!nodeChanges && !nodeChanges.errors.length && !nodeChanges.restarts && Object.keys(nodeChanges.live).length > 0);
	const canKeep = $derived(!!nodeChanges && !nodeChanges.errors.length && Object.keys(nodeChanges.board).length > 0);
	/** A field's value with its unit, as the drift note says it. */
	function withUnit(f, v) {
		return v == null ? 'its default' : f.unit ? `${v} ${f.unit}` : String(v);
	}
	// In use at once, over MQTT; the node doesn't save it, so a restart undoes it.
	async function useNow(n) {
		const ch = nodeChanges;
		if (!canUseNow || !ch) return;
		if (await act('tune', 'node_command', { room: n.room, command: ch.live })) {
			const words = `${n.name}: sent. It shows under the node once the node confirms it; Save and restart keeps it after a restart.`;
			plugin.say(words, 8000);
			closeTune();
		}
	}
	// Saved on the node's own page (it restarts to take it), live ones sent
	// at once as well so they apply while it does.
	async function saveTune(n) {
		const ch = nodeChanges;
		if (!canKeep || !ch) return;
		if (Object.keys(ch.live).length && !(await act('tune', 'node_command', { room: n.room, command: ch.live }))) return;
		const pending = { kind: 'restart', at: Date.now(), uptime: n.uptime_s ?? null, offline: false };
		if (await act('tune', 'save_node_settings', { room: n.room, settings: ch.board }, `${n.name}: saved. It restarts to take them.`)) {
			nodeWork = { ...nodeWork, [n.room]: pending };
			closeTune();
		}
	}
</script>

<section class="hc-panel">
	<div class="hc-panel-head">
		<h2>Nodes{#if rows.length}<span class="count">{rows.length}</span>{/if}</h2>
		<span class="hc-small">One ESP32 per room, listening for Bluetooth</span>
	</div>
	{#if none}
		<div class="hc-empty">
			<span>No node has signed in yet.</span>
			{#if admin}<button class="hc-btn" onclick={() => hc.ui.navigate(plugin.href())}>Set up a node, on Overview</button>{/if}
		</div>
	{:else}
		<div class="hc-panel-body card-grid">
			{#each rows as n (n.room)}
				{@const dev = deviceOf(n.device_id)}
				<article class="card node" class:off={n.online === false}>
					<div class="card-top">
						<div class="node-name">
							<strong>{n.name}</strong>
							<span class="hc-state {n.online === true ? 'good' : n.online === false ? 'bad' : ''}">{n.online === true ? `Up ${uptime(n.uptime_s)}` : n.online === false ? 'Offline' : 'Not said'}</span>
						</div>
						{#if n.firmware || dev?.model}<span class="fw">{#if dev?.model}<span>{dev.model}</span>{/if}{#if n.firmware}<code title="Firmware">{n.firmware}</code>{/if}</span>{/if}
					</div>
					<dl class="node-stats">
						<div><dt>Hears</dt><dd>{n.devices_heard ?? 0}</dd></div>
						<div><dt>Reach</dt><dd>{n.settings?.max_distance_m != null ? distance(n.settings.max_distance_m) : 'Any'}</dd></div>
						<div><dt>Here</dt><dd>{rooms.find((r) => r.room === n.room)?.present.length ?? 0}</dd></div>
					</dl>
					<div class="card-notes">
						{#if n.online === false && dev?.last_seen}<div class="hc-small">Last heard {ago(dev.last_seen, now)}</div>{/if}
					{#if nodeNote(n.room)}<div class="hc-small {nodeNote(n.room).tone}" role="status">{nodeNote(n.room).text}</div>{/if}
						{#if n.update_error}<div class="hc-small bad">{n.update_error}</div>{/if}
						{#if unconfirmedKeys(n).length}<div class="hc-small warn">Hasn’t confirmed {listWords(unconfirmedKeys(n))}: it may have hung. Power cycle it, then send again.</div>{/if}
						{#if n.configs_error}<div class="hc-small bad">Couldn’t check its pairings: {n.configs_error}</div>
						{:else if n.missing_configs?.length}<div class="hc-small warn">Doesn’t recognize {n.missing_configs.join(', ')}: it is missing their pairing</div>{/if}
					</div>
					<div class="card-actions">
						{#if canAct && n.online}
							{#if admin}<button class="hc-btn small" aria-expanded={tuning === n.room} onclick={() => tune(n)}>{tuning === n.room ? 'Close' : 'Settings'}</button>{/if}
							<button class="hc-btn small" disabled={busy === 'node' || !!nodeWork[n.room]} aria-label={`Restart ${n.name}`} onclick={() => nodeDo(n, 'restart')}>Restart</button>
							<button class="hc-btn small" disabled={busy === 'node' || !!nodeWork[n.room]} aria-label={`Update ${n.name}`} onclick={() => nodeDo(n, 'update')}>Update</button>
						{:else if admin && n.online !== true && !nodeWork[n.room]}
							<button
								class="hc-btn small danger"
								onclick={async () => {
									if (await hc.ui.confirm({ title: `Forget ${n.name}?`, body: 'Its node and room devices go from homeCore. If it comes back it is added again.', go: 'Forget', danger: true }))
										await act('forget', 'forget_node', { room: n.room });
								}}>Forget</button>
						{/if}
						{#if n.device_id}<button class="hc-btn small" aria-label={`Open ${n.name}`} onclick={() => hc.ui.openDevice(n.device_id)}>Open</button>{/if}
					</div>
				</article>
				{#if tuning === n.room}
					<div class="hc-panel edit">
						<div class="hc-panel-head"><h3>{n.name}: settings</h3></div>
						<div class="hc-panel-body edit-body">
							{#if nodeSetError}
								<p class="hc-small bad">{nodeSetError}</p>
							{:else if !nodeSet}
								<p class="hc-small">Asking {n.name} for its settings</p>
							{:else}
								<div class="nodeset">
									{#each bySection(nodeSet.fields) as [section, fields] (section)}
										<details open={section === 'Filtering' || section === 'Calibration'}>
											<summary>{section}</summary>
											<div class="fields">
												{#each fields as f (f.key)}
													{@const def = nodeSet.settings.defaults?.[f.key]}
													<label class="hc-field" class:wide={f.kind === 'words'}>
														<span class="hc-label">{f.label}{f.unit ? ` (${f.unit})` : ''}</span>
														{#if f.kind === 'words'}
															<input type="text" spellcheck="false" bind:value={nodeDraft[f.key]} placeholder="None" />
														{:else}
															<input type="number" step={f.kind === 'int' ? 1 : 0.1} min={f.min} max={f.max} bind:value={nodeDraft[f.key]} placeholder={def != null ? `${def} (default)` : 'Default'} />
														{/if}
														<span class="hc-small">{f.help}{f.live ? ' Can be used at once.' : ''}</span>
														{#if nodeDrift[f.key]}
															<span class="hc-small warn">
																In use {withUnit(f, nodeDrift[f.key].inUse)}; the node has {withUnit(f, nodeDrift[f.key].saved)} saved and goes back to it when it restarts. Save and restart to keep {withUnit(f, nodeDrift[f.key].inUse)}.
															</span>
														{/if}
													</label>
												{/each}
											</div>
										</details>
									{/each}
									<p class="hc-small">
										Leave a field empty for the node’s default. Wi-Fi, the broker login and the room’s name are on
										{#if n.ip}<a href="http://{n.ip}/" target="_blank" rel="noopener noreferrer">the node’s own page</a>{:else}the node’s own page{/if}.
									</p>
									<div class="acts">
										{#if canUseNow}
											<button class="hc-btn go" disabled={busy === 'tune'} onclick={() => useNow(n)}>Use now</button>
										{/if}
										<button class="hc-btn" class:go={!canUseNow} disabled={busy === 'tune' || !canKeep} onclick={() => saveTune(n)}>Save and restart</button>
										<button class="hc-btn" onclick={closeTune}>Cancel</button>
										{#each nodeChanges?.errors ?? [] as e (e)}<span class="hc-small bad">{e}</span>{/each}
										{#if canUseNow}
											<span class="hc-small">Use now changes it at once, until the node restarts. Save and restart keeps it; the node misses about 15 seconds.</span>
										{:else if canKeep}
											<span class="hc-small">The node restarts to take these, and misses about 15 seconds.</span>
										{/if}
									</div>
								</div>
							{/if}
						</div>
					</div>
				{/if}
			{/each}
		</div>
	{/if}
</section>

<style>
	/* Nodes */
	.node.off {
		border-style: dashed;
	}
	.node-name {
		flex: 1;
		display: grid;
		gap: 2px;
		min-width: 0;
	}
	.node-name .hc-state {
		font-size: var(--text-small);
		white-space: normal;
	}
	.fw {
		display: grid;
		justify-items: end;
		gap: 2px;
		font-size: var(--text-small);
		color: var(--ink-muted);
	}
	.node-stats {
		display: grid;
		grid-template-columns: repeat(3, 1fr);
		gap: var(--space-2);
		margin: 0;
	}
	.node-stats div {
		padding: var(--space-2);
		border-radius: var(--r-s);
		background: var(--surface);
		border: 1px solid var(--card-line);
	}
	.node-stats dt {
		font-size: var(--text-label);
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--ink-muted);
	}
	.node-stats dd {
		margin: 0;
		font-weight: 700;
		font-size: var(--text-row);
		font-variant-numeric: tabular-nums;
	}
	.nodeset {
		display: grid;
		gap: var(--space-3);
	}
	.nodeset details summary {
		cursor: pointer;
		font-weight: 600;
		padding: var(--space-1) 0;
	}
	.fields {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 14rem), 1fr));
		gap: var(--space-3) var(--space-4);
		padding: var(--space-2) 0 var(--space-3);
	}
	.fields .wide {
		grid-column: 1 / -1;
	}
</style>
