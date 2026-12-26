<svelte:options customElement={{ tag: 'hc-ecowitt-devices', props: { host: { type: 'Object' } } }} />

<!-- hc-ecowitt's devices, on its page's Devices tab: every sensor and the
     gateway in one table, found, narrowed and sorted with the app's list
     tools, each with its reading, battery, signal, model and when it was last
     heard. The signal and a sensor's model are the gateway's own list of what
     it has paired, asked for when the screen opens. -->
<script>
	import { untrack } from 'svelte';
	import { adopt, ago, bars, battery, batteryLow, kindOf, num, pagesMissing, pairedSensors, reading, sensorFor, stale } from './lib/weather.js';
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
	const label = (d) => hc.devices.label(d);
	const isGateway = (d) => d.device_type === 'gateway';
	const hasGateway = $derived(devices.some(isGateway));

	// ---- what the gateway hears: each sensor's signal and model ----
	let paired = $state(null); // null until the gateway has answered
	let hearing = $state(false);
	let hearError = $state('');
	async function ask() {
		hearing = true;
		const r = await hc.action('refresh_sensors', {});
		hearing = false;
		if (!r.ok) return void (hearError = r.error || 'it gave no reason');
		paired = pairedSensors(r.data);
		hearError = pagesMissing(r.data);
	}
	// Asked once there is a gateway to ask.
	let asked = false;
	$effect(() => {
		if (!hc || !hasGateway || asked) return;
		asked = true;
		void ask();
	});
	const sensorOf = (d) => (paired && !isGateway(d) ? sensorFor(d.device_id, paired) : undefined);
	const rssi = (s) => (s?.rssi && s.rssi !== '--' && Number.isFinite(Number(s.rssi)) ? Number(s.rssi) : undefined);

	// A sensor is quiet after three missed uploads; the gateway when the plugin can't reach it.
	const quiet = (d) => (isGateway(d) ? !d.available : stale(d.last_seen, now));
	const low = (d) => !isGateway(d) && batteryLow(d, alerts);
	const order = (d) => (quiet(d) ? 0 : low(d) ? 1 : 2);
	/** Its model: the device's own, else the gateway's name for the sensor paired behind it ("WH31"). */
	const model = (d) => d.model || (isGateway(d) ? d.attributes.model : sensorOf(d)?.img ? String(sensorOf(d).img).toUpperCase() : '') || '';
	const software = (d) => d.sw_version || (isGateway(d) ? d.attributes.firmware : '') || '';
	/** What it says now. The gateway has no reading: whether it is reporting, and where it is. */
	const nowWords = (d) => (isGateway(d) ? [d.available ? 'Reporting' : 'Not answering', d.attributes.ip].filter(Boolean).join(' · ') : reading(d));
	const batteryKey = (d) => {
		const a = d.attributes;
		if (isGateway(d) || (a.battery_kind === undefined && a.battery_low === undefined)) return undefined;
		return low(d) ? -1 : (num(a.battery_pct) ?? 100);
	};

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	// One chip per kind of sensor; the element leaves out a kind this house has none of.
	const KINDS = [
		['weather_station', 'Weather stations'],
		['temperature_sensor', 'Temperature'],
		['rain_sensor', 'Rain'],
		['lightning_sensor', 'Lightning'],
		['air_quality_sensor', 'Air quality'],
		['soil_sensor', 'Soil'],
		['ec_sensor', 'Soil EC'],
		['leaf_sensor', 'Leaf wetness'],
		['leak_sensor', 'Leaks'],
		['level_sensor', 'Water level'],
		['gateway', 'Gateway']
	];
	const CHIPS = [...KINDS.map(([id, label]) => ({ id, label })), { id: 'quiet', label: 'Not reporting', bad: true }, { id: 'low', label: 'Low battery', bad: true }];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'kind', label: 'Kind' },
		{ id: 'battery', label: 'Battery' },
		{ id: 'signal', label: 'Signal' },
		{ id: 'model', label: 'Model' }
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
		if (typeof tools?.view !== 'function') return [...devices].sort((a, b) => order(a) - order(b) || label(a).localeCompare(label(b)));
		return tools.view(devices, {
			text: (d) => [label(d), kindOf(d.device_type), d.room, model(d), d.manufacturer, software(d), isGateway(d) ? d.attributes.ip : sensorOf(d)?.id],
			chips: {
				...Object.fromEntries(KINDS.map(([id]) => [id, (d) => d.device_type === id])),
				quiet,
				low
			},
			sorts: {
				trouble: order,
				name: label,
				room: (d) => d.room,
				heard: (d) => (d.last_seen ? -Date.parse(d.last_seen) || undefined : undefined),
				kind: (d) => kindOf(d.device_type),
				battery: batteryKey,
				// Weakest first: by bars, then by the radio's own figure.
				signal: (d) => (sensorOf(d) ? bars(sensorOf(d).signal) * 1000 + (rssi(sensorOf(d)) ?? 0) : undefined),
				model
			},
			name: label
		}).rows;
	});
</script>

<div class="page">
	{#if hearError}
		<div class="hc-notice" role="status">
			<span class="hc-notice-text"
				>The gateway didn’t say what it hears: {hearError}<span class="hc-small"
					>Signal and each sensor’s model come from that list, so {paired ? 'some may be missing' : 'they show as not measured and not known'}. Readings are not affected.</span
				></span
			>
			<button class="hc-btn small" disabled={hearing} onclick={ask}>Ask again</button>
		</div>
	{/if}
	<hc-list-tools bind:this={tools} placeholder="Find a sensor" onchange={() => chose++}>
		<button class="hc-btn" disabled={hearing || !hasGateway} onclick={ask}>{hearing ? 'Asking the gateway' : 'Read signals again'}</button>
	</hc-list-tools>

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Sensors and gateway</h2>
			<span class="hc-small">Open one for its history</span>
		</div>
		{#if rows.length}
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col" data-sort="name">Device</th><th scope="col">Now</th><th scope="col" data-sort="battery">Battery</th><th scope="col" data-sort="signal">Signal</th><th
							scope="col"
							data-sort="model">Model</th
						><th scope="col" class="end" data-sort="heard">Last heard</th></tr
					>
				</thead>
				<tbody>
					{#each rows as d (d.device_id)}
						{@const b = battery(d.attributes, low(d))}
						{@const s = sensorOf(d)}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => hc.ui.openDevice(d.device_id)}>
							<td class="dev"><button class="name">{label(d)}</button><span class="hc-small">{kindOf(d.device_type)}{d.room ? ` · ${d.room}` : ''}</span></td>
							<td
								>{#if isGateway(d)}<span class="hc-state {d.available ? 'good' : 'bad'}">{nowWords(d)}</span>{:else}<span class="hc-num">{reading(d)}</span>{/if}</td
							>
							<td
								>{#if isGateway(d)}<span class="hc-small">Mains</span>{:else if b.tone}<span class="hc-state {b.tone}">{b.text}</span>{:else}<span class="hc-small">{b.text}</span>{/if}</td
							>
							<td>
								{#if s}
									<span class="sig"
										><span class="bars" role="img" aria-label={`${bars(s.signal)} of 4`}>
											{#each [1, 2, 3, 4] as n (n)}<i class:on={bars(s.signal) >= n} class:weak={bars(s.signal) <= 1} class={`b${n}`}></i>{/each}
										</span>
										{#if rssi(s) !== undefined}<span class="hc-num hc-small">{rssi(s)} dBm</span>{/if}</span
									>
								{:else}
									<span class="hc-small">{hearing && !paired ? 'Asking' : 'Not measured'}</span>
								{/if}
							</td>
							<td><span class="hc-small">{[model(d), software(d) ? `firmware ${software(d)}` : ''].filter(Boolean).join(' · ') || (hearing && !paired ? 'Asking' : 'Not known')}</span></td>
							<td class="end heard" class:late={quiet(d)}>{d.last_seen ? ago(d.last_seen, now) : 'Not yet'}</td>
						</tr>
					{/each}
				</tbody>
			</table>
		{:else if !devices.length}
			<div class="hc-empty"><strong>No sensors yet</strong><span>They show here with the gateway’s first upload. The gateway joins them once the plugin can reach it.</span></div>
		{/if}
		{#if devices.length}
			<div class="hc-panel-body foot">
				<span class="hc-small"
					>A sensor that misses three uploads in a row shows as not reporting. Signal is how well the gateway hears each sensor, out of 4 bars; a sensor built into the gateway has none.</span
				>
			</div>
		{/if}
	</section>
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
	.dev .hc-small {
		display: block;
	}
	.hc-notice-text .hc-small {
		margin-top: 2px;
	}
	.hc-panel {
		overflow: hidden;
	}
	tbody tr,
	.name {
		cursor: pointer;
	}
	tbody tr:hover {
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
	.hc-state {
		white-space: normal;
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
	.foot {
		border-top: 1px solid var(--line);
	}
	.sig {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		white-space: nowrap;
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
	.bars i.b1 {
		height: 7px;
	}
	.bars i.b2 {
		height: 10px;
	}
	.bars i.b3 {
		height: 13px;
	}
	.bars i.b4 {
		height: 16px;
	}
	.bars i.on {
		background: var(--state-good);
	}
	.bars i.on.weak {
		background: var(--state-bad);
	}
	/* A phone: the kit stacks the table as a card per device; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
