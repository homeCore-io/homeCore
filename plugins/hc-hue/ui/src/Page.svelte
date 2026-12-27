<svelte:options customElement={{ tag: 'hc-hue-page', props: { host: { type: 'Object' } } }} />

<!-- Hue's plugin page, inside the frame the app draws (title, state, version,
     tabs): the figures, its bridges and adding one, what needs a look, the
     alerts it can raise, and upkeep. Its rooms, lights, sensors and switches
     are on the Devices tab (Devices.svelte). -->
<script>
	import Bridge from './lib/Bridge.svelte';
	import Pair from './lib/Pair.svelte';
	import { boardOf, glowsOf, headline, lightLook, paletteCss, sensorLook, shortName } from './lib/board.js';
	import { follow, temperature } from './lib/units.svelte.js';
	import { adopt, batteryLow, configuredBridge, num, refreshProblem, roomsRead, runStreaming } from './lib/hue.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));
	$effect(() => follow(hc));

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

	// Rooms and zones, from the plugin: how many have scenes is a figure here.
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

	let error = $state('');
	// A figure about devices opens the Devices tab, narrowed to what it counts.
	const goDevices = (chip) => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices${chip ? `&show=${chip}` : ''}`);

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
	const hasList = (b) =>
		[
			[num(b.attributes.light_count), 'light'],
			[num(b.attributes.sensor_count), 'sensor'],
			[num(b.attributes.scene_count), 'scene']
		]
			.filter(([n]) => n !== undefined)
			.map(([n, w]) => plural(n, w));
	// How a bridge is drawn: live, answering, waiting for its button, silent.
	const bridgeLook = (b) =>
		conn(b).tone === 'bad' ? 'bad' : b.attributes.integration_state === 'auth_required' ? 'pair' : b.attributes.live ? 'good' : 'poll';
	const bridgeName = (id) => {
		const b = bridges.find((x) => String(x.attributes.bridge_id ?? '').toLowerCase() === String(id ?? '').toLowerCase());
		return b ? hc.devices.label(b) : '';
	};

	// The house drawn: each room and zone with its lights as they are now,
	// and every light once (zones repeat their rooms') for the bars on top.
	const board = $derived(boardOf(devices, rooms));
	const bars = $derived(board.filter((r) => r.kind !== 'zone').flatMap((r) => r.lights));
	const onCount = $derived(bars.filter((d) => d.available && d.attributes.on).length);
	const houseGlow = $derived(glowsOf(bars, 2));
	const words = $derived(headline(board));
	const byName = (a, b) => hc.devices.label(a).localeCompare(hc.devices.label(b));
	const sensorList = $derived(devices.filter((d) => ['motion_sensor', 'button', 'contact_sensor'].includes(d.device_type ?? '')).sort(byName));
	const batteries = $derived(sensorList.filter((d) => num(d.attributes.battery_pct) !== undefined));
	const sceneList = $derived(devices.filter((d) => d.device_type === 'scene').sort(byName));
	const liveWord = $derived(
		!bridges.length || bridges.some((b) => conn(b).tone === 'bad') ? 'Not all answering' : bridges.every((b) => b.attributes.live) ? 'Live' : 'Answering'
	);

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
			show: silentLights ? 'quiet' : 'lights',
			value: count('light'),
			bad: silentLights > 0,
			note: silentLights ? `${silentLights} not answering` : count('light') ? 'All answering' : 'None yet'
		},
		{
			label: 'Sensors and switches',
			show: lowBatteries ? 'low' : 'sensors',
			value: sensors,
			bad: lowBatteries > 0,
			note: lowBatteries ? `${plural(lowBatteries, 'battery', 'batteries')} low` : 'No battery is low'
		},
		{ label: 'Scenes', value: count('scene'), bad: false, note: sceneRooms ? `In ${plural(sceneRooms, 'room')}` : 'From the Hue app' }
	]);
</script>

{#snippet figure(s)}
	<span class="hc-eyebrow">{s.label}</span>
	<span class="hc-stat-value hc-num">{s.value}</span>
	{#if s.label === 'Bridges' && bridges.length}
		<span class="dots" aria-hidden="true">{#each bridges as b (b.device_id)}<i class={[conn(b).tone]}></i>{/each}</span>
	{:else if s.label === 'Lights' && s.value}
		<span class="split" aria-hidden="true">
			{#if onCount}<i class="on" style:flex={onCount}></i>{/if}
			{#if s.value - onCount - silentLights > 0}<i style:flex={s.value - onCount - silentLights}></i>{/if}
			{#if silentLights}<i class="gone" style:flex={silentLights}></i>{/if}
		</span>
	{:else if s.label === 'Sensors and switches' && batteries.length}
		<span class="cells" aria-hidden="true"
			>{#each batteries as d (d.device_id)}<i class={['cell', { low: batteryLow(d, alerts) }]}><b style:width="{Math.max(8, Math.min(100, d.attributes.battery_pct))}%"></b></i>{/each}</span
		>
	{:else if s.label === 'Scenes' && sceneList.length}
		<span class="mosaic" aria-hidden="true">{#each sceneList as sc (sc.device_id)}<i style:background={paletteCss(sc)}></i>{/each}</span>
	{/if}
	<span class="hc-small">{s.note}</span>
{/snippet}

<div class="page">
	{#if error}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>
	{/if}

	{#if bars.length}
		<section class="hc-panel hero" style:--g1={houseGlow[0] ?? 'transparent'} style:--g2={houseGlow[1] ?? houseGlow[0] ?? 'transparent'}>
			<div class="lead">
				<span class={['livetag', { off: liveWord !== 'Live' }]}><i></i>{liveWord}</span>
				<h2 class="big"><b>{onCount} of {bars.length}</b> {bars.length === 1 ? 'light' : 'lights'} on</h2>
				<p class="hc-small">{words}</p>
				<div class="acts">
					<button class="hc-btn" onclick={() => goDevices('lights')}>All lights</button>
					<button class="hc-btn" onclick={() => goDevices('')}>All devices</button>
				</div>
			</div>
			<div class="glow" role="img" aria-label={`${onCount} of ${bars.length} lights on. ${words}`}>
				<div class="bars">
					{#each bars as d (d.device_id)}
						{@const l = lightLook(d)}
						<i class={['bar', l.state]} style:height={l.state === 'on' ? `${Math.max(8, l.pct)}%` : null} style:--c={l.fill} style:--g={l.glow} title={`${hc.devices.label(d)}: ${l.words}`}></i>
					{/each}
				</div>
				<span class="hc-small">Each bar is a light, as bright as it is now</span>
			</div>
		</section>
	{/if}

	<div class="hc-stats four">
		{#each stats as s (s.label)}
			{#if s.show !== undefined}
				<button type="button" class={['hc-stat', { bad: s.bad }]} onclick={() => goDevices(s.show)}>{@render figure(s)}</button>
			{:else}
				<div class={['hc-stat', { bad: s.bad }]}>{@render figure(s)}</div>
			{/if}
		{/each}
	</div>

	{#if board.length}
		<div class="board">
			{#each board as r (r.key)}
				{@const g = glowsOf(r.lights, 2)}
				{@const sub = [r.kind === 'zone' ? 'Zone' : '', bridges.length > 1 ? bridgeName(r.bridge_id) : ''].filter(Boolean).join(' · ')}
				<section class="hc-panel room" class:lit={r.on > 0} style:--g1={g[0] ?? 'transparent'} style:--g2={g[1] ?? g[0] ?? 'transparent'}>
					<div class="room-head">
						<div class="room-title">
							{#if r.device_id}<button class="link room-name" onclick={() => hc.ui.openDevice(r.device_id)}>{r.name}</button>{:else}<h2 class="room-name">{r.name}</h2>{/if}
							{#if sub}<span class="hc-small">{sub}</span>{/if}
						</div>
						<span class="room-state">
							{#if r.gone}<span class="hc-state bad">{r.gone} not answering</span>{/if}
							<span class="hc-state {r.on ? 'on' : 'off'}">{r.on ? `${r.on} of ${r.lights.length} on` : r.lights.length === 1 ? 'Off' : 'All off'}</span>
						</span>
					</div>
					<div class="lamps">
						{#each r.lights as d (d.device_id)}
							{@const l = lightLook(d)}
							<button class={['lamp', l.state]} style:--c={l.fill} style:--g={l.glow} style:--pct={l.pct} onclick={() => hc.ui.openDevice(d.device_id)} title={hc.devices.label(d)}>
								<span class="bulb"
									>{#if l.state === 'gone'}<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18" /></svg>{/if}</span
								>
								<b>{shortName(hc.devices.label(d), r.name)}</b>
								<span class="hc-small hc-num">{l.words}</span>
							</button>
						{/each}
					</div>
					{#if r.scenes.length}
						<div class="scenes">
							<span class="hc-small">{r.running ? `${hc.devices.label(r.running)} is running` : plural(r.scenes.length, 'scene')}</span>
							<span class="pals">
								{#each r.scenes as sc (sc.device_id)}
									<button
										class={['pal', { on: sc.attributes.active === true }]}
										style:background={paletteCss(sc)}
										title={hc.devices.label(sc)}
										aria-label={`Scene ${hc.devices.label(sc)}${sc.attributes.active === true ? ', running' : ''}`}
										onclick={() => hc.ui.openDevice(sc.device_id)}
									></button>
								{/each}
							</span>
						</div>
					{/if}
				</section>
			{/each}
		</div>
	{/if}

	{#if sensorList.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<div>
					<h2>Sensors and switches</h2>
					<p class="hc-small">What each one says right now</p>
				</div>
				<button class="link" onclick={() => goDevices('sensors')}>Show in Devices</button>
			</div>
			<div class="sensors">
				{#each sensorList as d (d.device_id)}
					{@const k = sensorLook(d)}
					{@const bat = num(d.attributes.battery_pct)}
					{@const t = num(d.attributes.temperature)}
					{@const lux = num(d.attributes.illuminance)}
					<button class={['sensor', { active: k.active, gone: k.gone }]} onclick={() => hc.ui.openDevice(d.device_id)}>
						<span class="eye">
							<svg viewBox="0 0 32 32" width="30" height="30" fill="none" aria-hidden="true">
								{#if k.kind === 'motion'}
									<circle class="dot" cx="16" cy="16" r="4" />
									<path class="w1" d="M9.500 9.500a9.200 9.200 0 0 0 0 13M22.500 9.500a9.200 9.200 0 0 1 0 13" />
									<path class="w2" d="M5.500 5.500a14.800 14.800 0 0 0 0 21M26.500 5.500a14.800 14.800 0 0 1 0 21" />
								{:else if k.kind === 'contact'}
									<rect class="frame" x="7" y="4" width="12" height="24" rx="2" />
									<rect class="frame" x="22" y="8" width="4" height="16" rx="2" />
								{:else}
									<rect class="frame" x="10" y="3" width="12" height="26" rx="4" />
									<circle class="dot" cx="16" cy="9" r="1.800" /><circle class="dot" cx="16" cy="14" r="1.800" /><circle class="dot" cx="16" cy="19" r="1.800" /><circle class="dot" cx="16" cy="24" r="1.800" />
								{/if}
							</svg>
						</span>
						<span class="sensor-body"><b>{hc.devices.label(d)}</b><span class="hc-small">{k.word}</span></span>
						<span class="facts">
							{#if t !== undefined}<span class="hc-chip hc-num">{temperature(t).n} {temperature(t).unit}</span>{/if}
							{#if lux !== undefined}<span class="hc-chip hc-num">{Math.round(lux)} lux</span>{/if}
							{#if bat !== undefined}
								<span class="battery"><i class={['cell', { low: batteryLow(d, alerts) }]}><b style:width="{Math.max(8, Math.min(100, bat))}%"></b></i><span class="hc-small hc-num">{Math.round(bat)}%</span></span>
							{/if}
						</span>
					</button>
				{/each}
			</div>
		</section>
	{/if}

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
			<div class="bridges">
				{#each bridges as b (b.device_id)}
					{@const c = conn(b)}
					<div class="bridge">
						<Bridge state={bridgeLook(b)} />
						<div class="bridge-body">
							<div class="bridge-top">
								<span class="who"><span class="name">{hc.devices.label(b)}</span><span class="hc-small hc-num">{model(b)} · {b.attributes.bridge_id}</span></span>
								<span class="hc-state {c.tone}">{c.word}</span>
							</div>
							<div class="chips">
								{#each hasList(b) as h (h)}<span class="hc-chip hc-num">{h}</span>{:else}<span class="hc-small">Not counted yet</span>{/each}
							</div>
							{#if b.attributes.update_state === 'ready_to_install'}<span class="hc-small">An update is waiting in the Hue app</span>{/if}
							<div class="bridge-acts">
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
								<button class="hc-btn small" disabled={!!refreshingBridges[b.device_id]} onclick={() => refreshBridge(b)}
									>{refreshingBridges[b.device_id] ? 'Refreshing' : 'Refresh'}</button
								>
							</div>
							{#if bridgeErrors[b.device_id]}
								<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{bridgeErrors[b.device_id]}</span></div>
							{/if}
						</div>
					</div>
				{/each}
			</div>
		{:else}
			<div class="hc-empty">
				<strong>No bridge yet</strong>
				<span>Add one: homeCore looks for it on the network, and you press its button.</span>
			</div>
		{/if}
	</section>

	<div class="cols">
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

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-hue-devices host={hc}></hc-hue-devices>{/if}

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	/* A figure that opens the Devices tab is still a figure. */
	button.hc-stat {
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	button.hc-stat:hover {
		border-color: var(--line-strong);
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
			grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
			align-items: start;
		}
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
	.hc-stat .hc-small {
		display: block;
	}
	.four {
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 150px), 1fr));
	}

	/* ---- the top: the house's light, as bars ---- */
	.hero {
		display: grid;
		grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
		gap: var(--space-6);
		align-items: center;
		padding: var(--space-6);
		overflow: hidden;
		background:
			radial-gradient(110% 140% at 100% 0%, color-mix(in srgb, var(--g1) 22%, transparent), transparent 60%),
			radial-gradient(90% 120% at 0% 100%, color-mix(in srgb, var(--g2) 14%, transparent), transparent 55%), var(--surface);
	}
	.lead {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		align-items: flex-start;
		min-width: 0;
	}
	.big {
		margin: 0;
		font-size: clamp(1.5rem, 1rem + 2vw, 2.3rem);
		line-height: 1.15;
	}
	.big b {
		color: var(--accent);
	}
	.livetag {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		font-size: var(--text-label);
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--state-good-ink, var(--state-good));
	}
	.livetag i {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: currentColor;
		animation: beat 1.600s ease-in-out infinite;
	}
	.livetag.off {
		color: var(--ink-muted);
	}
	.livetag.off i {
		animation: none;
	}
	@keyframes beat {
		50% {
			opacity: 0.25;
		}
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.glow {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		align-items: center;
		min-width: 0;
		text-align: center;
	}
	.bars {
		display: flex;
		align-items: flex-end;
		justify-content: center;
		gap: clamp(2px, 1.5%, 10px);
		width: 100%;
		height: 150px;
		padding: var(--space-3) var(--space-3) 0;
		border-bottom: 2px solid var(--line-strong);
	}
	.bar {
		flex: 1 1 0;
		min-width: 3px;
		max-width: 34px;
		height: 6px;
		border-radius: var(--r-s) var(--r-s) 0 0;
		background: var(--track-off);
		transition:
			height 0.400s ease,
			box-shadow 0.400s ease;
	}
	.bar.on {
		background: var(--c);
		box-shadow:
			0 0 0 1px color-mix(in srgb, var(--ink) 14%, transparent),
			0 -4px 22px color-mix(in srgb, var(--g) 55%, transparent);
	}
	.bar.gone {
		background: none;
		border: 1px dashed var(--state-bad);
		border-bottom: 0;
		height: 12px;
	}

	/* ---- figures ---- */
	.dots,
	.cells,
	.split,
	.mosaic {
		display: flex;
		gap: var(--space-1);
		margin: var(--space-2) 0;
	}
	.dots i {
		width: 12px;
		height: 12px;
		border-radius: 50%;
		background: var(--state-info, var(--accent));
	}
	.dots i.good {
		background: var(--state-good);
	}
	.dots i.bad {
		background: var(--state-bad);
	}
	.split {
		gap: 2px;
		height: 10px;
		border-radius: var(--r-pill);
		overflow: hidden;
	}
	.split i {
		background: var(--track-off);
	}
	.split i.on {
		background: var(--accent);
	}
	.split i.gone {
		background: var(--state-bad);
	}
	.cells {
		flex-wrap: wrap;
	}
	.cell {
		display: block;
		width: 26px;
		height: 10px;
		padding: 1px;
		border: 1px solid var(--line-strong);
		border-radius: var(--r-s);
	}
	.cell b {
		display: block;
		height: 100%;
		background: var(--state-good);
	}
	.cell.low b {
		background: var(--state-bad);
	}
	.mosaic {
		gap: 1px;
		height: 10px;
		border-radius: var(--r-pill);
		overflow: hidden;
	}
	.mosaic i {
		flex: 1 1 0;
		min-width: 1px;
	}

	/* ---- the rooms, each light as it is now ---- */
	.board {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 330px), 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	.room {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		padding: var(--space-4);
		overflow: hidden;
	}
	.room.lit {
		background:
			radial-gradient(120% 90% at 0% 0%, color-mix(in srgb, var(--g1) 20%, transparent), transparent 65%),
			radial-gradient(100% 90% at 100% 100%, color-mix(in srgb, var(--g2) 12%, transparent), transparent 60%), var(--surface);
	}
	.room-head {
		display: flex;
		align-items: flex-start;
		justify-content: space-between;
		gap: var(--space-2);
	}
	.room-title {
		min-width: 0;
	}
	.room-title .hc-small {
		display: block;
	}
	.room-name {
		margin: 0;
		font-size: 1.1rem;
		font-weight: 700;
		line-height: 1.25;
	}
	h2.room-name {
		color: var(--ink);
	}
	.room-state {
		display: flex;
		flex-wrap: wrap;
		justify-content: flex-end;
		gap: var(--space-1);
		flex: none;
	}
	.lamps {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(88px, 1fr));
		gap: var(--space-2);
	}
	.lamp {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: var(--space-1);
		min-width: 0;
		padding: var(--space-3) var(--space-1) var(--space-2);
		border: 1px solid transparent;
		border-radius: var(--r-m);
		background: none;
		color: inherit;
		font: inherit;
		text-align: center;
		cursor: pointer;
	}
	.lamp:hover,
	.lamp:focus-visible {
		border-color: var(--line-strong);
		background: color-mix(in srgb, var(--surface-2) 70%, transparent);
	}
	.lamp b {
		max-width: 100%;
		font-size: var(--text-small);
		font-weight: 600;
		line-height: 1.25;
		overflow-wrap: anywhere;
	}
	/* The ring is how bright it is; the middle is its color. */
	.bulb {
		display: grid;
		place-items: center;
		width: 52px;
		height: 52px;
		margin-bottom: var(--space-1);
		border-radius: 50%;
		background: conic-gradient(var(--ink-2) calc(var(--pct, 0) * 1%), var(--line) 0);
		position: relative;
		transition: box-shadow 0.400s ease;
	}
	.bulb::after {
		content: '';
		position: absolute;
		inset: 4px;
		border-radius: 50%;
		border: 2px solid var(--surface);
		background: var(--track-off);
	}
	.lamp.on .bulb {
		box-shadow: 0 0 calc(6px + var(--pct) * 0.2px) color-mix(in srgb, var(--g) 70%, transparent);
	}
	.lamp.on .bulb::after {
		background: var(--c);
	}
	.lamp.off b,
	.lamp.gone b {
		color: var(--ink-2);
	}
	.lamp.gone .bulb {
		background: none;
		border: 2px dashed var(--state-bad);
	}
	.lamp.gone .bulb::after {
		display: none;
	}
	.lamp.gone svg {
		stroke: var(--state-bad);
		stroke-width: 2.500;
		stroke-linecap: round;
	}
	.lamp.gone .hc-small {
		color: var(--state-bad-ink, var(--state-bad));
	}
	.scenes {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		margin-top: auto;
		padding-top: var(--space-3);
		border-top: 1px solid var(--line);
	}
	.pals {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.pal {
		width: 28px;
		height: 28px;
		padding: 0;
		border: 1px solid color-mix(in srgb, var(--ink) 18%, transparent);
		border-radius: 50%;
		cursor: pointer;
	}
	.pal:hover,
	.pal:focus-visible {
		transform: scale(1.12);
	}
	.pal.on {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}

	/* ---- sensors and switches ---- */
	.sensors {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 300px), 1fr));
		gap: var(--space-3);
		padding: var(--space-4);
	}
	.sensor {
		display: grid;
		grid-template-columns: auto minmax(0, 1fr);
		gap: var(--space-2) var(--space-3);
		align-items: center;
		padding: var(--space-3);
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		background: var(--surface-2);
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.sensor:hover {
		border-color: var(--line-strong);
	}
	.sensor.active {
		border-color: var(--accent);
	}
	.eye {
		display: grid;
		place-items: center;
		width: 46px;
		height: 46px;
		border-radius: 50%;
		background: var(--bg);
		color: var(--ink-muted);
	}
	.eye svg {
		stroke: currentColor;
		stroke-width: 1.800;
		stroke-linecap: round;
	}
	.eye .dot {
		fill: currentColor;
		stroke: none;
	}
	.eye .w2 {
		opacity: 0.45;
	}
	.sensor.active .eye {
		color: var(--accent);
	}
	.sensor.active .eye .w1,
	.sensor.active .eye .w2 {
		animation: beat 1.200s ease-in-out infinite;
	}
	.sensor.active .eye .w2 {
		animation-delay: 0.300s;
	}
	.sensor.gone .eye {
		color: var(--state-bad);
	}
	.sensor.gone .sensor-body .hc-small {
		color: var(--state-bad-ink, var(--state-bad));
	}
	.sensor-body {
		display: flex;
		flex-direction: column;
		min-width: 0;
	}
	.facts {
		grid-column: 1 / -1;
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-2);
	}
	.battery {
		display: inline-flex;
		align-items: center;
		gap: var(--space-1);
		margin-left: auto;
	}

	/* ---- bridges, drawn ---- */
	.bridges {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 400px), 1fr));
		gap: var(--space-3);
		padding: var(--space-4);
	}
	.bridge {
		display: flex;
		gap: var(--space-4);
		align-items: flex-start;
		padding: var(--space-4);
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		background: var(--surface-2);
	}
	.bridge-body {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		flex: 1;
		min-width: 0;
	}
	.bridge-top {
		display: flex;
		flex-wrap: wrap;
		justify-content: space-between;
		align-items: flex-start;
		gap: var(--space-2);
	}
	.who {
		display: flex;
		flex-direction: column;
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-1);
	}
	.bridge-acts {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2);
		margin-top: var(--space-1);
	}
	.addr {
		flex-wrap: wrap;
	}

	@container (max-width: 700px) {
		.hero {
			grid-template-columns: minmax(0, 1fr);
			padding: var(--space-4);
		}
		.bars {
			height: 110px;
		}
	}
	@container (max-width: 460px) {
		.bridge {
			flex-direction: column;
			align-items: stretch;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.livetag i,
		.sensor.active .eye .w1,
		.sensor.active .eye .w2 {
			animation: none !important;
		}
		.bar,
		.bulb {
			transition: none;
		}
		.pal:hover,
		.pal:focus-visible {
			transform: none;
		}
	}
</style>
