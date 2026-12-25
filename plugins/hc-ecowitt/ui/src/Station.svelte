<svelte:options
	customElement={{
		tag: 'hc-ecowitt-station',
		props: { host: { type: 'Object' }, deviceId: { type: 'String', attribute: 'device-id' } }
	}}
/>

<!-- A weather station's panel: the weather now, its day, and the other
     sensors on the same gateway. -->
<script>
	import Now from './lib/Now.svelte';
	import Spark from './lib/Spark.svelte';
	import { adopt, ago, kindOf, reading, tempUnit, trend, u } from './lib/weather.js';
	import { follow, series } from './lib/units.svelte.js';

	/** @type {{ host: import('../../../../sdk/ui/index.js').Host, deviceId?: string }} */
	let { host: hc, deviceId } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));
	$effect(() => follow(hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const station = $derived(devices.find((d) => d.device_id === deviceId));

	const DAY = 24 * 3600_000;
	let temp = $state([]);
	let wind = $state([]);
	let pressure = $state([]);
	$effect(() => {
		if (!hc || !deviceId) return;
		const from = new Date(Date.now() - DAY).toISOString();
		const get = (attr) =>
			hc.devices.history(deviceId, attr, { from, limit: 3000 }).then((r) => (r.ok ? r.data : []));
		void get('temperature').then((x) => (temp = x));
		void get('wind_speed').then((x) => (wind = x));
		void get('pressure').then((x) => (pressure = x));
	});
	const pressureTrend = $derived(trend(pressure.filter((p) => Date.parse(p.at) > Date.now() - 3 * 3600_000)));
	const others = $derived(
		devices.filter((d) => d.device_id !== deviceId && d.device_type !== 'gateway' && d.device_type !== 'weather_station')
	);
</script>

<div class="station">
	<Now {devices} {pressureTrend} />

	<section class="hc-panel">
		<div class="hc-panel-head"><h2>The last day</h2></div>
		<div class="hc-panel-body days">
			<Spark points={series(temp, tempUnit(station?.attributes))} label="Temperature" unit={u(tempUnit(station?.attributes))} />
			<Spark points={series(wind, 'm/s')} label="Wind" unit={` ${u('m/s')}`} />
			<Spark points={series(pressure, 'hPa')} label="Pressure" unit={` ${u('hPa')}`} digits={u('hPa') === 'hPa' ? 0 : 2} />
		</div>
	</section>

	{#if others.length}
		<section class="hc-panel">
			<div class="hc-panel-head"><h2>On the same gateway</h2></div>
			<ul class="hc-list">
				{#each others as d (d.device_id)}
					<li class="hc-item">
						<span class="hc-item-body"
							><button type="button" class="name" onclick={() => hc.ui.openDevice(d.device_id)}>{hc.devices.label(d)}</button><span class="hc-small"
								>{kindOf(d.device_type)}{d.room ? ` · ${d.room}` : ''}</span
							></span
						>
						<span class="what"><span class="hc-num">{reading(d)}</span><span class="hc-small">{ago(d.last_seen)}</span></span>
					</li>
				{/each}
			</ul>
		</section>
	{/if}
</div>

<style>
	.station {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-panel {
		overflow: hidden;
	}
	.days {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 200px), 1fr));
		gap: var(--space-4);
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
	.hc-item-body .hc-small {
		display: block;
	}
	.what {
		display: flex;
		flex-direction: column;
		align-items: flex-end;
		gap: 2px;
		min-width: 0;
		text-align: right;
	}
</style>
