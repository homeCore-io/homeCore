<svelte:options
	customElement={{ tag: 'hc-thermostat-devices', props: { host: { type: 'Object' } } }}
/>

<!-- The Thermostat plugin's thermostats, on its page's Devices tab: the app's
     list tools (search, sort, chips) with "Add a thermostat", then a panel
     per thermostat: the room, the target, what it is doing and why, its
     sensor and switch, today, its guards, Open, Turn on or off, and Remove.
     Adding one takes the screen over until it is added or closed. What the
     plugin can't run from Settings is on Overview (Page.svelte). -->
<script>
	import { untrack } from 'svelte';
	import Add from './lib/Add.svelte';
	import {
		activeMode,
		adopt,
		configId,
		KINDS,
		ago,
		attrs,
		house,
		kindOf,
		kindWords,
		MODE_NAMES,
		minutes,
		needsYou,
		newest,
		nowOf,
		pageLine,
		readingsOf,
		targetNow,
		targetText,
		tempText,
		thermostatsOf,
		todayLine
	} from './lib/thermo.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const therms = $derived(thermostatsOf(devices, label));
	const canRun = $derived(!!hc?.me.can('devices:command'));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	let units = $state({ temperature: 'C' });
	$effect(() => {
		if (!hc?.units) return;
		units = { temperature: hc.units.temperature };
		return hc.units.subscribe?.((u) => (units = u));
	});
	let now = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 5000);
		return () => clearInterval(t);
	});

	let home = $state({ devices: [], rooms: [], names: {} });
	async function readHouse(fresh = false) {
		home = await house(hc, { fresh });
	}
	$effect(() => {
		if (!hc) return;
		void readHouse();
		const t = setInterval(() => void readHouse(true), 30000);
		return () => clearInterval(t);
	});
	const names = $derived(home.names);
	const called = (id) => names[id] ?? id;
	let adding = $state(false);
	let error = $state('');
	let said = $state('');
	async function run(p) {
		error = '';
		const r = await p;
		if (r && !r.ok) error = r.error;
		else if (r?.data?.status === 'error') error = r.data.error;
		return r;
	}
	async function remove(d) {
		const ok = await hc.ui.confirm({
			title: `Remove ${label(d)}?`,
			body: 'Its switch is turned off first if the thermostat was running it.',
			lost: ['Its place in automations and on dashboards', 'Its history'],
			go: 'Remove',
			danger: true
		});
		if (!ok) return;
		const id = configId(d);
		const r = await run(hc.action('remove_thermostat', { id }));
		if (r?.ok && r.data?.status !== 'error') said = `${label(d)} was removed.`;
	}
	function added(r) {
		adding = false;
		said = `Added. It starts at once; the plugin restarts a moment later to read its settings.`;
		void readHouse(true);
		if (r?.device_id) setTimeout(() => hc.ui.openDevice(r.device_id), 3500);
	}

	// What it is doing as a tone: amber heats, blue cools, red needs someone.
	const TONES = { heat: 'on', cool: 'info', warn: 'bad', quiet: 'off', plain: 'off' };

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const isRunning = (d) => ['cooling', 'heating'].includes(attrs(d).reason) && d.available !== false;
	$effect(() => {
		if (!tools) return;
		tools.chips = [
			...Object.entries(KINDS).map(([id, k]) => ({ id, label: k.name })),
			{ id: 'running', label: 'Running now' },
			{ id: 'off', label: 'Turned off' },
			{ id: 'needs', label: 'Needs a look', bad: true }
		];
		tools.sorts = [
			{ id: 'trouble', label: 'Trouble first' },
			{ id: 'name', label: 'Name' },
			{ id: 'room', label: 'Room' },
			{ id: 'heard', label: 'Last heard' },
			{ id: 'now', label: 'Temperature' },
			{ id: 'set', label: 'Set to' },
			{ id: 'ran', label: 'Ran today' }
		];
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	// Not answering first, then what needs someone, then the rest.
	const rank = (d) => (d.available === false ? 0 : needsYou(d) ? 1 : 2);
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, by name.
		if (typeof tools?.view !== 'function') return therms;
		return tools.view(therms, {
			text: (d) => {
				const a = attrs(d);
				const k = kindWords(d);
				return [label(d), d.room, 'Thermostat', k.name, d.model, called(a.actuator_device_id), ...readingsOf(d).map((r) => called(r.id)), nowOf(d, { units, names, now }).title];
			},
			chips: {
				ac: (d) => kindOf(d) === 'ac',
				heater: (d) => kindOf(d) === 'heater',
				fan: (d) => kindOf(d) === 'fan',
				running: isRunning,
				off: (d) => attrs(d).hvac_mode === 'off',
				needs: needsYou
			},
			sorts: {
				trouble: rank,
				name: label,
				room: (d) => d.room,
				// When its sensors last read the room.
				heard: (d) => {
					const at = Date.parse(newest(d)?.at ?? d.last_seen ?? '');
					return Number.isFinite(at) ? -at : undefined;
				},
				now: (d) => (typeof attrs(d).temperature === 'number' ? attrs(d).temperature : undefined),
				set: (d) => (attrs(d).hvac_mode === 'off' ? undefined : (targetNow(d) ?? undefined)),
				ran: (d) => (typeof attrs(d).run_secs_today === 'number' ? -attrs(d).run_secs_today : undefined)
			},
			name: label
		}).rows;
	});
	const sensorLine = (d) => {
		const rs = readingsOf(d);
		if (!rs.length) return 'none chosen';
		const r = rs.find((x) => !x.stale) ?? newest(d) ?? rs[0];
		const more = rs.length > 1 ? ` (+${rs.length - 1})` : '';
		return `${called(r.id)}${more} · ${r.at ? ago(r.at, now) : 'no reading yet'}`;
	};
	const switchLine = (d) => {
		const a = attrs(d);
		if (!a.actuator_device_id) return 'nothing chosen';
		const st = a.actuator_online === false ? 'offline' : a.actuator_state ? 'on' : 'off';
		const why = a.reason === 'sensors_stale' && !a.actuator_state ? ' (turned off for safety)' : '';
		const unconfirmed = a.actuator_confirmed === false ? ' · not confirmed' : '';
		return `${called(a.actuator_device_id)} · ${st}${why}${unconfirmed}`;
	};
	const guardsLine = (d) => {
		const a = attrs(d);
		if (kindOf(d) === 'heater')
			return `${a.max_run_secs ? `longest run ${minutes(a.max_run_secs)} · ` : ''}off when the plugin stops`;
		if (!a.min_on_secs && !a.min_off_secs) return 'none, it can switch at any time';
		return `on at least ${minutes(a.min_on_secs)}, off at least ${minutes(a.min_off_secs)}`;
	};
</script>

<div class="page">
	{#if adding}
		<Add {hc} {home} devices={therms} {units} onclose={() => (adding = false)} ondone={added} />
	{:else}
		{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
		{#if said}<div class="hc-notice" role="status"><span class="hc-notice-text">{said}</span></div>{/if}
		<hc-list-tools bind:this={tools} placeholder="Find a thermostat" onchange={() => chose++}>
			{#if admin}
				<button
					class="hc-btn go"
					onclick={() => {
						said = '';
						void readHouse(true);
						adding = true;
					}}>Add a thermostat</button
				>
			{/if}
		</hc-list-tools>

		{#if therms.length}
			<div class="grid">
				{#each rows as d (d.device_id)}
					{@const a = attrs(d)}
					{@const k = kindWords(d)}
					{@const n = nowOf(d, { units, names, now })}
					<section class="hc-panel" class:needs={needsYou(d)}>
						<div class="hc-panel-head">
							<div class="who">
								<h2>{label(d)}</h2>
								<span class="hc-small">{k.name} · {k.does}{d.room ? ` · ${d.room}` : ''}</span>
							</div>
							<span class="hc-state tag {needsYou(d) ? 'bad' : (TONES[n.tone] ?? 'off')}">{n.title}</span>
						</div>
						<div class="hc-panel-body tile">
							<div class="read">
								{#if typeof a.temperature === 'number'}
									<span class="big-temp">{tempText(a.temperature, units)}</span>
								{:else}
									<span class="hc-small">No reading yet</span>
								{/if}
								<span class="hc-small"
									>{a.hvac_mode === 'off' ? 'Off' : `Set to ${targetText(targetNow(d), units)} · ${MODE_NAMES[a.hvac_mode]}`}</span
								>
							</div>
							<span class="hc-small line">{pageLine(d, { units, names, now })}</span>
						</div>
						<dl class="hc-kv">
							<dt>Sensor</dt>
							<dd>{sensorLine(d)}</dd>
							<dt>Switches</dt>
							<dd>{switchLine(d)}</dd>
							<dt>Today</dt>
							<dd>{todayLine(d, now)}</dd>
							<dt>Guards</dt>
							<dd>{guardsLine(d)}</dd>
						</dl>
						<div class="acts foot">
							<button class="hc-btn small" onclick={() => hc.ui.openDevice(d.device_id)}>Open</button>
							{#if canRun && d.available !== false}
								{#if a.hvac_mode === 'off'}
									<button class="hc-btn small" onclick={() => run(hc.command(d.device_id, { hvac_mode: activeMode(d) }))}
										>Turn on ({MODE_NAMES[activeMode(d)]})</button
									>
								{:else}
									<button class="hc-btn small" onclick={() => run(hc.command(d.device_id, { hvac_mode: 'off' }))}>Turn off</button>
								{/if}
							{/if}
							{#if admin}
								<span class="grow"></span>
								<button class="hc-btn small danger" onclick={() => remove(d)}>Remove</button>
							{/if}
						</div>
					</section>
				{/each}
			</div>
		{:else}
			<div class="hc-empty">
				<strong>No thermostats yet</strong>
				<span
					>One needs a temperature sensor in the room and the plug or switch that runs the AC, heater or fan.{admin
						? ' Add a thermostat starts one.'
						: ' An admin adds one.'}</span
				>
			</div>
		{/if}
	{/if}
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this screen's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
	}
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(330px, 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	.hc-panel {
		overflow: hidden;
	}
	.hc-panel.needs {
		border-color: var(--state-bad);
	}
	.who {
		display: flex;
		flex-direction: column;
		gap: 2px;
		flex: 1;
		min-width: 0;
	}
	.tile {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}
	.read {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: var(--space-2) var(--space-3);
	}
	/* The reading is the tile's headline. */
	.big-temp {
		/* style-guard: ok a display numeral */
		font-size: 34px;
		font-weight: 600;
		line-height: 1;
	}
	.line {
		overflow-wrap: anywhere;
	}
	.grow {
		flex: 1;
	}
	.hc-kv {
		border-top: 1px solid var(--line);
		font-size: var(--text-small);
	}
	.hc-kv dd {
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.foot {
		padding: var(--space-3) var(--space-4);
		border-top: 1px solid var(--line);
	}
	@container (max-width: 520px) {
		.grid {
			grid-template-columns: minmax(0, 1fr);
		}
	}
</style>
