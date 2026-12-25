<svelte:options customElement={{ tag: 'hc-hue-page', props: { host: { type: 'Object' } } }} />

<!-- Hue's plugin page, inside the frame the app draws (title, state, version,
     tabs): the figures, its bridges and adding one, its rooms and zones (and
     which are devices of their own), what needs a look, and upkeep. -->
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
				if (!d.available && d.device_type === 'light')
					out.push({ d, tone: 'bad', word: 'Not answering', why: 'Switched off at the wall?' });
				const bat = num(d.attributes.battery_pct);
				if (batteryLow(d, alerts))
					out.push({ d, tone: 'bad', word: 'Battery low', why: bat === undefined ? 'Its battery needs changing' : `Battery at ${Math.round(bat)}%` });
				if (d.attributes.update_state === 'ready_to_install')
					out.push({ d, tone: 'info', word: 'Update ready', why: 'Install it from the Hue app' });
				return out;
			})
	);
	const conn = (b) =>
		!b.available || b.attributes.online === false
			? { tone: 'bad', word: 'Not answering' }
			: b.attributes.integration_state === 'auth_required'
				? { tone: 'info', word: 'Needs pairing' }
				: b.attributes.live
					? { tone: 'good', word: 'Live' }
					: { tone: 'info', word: `Checked every ${hue.resync_interval_secs ?? 60} s` };
	const model = (b) =>
		b.attributes.model_id === 'BSB002' ? 'Bridge v2' : b.attributes.model_id === 'BSB003' ? 'Bridge Pro' : (b.attributes.model_id ?? 'Bridge');
	const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
	// What a bridge has, leaving out a figure it has not counted yet.
	const has = (b) =>
		[
			[num(b.attributes.light_count), 'light'],
			[num(b.attributes.sensor_count), 'sensor'],
			[num(b.attributes.scene_count), 'scene']
		]
			.filter(([n]) => n !== undefined)
			.map(([n, w]) => plural(n, w))
			.join(' · ');

	// homeCore's other alerts on Hue's devices (an alert rule, a plugin
	// alert), which the lines above do not already say.
	const others = $derived((alerts ?? []).filter((x) => !['low_battery', 'offline'].includes(x.kind) && !x.acknowledged));

	// The figures the page opens with, each with what is wrong under it.
	const silentBridges = $derived(bridges.filter((b) => conn(b).tone === 'bad').length);
	const silentLights = $derived(devices.filter((d) => d.device_type === 'light' && !d.available).length);
	const lowBatteries = $derived(
		devices.filter((d) => d.device_type !== 'bridge' && d.device_type !== 'scene' && batteryLow(d, alerts)).length
	);
	const sceneRooms = $derived(rooms.filter((r) => r.scenes > 0).length);
	const stats = $derived([
		{
			label: 'Bridges',
			value: bridges.length,
			bad: silentBridges > 0,
			note: !bridges.length
				? 'None added yet'
				: silentBridges
					? `${silentBridges} not answering`
					: bridges.every((b) => b.attributes.live)
						? 'Live'
						: 'Answering'
		},
		{
			label: 'Lights',
			value: count('light'),
			bad: silentLights > 0,
			note: silentLights ? `${silentLights} not answering` : count('light') ? 'All answering' : 'None yet'
		},
		{
			label: 'Sensors and switches',
			value: sensors,
			bad: lowBatteries > 0,
			note: lowBatteries ? `${plural(lowBatteries, 'battery', 'batteries')} low` : 'No battery is low'
		},
		{ label: 'Scenes', value: count('scene'), bad: false, note: sceneRooms ? `In ${plural(sceneRooms, 'room')}` : 'From the Hue app' }
	]);
</script>

<div class="page">
	{#if error}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>
	{/if}

	<div class="hc-stats">
		{#each stats as s (s.label)}
			<div class="hc-stat" class:bad={s.bad}>
				<span class="hc-eyebrow">{s.label}</span>
				<span class="hc-stat-value hc-num">{s.value}</span>
				<span class="hc-small">{s.note}</span>
			</div>
		{/each}
	</div>

	{#if adding}
		<Pair {hc} ondone={() => {
			adding = false;
			void load();
		}} />
	{/if}

	<section class="hc-panel">
		<div class="hc-panel-head">
			<div>
				<h2>Bridges</h2>
				<p class="hc-small">Live means changes arrive the moment they happen</p>
			</div>
			{#if admin}
				<button class="hc-btn" class:go={!adding} onclick={() => (adding = !adding)}>{adding ? 'Close' : 'Add a bridge'}</button>
			{/if}
		</div>
		{#if bridges.length}
			<table class="hc-table hc-data">
				<thead><tr><th>Bridge</th><th>Address</th><th>Connection</th><th>Has</th><th></th></tr></thead>
				<tbody>
					{#each bridges as b (b.device_id)}
						{@const c = conn(b)}
						<tr>
							<td
								><span class="name">{hc.devices.label(b)}</span><span class="hc-small hc-num">{model(b)} · {b.attributes.bridge_id}</span></td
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
										<input class="hc-input hc-num" name="host" value={b.attributes.host} aria-label={`Address of ${hc.devices.label(b)}`} />
										{#if moving === b.device_id}<span class="hc-small">Checking</span>{:else}<button class="hc-btn small" type="submit">Save</button>{/if}
									</form>
								{:else}<span class="hc-num">{b.attributes.host}</span>{/if}
							</td>
							<td><span class="hc-state {c.tone}">{c.word}</span></td>
							<td
								>{has(b) || 'Not counted yet'}{#if b.attributes.update_state === 'ready_to_install'}<span class="hc-small"
										>An update is waiting in the Hue app</span
									>{/if}</td
							>
							<td class="end">
								<button class="hc-btn small" disabled={!!refreshingBridges[b.device_id]} onclick={() => refreshBridge(b)}
									>{refreshingBridges[b.device_id] ? 'Refreshing' : 'Refresh'}</button
								>
							</td>
						</tr>
						{#if bridgeErrors[b.device_id]}
							<tr
								><td colspan="5"
									><div class="hc-notice bad" role="alert"><span class="hc-notice-text">{bridgeErrors[b.device_id]}</span></div></td
								></tr
							>
						{/if}
					{/each}
				</tbody>
			</table>
		{:else}
			<div class="hc-empty">
				<strong>No bridge yet</strong>
				<span>Add one: homeCore looks for it on the network, and you press its button.</span>
			</div>
		{/if}
	</section>

	<div class="cols">
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Rooms and zones</h2>
				<span class="hc-small">As set up in the Hue app</span>
			</div>
			<p class="hc-small lede">
				A room or zone can be a homeCore device of its own: one switch and one dimmer for all its lights, a card, and its scenes
				in automations. Changing this restarts the plugin.
			</p>
			{#if saving}<p class="hc-small lede" role="status">Saving, and restarting the plugin</p>{/if}
			{#if rooms.length}
				<table class="hc-table hc-data">
					<thead><tr><th>Room or zone</th><th class="end">Lights</th><th class="end">Scenes</th><th class="end">As a device</th></tr></thead>
					<tbody>
						{#each rooms as r (r.id)}
							<tr>
								<td
									>{#if published(r)}<button class="link" onclick={() => hc.ui.openDevice(r.device_id)}>{r.name}</button>{:else}<span
											class="name">{r.name}</span
										>{/if}
									{#if r.kind === 'zone' || bridges.length > 1}
										<span class="hc-small">{[r.kind === 'zone' ? 'Zone' : '', bridges.length > 1 ? bridgeLabel(r) : ''].filter(Boolean).join(' · ')}</span>
									{/if}
								</td>
								<td class="end hc-num">{r.lights}</td>
								<td class="end hc-num">{r.scenes}</td>
								<td class="end">
									<input
										type="checkbox"
										role="switch"
										class="hc-switch"
										checked={published(r)}
										aria-label={`${r.name} as a device`}
										disabled={!admin || saving !== '' || !config}
										onchange={(e) => {
											// The switch shows what the plugin says, not the click.
											e.currentTarget.checked = published(r);
											toggleRoom(r);
										}}
									/>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			{:else}
				<div class="hc-empty">
					<strong>No rooms yet</strong>
					<span>Rooms and zones made in the Hue app show here once a bridge is added.</span>
				</div>
			{/if}
		</section>

		<div class="side">
			<section class="hc-panel">
				<div class="hc-panel-head"><h2>Needs a look</h2></div>
				{#if attention.length || others.length}
					<ul class="hc-list">
						{#each attention as x (`${x.d.device_id}:${x.word}`)}
							<li class="hc-item">
								<span class="hc-item-body"
									><button class="link" onclick={() => hc.ui.openDevice(x.d.device_id)}>{hc.devices.label(x.d)}</button><span
										class="hc-small">{x.why}</span
									></span
								>
								<span class="hc-state {x.tone}">{x.word}</span>
							</li>
						{/each}
						{#each others as x (x.id)}
							<li class="hc-item">
								<span class="hc-item-body"
									><button class="link" onclick={() => hc.ui.openDevice(x.device_id)}>{x.message}</button></span
								>
								<span class="hc-state {x.severity === 'info' ? 'info' : 'bad'}">{x.severity === 'info' ? 'Note' : 'Alert'}</span>
							</li>
						{/each}
					</ul>
				{:else}
					<ul class="hc-list">
						<li class="hc-item">
							<span class="hc-item-body">Nothing<span class="hc-small">Every light answers, and no battery is low.</span></span>
							<span class="hc-state good">Good</span>
						</li>
					</ul>
				{/if}
			</section>
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Alerts it can raise</h2>
					<button class="link" onclick={() => hc.ui.navigate('/settings/alerts')}>Alert settings</button>
				</div>
				<ul class="hc-list">
					<li class="hc-item"><span class="hc-item-body">Bridge not answering</span><span class="hc-state tag bad">Error</span></li>
					<li class="hc-item"><span class="hc-item-body">Light not answering</span><span class="hc-state tag on">Warning</span></li>
					<li class="hc-item"><span class="hc-item-body">Software update waiting</span><span class="hc-state tag">Off until wanted</span></li>
				</ul>
				<p class="hc-small lede">A low battery is homeCore's own alert, for every device that has one.</p>
			</section>
		</div>
	</div>

	{#if bridges.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Upkeep</h2>
				<span class="hc-small">Rarely needed</span>
			</div>
			<ul class="hc-list">
				<li class="hc-item">
					<span class="hc-item-body"
						>Read everything again<span class="hc-small"
							>Asks every bridge for its lights, rooms, scenes and sensors. Use it after changes in the Hue app that have not shown up.</span
						></span
					>
					<button class="hc-btn small" onclick={refresh} disabled={refreshing}>{refreshing ? 'Refreshing' : 'Refresh everything'}</button>
				</li>
				{#if admin}
					{#each bridges as b (b.device_id)}
						<li class="hc-item">
							<span class="hc-item-body"
								>Remove {hc.devices.label(b)}<span class="hc-small"
									>Its lights, rooms, scenes and sensors leave homeCore. You can add the bridge again later.</span
								></span
							>
							<button class="hc-btn small danger" disabled={!!removing[b.device_id]} onclick={() => remove(b)}
								>{removing[b.device_id] ? 'Removing' : 'Remove'}</button
							>
						</li>
					{/each}
				{/if}
			</ul>
		</section>
	{/if}
</div>

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	.name {
		font-weight: 600;
	}
	.hc-item-body .hc-small {
		display: block;
	}
	.lede {
		padding: var(--space-3) var(--space-4) 0;
	}
	.hc-list + .lede {
		padding-bottom: var(--space-3);
	}
	.addr {
		display: flex;
		gap: var(--space-2);
		align-items: center;
	}
	.addr .hc-input {
		width: 150px;
		max-width: 100%;
	}
	.cols {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: var(--space-4);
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
		gap: var(--space-4);
	}
	.link {
		border: none;
		background: none;
		padding: 0;
		font: inherit;
		font-size: var(--text-body);
		font-weight: 600;
		color: var(--accent);
		text-align: left;
		cursor: pointer;
	}
	/* The kit stacks a table into a card per row on a phone; inside a panel
	   the rows keep the panel's inset. */
	@media (max-width: 640px) {
		.page table.hc-table tr {
			padding: var(--space-2) var(--space-4);
		}
		.page table.hc-table tr:first-child {
			border-top: 0;
		}
	}
</style>
