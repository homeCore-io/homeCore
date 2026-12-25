<svelte:options
	customElement={{ tag: 'hc-thermostat-page', props: { host: { type: 'Object' } } }}
/>

<!-- The Thermostat plugin's page, inside the app's frame (title, state, tabs):
     a stats row, "Add a thermostat"; a panel per thermostat — the room, the
     target, what it is doing and why, its sensor and switch, today, its
     guards, Open and Turn off; any thermostat in Settings that can't run, with
     the one-press fix where there is one; and what happens when something
     goes wrong. -->
<script>
	import Add from './lib/Add.svelte';
	import {
		activeMode,
		adopt,
		configId,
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
		settingsHref,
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
	// The entries in Settings that can't run, from the plugin.
	let status = $state(null);
	async function readStatus() {
		const r = await hc.query('status');
		if (r.ok) status = r.data;
	}
	$effect(() => {
		if (!hc) return;
		void readHouse();
		void readStatus();
		const t = setInterval(() => {
			void readStatus();
			void readHouse(true);
		}, 30000);
		return () => clearInterval(t);
	});
	const names = $derived(home.names);
	const called = (id) => names[id] ?? id;
	const skipped = $derived(status?.skipped ?? []);
	const needs = $derived(therms.filter(needsYou));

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
	async function fix(s) {
		const r = await run(
			hc.action('fix_entry', { index: s.index, id: s.id, setpoint: s.fix.celsius })
		);
		if (r?.ok && r.data?.status !== 'error') {
			said = `“${s.name ?? s.id}” is now ${s.fix.celsius} °C. The plugin restarts with it.`;
			setTimeout(readStatus, 4000);
		}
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
	const running = $derived(therms.filter((d) => ['cooling', 'heating'].includes(attrs(d).reason) && d.available !== false));
	const offNow = $derived(therms.filter((d) => attrs(d).hvac_mode === 'off'));
	const stats = $derived([
		{
			label: 'Thermostats',
			value: therms.length,
			detail: !therms.length ? 'None yet' : offNow.length ? `${offNow.length} turned off` : 'All turned on'
		},
		{
			label: 'Running now',
			value: running.length,
			detail: running.length ? running.map(label).join(', ') : 'Nothing is heating or cooling'
		},
		{
			label: 'Needs a look',
			value: needs.length + skipped.length,
			detail: needs.length + skipped.length ? [...needs.map(label), ...skipped.map((s) => s.name ?? s.id ?? `thermostat ${s.index + 1}`)].join(', ') : 'Nothing',
			bad: needs.length + skipped.length > 0
		}
	]);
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
		<section class="hc-stats" aria-label="Thermostats at a glance">
			{#each stats as t (t.label)}
				<div class="hc-stat" class:bad={t.bad}>
					<span class="hc-eyebrow">{t.label}</span>
					<span class="hc-stat-value">{t.value}</span>
					{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
				</div>
			{/each}
		</section>

		{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
		{#if said}<div class="hc-notice" role="status"><span class="hc-notice-text">{said}</span></div>{/if}
		{#each skipped as s (s.index)}
			<div class="hc-notice bad">
				<span class="hc-notice-text"
					>Not running: “{s.name ?? s.id ?? `thermostat ${s.index + 1}`}” in Settings<span class="hc-small"
						>{s.problem.replace(/^./, (c) => c.toUpperCase())}{s.fix ? ', so it was left off' : ''}. The other
						thermostats run as normal.</span
					></span
				>
				{#if admin}
					<span class="acts">
						{#if s.fix}
							<button class="hc-btn small go" onclick={() => fix(s)}>Make it {s.fix.fahrenheit} °F ({s.fix.celsius} °C)</button>
						{/if}
						<button class="hc-btn small" onclick={() => hc.ui.navigate(settingsHref(hc))}>Open Settings</button>
					</span>
				{/if}
			</div>
		{/each}

		{#if admin}
			<div class="hc-toolbar">
				<span class="grow"></span>
				<button
					class="hc-btn go"
					onclick={() => {
						said = '';
						void readHouse(true);
						adding = true;
					}}>Add a thermostat</button
				>
			</div>
		{/if}

		{#if therms.length}
			<div class="grid">
				{#each therms as d (d.device_id)}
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
						</div>
					</section>
				{/each}
			</div>
		{:else if !skipped.length}
			<div class="hc-empty">
				<strong>No thermostats yet</strong>
				<span>One needs a temperature sensor in the room and the plug or switch that runs the AC, heater or fan.</span>
			</div>
		{/if}

		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>When something goes wrong</h2>
				<span class="hc-small">What every thermostat here does</span>
			</div>
			<div class="hc-panel-body wrong">
				<div>
					<b>A sensor goes quiet</b><span class="hc-small"
						>After 2 h with no reading it no longer counts. With none left, the switch is turned off and an alert says
						so, until a reading comes back.</span
					>
				</div>
				<div>
					<b>The switch doesn't answer</b><span class="hc-small"
						>Every on and off is checked. One the plug never confirms, or a plug that's offline, raises an alert and is
						tried again.</span
					>
				</div>
				<div>
					<b>Someone flips the switch</b><span class="hc-small"
						>Taken as a manual override: left alone for 1 h (or until the target or mode changes), then the thermostat
						takes over again.</span
					>
				</div>
				<div>
					<b>Heaters, always</b><span class="hc-small"
						>Turned off when the plugin stops or a thermostat is removed, and never left on longer than their longest
						run (4 h unless you change it). A plug with its own auto-off is safer still.</span
					>
				</div>
			</div>
		</section>

		{#if admin && therms.length}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Upkeep</h2>
					<span class="hc-small">Rarely needed</span>
				</div>
				<ul class="hc-list">
					{#each therms as d (d.device_id)}
						<li class="hc-item">
							<span class="hc-item-body"
								>Remove {label(d)}<span class="hc-small"
									>Its switch is turned off first if the thermostat was running it. It leaves automations and loses its
									history.</span
								></span
							>
							<button class="hc-btn small danger" onclick={() => remove(d)}>Remove</button>
						</li>
					{/each}
				</ul>
			</section>
		{/if}
	{/if}
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	.hc-notice-text .hc-small,
	.hc-item-body .hc-small {
		display: block;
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
	.wrong {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 240px), 1fr));
		gap: var(--space-4);
	}
	.wrong > div {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
	}
	.wrong b {
		font-weight: 600;
	}
	@container (max-width: 520px) {
		.grid {
			grid-template-columns: minmax(0, 1fr);
		}
	}
</style>
