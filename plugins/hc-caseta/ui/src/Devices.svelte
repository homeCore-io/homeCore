<svelte:options customElement={{ tag: 'hc-caseta-devices', props: { host: { type: 'Object' } } }} />

<!-- Caséta's devices, on its page's Devices tab: the lights, plugs and
     sensors with what each works as (from Settings) and a hint where a
     "switch" dims; each Pico's last press and what its buttons start; and
     what the bridge talks about that nobody set up here. Found, narrowed and
     sorted with the app's list tools. Scenes are run from Overview. -->
<script>
	import { untrack } from 'svelte';
	import { adopt, ago, automationsOn, buttonsOf, loadRules } from './lib/lutron.js';
	import { clock, heardWords, linkWords, nowWords, settingsHref, worksAs } from './lib/caseta.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	// "3 min ago" moves on without a change from the house.
	let tick = $state(0);

	// The session with the bridge, and what it has heard, from the plugin.
	// A read that failed keeps what was read before, and says so.
	let status = $state(null);
	let statusError = $state('');
	async function refresh() {
		const r = await hc.query('status');
		statusError = r.ok ? '' : r.error || 'it failed';
		if (r.ok) status = r.data;
		tick++;
	}
	$effect(() => {
		if (!hc) return;
		void refresh();
		const t = setInterval(refresh, 10000);
		return () => clearInterval(t);
	});
	const link = $derived(linkWords(status));

	let rules = $state([]);
	$effect(() => {
		if (hc) void loadRules(hc).then((r) => (rules = r));
	});

	// homeCore's alerts on Caséta's devices that nobody has answered.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const alertOn = (d) => (alerts ?? []).find((x) => x.device_id === d.device_id && !x.acknowledged);

	// ---- one row per device, and per thing heard that is not set up ----
	const isPico = (d) => d.device_type === 'pico_remote';
	const isLoad = (d) => ['light', 'switch', 'fan', 'cover'].includes(d.device_type);
	const isOccupancy = (d) => d.device_type === 'occupancy_sensor';
	const kindOf = (d) => status?.lights?.find((l) => l.device_id === d.device_id);
	const picoOf = (d) => status?.picos?.find((p) => p.device_id === d.device_id);
	const dims = (d) => kindOf(d)?.dims_at != null;
	// In the order the settings list them.
	const rank = (list, d) => {
		const i = (list ?? []).findIndex((x) => x.device_id === d.device_id);
		return i < 0 ? 999 : i;
	};
	const TYPE_WORDS = { light: 'Dimmer', switch: 'On/off', fan: 'Fan', cover: 'Shade', occupancy_sensor: 'Occupancy sensor' };
	const works = (d) => (kindOf(d) ? worksAs(kindOf(d).kind) : (TYPE_WORDS[d.device_type] ?? 'Device'));
	const picoKind = (d) => (buttonsOf(d).length ? `${buttonsOf(d).length}-button Pico` : 'Pico');
	function nowState(d) {
		if (d.available === false) return ['bad', 'Not answering'];
		const a = d.attributes;
		if (isOccupancy(d)) return a.occupied === true ? ['on', 'Occupied'] : a.occupied === false ? ['off', 'Vacant'] : ['off', 'Not known'];
		return [a.on === true || (a.position ?? 0) > 0 ? 'on' : 'off', nowWords(d) || 'Not known'];
	}
	// What each of a Pico's buttons starts, top to bottom by number.
	const buttonRows = (p) => buttonsOf(p).map((b) => ({ ...b, rules: automationsOn(rules, p.device_id, b.number) }));
	const unused = (p) => isPico(p) && !picoOf(p)?.assumed && buttonRows(p).every((b) => !b.rules.length);
	const lastLine = (p) => {
		const last = picoOf(p)?.last;
		if (last) return `${last.name}, ${clock(last.at)}`;
		if (p.attributes.last_button_name) return p.attributes.last_button_name;
		return 'No presses seen yet';
	};
	const heardAgo = (d) => (void tick, d.last_seen ? ago(d.last_seen) : 'Not yet');

	// Scenes are run from Overview. Any other kind the plugin registers is listed.
	const listed = $derived(devices.filter((d) => d.device_type !== 'scene'));
	const lights = $derived(listed.filter(isLoad));
	const onCount = $derived(lights.filter((d) => d.attributes.on === true).length);
	const heard = $derived(status?.heard_not_set_up ?? []);
	const all = $derived([...listed.map((d) => ({ id: d.device_id, d })), ...heard.map((h) => ({ id: `heard:${h.what}:${h.id}`, h }))]);
	const section = (r) => (r.h ? 3 : isPico(r.d) ? 2 : 1);
	const trouble = (r) => (r.h ? 3 : r.d.available === false ? 0 : alertOn(r.d) ? 1 : 2);
	const name = (r) => (r.h ? heardWords(r.h) : label(r.d));
	// Lights as Settings lists them, then the Picos the same way, then what is left over.
	const settingsOrder = (r) => section(r) * 1000 + (r.h ? 0 : rank(isPico(r.d) ? status?.picos : status?.lights, r.d));

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'lights', label: 'Lights and plugs' },
		{ id: 'picos', label: 'Picos' },
		{ id: 'occupancy', label: 'Occupancy sensors' },
		{ id: 'other', label: 'Other' },
		{ id: 'dims', label: 'Dims' },
		{ id: 'unused', label: 'Not used by an automation' },
		{ id: 'heard', label: 'Not set up here' },
		{ id: 'quiet', label: 'Not answering', bad: true },
		{ id: 'alerts', label: 'Alerts', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'kind', label: 'Works as' },
		{ id: 'now', label: 'On first' }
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
		// An app from before the list tools: the whole list, as Settings has it.
		if (typeof tools?.view !== 'function') return [...all].sort((a, b) => settingsOrder(a) - settingsOrder(b) || name(a).localeCompare(name(b)));
		const dev = (test) => (r) => !!r.d && test(r.d);
		return tools.view(all, {
			text: (r) =>
				r.h
					? [heardWords(r.h), r.h.detail, 'not set up']
					: [label(r.d), r.d.room, isPico(r.d) ? picoKind(r.d) : works(r.d), r.d.model, r.d.manufacturer, r.d.device_id, isPico(r.d) ? buttonsOf(r.d).map((b) => b.name).join(' ') : nowState(r.d)[1]],
			chips: {
				lights: dev(isLoad),
				picos: dev(isPico),
				occupancy: dev(isOccupancy),
				other: dev((d) => !isLoad(d) && !isPico(d) && !isOccupancy(d)),
				dims: dev(dims),
				unused: dev(unused),
				heard: (r) => !!r.h,
				quiet: dev((d) => d.available === false),
				alerts: dev((d) => !!alertOn(d))
			},
			sorts: {
				trouble: (r) => trouble(r) * 10000 + settingsOrder(r),
				name,
				room: (r) => r.d?.room,
				heard: (r) => -Date.parse(r.h ? r.h.at : (r.d.last_seen ?? '')) || undefined,
				kind: (r) => (r.h ? undefined : isPico(r.d) ? picoKind(r.d) : works(r.d)),
				now: (r) => (r.h || isPico(r.d) ? undefined : nowState(r.d)[0] === 'on' ? 0 : 1)
			},
			name
		}).rows;
	});
	const loadRows = $derived(rows.filter((r) => r.d && !isPico(r.d)).map((r) => r.d));
	const picoRows = $derived(rows.filter((r) => r.d && isPico(r.d)).map((r) => r.d));
	const heardRows = $derived(rows.filter((r) => r.h).map((r) => r.h));
	const hasSensors = $derived(listed.some((d) => !isLoad(d) && !isPico(d)));
	const hasModel = $derived(listed.some((d) => d.model));
	// Nothing chosen: the whole list is showing, so "nothing left over" can be said.
	const whole = $derived.by(() => {
		void chose;
		const v = tools?.value;
		return typeof tools?.view !== 'function' || (!v?.q && (v?.chip ?? 'all') === 'all');
	});

	const go = (tab) => hc.ui.navigate(settingsHref(hc, tab));
	const open = (d) => hc.ui.openDevice(d.device_id);
	const openRule = (id) => hc.ui.navigate(`/settings/automations/${encodeURIComponent(id)}`);
</script>

<div class="page">
	{#if statusError}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text"
				>The plugin didn’t answer “status”: {statusError}<span class="hc-small"
					>What each device works as, a Pico's last press and what is not set up may be missing or old. Asking again every 10 seconds.</span
				></span
			>
		</div>
	{:else if status && !link.good && status.state !== 'connecting'}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text"
				>{link.text}<span class="hc-small">What is shown here is what was last heard, and nothing can be commanded until it is back. {status.error ?? ''}</span></span
			>
		</div>
	{/if}
	<hc-list-tools bind:this={tools} placeholder="Find a device" onchange={() => chose++}>
		{#if admin}<button class="hc-btn" onclick={() => go('settings')}>Add a device</button>{/if}
	</hc-list-tools>

	{#if loadRows.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>{hasSensors ? 'Lights, plugs and sensors' : 'Lights and plugs'}</h2>
				<span class="hc-small">{onCount} of {lights.length} on</span>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col" data-sort="name">Device</th><th scope="col" data-sort="room">Room</th><th scope="col" data-sort="now">Now</th><th scope="col" data-sort="kind">Works as</th
						>{#if hasModel}<th scope="col">Model</th>{/if}<th scope="col" class="end" data-sort="heard">Last heard</th></tr
					>
				</thead>
				<tbody>
					{#each loadRows as d (d.device_id)}
						{@const k = kindOf(d)}
						{@const [tone, words] = nowState(d)}
						{@const alert = alertOn(d)}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => open(d)}>
							<td>
								<span class="who">
									<button class="name">{label(d)}</button>
									{#if alert}<span class="hc-small low">{alert.reason || alert.message}</span>{/if}
								</span>
							</td>
							<td>{d.room ?? ''}</td>
							<td><span class="hc-state {tone}">{words}</span></td>
							<td>
								{works(d)}
								{#if k?.dims_at != null}
									<span class="hc-state tag on">Dims</span>
								{/if}
							</td>
							{#if hasModel}<td><span class="hc-small">{[d.manufacturer, d.model].filter(Boolean).join(' ') || 'Not known'}</span></td>{/if}
							<td class="end heard" class:low={d.available === false}>{heardAgo(d)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
			<div class="hc-panel-body foot">
				<span class="hc-small"
					>“Works as” comes from each device's kind in Settings. A device set to on/off that the bridge reports at a part level (say 40%) is marked “Dims”: change it to a dimmer in the Lutron
					app first, then in Settings.</span
				>
				{#if admin}<button class="hc-btn small" onclick={() => go('settings')}>Change kinds</button>{/if}
			</div>
		</section>
	{/if}

	{#if picoRows.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Keypads and remotes</h2>
				<span class="hc-small">Open one for its buttons and what they start</span>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col" data-sort="name">Device</th><th scope="col" data-sort="room">Room</th><th scope="col" data-sort="kind">Kind</th><th scope="col">Last press</th><th scope="col"
							>What its buttons start</th
						><th scope="col" class="end" data-sort="heard">Last heard</th></tr
					>
				</thead>
				<tbody>
					{#each picoRows as p (p.device_id)}
						{@const info = picoOf(p)}
						{@const alert = alertOn(p)}
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => open(p)}>
							<td>
								<span class="dev">
									<span class="pico" class:tall={buttonsOf(p).length > 2} aria-hidden="true"></span>
									<span class="who">
										<button class="name">{label(p)}</button>
										{#if p.available === false}<span class="hc-state bad">Not answering</span>{/if}
										{#if alert}<span class="hc-small low">{alert.reason || alert.message}</span>{/if}
									</span>
								</span>
							</td>
							<td>{p.room ?? ''}</td>
							<td>{picoKind(p)}</td>
							<td class="last">{lastLine(p)}</td>
							<td>
								{#if info?.assumed}
									<span class="hc-small"
										>Set up as the usual 5-button Pico. A 4-button one is put right the first time a button is pressed; a 2-button one is set in Settings.</span
									>
								{:else}
									{@const used = buttonRows(p).filter((b) => b.rules.length)}
									{#each used as b (b.number)}
										<span class="use"
											><span class="hc-small">{b.name}</span>
											{#each b.rules as r (r.id)}<button
													class="link"
													onclick={(e) => {
														e.stopPropagation();
														openRule(r.id);
													}}>{r.name}</button
												>{/each}</span
										>
									{:else}
										<span class="hc-small">Not used by an automation</span>
									{/each}
								{/if}
							</td>
							<td class="end heard" class:low={p.available === false}>{heardAgo(p)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
			<div class="hc-panel-body foot">
				<span class="hc-small">The bridge runs what a Pico is paired to in the Lutron app; homeCore runs the automations listed here as well.</span>
			</div>
		</section>
	{/if}

	{#if heardRows.length || (whole && listed.length && status)}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Heard from the bridge, not set up here</h2>
			</div>
			{#if heardRows.length}
				<ul class="hc-list">
					{#each heardRows as h (`${h.what}:${h.id}`)}
						<li class="hc-item">
							<span class="hc-item-body">{heardWords(h)}<span class="hc-small">{h.detail} · {(void tick, ago(h.at))}</span></span>
							{#if admin}<button class="hc-btn small" onclick={() => go('settings')}>Add it</button>{/if}
						</li>
					{/each}
				</ul>
			{:else}
				<div class="hc-empty">
					<strong>Nothing left over</strong>
					<span>A device the bridge talks about that homeCore doesn't know shows here with “Add it”.</span>
				</div>
			{/if}
		</section>
	{/if}

	{#if !listed.length && !heard.length}
		<div class="hc-panel">
			<div class="hc-empty">
				{#if status || statusError}
					<strong>No devices yet</strong>
					<span>Paste the integration report in Settings, check the rows, and save.</span>
					{#if admin}<button class="hc-btn go" onclick={() => go('settings')}>Paste the integration report</button>{/if}
				{:else}
					<span>Asking the bridge</span>
				{/if}
			</div>
		</div>
	{/if}
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm and the small
	   drawing of a Pico. The same as hc-lutron's where the two show the
	   same thing. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-notice-text .hc-small,
	.hc-item-body .hc-small,
	.who .hc-small {
		display: block;
	}
	.hc-notice-text .hc-small {
		margin-top: 2px;
	}
	.hc-panel {
		overflow: hidden;
	}
	.foot {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-3);
		border-top: 1px solid var(--line);
	}
	.foot .hc-small {
		flex: 1 1 280px;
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
	.use {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 2px var(--space-2);
	}
	.link {
		padding: 0;
		border: 0;
		background: none;
		color: var(--accent);
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.pico {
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
	/* A phone: the kit stacks the tables as a card per row; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
