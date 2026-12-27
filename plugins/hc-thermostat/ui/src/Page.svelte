<svelte:options
	customElement={{ tag: 'hc-thermostat-page', props: { host: { type: 'Object' } } }}
/>

<!-- The Thermostat plugin's Overview, inside the app's frame (title, state,
     tabs): how many run, in words and figures; what needs a look, each with
     the button that opens it; any thermostat in Settings that can't run,
     with the one-press fix where there is one; every thermostat as a dial
     (the room against its target, lit while its switch is on) with its last
     24 hours; and what happens when something goes wrong. The whole list,
     and adding one, are on the Devices tab (Devices.svelte). -->
<script>
	import Tile from './lib/Tile.svelte';
	import {
		activeMode,
		adopt,
		attrs,
		house,
		needsLine,
		needsYou,
		nowOf,
		num,
		pageHref,
		pageLine,
		settingsHref,
		shortName,
		targetNow,
		targetText,
		tempText,
		thermostatsOf,
		todayLine,
		unitLetter
	} from './lib/thermo.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const therms = $derived(thermostatsOf(devices, label));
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
	let statusError = $state('');
	async function readStatus() {
		const r = await hc.query('status');
		// An answer that isn't a status (an older plugin, a stand-in) is said
		// too: read as "nothing was left out", it would hide an entry that can't run.
		statusError = !r.ok
			? r.error || 'it gave no reason'
			: r.data?.status === 'error'
				? r.data.error || 'it gave no reason'
				: Array.isArray(r.data?.skipped)
					? ''
					: 'what came back was not its status (it does not list the entries it left out)';
		if (!statusError) status = r.data;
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
	const skipped = $derived(status?.skipped ?? []);
	const needs = $derived(therms.filter(needsYou));
	// Not answering is one cause, said once for all of them; the rest each have their own reason.
	const quiet = $derived(needs.filter((d) => d.available === false));
	const reasons = $derived(needs.filter((d) => d.available !== false));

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
	const running = $derived(therms.filter((d) => ['cooling', 'heating'].includes(attrs(d).reason) && d.available !== false));
	const offNow = $derived(therms.filter((d) => attrs(d).hvac_mode === 'off'));
	const toDevices = (chip) => hc.ui.navigate(`${pageHref(hc)}?tab=devices${chip ? `&show=${chip}` : ''}`);
	const plural = (n, one, many = `${one}s`) => (n === 1 ? one : many);
	const list = (names) => names.filter(Boolean).join(', ');
	const called = (s) => s.name ?? s.id ?? `thermostat ${s.index + 1}`;
	const look = $derived(needs.length + skipped.length);

	// Temperatures as this plugin's other screens read them: a reading to one
	// place, a target in whole degrees (°F) or halves (°C), the unit's letter once.
	const showC = (c) => `${tempText(c, units)}${unitLetter(units).slice(1)}`;
	const showTargetC = (c) => `${targetText(c, units)}${unitLetter(units).slice(1)}`;

	// One tile per thermostat, as plain values: a tile draws again only where
	// one of its own changed.
	const tiles = $derived(
		therms.map((d) => {
			const a = attrs(d);
			const opts = { units, names, now };
			const n = nowOf(d, opts);
			const gone = d.available === false;
			const off = a.hvac_mode === 'off';
			const cools = activeMode(d) === 'cool';
			const on = !gone && ['cooling', 'heating'].includes(a.reason);
			return {
				id: d.device_id,
				name: shortName(label(d)),
				room: d.room ?? '',
				tone: gone ? 'away' : off ? 'off' : cools ? 'cool' : 'heat',
				active: on,
				tag: gone || needsYou(d) ? 'bad' : on ? (cools ? 'info' : 'on') : 'off',
				word: gone ? 'Not running' : on ? n.title : off ? 'Off' : needsYou(d) ? 'Needs a look' : n.code === 'idle_in_band' ? 'Idle' : n.title,
				dialWord: gone ? 'No answer' : off ? 'Off' : '',
				tempC: num(a.temperature),
				targetC: targetNow(d),
				line: gone ? n.why : pageLine(d, opts),
				chips: [
					a.actuator_device_id ? `Switch: ${names[a.actuator_device_id] ?? a.actuator_device_id}, ${a.actuator_state === true ? 'on' : 'off'}` : '',
					`Today: ${todayLine(d, now)}`
				].filter(Boolean)
			};
		})
	);
</script>

{#snippet glyph(d)}
	<span class="glyph" aria-hidden="true"
		><svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="1.750" stroke-linecap="round" stroke-linejoin="round"><path {d} /></svg></span
	>
{/snippet}

<div class="page">
	<section class="hc-panel hero">
		<div class="lead">
			<span class={['livetag', { off: !status }]}><i></i>{status ? 'Running' : statusError ? 'No answer from the plugin' : 'Asking'}</span>
			{#if !therms.length}
				<h2 class="big">No thermostats yet</h2>
				<p class="hc-small">A thermostat here is a temperature sensor and a switch you already have, with a target between them.</p>
			{:else}
				{#if running.length === 1 && therms.length === 1}
					<h2 class="big"><b>{shortName(label(running[0]))}</b> is {attrs(running[0]).reason}</h2>
				{:else if running.length}
					<h2 class="big"><b>{running.length} of {therms.length}</b> running</h2>
				{:else}
					<h2 class="big">Nothing is heating or cooling</h2>
				{/if}
				<p class="hc-small">
					{running.length && therms.length > 1 ? `${list(running.map(label))} ${plural(running.length, 'is', 'are')} on. ` : ''}{offNow.length
						? `${offNow.length} of ${therms.length} turned off.`
						: therms.length === 1
							? 'It is turned on and watching its sensor.'
							: `All ${therms.length} are turned on.`}
				</p>
			{/if}
			<div class="acts">
				<button class="hc-btn" class:go={!therms.length && admin} onclick={() => toDevices('')}>{therms.length ? 'All thermostats' : 'Open Devices to add one'}</button>
			</div>
		</div>
		{#if therms.length || look}
			<div class="figs" aria-label="Thermostats at a glance">
				<button type="button" class="fig" onclick={() => toDevices('')}>
					<span class="hc-stat-value">{therms.length}</span>
					<span class="hc-eyebrow">{plural(therms.length, 'Thermostat')}</span>
					<span class="hc-small">{!therms.length ? 'None yet' : offNow.length ? `${offNow.length} turned off` : 'All turned on'}</span>
				</button>
				<button type="button" class="fig" class:on={running.length > 0} disabled={!running.length} onclick={() => toDevices('running')}>
					<span class="hc-stat-value">{running.length}</span>
					<span class="hc-eyebrow">Running now</span>
					<span class="hc-small">{running.length ? list(running.map(label)) : 'None'}</span>
				</button>
				<button type="button" class="fig" class:bad={look > 0} disabled={!needs.length} onclick={() => toDevices('needs')}>
					<span class="hc-stat-value">{look}</span>
					<span class="hc-eyebrow">Needs a look</span>
					<span class="hc-small">{look ? list([...needs.map(label), ...skipped.map(called)]) : 'Nothing'}</span>
				</button>
			</div>
		{/if}
	</section>

	{#if statusError}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text"
				>The plugin didn't answer "status": {statusError}<span class="hc-small"
					>So thermostats in Settings that can't run aren't shown. Trying again every 30 seconds.</span
				></span
			>
		</div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if said}<div class="hc-notice" role="status"><span class="hc-notice-text">{said}</span></div>{/if}
	{#each skipped as s (s.index)}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>Not running: “{called(s)}” in Settings<span class="hc-small"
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

	{#if quiet.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text">{quiet.map(label).join(', ')} {quiet.length === 1 ? "isn't" : "aren't"} answering</span>
			<button class="hc-btn small" onclick={() => toDevices('needs')}>Show {quiet.length === 1 ? 'it' : 'them'}</button>
		</div>
	{/if}
	{#each reasons as d (d.device_id)}
		<div class="hc-notice bad">
			<span class="hc-notice-text">{label(d)} needs a look<span class="hc-small">{needsLine(d, { units, names, now })}</span></span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(d.device_id)}>Open</button>
		</div>
	{/each}

	{#if tiles.length}
		<div class="tiles">
			{#each tiles as t (t.id)}
				<Tile {hc} deviceId={t.id} name={t.name} room={t.room} tone={t.tone} active={t.active} tag={t.tag} word={t.word} dialWord={t.dialWord} caption="room" tempC={t.tempC} targetC={t.targetC} show={showC} showTarget={showTargetC} line={t.line} chips={t.chips} runAttr="actuator_state" runOn={true} />
			{/each}
		</div>
	{/if}

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>When something goes wrong</h2>
			<span class="hc-small">What every thermostat here does</span>
		</div>
		<div class="hc-panel-body wrong">
			<div>
				{@render glyph('M12 4a2 2 0 0 0-2 2v8.500a4 4 0 1 0 4 0V6a2 2 0 0 0-2-2ZM4 4l16 16')}
				<span
					><b>A sensor goes quiet</b><span class="hc-small"
						>After 2 h with no reading it no longer counts. With none left, the switch is turned off and an alert says
						so, until a reading comes back.</span
					></span
				>
			</div>
			<div>
				{@render glyph('M12 3v8M6.300 6.800a8 8 0 1 0 11.400 0')}
				<span
					><b>The switch doesn't answer</b><span class="hc-small"
						>Every on and off is checked. One the plug never confirms, or a plug that's offline, raises an alert and is
						tried again.</span
					></span
				>
			</div>
			<div>
				{@render glyph('M8 7h8a5 5 0 0 1 0 10H8A5 5 0 0 1 8 7ZM16 10a2 2 0 1 0 0 4 2 2 0 0 0 0-4Z')}
				<span
					><b>Someone flips the switch</b><span class="hc-small"
						>Taken as a manual override: left alone for 1 h (or until the target or mode changes), then the thermostat
						takes over again.</span
					></span
				>
			</div>
			<div>
				{@render glyph('M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18ZM12 7v5l3 2')}
				<span
					><b>Heaters, always</b><span class="hc-small"
						>Turned off when the plugin stops or a thermostat is removed, and never left on longer than their longest
						run (4 h unless you change it). A plug with its own auto-off is safer still.</span
					></span
				>
			</div>
		</div>
	</section>
</div>

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-thermostat-devices host={hc}></hc-thermostat-devices>{/if}

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	.hc-panel {
		overflow: hidden;
	}
	.hc-notice-text .hc-small {
		display: block;
	}
	/* The summary: what is happening in words, and the figures beside it. */
	.hero {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: var(--space-5);
		align-items: center;
		padding: var(--space-6);
		background:
			radial-gradient(110% 150% at 100% 0%, color-mix(in srgb, var(--state-on) 13%, transparent), transparent 60%),
			radial-gradient(90% 120% at 0% 100%, color-mix(in srgb, var(--accent) 9%, transparent), transparent 55%), var(--surface);
	}
	@container (min-width: 760px) {
		.hero {
			grid-template-columns: minmax(0, 1fr) auto;
		}
		.fig {
			max-width: 220px;
		}
	}
	.lead {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		align-items: flex-start;
		min-width: 0;
	}
	.lead p {
		margin: 0;
	}
	.big {
		margin: 0;
		font-size: var(--text-title);
		line-height: 1.15;
	}
	.big b {
		color: var(--state-on-ink);
	}
	.livetag {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		font-size: var(--text-label);
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--state-good-ink);
	}
	.livetag i {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: currentColor;
		animation: beat 1.6s ease-in-out infinite;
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
	.figs {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-3);
	}
	.fig {
		display: flex;
		flex-direction: column;
		gap: 2px;
		flex: 1 1 120px;
		min-width: 120px;
		padding: var(--space-3) var(--space-4);
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		background: color-mix(in srgb, var(--bg) 55%, transparent);
		color: inherit;
		font: inherit;
		text-align: left;
	}
	button.fig:not(:disabled) {
		cursor: pointer;
	}
	button.fig:not(:disabled):hover {
		border-color: var(--line-strong);
	}
	.fig.on .hc-stat-value {
		color: var(--state-on-ink);
	}
	.fig.bad .hc-stat-value,
	.fig.bad .hc-small {
		color: var(--state-bad-ink, var(--state-bad));
	}
	.fig .hc-eyebrow {
		white-space: nowrap;
	}
	.fig .hc-small {
		overflow-wrap: anywhere;
	}
	/* One thermostat fills the row, two share it, more wrap. */
	.tiles {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 300px), 1fr));
		gap: var(--space-4);
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
	}
	@media (prefers-reduced-motion: reduce) {
		.livetag i {
			animation: none;
		}
	}
	.wrong {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 240px), 1fr));
		gap: var(--space-4);
	}
	.wrong > div {
		display: flex;
		gap: var(--space-3);
		align-items: flex-start;
	}
	.wrong > div > span:last-child {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		min-width: 0;
	}
	.wrong b {
		font-weight: 600;
	}
	.glyph {
		display: grid;
		place-items: center;
		flex: none;
		width: 36px;
		height: 36px;
		border-radius: var(--r-m);
		background: var(--tint);
		color: var(--ink-2);
	}
</style>
