<svelte:options customElement={{ tag: 'hc-hue-devices', props: { host: { type: 'Object' } } }} />

<!-- Hue's devices, on its page's Devices tab: the rooms and zones (and which
     are devices of their own), then every light, sensor and switch with what
     it says now, its battery, its software and when it was last heard, in
     groups by Hue room when sorted by room. Found, narrowed and sorted with
     the app's list tools. Bridges are on Overview; scenes are run from their
     rooms. -->
<script>
	import { untrack } from 'svelte';
	import { adopt, ago, batteryLow, num, refreshProblem, roomsRead, roomSwitch, runStreaming, swatchOf } from './lib/hue.js';
	import { follow, temperature } from './lib/units.svelte.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));
	$effect(() => follow(hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const label = (d) => hc.devices.label(d);
	const admin = $derived(hc?.me.isAdmin || hc?.me.can('plugins:write'));
	const bridges = $derived(
		devices.filter(
			(d) => d.device_type === 'bridge' && (d.attributes.light_count !== undefined || d.attributes.integration_state === 'auth_required')
		)
	);

	// "3 min ago" moves on without a change from the house.
	let now = $state(new Date());
	$effect(() => {
		const t = setInterval(() => (now = new Date()), 30000);
		return () => clearInterval(t);
	});

	// Rooms and zones, published as devices or not, from the plugin.
	let rooms = $state([]);
	let roomsAsked = $state(false);
	let config = $state(null);
	let error = $state('');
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
			const got = bridgesOf(list);
			const partial = [...bridgesOf(rooms)].some((b) => !got.has(b));
			if (restarted && tries < 5 && (!r.ok || partial)) {
				await wait(2000);
				continue;
			}
			// Still nothing at the last try: the old list stays, and nothing is
			// said, since the plugin answered (`roomsRead`).
			const read = roomsRead(r, rooms, restarted);
			rooms = read.rooms;
			if (read.error) error = `${read.error}. The rooms shown are as last read; open this tab again to ask once more.`;
			break;
		}
		roomsAsked = true;
		if (admin) {
			const c = await hc.config.get();
			if (c.ok) config = c.data;
			else error = `Could not read the settings: ${c.error}. The “As a device” switches stay off until they are read; open this tab again to ask once more.`;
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
		return b ? label(b) : '';
	};

	// A switch being saved; every switch waits until the plugin has restarted
	// and the page has read it again. A second flip before then built on the
	// settings as they were and undid the first.
	let saving = $state('');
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

	// New lights and sensors are added in the Hue app; this asks every bridge
	// for them now instead of at its next check.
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

	// ---- one row per room or zone, and per light, sensor and switch ----
	const KINDS = {
		light: { chip: 'lights', word: 'Light', order: 0 },
		motion_sensor: { chip: 'sensors', word: 'Motion sensor', order: 1 },
		contact_sensor: { chip: 'sensors', word: 'Contact sensor', order: 1 },
		temperature_sensor: { chip: 'sensors', word: 'Temperature sensor', order: 1 },
		illuminance_sensor: { chip: 'sensors', word: 'Light sensor', order: 1 },
		sensor: { chip: 'sensors', word: 'Sensor', order: 1 },
		button: { chip: 'switches', word: 'Switch', order: 2 },
		group: { chip: 'rooms', word: 'Room', order: 3 }
	};
	const kindOf = (d) => KINDS[d.device_type] ?? { chip: 'other', word: 'Device', order: 4 };
	// A room that is a device of its own is in the rooms' table; one the
	// plugin's list does not have (the read failed) is listed with the devices.
	const roomDevices = $derived(new Set(rooms.map((r) => r.device_id).filter(Boolean)));
	const listed = $derived(devices.filter((d) => d.device_type !== 'bridge' && d.device_type !== 'scene' && !roomDevices.has(d.device_id)));
	const all = $derived([...rooms.map((r, i) => ({ id: `room:${r.bridge_id}:${r.id}`, r, i })), ...listed.map((d) => ({ id: d.device_id, d }))]);

	const hueRoom = (d) => d.attributes.room_name || d.room || '';
	const quiet = (d) => !d.available || (d.attributes.connectivity_status !== undefined && d.attributes.connectivity_status !== 'connected');
	const updateReady = (d) => d.attributes.update_state === 'ready_to_install';
	const low = (d) => batteryLow(d, alerts);
	const alertOn = (d) => (alerts ?? []).find((x) => x.device_id === d.device_id && !x.acknowledged && !['low_battery', 'offline'].includes(x.kind));
	// What it is: "Hue color lamp · LCT016".
	const product = (d) => [d.attributes.product_name ?? d.manufacturer, d.attributes.model_id ?? d.model].filter(Boolean).join(' · ');
	const software = (d) => d.attributes.sw_version ?? d.sw_version ?? '';
	/** What it says now: a tone for the dot and the words. */
	function nowState(d) {
		if (quiet(d)) return ['bad', d.device_type === 'light' ? 'Not answering · switched off at the wall?' : 'Not answering'];
		const a = d.attributes;
		switch (d.device_type) {
			case 'light':
			case 'group': {
				if (a.on !== true) return ['off', a.on === false ? 'Off' : 'Not said yet'];
				const b = num(a.brightness_pct);
				return ['on', b === undefined ? 'On' : `On · ${Math.round(b)}%`];
			}
			case 'motion_sensor': {
				if (a.enabled === false) return ['off', 'Paused'];
				const t = num(a.temperature);
				const lux = num(a.illuminance);
				const more = [t === undefined ? '' : `${temperature(t).n}${temperature(t).unit}`, lux === undefined ? '' : `${Math.round(lux)} lux`].filter(Boolean);
				return [a.motion === true ? 'on' : 'off', [a.motion === true ? 'Motion now' : 'No motion', ...more].join(' · ')];
			}
			case 'contact_sensor':
				return a.open === true ? ['on', 'Open'] : a.open === false ? ['off', 'Closed'] : ['off', 'Not known yet'];
			case 'temperature_sensor': {
				const t = num(a.temperature);
				return ['off', t === undefined ? 'Not said yet' : `${temperature(t).n}${temperature(t).unit}`];
			}
			case 'illuminance_sensor':
				return ['off', num(a.illuminance) === undefined ? 'Not said yet' : `${Math.round(num(a.illuminance))} lux`];
			case 'button':
				return ['off', a.last_press ? `${a.last_press}${a.last_pressed_at ? `, ${ago(a.last_pressed_at, now)}` : ''}` : 'No presses seen yet'];
			default:
				return ['off', 'Not said yet'];
		}
	}
	const heard = (d) => (d.last_seen ? ago(d.last_seen, now) : 'Not yet');
	// Trouble first: not answering, a low battery, an alert, an update waiting.
	const trouble = (d) => (quiet(d) ? 0 : low(d) ? 1 : alertOn(d) ? 2 : updateReady(d) ? 3 : 4);
	const name = (x) => (x.r ? x.r.name : label(x.d));

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'rooms', label: 'Rooms and zones' },
		{ id: 'lights', label: 'Lights' },
		{ id: 'sensors', label: 'Sensors' },
		{ id: 'switches', label: 'Switches' },
		{ id: 'other', label: 'Other' },
		{ id: 'updates', label: 'Update ready' },
		{ id: 'quiet', label: 'Not answering', bad: true },
		{ id: 'low', label: 'Low battery', bad: true },
		{ id: 'alerts', label: 'Alerts', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'battery', label: 'Battery' },
		{ id: 'model', label: 'Model' },
		{ id: 'software', label: 'Software' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, trouble first.
		if (typeof tools?.view !== 'function')
			return [...all].sort((x, y) => (x.r ? -1 : trouble(x.d) * 10 + kindOf(x.d).order) - (y.r ? -1 : trouble(y.d) * 10 + kindOf(y.d).order) || (x.r && y.r ? x.i - y.i : name(x).localeCompare(name(y))));
		const dev = (test) => (x) => !!x.d && test(x.d);
		return tools.view(all, {
			text: (x) =>
				x.r
					? [x.r.name, x.r.kind === 'zone' ? 'zone' : 'room', bridgeLabel(x.r), published(x.r) ? 'as a device' : '']
					: [label(x.d), x.d.room, hueRoom(x.d), kindOf(x.d).word, product(x.d), x.d.model, software(x.d), x.d.device_id, nowState(x.d)[1]],
			chips: {
				rooms: (x) => !!x.r || x.d.device_type === 'group',
				lights: dev((d) => kindOf(d).chip === 'lights'),
				sensors: dev((d) => kindOf(d).chip === 'sensors'),
				switches: dev((d) => kindOf(d).chip === 'switches'),
				other: dev((d) => kindOf(d).chip === 'other'),
				updates: dev(updateReady),
				quiet: dev(quiet),
				low: dev(low),
				alerts: dev((d) => !!alertOn(d))
			},
			sorts: {
				// Rooms keep the order the Hue app has them in.
				trouble: (x) => (x.r ? x.i : trouble(x.d) * 10 + kindOf(x.d).order),
				name,
				room: (x) => (x.r ? x.r.name : hueRoom(x.d)),
				heard: (x) => (x.d?.last_seen ? -Date.parse(x.d.last_seen) || undefined : undefined),
				battery: (x) => (x.d ? num(x.d.attributes.battery_pct) : undefined),
				model: (x) => (x.d ? product(x.d) : undefined),
				software: (x) => (x.d ? software(x.d) : undefined)
			},
			name
		}).rows;
	});
	const roomRows = $derived(rows.filter((x) => x.r).map((x) => x.r));
	const deviceRows = $derived(rows.filter((x) => x.d).map((x) => x.d));
	// Sorted by room: the devices in groups, one per Hue room.
	const byRoom = $derived.by(() => {
		void chose;
		return typeof tools?.view === 'function' && tools.value?.sort === 'room';
	});
	const groups = $derived.by(() => {
		if (!byRoom) return [{ name: '', list: deviceRows }];
		const out = [];
		for (const d of deviceRows) {
			const room = hueRoom(d) || 'In no room';
			if (out.at(-1)?.name !== room) out.push({ name: room, list: [] });
			out.at(-1).list.push(d);
		}
		return out;
	});
	// Nothing chosen: the whole list is showing, so "no rooms yet" can be said.
	const whole = $derived.by(() => {
		void chose;
		const v = tools?.value;
		return typeof tools?.view !== 'function' || (!v?.q && (v?.chip ?? 'all') === 'all');
	});
	const hasBattery = $derived(listed.some((d) => num(d.attributes.battery_pct) !== undefined));

	const open = (d) => hc.ui.openDevice(d.device_id);
	const goOverview = () => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}`);
</script>

<div class="page">
	{#if error}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>
	{/if}
	<hc-list-tools bind:this={tools} placeholder="Find a device or room" onchange={() => chose++}>
		{#if bridges.length}
			<button class="hc-btn" onclick={refresh} disabled={refreshing} title="Asks every bridge for its lights, rooms, scenes and sensors">{refreshing ? 'Looking' : 'Look for new devices'}</button>
		{/if}
	</hc-list-tools>
	{#if saving}<span class="hc-small" role="status">Saving, and restarting the plugin</span>{/if}

	{#if roomRows.length || (whole && roomsAsked && !rooms.length && listed.length)}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Rooms and zones</h2>
				<span class="hc-small">As set up in the Hue app</span>
			</div>
			{#if !roomRows.length}
				<div class="hc-empty">
					<strong>No rooms yet</strong>
					<span>Rooms and zones made in the Hue app show here once a bridge is added.</span>
				</div>
			{:else}
			<p class="hc-small lede">
				A room or zone can be a homeCore device of its own: one switch and one dimmer for all its lights, a card, and its scenes in automations. Changing this restarts the plugin.
			</p>
			<table class="hc-table hc-data">
				<thead><tr><th scope="col" data-sort="name">Room or zone</th><th scope="col" class="end">Lights</th><th scope="col" class="end">Scenes</th><th scope="col" class="end">As a device</th></tr></thead>
				<tbody>
					{#each roomRows as r (`${r.bridge_id}:${r.id}`)}
						<tr>
							<td
								>{#if published(r)}<button class="link" onclick={() => hc.ui.openDevice(r.device_id)}>{r.name}</button>{:else}<span class="plain">{r.name}</span>{/if}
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
			{/if}
		</section>
	{/if}

	{#if deviceRows.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Lights, sensors and switches</h2>
				<span class="hc-small">Open one for its controls and history. Scenes are run from their rooms.</span>
			</div>
			<table class="hc-table hc-data">
				<thead>
					<tr
						><th scope="col" data-sort="name">Device</th><th scope="col" data-sort="room">Room</th><th scope="col">Now</th>{#if hasBattery}<th scope="col" data-sort="battery">Battery</th>{/if}<th
							scope="col"
							data-sort="software">Software</th
						><th scope="col" class="end" data-sort="heard">Last heard</th></tr
					>
				</thead>
				<tbody>
					{#each groups as g (g.name)}
						{#if byRoom}
							<tr class="group"><th colspan={hasBattery ? 6 : 5} scope="colgroup">{g.name}<span class="hc-small">{g.list.length}</span></th></tr>
						{/if}
						{#each g.list as d (d.device_id)}
							{@const [tone, words] = nowState(d)}
							{@const bat = num(d.attributes.battery_pct)}
							{@const alert = alertOn(d)}
							<!-- The name is the button; a click anywhere on the row reaches it too. -->
							<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
							<tr class="row" onclick={() => open(d)}>
								<td>
									<span class="dev">
										{#if d.device_type === 'light'}<span class="swatch" style:background={swatchOf(d.attributes)} aria-hidden="true"></span>{/if}
										<span class="who">
											<button class="name">{label(d)}</button>
											<span class="hc-small">{[kindOf(d).word, product(d)].filter(Boolean).join(' · ')}</span>
											{#if alert}<span class="hc-small low">{alert.reason || alert.message}</span>{/if}
										</span>
									</span>
								</td>
								<td>{hueRoom(d)}</td>
								<td><span class="hc-state {tone}">{words}</span></td>
								{#if hasBattery}
									<td>
										{#if low(d)}<span class="low">{bat === undefined ? 'Low, change soon' : `${Math.round(bat)}% · Low, change soon`}</span>
										{:else if bat !== undefined}<span class="hc-num">{Math.round(bat)}%</span>
										{:else}<span class="hc-small">Mains</span>{/if}
									</td>
								{/if}
								<td>
									{#if software(d)}<span class="hc-small hc-num">{software(d)}</span>{:else}<span class="hc-small">Not known</span>{/if}
									{#if updateReady(d)}<span class="hc-state tag info">Update ready in the Hue app</span>{/if}
								</td>
								<td class="end heard" class:low={quiet(d)}>{heard(d)}</td>
							</tr>
						{/each}
					{/each}
				</tbody>
			</table>
		</section>
	{/if}

	{#if !all.length}
		<div class="hc-panel">
			<div class="hc-empty">
				{#if !roomsAsked && !devices.length}
					<span>Asking the plugin</span>
				{:else if !bridges.length}
					<strong>No devices yet</strong>
					<span>Add a bridge on Overview: its rooms, lights, sensors and switches show here once it is paired.</span>
					<button class="hc-btn go" onclick={goOverview}>Go to Overview</button>
				{:else}
					<strong>No devices yet</strong>
					<span>Lights, sensors and switches are added in the Hue app. They show here once the bridge has been read.</span>
					<button class="hc-btn go" onclick={refresh} disabled={refreshing}>{refreshing ? 'Looking' : 'Look for new devices'}</button>
				{/if}
			</div>
		</div>
	{/if}
</div>

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-panel {
		overflow: hidden;
	}
	.lede {
		padding: var(--space-3) var(--space-4) 0;
	}
	.plain {
		font-weight: 600;
	}
	td .hc-small,
	.who .hc-small {
		display: block;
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
	tr.row {
		cursor: pointer;
	}
	tr.row:hover {
		background: var(--surface-2);
	}
	tr.group th {
		background: var(--surface-2);
		color: var(--ink);
		font-size: var(--text-small);
		font-weight: 600;
		text-align: left;
		text-transform: none;
		letter-spacing: 0;
	}
	tr.group th .hc-small {
		display: inline;
		margin-left: var(--space-2);
		font-weight: 400;
	}
	.dev {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-width: 0;
	}
	.swatch {
		flex: none;
		width: 14px;
		height: 14px;
		border-radius: 50%;
		border: 1px solid var(--line);
	}
	.who {
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		gap: 2px;
		min-width: 0;
	}
	.name {
		display: block;
		max-width: 100%;
		padding: 0;
		border: 0;
		background: none;
		color: inherit;
		font: inherit;
		font-weight: 600;
		text-align: left;
		overflow-wrap: anywhere;
		cursor: pointer;
	}
	.heard {
		color: var(--ink-muted);
		font-size: var(--text-small);
		white-space: nowrap;
	}
	.low,
	.heard.low {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	.hc-state {
		white-space: normal;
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
