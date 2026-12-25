<svelte:options customElement={{ tag: 'hc-ecowitt-page', props: { host: { type: 'Object' } } }} />

<!-- hc-ecowitt's page, inside the app's frame: figures at a glance (is the
     gateway reporting, sensors, batteries); the weather now, large; every
     sensor with its reading, battery and when it was heard; the gateway and
     what it hears; the receiver's settings; and the rarely needed. -->
<script>
	import Now from './lib/Now.svelte';
	import { adopt, ago, battery, batteryLow, kindOf, reading, stale } from './lib/weather.js';
	import { follow } from './lib/units.svelte.js';

	/** @type {{ host: import('../../../../sdk/ui/index.js').Host }} */
	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));
	$effect(() => follow(hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	let now = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 5000);
		return () => clearInterval(t);
	});

	const admin = $derived(hc?.me.isAdmin ?? false);
	const gateway = $derived(devices.find((d) => d.device_type === 'gateway' && d.available) ?? devices.find((d) => d.device_type === 'gateway'));
	const g = $derived(gateway?.attributes ?? {});
	const sensors = $derived(devices.filter((d) => d.device_type !== 'gateway'));
	const newest = $derived(
		sensors.map((d) => d.last_seen).filter(Boolean).sort().at(-1)
	);
	const reporting = $derived(newest !== undefined && !stale(newest, now));
	const low = $derived(sensors.filter((d) => batteryLow(d, alerts)));
	const quiet = $derived(sensors.filter((d) => stale(d.last_seen, now)));

	// ---- the plugin's settings (admins) ----
	let cfg = $state(null);
	let msg = $state('');
	let busy = $state(false);
	let form = $state({ listen_port: 8888, bind_addr: '127.0.0.1', allowed: '', gateway_ip: '', poll: 60 });
	$effect(() => {
		if (!hc || !admin) return;
		void hc.config.get().then((r) => {
			if (!r.ok) return void (msg = `Couldn't read the settings: ${r.error}`);
			const e = r.data.ecowitt ?? {};
			cfg = e;
			form = {
				listen_port: e.listen_port ?? 8888,
				bind_addr: e.bind_addr ?? '127.0.0.1',
				allowed: (e.allowed_source_ips ?? []).join('\n'),
				gateway_ip: e.gateway_ip ?? '',
				poll: e.poll_interval_secs ?? 60
			};
		});
	});
	// A whole number in [lo, hi], or null. An emptied number box binds as
	// null or '' — saved as it was, `Number()` made NaN (written as null,
	// which the plugin cannot load) or 0.
	function whole(v, lo, hi) {
		const n = typeof v === 'number' ? v : String(v ?? '').trim() === '' ? NaN : Number(v);
		return Number.isInteger(n) && n >= lo && n <= hi ? n : null;
	}
	async function save() {
		const port = whole(form.listen_port, 1, 65535);
		const poll = whole(form.poll, 1, 86400);
		if (port === null) return void (msg = 'The port must be a whole number from 1 to 65535.');
		if (poll === null) return void (msg = 'Poll every must be a whole number of seconds, 1 or more.');
		const ok = await hc.ui.confirm({
			title: 'Save and restart the Ecowitt plugin?',
			body: 'It reads its settings when it starts. Readings pause for a few seconds.',
			go: 'Save and restart'
		});
		if (!ok) return;
		busy = true;
		const w = await hc.config.patch('ecowitt', {
			listen_port: port,
			bind_addr: form.bind_addr.trim(),
			allowed_source_ips: form.allowed.split(/[\s,]+/).filter(Boolean),
			gateway_ip: form.gateway_ip.trim(),
			poll_interval_secs: poll
		});
		const r = w.ok ? await hc.config.restartPlugin() : w;
		busy = false;
		msg = r.ok ? 'Saved; the plugin is restarting.' : r.error;
	}

	// The gateway's upload, against where the plugin listens.
	const uploads = $derived(
		g['customserver.server']
			? `${g['customserver.server']}:${g['customserver.port']}${g['customserver.path'] ?? ''}`
			: ''
	);
	const mismatch = $derived(
		cfg && g['customserver.port'] && String(g['customserver.port']) !== String(cfg.listen_port ?? 8888)
	);
	async function pointHere() {
		const ok = await hc.ui.confirm({
			title: 'Point the gateway’s uploads at homeCore?',
			body: 'It sets the gateway’s “Customized” upload to this plugin’s receiver, every 60 seconds, in Ecowitt’s format.',
			go: 'Point it here'
		});
		if (!ok) return;
		busy = true;
		const r = await hc.action('set_custom_server', {});
		busy = false;
		msg = r.ok ? 'The gateway now uploads here.' : r.error;
	}

	// ---- what the gateway hears ----
	let heard = $state(null);
	let hearing = $state(false);
	async function ask() {
		hearing = true;
		const r = await hc.action('refresh_sensors', {});
		hearing = false;
		if (!r.ok) return void (msg = r.error);
		const pages = Object.values(r.data.sensors ?? {}).flatMap((p) => (Array.isArray(p) ? p : []));
		heard = pages.filter((s) => s.idst === '1' && !/^F{7}[EF]$/i.test(s.id ?? ''));
	}
	const bars = (s) => Math.max(0, Math.min(4, Number(s) || 0));

	const stats = $derived([
		{
			label: 'Gateway',
			value: reporting ? 'Reporting' : newest ? 'Not reporting' : 'Waiting',
			detail: newest ? `Last reading ${ago(newest, now)}` : 'No readings yet',
			bad: !reporting && !!newest
		},
		{
			label: 'Sensors',
			value: String(sensors.length),
			detail: quiet.length ? `${quiet.length} gone quiet` : sensors.length ? 'All heard lately' : 'None yet',
			bad: quiet.length > 0
		},
		{
			label: 'Batteries',
			value: low.length ? `${low.length} low` : sensors.length ? 'Fine' : 'None',
			detail: low.length ? low.map((d) => hc.devices.label(d)).join(', ') : '',
			bad: low.length > 0
		},
		{
			label: 'Firmware',
			value: g.firmware ?? 'Not known',
			detail: g.update_available === true ? 'Update available' : (g.model ?? ''),
			bad: false
		}
	]);
	const facts = $derived(
		[
			['Model', g.model ?? ''],
			['Firmware', g.firmware ?? '', true],
			['Address', g.ip ?? '', true],
			['Uploads to', uploads ? `${uploads} every ${g['customserver.interval'] ?? '?'} s${g['customserver.enable'] === false ? ', turned off' : ''}` : '', true]
		].filter(([, v]) => v !== '')
	);
</script>

<div class="page">
	<section class="hc-stats" aria-label="Ecowitt at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
			</div>
		{/each}
	</section>

	{#if mismatch}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>The gateway uploads to port {g['customserver.port']}, but this plugin listens on {cfg.listen_port}<span class="hc-small">Readings do not arrive until the two match.</span></span
			>
			{#if admin}<button class="hc-btn small" disabled={busy} onclick={pointHere}>Point its uploads here</button>{/if}
		</div>
	{/if}
	{#if !gateway}
		<div class="hc-notice">
			<span class="hc-notice-text">The gateway hasn’t been reached yet<span class="hc-small">It shows up once the plugin can reach it. Set its address under Receiver settings.</span></span>
		</div>
	{/if}
	{#each low as d (d.device_id)}
		<div class="hc-notice">
			<span class="hc-notice-text">{hc.devices.label(d)}’s battery is low<span class="hc-small">Change it soon; a sensor with a flat battery stops reporting.</span></span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(d.device_id)}>Open it</button>
		</div>
	{/each}
	{#if msg}<div class="hc-notice" role="status"><span class="hc-notice-text">{msg}</span></div>{/if}

	<Now devices={sensors} />

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Sensors</h2>
			<span class="hc-small">{sensors.length} · open one for its history</span>
		</div>
		{#if sensors.length}
			<table class="hc-data hc-table">
				<thead>
					<tr><th scope="col">Sensor</th><th scope="col">Reading</th><th scope="col">Battery</th><th scope="col" class="end">Last heard</th></tr>
				</thead>
				<tbody>
					{#each sensors as d (d.device_id)}
						{@const b = battery(d.attributes, batteryLow(d, alerts))}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => hc.ui.openDevice(d.device_id)}>
							<td class="dev"
								><button class="name">{hc.devices.label(d)}</button><span class="hc-small">{kindOf(d.device_type)}{d.room ? ` · ${d.room}` : ''}</span></td
							>
							<td class="hc-num">{reading(d)}</td>
							<td>{#if b.tone}<span class="hc-state {b.tone}">{b.text}</span>{:else}<span class="hc-small">{b.text}</span>{/if}</td>
							<td class="end heard" class:late={stale(d.last_seen, now)}>{ago(d.last_seen, now)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
		{:else}
			<div class="hc-empty"><strong>No sensors yet</strong><span>They show here with the gateway’s first upload.</span></div>
		{/if}
	</section>

	<div class="pair">
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Gateway</h2>
				<span class="hc-state tag {reporting ? 'good' : newest ? 'bad' : 'info'}">{reporting ? 'Reporting' : newest ? 'Not reporting' : 'Waiting'}</span>
			</div>
			{#if gateway && facts.length}
				<dl class="hc-kv">
					{#each facts as [k, v, mono] (k)}
						<dt>{k}</dt>
						<dd class:hc-num={mono}>{v}{#if k === 'Firmware' && g.update_available === true} <span class="hc-state tag on">Update available</span>{/if}</dd>
					{/each}
				</dl>
			{:else}
				<div class="hc-panel-body"><span class="hc-small">Nothing is known about the gateway until the plugin can reach it.</span></div>
			{/if}
			{#if gateway}
				<div class="hc-panel-body foot">
					<button class="hc-btn small" onclick={() => hc.ui.openDevice(gateway.device_id)}>Gateway details</button>
				</div>
			{/if}
		</section>

		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>What the gateway hears</h2>
				<button class="hc-btn small" disabled={hearing} onclick={ask}>{heard ? 'Ask again' : 'Ask the gateway'}</button>
			</div>
			{#if heard}
				<table class="hc-data hc-table">
					<thead><tr><th scope="col">Sensor</th><th scope="col">Signal</th><th scope="col">Battery</th><th scope="col">Id</th></tr></thead>
					<tbody>
						{#each heard as s (s.id + s.type)}
							<tr>
								<td>{s.name}</td>
								<td>
									<span class="bars" role="img" aria-label={`${bars(s.signal)} of 4`}>
										{#each [1, 2, 3, 4] as n (n)}<i class:on={bars(s.signal) >= n} class:weak={bars(s.signal) <= 1} style:height={`${4 + n * 3}px`}></i>{/each}
									</span>
									{#if s.rssi && s.rssi !== '--'}<span class="hc-num hc-small"> {s.rssi} dBm</span>{/if}
								</td>
								<td class="hc-num">{s.batt}</td>
								<td class="hc-num hc-small">{s.id}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			{:else}
				<div class="hc-panel-body"><span class="hc-small">Every sensor paired with it, with its signal: the place to look when one goes quiet.</span></div>
			{/if}
		</section>
	</div>

	{#if admin}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Receiver settings</h2>
				<span class="hc-small">Saving restarts the plugin</span>
			</div>
			<div class="hc-panel-body form">
				<div class="two">
					<label class="hc-field"
						><span class="hc-label">Receive on port</span>
						<input class="hc-input" type="number" min="1" max="65535" bind:value={form.listen_port} /></label
					>
					<label class="hc-field"
						><span class="hc-label">Listen on</span>
						<select class="hc-select" bind:value={form.bind_addr}>
							<option value="0.0.0.0">The network (0.0.0.0)</option>
							<option value="127.0.0.1">This machine only</option>
							{#if !['0.0.0.0', '127.0.0.1'].includes(form.bind_addr)}<option value={form.bind_addr}>{form.bind_addr}</option>{/if}
						</select></label
					>
					<label class="hc-field"
						><span class="hc-label">Gateway address</span>
						<input class="hc-input" bind:value={form.gateway_ip} placeholder="192.168.1.21" /></label
					>
					<label class="hc-field"
						><span class="hc-label">Also read it every (s, 0 for never)</span>
						<input class="hc-input" type="number" min="1" bind:value={form.poll} /></label
					>
				</div>
				<label class="hc-field"
					><span class="hc-label">Accept readings only from</span>
					<textarea class="hc-input" rows="2" bind:value={form.allowed} placeholder="The gateway’s address. Ecowitt uploads have no password"></textarea></label
				>
				{#if form.bind_addr === '0.0.0.0' && !form.allowed.trim()}
					<div class="hc-notice bad"><span class="hc-notice-text">Anyone on the network could send readings. Name the gateway above.</span></div>
				{/if}
				<div><button class="hc-btn go" disabled={busy} onclick={save}>Save</button></div>
			</div>
		</section>

		{#if gateway}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Upkeep</h2>
					<span class="hc-small">Rarely needed</span>
				</div>
				<ul class="hc-list">
					<li class="hc-item">
						<span class="hc-item-body"
							>Point the gateway’s uploads here<span class="hc-small"
								>Sets the gateway’s “Customized” upload to this plugin’s receiver, every 60 seconds, in Ecowitt’s format. Use it after changing the port or moving homeCore.</span
							></span
						>
						<button class="hc-btn small" disabled={busy} onclick={pointHere}>Point it here</button>
					</li>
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
	}
	.hc-notice-text .hc-small,
	.hc-item-body .hc-small,
	.dev .hc-small {
		display: block;
	}
	.hc-notice-text .hc-small {
		margin-top: 2px;
	}
	.hc-panel {
		overflow: hidden;
	}
	tbody tr[onclick],
	.name {
		cursor: pointer;
	}
	.hc-panel > .hc-table:first-of-type tbody tr:hover {
		background: var(--surface-2);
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
	}
	.heard {
		font-size: var(--text-small);
		color: var(--ink-muted);
		white-space: nowrap;
	}
	.late {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	.pair {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	.foot {
		border-top: 1px solid var(--line);
	}
	.bars {
		display: inline-flex;
		align-items: flex-end;
		gap: 2px;
		height: 16px;
	}
	.bars i {
		width: 4px;
		border-radius: var(--r-s);
		background: var(--track-off);
	}
	.bars i.on {
		background: var(--state-good);
	}
	.bars i.on.weak {
		background: var(--state-bad);
	}
	.form {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.two {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 200px), 1fr));
		gap: var(--space-3);
	}
	textarea.hc-input {
		height: auto;
		padding-block: var(--space-2);
		resize: vertical;
	}
	/* A phone: the kit stacks the tables as a card per row; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
