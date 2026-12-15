<svelte:options customElement={{ tag: 'hc-hue-page', props: { host: { type: 'Object' } } }} />

<!-- Hue's plugin page: its bridges and adding one, its rooms and zones (and
     which are devices of their own), what needs a look, and its main
     settings. -->
<script>
	import Pair from './lib/Pair.svelte';
	import { adopt, batteryLow, configuredBridge, num, refreshProblem, roomsRead, roomSwitch, runStreaming } from './lib/hue.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	// Bridges this plugin is running: a refresh has counted their lights, or
	// they are waiting to be paired.
	const bridges = $derived(
		devices.filter(
			(d) => d.device_type === 'bridge' && (d.attributes.light_count !== undefined || d.attributes.integration_state === 'auth_required')
		)
	);
	const count = (t) => devices.filter((d) => d.device_type === t).length;
	const sensors = $derived(devices.filter((d) => ['motion_sensor', 'button', 'contact_sensor'].includes(d.device_type ?? '')).length);
	const admin = $derived(hc?.me.isAdmin || hc?.me.can('plugins:write'));

	// Rooms and zones, published as devices or not, from the plugin.
	let rooms = $state([]);
	let config = $state(null);
	const wait = (ms) => new Promise((go) => setTimeout(go, ms));
	// `restarted`: the plugin was just restarted, and until its first sync it
	// may not answer or list no rooms. Then the rooms are asked again a few
	// times, and the old list kept meanwhile rather than blanked.
	async function load(restarted = false) {
		for (let tries = 0; ; tries++) {
			const r = await hc.query('rooms');
			const list = r.ok ? (r.data.rooms ?? []) : [];
			// Each bridge lists its rooms once it has synced: a list missing a
			// bridge the old one had is not finished yet.
			const bridgesOf = (l) => new Set(l.map((x) => String(x.bridge_id ?? '').toLowerCase()));
			const now = bridgesOf(list);
			const partial = [...bridgesOf(rooms)].some((b) => !now.has(b));
			if (restarted && tries < 5 && (!r.ok || partial)) {
				await wait(2000);
				continue;
			}
			// Still nothing at the last try: the old list stays, and nothing is
			// said, since the plugin answered (`roomsRead`).
			const read = roomsRead(r, rooms, restarted);
			rooms = read.rooms;
			if (read.error) error = read.error;
			break;
		}
		if (admin) {
			const c = await hc.config.get();
			if (c.ok) config = c.data;
			else error = `Could not read the settings: ${c.error}`;
		}
	}
	// Read again once the person turns out to be an admin: the settings
	// are read only for one, and switches built on none wiped the lists.
	$effect(() => {
		if (hc && (admin || !admin)) void load();
	});
	const hue = $derived(config?.hue ?? {});
	const published = (r) => r.device_id !== null && r.device_id !== undefined;
	// The bridge a room is on, by the name homeCore gives it.
	const bridgeLabel = (r) => {
		const b = bridges.find((b) => b.attributes.bridge_id?.toLowerCase() === r.bridge_id?.toLowerCase());
		return b ? hc.devices.label(b) : '';
	};

	// A switch being saved; every switch waits until the plugin has restarted
	// and the page has read it again. A second flip before then built on the
	// settings as they were and undid the first.
	let saving = $state('');
	let error = $state('');
	async function setting(values, what) {
		saving = what;
		error = '';
		try {
			const r = await hc.config.patch('hue', values);
			if (!r.ok) {
				error = r.error;
				await load();
				return;
			}
			// Saved: the page's copy says so at once, whatever the reload finds.
			if (config) config = { ...config, hue: { ...(config.hue ?? {}), ...values } };
			const back = await hc.config.restartPlugin();
			if (!back.ok) error = back.error;
			await wait(4000);
			await load(true);
		} catch (e) {
			error = String(e?.message ?? e);
		} finally {
			saving = '';
		}
	}
	function toggleRoom(r) {
		const values = roomSwitch(hue, r, !published(r));
		if (Object.keys(values).length) void setting(values, r.id);
		else error = `Nothing in the plugin's settings names ${r.name} in a way this page can change. Look at publish_grouped_lights_for and skip_grouped_lights_for.`;
	}

	let refreshing = $state(false);
	async function refresh() {
		refreshing = true;
		error = '';
		// A streaming action: followed to its end, so a bridge that did not
		// answer is said here rather than lost after "accepted".
		const r = await runStreaming(hc, 'refresh_devices');
		const problem = refreshProblem(r);
		if (problem) error = problem;
		refreshing = false;
		void load();
	}

	// One bridge read again; a bridge that did not answer says so in its own
	// row. Each bridge refreshes and fails on its own: another starting
	// neither wipes its message nor frees its button.
	let refreshingBridges = $state({});
	let bridgeErrors = $state({});
	async function refreshBridge(b) {
		const id = b.device_id;
		refreshingBridges[id] = true;
		delete bridgeErrors[id];
		const r = await hc.command(id, { action: 'refresh' });
		if (!r.ok) bridgeErrors[id] = `Could not refresh ${hc.devices.label(b)}: ${r.error}`;
		delete refreshingBridges[id];
	}

	// A bridge being removed: its button says so and takes no second click
	// (a second run found the bridge already gone and said it failed).
	let removing = $state({});
	async function remove(b) {
		const id = b.device_id;
		if (removing[id]) return;
		removing[id] = true;
		try {
			const ok = await hc.ui.confirm({
				title: `Remove ${hc.devices.label(b)}?`,
				body: 'Its lights, rooms, scenes and sensors leave homeCore. Automations that use them stop working. You can add the bridge again later.',
				go: 'Remove',
				danger: true
			});
			if (!ok) return;
			error = '';
			const name = hc.devices.label(b);
			const r = await runStreaming(hc, 'unpair_bridge', { bridge_id: b.attributes.bridge_id });
			if (!r.ok) {
				error = `Could not remove ${name}: ${r.error}`;
				return;
			}
			// The plugin forgets the bridge and its key; the settings are
			// homeCore's, and a bridge listed in them is connected to again at
			// the next start. An app with `host.config.replaceTables` takes the
			// row out of `[[bridges]]`: the others go back exactly as read, so
			// their keys (kept hidden as `__redacted__`) stay. An older app, or
			// one that fails, says where to take it out.
			if (configuredBridge(config?.bridges, b.attributes) >= 0) {
				const listed = `${name} is removed, but it is still listed under Static bridges in the plugin's settings, and comes back when the plugin restarts. Take it out there.`;
				if (typeof hc.config.replaceTables !== 'function') error = listed;
				else {
					// The rows as homeCore has them now, not as the page last read them.
					const now = await hc.config.get();
					const list = now.ok ? now.data?.bridges : $state.snapshot(config?.bridges);
					const at = configuredBridge(list, b.attributes);
					if (at >= 0) {
						const w = await hc.config.replaceTables('bridges', list.filter((_, i) => i !== at));
						if (!w.ok)
							error = `${name} is removed, but homeCore could not take it out of Static bridges in the plugin's settings (${w.error}), so it comes back when the plugin restarts. Take it out there.`;
					}
				}
			}
			await load();
		} finally {
			delete removing[id];
		}
	}

	// A new address: the plugin checks it answers as the same bridge, keeps
	// it, and connects there once restarted.
	let moving = $state('');
	async function move(b, host) {
		host = host.trim();
		if (!host || host === b.attributes.host) return;
		moving = b.device_id;
		error = '';
		const r = await hc.action('set_bridge_address', { bridge_id: b.attributes.bridge_id, host });
		if (!r.ok) error = r.error;
		else if (r.data.status === 'error') error = String(r.data.error);
		else {
			const back = await hc.config.restartPlugin();
			if (!back.ok) error = back.error;
		}
		moving = '';
	}

	let adding = $state(false);
	const attention = $derived(
		devices
			.filter((d) => d.device_type !== 'bridge' && d.device_type !== 'scene')
			.flatMap((d) => {
				const out = [];
				if (!d.available && d.device_type === 'light') out.push({ d, why: 'not answering. Switched off at the wall?' });
				const bat = num(d.attributes.battery_pct);
				if (batteryLow(d, alerts)) out.push({ d, why: bat === undefined ? 'battery low' : `battery ${Math.round(bat)} %` });
				if (d.attributes.update_state === 'ready_to_install') out.push({ d, why: 'an update is ready in the Hue app' });
				return out;
			})
	);
	const conn = (b) =>
		!b.available || b.attributes.online === false
			? { tone: 'bad', word: 'Not answering' }
			: b.attributes.integration_state === 'auth_required'
				? { tone: 'warn', word: 'Needs pairing' }
				: b.attributes.live
					? { tone: 'good', word: 'Live' }
					: { tone: 'warn', word: `Checked every ${hue.resync_interval_secs ?? 60} s` };
</script>

<div class="page">
	<header class="hc-head top">
		<span class="hc-quiet hc-num"
			>{bridges.length} bridge{bridges.length === 1 ? '' : 's'} · {count('light')} lights · {sensors} sensors and switches · {count('scene')} scenes</span
		>
		{#if admin}
			<span class="hc-row">
				<button class="hc-pill go" onclick={() => (adding = !adding)}>{adding ? 'Close' : 'Add a bridge'}</button>
				<button class="hc-pill" onclick={refresh} disabled={refreshing}>{refreshing ? 'Refreshing…' : 'Refresh everything'}</button>
			</span>
		{/if}
	</header>
	{#if error}<p class="err" role="alert">{error}</p>{/if}

	{#if adding}
		<Pair {hc} ondone={() => {
			adding = false;
			void load();
		}} />
	{/if}

	<section class="hc-card">
		<div class="hc-head"><h2>Bridges</h2><span class="hc-quiet">live = changes arrive the moment they happen</span></div>
		{#if bridges.length}
			<div class="scroll">
				<table class="hc-table">
					<thead><tr><th>Bridge</th><th>Address</th><th>Connection</th><th>Has</th><th></th></tr></thead>
					<tbody>
						{#each bridges as b (b.device_id)}
							{@const c = conn(b)}
							<tr>
								<td
									><b>{hc.devices.label(b)}</b><br /><span class="hc-quiet hc-num"
										>{b.attributes.model_id === 'BSB002' ? 'Bridge v2' : b.attributes.model_id === 'BSB003' ? 'Bridge Pro' : (b.attributes.model_id ?? 'Bridge')} · {b.attributes.bridge_id}</span
									></td
								>
								<td>
									{#if admin}
										<form
											class="addr"
											onsubmit={(e) => {
												e.preventDefault();
												const v = new FormData(e.currentTarget).get('host');
												void move(b, String(v ?? ''));
											}}
										>
											<input name="host" value={b.attributes.host} aria-label={`Address of ${hc.devices.label(b)}`} />
											{#if moving === b.device_id}<span class="hc-quiet">Checking…</span>{:else}<button class="hc-pill" type="submit">Save</button>{/if}
										</form>
									{:else}<span class="hc-num">{b.attributes.host}</span>{/if}
								</td>
								<td><span class="hc-dot {c.tone}"></span> {c.word}</td>
								<td class="hc-quiet hc-num"
									>{num(b.attributes.light_count) ?? '—'} lights · {num(b.attributes.sensor_count) ?? '—'} sensors · {num(b.attributes.scene_count) ?? '—'} scenes{b.attributes
										.update_state === 'ready_to_install'
										? ' · update waiting in the Hue app'
										: ''}</td
								>
								<td class="actions">
									<button class="hc-pill" disabled={!!refreshingBridges[b.device_id]} onclick={() => refreshBridge(b)}
										>{refreshingBridges[b.device_id] ? 'Refreshing…' : 'Refresh'}</button
									>
									{#if admin}<button class="hc-pill danger" disabled={!!removing[b.device_id]} onclick={() => remove(b)}
										>{removing[b.device_id] ? 'Removing…' : 'Remove'}</button
									>{/if}
								</td>
							</tr>
							{#if bridgeErrors[b.device_id]}
								<tr><td colspan="5"><p class="err" role="alert">{bridgeErrors[b.device_id]}</p></td></tr>
							{/if}
						{/each}
					</tbody>
				</table>
			</div>
		{:else}
			<p class="hc-quiet">No bridge yet. Add one: homeCore looks for it on the network, and you press its button.</p>
		{/if}
	</section>

	<div class="cols">
		<section class="hc-card">
			<div class="hc-head"><h2>Rooms and zones</h2><span class="hc-quiet">as set up in the Hue app</span></div>
			<p class="hc-quiet">
				Each room or zone can be a device of its own in homeCore: one switch and one dimmer for all its lights, a card, and its
				scenes in automations. Changing it restarts the plugin.
			</p>
			<table class="hc-table">
				<thead><tr><th>Room or zone</th><th>Lights · scenes</th><th>As a device</th></tr></thead>
				<tbody>
					{#each rooms as r (r.id)}
						<tr>
							<td
								>{#if published(r)}<button class="link" onclick={() => hc.ui.openDevice(r.device_id)}>{r.name}</button>{:else}{r.name}{/if}
								{#if r.kind === 'zone'}<span class="hc-quiet">zone</span>{/if}
								{#if bridges.length > 1}<span class="hc-quiet">· {bridgeLabel(r)}</span>{/if}
							</td>
							<td class="hc-num">{r.lights} · {r.scenes}</td>
							<td>
								<button
									class="tog"
									class:off={!published(r)}
									role="switch"
									aria-checked={published(r)}
									aria-label={`${r.name} as a device`}
									disabled={!admin || saving !== '' || !config}
									onclick={() => toggleRoom(r)}
								></button>
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
		</section>

		<div class="side">
			<section class="hc-card">
				<h2>Needs a look</h2>
				{#each attention as x (`${x.d.device_id}:${x.why}`)}
					<button class="warn" onclick={() => hc.ui.openDevice(x.d.device_id)}
						><span class="hc-dot bad"></span><span><b>{hc.devices.label(x.d)}</b>: {x.why}</span></button
					>
				{:else}
					<p class="hc-quiet">Nothing. Every light answers, and no battery is low.</p>
				{/each}
				<p class="hc-quiet">Settings › Alerts can send these to you.</p>
			</section>
			<section class="hc-card">
				<h2>Alerts it can raise</h2>
				<dl>
					<dt>Bridge not answering</dt><dd>error</dd>
					<dt>Light not answering</dt><dd>warning</dd>
					<dt>Software update waiting</dt><dd>information · off until wanted</dd>
				</dl>
				<p class="hc-quiet">A low battery is homeCore's own alert, for every device that has one.</p>
			</section>
		</div>
	</div>

	{#if admin && config}
		<section class="hc-card">
			<div class="hc-head">
				<h2>Settings</h2>
				<button class="link" onclick={() => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=settings`)}>All settings ›</button>
			</div>
			<div class="settings">
				<span class="hc-field"
					><span class="hc-label">Entertainment areas</span>
					<span class="hc-row"
						><button
							class="tog"
							class:off={!hue.publish_entertainment_configurations}
							role="switch"
							aria-checked={!!hue.publish_entertainment_configurations}
							aria-label="Show entertainment areas"
							disabled={saving !== '' || !config}
							onclick={() => setting({ publish_entertainment_configurations: !hue.publish_entertainment_configurations }, 'ent')}
						></button>{hue.publish_entertainment_configurations ? 'shown as devices' : 'not shown'}</span
					></span
				>
				<span class="hc-field"
					><span class="hc-label">Live updates</span>
					<span class="hc-row"
						><button
							class="tog"
							class:off={hue.eventstream_enabled === false}
							role="switch"
							aria-checked={hue.eventstream_enabled !== false}
							aria-label="Live updates from the bridge"
							disabled={saving !== '' || !config}
							onclick={() => setting({ eventstream_enabled: hue.eventstream_enabled === false }, 'live')}
						></button>{hue.eventstream_enabled === false ? `checked every ${hue.resync_interval_secs ?? 60} s` : 'on'}</span
					></span
				>
			</div>
			{#if saving}<p class="hc-quiet">Saving, and restarting the plugin…</p>{/if}
		</section>
	{/if}
</div>

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: 16px;
		container-type: inline-size;
	}
	h2 {
		margin: 0;
		font-size: 17px;
	}
	.err {
		margin: 0;
		color: var(--alert);
	}
	.scroll {
		overflow-x: auto;
	}
	.hc-table {
		width: 100%;
	}
	td {
		vertical-align: middle;
	}
	.addr {
		display: flex;
		gap: 6px;
		align-items: center;
	}
	.addr input {
		width: 150px;
		min-height: 34px;
		border-radius: 9px;
		border: 1px solid var(--line);
		background: var(--surface);
		padding: 0 8px;
		font-family: var(--font-num, monospace);
	}
	.addr .hc-pill {
		min-height: 34px;
	}
	.actions {
		white-space: nowrap;
		text-align: right;
	}
	.actions .hc-pill {
		min-height: 32px;
	}
	.cols {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: 16px;
	}
	@container (min-width: 820px) {
		.cols {
			grid-template-columns: minmax(0, 1.7fr) minmax(0, 1fr);
			align-items: start;
		}
	}
	.side {
		display: flex;
		flex-direction: column;
		gap: 16px;
	}
	.link {
		border: none;
		background: none;
		padding: 0;
		color: var(--accent);
		font-weight: 600;
	}
	.warn {
		display: flex;
		gap: 10px;
		align-items: center;
		text-align: left;
		padding: 10px 12px;
		border-radius: 10px;
		background: var(--alert-bg);
		border: 1px solid var(--alert-line);
		font-size: 14px;
	}
	dl {
		display: grid;
		grid-template-columns: minmax(0, 1fr) auto;
		gap: 6px 12px;
		margin: 0;
		font-size: 14px;
	}
	dd {
		margin: 0;
		color: var(--ink-muted);
	}
	.settings {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
		gap: 16px;
	}
	.tog {
		width: 46px;
		height: 28px;
		border-radius: 14px;
		background: var(--track-on, var(--accent));
		position: relative;
		flex: none;
		border: none;
	}
	.tog::after {
		content: '';
		position: absolute;
		right: 3px;
		top: 3px;
		width: 22px;
		height: 22px;
		border-radius: 50%;
		background: #fff;
	}
	.tog.off {
		background: var(--track-off, #cfc8ba);
	}
	.tog.off::after {
		right: auto;
		left: 3px;
	}
	.tog:disabled {
		opacity: 0.5;
	}
</style>
