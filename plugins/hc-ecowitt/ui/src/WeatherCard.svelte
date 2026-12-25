<svelte:options
	customElement={{
		tag: 'hc-ecowitt-weather',
		props: { host: { type: 'Object' }, form: { type: 'String' }, config: { type: 'Object' } }
	}}
/>

<!-- "Weather now", for a page: the station's weather at a glance — large,
     with UV, lightning and the sensors that need a battery. "Details" opens
     the station's panel. -->
<script>
	import { adopt, batteryLow, compass, fmt, n, num, rainGauge, trend, u, unitFor, uvWords, value } from './lib/weather.js';
	import { follow } from './lib/units.svelte.js';

	let { host: hc, form = 'standard' } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));
	$effect(() => follow(hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const station = $derived(devices.find((d) => d.device_type === 'weather_station'));
	const sensors = $derived(devices.filter((d) => d.device_type !== 'gateway'));
	const low = $derived(sensors.filter((d) => batteryLow(d, alerts)));
	const s = $derived(station?.attributes ?? {});
	const rain = $derived(rainGauge(devices));
	const r = $derived(rain?.attributes ?? {});
	const indoor = $derived(devices.find((d) => /[._]indoor$/.test(d.device_id)));
	const lightning = $derived(devices.find((d) => d.device_type === 'lightning_sensor'));
	const deg = $derived(unitFor(s, 'temperature'));
	// Which way the pressure is going: the last three hours of it.
	let pressure = $state([]);
	$effect(() => {
		if (!hc || !station) return;
		const from = new Date(Date.now() - 3 * 3600_000).toISOString();
		void hc.devices
			.history(station.device_id, 'pressure', { from, limit: 500 })
			.then((x) => (pressure = x.ok ? x.data : []));
	});
</script>

<div class="hc-tile weather">
	<div class="head">
		<span class="hc-tile-name">Weather now</span>
		{#if station}<button class="link" onclick={() => hc.ui.openDevice(station.device_id)}>Details</button>{/if}
	</div>
	{#if station}
		<div class="glance" class:narrow={form !== 'large'}>
			<span class="temp"><b class="hc-num">{value(s, 'temperature')}</b><i>{deg}</i></span>
			<dl>
				<dt>Humidity</dt><dd>{fmt(s.humidity, 0, '%')}</dd>
				<dt>Wind</dt>
				<dd>
					<span class="arrow" style:transform={`rotate(${(num(s.wind_direction) ?? 0) + 180}deg)`}>↑</span>
					{value(s, 'wind_speed')} {unitFor(s, 'wind_speed')} {compass(s.wind_direction)}
				</dd>
				<dt>Rain</dt><dd>{n(r.rain_daily_mm, 'mm', 1, ` ${u('mm')}`)} today</dd>
				<dt>Pressure</dt><dd>{value(s, 'pressure', unitFor(s, 'pressure') === 'hPa' ? 0 : 2)} {unitFor(s, 'pressure')}{trend(pressure) ? ` · ${trend(pressure)}` : ''}</dd>
				{#if indoor}<dt>Inside</dt><dd>{value(indoor.attributes, 'temperature')}{unitFor(indoor.attributes, 'temperature')}</dd>{/if}
				{#if form === 'large'}
					<dt>UV</dt><dd>{fmt(s.uvi, 0)} {uvWords(s.uvi)}</dd>
					{#if lightning}<dt>Lightning</dt><dd>{fmt(lightning.attributes.strike_count, 0, ' strikes today')}, nearest {n(lightning.attributes.distance_km, 'km', 0, ' ' + u('km'))}</dd>{/if}
				{/if}
			</dl>
		</div>
		{#if form === 'large' && low.length}
			<p class="hc-tile-state warn">Low battery: {low.map((d) => hc.devices.label(d)).join(', ')}</p>
		{/if}
	{:else}
		<p class="hc-tile-state">No weather station has reported yet.</p>
	{/if}
</div>

<style>
	.head {
		display: flex;
		justify-content: space-between;
		align-items: baseline;
	}
	.link {
		font: inherit;
		font-size: 13px;
		border: none;
		background: none;
		color: var(--accent);
		cursor: pointer;
		padding: 0;
	}
	.warn {
		color: var(--alert);
	}
	.glance {
		display: flex;
		align-items: center;
		gap: 14px;
	}
	/* One column wide: the temperature over the rest. */
	.glance.narrow {
		flex-direction: column;
		align-items: stretch;
		gap: 6px;
	}
	.temp {
		display: flex;
		align-items: flex-start;
		line-height: 1;
	}
	.temp b {
		/* style-guard: ok a display numeral */
		font-size: 40px;
		font-weight: 600;
	}
	.temp i {
		font-style: normal;
		font-size: 15px;
		color: var(--ink-muted);
		margin-top: 4px;
	}
	dl {
		display: grid;
		grid-template-columns: max-content 1fr;
		gap: 2px 10px;
		margin: 0;
		font-size: 13px;
	}
	dt {
		color: var(--ink-muted);
	}
	dd {
		margin: 0;
		font-variant-numeric: tabular-nums;
	}
	.arrow {
		display: inline-block;
		color: var(--accent);
		font-weight: 700;
	}
</style>
