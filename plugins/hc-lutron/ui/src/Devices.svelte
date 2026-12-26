<svelte:options customElement={{ tag: 'hc-lutron-devices', props: { host: { type: 'Object' } } }} />

<!-- Lutron RA2's devices, on its page's Devices tab: the keypads and remotes
     with their buttons drawn and their last press, then every switch,
     dimmer, fan, shade, occupancy group and timeclock event with what it
     says now. Found, narrowed and sorted with the app's list tools. Scenes
     are run from Overview. -->
<script>
	import { untrack } from 'svelte';
	import { adopt, ago, buttonsOf, ledButtonsIn, ledOf, listWords, pressWord, schemaOf, settingsHref, presses, unnamed } from './lib/lutron.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	// homeCore's alerts on Lutron's devices that nobody has answered.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const alertOn = (d) => (alerts ?? []).find((x) => x.device_id === d.device_id && !x.acknowledged);

	// "3 min ago" moves on without a change from the house.
	let tick = $state(0);
	$effect(() => {
		const t = setInterval(() => tick++, 30000);
		return () => clearInterval(t);
	});

	// The session with the repeater: without it nothing here is current.
	let link = $state(null);
	async function status() {
		const r = await hc.query('status');
		link = r.ok ? r.data : { connected: false, error: r.error };
	}
	$effect(() => {
		if (!hc) return;
		void status();
		const t = setInterval(status, 15000);
		return () => clearInterval(t);
	});

	// ---- what each kind is called, and where it sits in the list ----
	const KINDS = {
		keypad: { chip: 'keypads', order: 0, control: true },
		pico_remote: { chip: 'picos', order: 1, control: true },
		vcrx: { chip: 'receivers', order: 2, control: true },
		switch: { chip: 'switches', order: 3, word: 'Switch' },
		light: { chip: 'dimmers', order: 4, word: 'Dimmer' },
		fan: { chip: 'fans', order: 5, word: 'Fan' },
		cover: { chip: 'shades', order: 6, word: 'Shade' },
		occupancy_sensor: { chip: 'occupancy', order: 7, word: 'Occupancy group' },
		timeclock_event: { chip: 'timeclock', order: 8, word: 'Timeclock event' }
	};
	// Scenes are run from Overview. Anything of a kind not known here is still listed.
	const all = $derived(devices.filter((d) => d.device_type !== 'scene'));
	const kindOf = (d) => KINDS[d.device_type] ?? { chip: 'other', order: 9, word: 'Device' };
	const isControl = (d) => !!kindOf(d).control;
	const keypads = $derived(all.filter((d) => d.device_type === 'keypad'));
	const faceCount = (d) => buttonsOf(d).filter((b) => b.number < 16).length;
	function what(d) {
		if (d.device_type === 'keypad') return faceCount(d) ? `${faceCount(d)}-button keypad` : 'Keypad';
		if (d.device_type === 'pico_remote') return buttonsOf(d).length ? `${buttonsOf(d).length}-button Pico` : 'Pico';
		if (d.device_type === 'vcrx') return 'Visor receiver';
		return kindOf(d).word;
	}

	// Which keypad buttons have lights, from their schemas.
	let lights = $state({});
	$effect(() => {
		for (const k of keypads) void schemaOf(hc, k.device_id).then((s) => (lights = { ...lights, [k.device_id]: ledButtonsIn(s) }));
	});
	const dots = (k) =>
		buttonsOf(k)
			.filter((b) => b.number < 16)
			.map((b) => ({ n: b.number, s: ledOf(k, b.number) ?? ((lights[k.device_id] ?? []).includes(b.number) ? 0 : undefined) }));

	// Each keypad's last press, held or pressed, and when, from history.
	let lastOf = $state({});
	const lastStamp = $derived(keypads.map((k) => `${k.attributes.last_button}:${k.attributes[`button_${k.attributes.last_button}`]}`).join('|'));
	$effect(() => {
		void lastStamp;
		for (const k of untrack(() => keypads)) {
			const b = buttonsOf(k).find((x) => x.number === k.attributes.last_button);
			if (b) void presses(hc, k.device_id, [b], 10).then((p) => (lastOf = { ...lastOf, [k.device_id]: p[0] }));
		}
	});
	function lastPress(d) {
		void tick;
		const a = d.attributes;
		const p = d.device_type === 'keypad' ? lastOf[d.device_id] : null;
		if (p) return `${p.name}, ${p.how}, ${ago(p.at)}`;
		// A Pico or a visor receiver says its last button, not when.
		if (!a.last_button_name) return 'No presses seen yet';
		return `${a.last_button_name}, ${pressWord(a[`button_${a.last_button}`])}`;
	}
	const namelessOn = (d) => (d.device_type === 'keypad' ? buttonsOf(d).filter(unnamed) : []);

	// ---- what a load, a group or an event says now: a tone for the dot, and the words ----
	const pct = (v) => (typeof v === 'number' && Number.isFinite(v) ? `${Math.round(v)}%` : '');
	const SPEEDS = { low: 'Low', medium: 'Medium', 'medium-high': 'Medium high', high: 'High' };
	function nowState(d) {
		if (d.available === false) return ['bad', 'Not answering'];
		const a = d.attributes;
		switch (d.device_type) {
			case 'switch':
				return a.on === true ? ['on', 'On'] : a.on === false ? ['off', 'Off'] : ['off', 'Not said yet'];
			case 'light':
				return a.on === true ? ['on', ['On', pct(a.brightness_pct)].filter(Boolean).join(' · ')] : a.on === false ? ['off', 'Off'] : ['off', 'Not said yet'];
			case 'fan':
				return a.on === true ? ['on', SPEEDS[a.speed] ?? (pct(a.speed_pct) ? `Running · ${pct(a.speed_pct)}` : 'Running')] : a.on === false ? ['off', 'Off'] : ['off', 'Not said yet'];
			case 'cover':
				return typeof a.position !== 'number' ? ['off', 'Not said yet'] : a.position > 0 ? ['on', a.position >= 100 ? 'Open' : `Open · ${pct(a.position)}`] : ['off', 'Closed'];
			case 'occupancy_sensor':
				return a.occupied === true ? ['on', 'Occupied'] : a.occupied === false ? ['off', 'Vacant'] : ['off', 'Not said yet'];
			case 'timeclock_event':
				return a.enabled === false ? ['off', 'Disabled'] : ['good', 'Enabled'];
			default:
				return ['off', 'Not said yet'];
		}
	}
	const heard = (d) => (void tick, d.last_seen ? ago(d.last_seen) : 'Not yet');
	const heardKey = (d) => (d.last_seen ? -Date.parse(d.last_seen) || undefined : undefined);
	// Trouble first: not answering, then an alert; within that keypads, Picos,
	// receivers, then the loads kind by kind, as the page always had them.
	const trouble = (d) => (d.available === false ? 0 : alertOn(d) ? 1 : 2);
	const active = (d) => {
		const a = d.attributes;
		return a.on === true || (a.position ?? 0) > 0 || a.occupied === true ? 0 : 1;
	};

	// One line for the foot: each kind of load, counted, with what is on now.
	const named = (list) => listWords(list.slice(0, 2).map(label)) + (list.length > 2 ? ` and ${list.length - 2} more` : '');
	const summary = $derived(
		[
			{ t: 'switch', one: 'switch', name: 'switches', now: (l) => `${l.filter((d) => d.attributes.on).length} on` },
			{ t: 'light', one: 'dimmer', name: 'dimmers', now: (l) => `${l.filter((d) => d.attributes.on).length} on` },
			{
				t: 'fan',
				one: 'fan', name: 'fans',
				now: (l) => {
					const on = l.filter((d) => d.attributes.on);
					return on.length ? `${named(on)} running` : 'all off';
				}
			},
			{ t: 'cover', one: 'shade', name: 'shades', now: (l) => `${l.filter((d) => (d.attributes.position ?? 0) > 0).length} open` },
			{
				t: 'occupancy_sensor',
				one: 'occupancy group', name: 'occupancy groups',
				now: (l) => {
					const on = l.filter((d) => d.attributes.occupied === true);
					const room = (d) => d.room ?? label(d).replace(/ Occupancy$/, '');
					return on.length ? `${listWords(on.slice(0, 2).map(room))}${on.length > 2 ? ` and ${on.length - 2} more` : ''} occupied` : 'nobody anywhere';
				}
			},
			{ t: 'timeclock_event', one: 'timeclock event', name: 'timeclock events', now: (l) => `${l.filter((d) => d.attributes.enabled !== false).length} enabled` }
		]
			.map((k) => ({ ...k, list: all.filter((d) => d.device_type === k.t) }))
			.filter((k) => k.list.length)
			.map((k) => `${k.list.length} ${k.list.length === 1 ? k.one : k.name}, ${k.now(k.list)}`)
			.join(' · ')
	);

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'keypads', label: 'Keypads' },
		{ id: 'picos', label: 'Picos' },
		{ id: 'receivers', label: 'Visor receivers' },
		{ id: 'switches', label: 'Switches' },
		{ id: 'dimmers', label: 'Dimmers' },
		{ id: 'fans', label: 'Fans' },
		{ id: 'shades', label: 'Shades' },
		{ id: 'occupancy', label: 'Occupancy groups' },
		{ id: 'timeclock', label: 'Timeclock events' },
		{ id: 'other', label: 'Other' },
		{ id: 'nameless', label: 'Buttons to name' },
		{ id: 'quiet', label: 'Not answering', bad: true },
		{ id: 'alerts', label: 'Alerts', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'kind', label: 'Kind' },
		{ id: 'now', label: 'On or open first' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	const byKind = (a, b) => kindOf(a).order - kindOf(b).order || label(a).localeCompare(label(b)) || (a.room ?? '').localeCompare(b.room ?? '');
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, trouble first.
		if (typeof tools?.view !== 'function') return [...all].sort((a, b) => trouble(a) - trouble(b) || byKind(a, b));
		const chips = { nameless: (d) => namelessOn(d).length > 0, quiet: (d) => d.available === false, alerts: (d) => !!alertOn(d) };
		for (const c of CHIPS) chips[c.id] ??= (d) => kindOf(d).chip === c.id;
		return tools.view(all, {
			text: (d) => [label(d), d.room, what(d), d.model, d.manufacturer, d.device_id, isControl(d) ? buttonsOf(d).map((b) => b.name).join(' ') : nowState(d)[1]],
			chips,
			sorts: {
				trouble: (d) => trouble(d) * 10 + kindOf(d).order,
				name: label,
				room: (d) => d.room,
				heard: heardKey,
				kind: (d) => kindOf(d).order,
				now: (d) => (isControl(d) ? 2 : active(d))
			},
			name: label
		}).rows;
	});
	const controls = $derived(rows.filter(isControl));
	const loads = $derived(rows.filter((d) => !isControl(d)));
	const hasModel = $derived(all.some((d) => d.model));

	const open = (d) => hc.ui.openDevice(d.device_id);
	const goSettings = () => hc.ui.navigate(settingsHref(hc));
</script>

<div class="page">
	{#if link && !link.connected}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text"
				>The main repeater is not connected<span class="hc-small"
					>What is shown here is what was last heard, and nothing can be commanded until it is back. {link.error ?? ''} Asking again every 15 seconds.</span
				></span
			>
		</div>
	{/if}
	<hc-list-tools bind:this={tools} placeholder="Find a device" onchange={() => chose++}>
		{#if admin}<button class="hc-btn" onclick={goSettings}>Read the repeater's layout</button>{/if}
	</hc-list-tools>

	{#if controls.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Keypads and remotes</h2>
				<span class="hc-small">Open one for its buttons and what they start</span>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col" data-sort="name">Device</th><th scope="col" data-sort="room">Room</th><th scope="col" data-sort="kind">Kind</th><th scope="col">Last press</th><th
							scope="col"
							class="end"
							data-sort="heard">Last heard</th
						></tr
					>
				</thead>
				<tbody>
					{#each controls as d (d.device_id)}
						{@const nameless = namelessOn(d)}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => open(d)}>
							<td>
								<span class="dev">
									{#if d.device_type === 'keypad'}
										<span class="mini" aria-hidden="true">
											{#each dots(d) as b (b.n)}
												<span class="mrow"><span class="dot" class:on={b.s > 0} class:none={b.s === undefined}></span><span class="bar"></span></span>
											{/each}
										</span>
									{:else if d.device_type === 'pico_remote'}
										<span class="pico" class:tall={buttonsOf(d).length > 2} aria-hidden="true"></span>
									{:else}
										<span class="visor" aria-hidden="true"></span>
									{/if}
									<span class="who">
										<button class="name">{label(d)}</button>
										{#if d.available === false}<span class="hc-state bad">Not answering</span>{/if}
										{#if nameless.length}<span class="hc-small">{nameless.length === buttonsOf(d).length ? 'No button has a name yet' : `${nameless.length} button${nameless.length === 1 ? '' : 's'} to name`}</span>{/if}
									</span>
								</span>
							</td>
							<td>{d.room ?? ''}</td>
							<td>{what(d)}</td>
							<td class="last">{lastPress(d)}</td>
							<td class="end heard" class:low={d.available === false}>{heard(d)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
		</section>
	{/if}

	{#if loads.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Lights, loads and sensors</h2>
				<span class="hc-small">Open one for its controls and history</span>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col" data-sort="name">Device</th><th scope="col" data-sort="room">Room</th><th scope="col" data-sort="kind">Kind</th><th scope="col" data-sort="now">Now</th
						>{#if hasModel}<th scope="col">Model</th>{/if}<th scope="col" class="end" data-sort="heard">Last heard</th></tr
					>
				</thead>
				<tbody>
					{#each loads as d (d.device_id)}
						{@const [tone, words] = nowState(d)}
						{@const alert = alertOn(d)}
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => open(d)}>
							<td>
								<span class="who">
									<button class="name">{label(d)}</button>
									{#if alert}<span class="hc-small low">{alert.reason || alert.message}</span>{/if}
								</span>
							</td>
							<td>{d.room ?? ''}</td>
							<td>{what(d)}</td>
							<td><span class="hc-state {tone}">{words}</span></td>
							{#if hasModel}<td><span class="hc-small">{[d.manufacturer, d.model].filter(Boolean).join(' ') || 'Not known'}</span></td>{/if}
							<td class="end heard" class:low={d.available === false}>{heard(d)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
			{#if summary}
				<div class="hc-panel-body foot"><span class="hc-small">In all: {summary}.</span></div>
			{/if}
		</section>
	{/if}

	{#if !all.length}
		<div class="hc-panel">
			<div class="hc-empty">
				<strong>No devices yet</strong>
				<span>Read the repeater's layout in Settings, check the rows, and save.</span>
				{#if admin}<button class="hc-btn go" onclick={goSettings}>Read the repeater's layout</button>{/if}
			</div>
		</div>
	{/if}
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the small
	   drawings of a keypad, a Pico and a receiver. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-notice-text .hc-small,
	.who .hc-small {
		display: block;
	}
	.hc-notice-text .hc-small {
		margin-top: 2px;
	}
	.hc-panel {
		overflow: hidden;
	}
	tbody tr {
		cursor: pointer;
	}
	tbody tr:hover {
		background: var(--surface-2);
	}
	.dev {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-width: 0;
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
	.last,
	.heard {
		color: var(--ink-muted);
		font-size: var(--text-small);
	}
	.heard {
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
	.foot {
		border-top: 1px solid var(--line);
	}
	.mini {
		flex: none;
		width: 34px;
		padding: 5px 4px;
		border-radius: var(--r-s);
		background: var(--surface-2);
		border: 1px solid var(--line);
		display: flex;
		flex-direction: column;
		gap: 3px;
		align-items: center;
	}
	.mrow {
		display: flex;
		align-items: center;
		gap: 3px;
	}
	.dot {
		width: 4px;
		height: 4px;
		border-radius: 50%;
		background: var(--track-off);
	}
	.dot.on {
		background: var(--track-on);
	}
	.dot.none {
		background: none;
	}
	.bar {
		width: 16px;
		height: 4px;
		border-radius: var(--r-s);
		background: var(--line);
	}
	.pico,
	.visor {
		flex: none;
		width: 18px;
		height: 24px;
		margin: 0 8px;
		border-radius: var(--r-m);
		background: var(--surface-2);
		border: 1px solid var(--line);
	}
	.pico.tall {
		height: 34px;
	}
	.visor {
		height: 30px;
		border-radius: var(--r-s);
	}
	/* A phone: the kit stacks the tables as a card per row; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
