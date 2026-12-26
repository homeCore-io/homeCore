<svelte:options
	customElement={{ tag: 'hc-thermostat-page', props: { host: { type: 'Object' } } }}
/>

<!-- The Thermostat plugin's Overview, inside the app's frame (title, state,
     tabs): a stats row; what needs a look, each with the button that opens
     it; any thermostat in Settings that can't run, with the one-press fix
     where there is one; and what happens when something goes wrong. The
     thermostats themselves, and adding one, are on the Devices tab
     (Devices.svelte). -->
<script>
	import {
		adopt,
		attrs,
		house,
		needsLine,
		needsYou,
		pageHref,
		settingsHref,
		thermostatsOf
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
		statusError = r.ok ? '' : r.error || 'it gave no reason';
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
	// One with `show` opens the Devices tab: '' for all of it, or narrowed to that chip.
	const stats = $derived([
		{
			label: 'Thermostats',
			value: therms.length,
			detail: !therms.length ? 'None yet' : offNow.length ? `${offNow.length} turned off` : 'All turned on',
			show: ''
		},
		{
			label: 'Running now',
			value: running.length,
			detail: running.length ? running.map(label).join(', ') : 'Nothing is heating or cooling',
			show: running.length ? 'running' : undefined
		},
		{
			label: 'Needs a look',
			value: needs.length + skipped.length,
			detail: needs.length + skipped.length ? [...needs.map(label), ...skipped.map((s) => s.name ?? s.id ?? `thermostat ${s.index + 1}`)].join(', ') : 'Nothing',
			bad: needs.length + skipped.length > 0,
			show: needs.length ? 'needs' : undefined
		}
	]);
	const toDevices = (chip) => hc.ui.navigate(`${pageHref(hc)}?tab=devices${chip ? `&show=${chip}` : ''}`);
</script>

<div class="page">
	<section class="hc-stats" aria-label="Thermostats at a glance">
		{#each stats as t (t.label)}
			{#snippet figure()}
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
			{/snippet}
			{#if t.show !== undefined}
				<button type="button" class="hc-stat" class:bad={t.bad} onclick={() => toDevices(t.show)}>{@render figure()}</button>
			{:else}
				<div class="hc-stat" class:bad={t.bad}>{@render figure()}</div>
			{/if}
		{/each}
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
	.hc-notice-text .hc-small {
		display: block;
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
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
	}
	.hc-panel {
		overflow: hidden;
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
</style>
