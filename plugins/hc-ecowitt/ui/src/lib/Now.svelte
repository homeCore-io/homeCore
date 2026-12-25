<!-- The weather now, from the station and the sensors beside it: outside,
     wind, rain, the sky, and inside. -->
<script>
	import Compass from './Compass.svelte';
	import { ago, fmt, isRaining, n, num, own, rainGauge, stale, u, unitFor, uvWords, value } from './weather.js';

	/** @type {{ devices: import('./weather.js').Device[], pressureTrend?: string }} */
	let { devices = [], pressureTrend = '' } = $props();

	const of = (type) => devices.find((d) => d.device_type === type);
	const station = $derived(of('weather_station'));
	const rain = $derived(rainGauge(devices));
	const lightning = $derived(of('lightning_sensor'));
	const indoor = $derived(devices.find((d) => /[._]indoor$/.test(d.device_id)));
	const s = $derived(station?.attributes ?? {});
	const r = $derived(rain?.attributes ?? {});
	const raining = $derived(isRaining(r));
	const strikeAt = $derived(Number(lightning?.attributes.last_strike) * 1000);
	// In the person's units: °F, mph, in, inHg where they read those, from the
	// unit each device wrote its reading in.
	const deg = $derived(unitFor(s, 'temperature'));
	const inDeg = $derived(unitFor(indoor?.attributes, 'temperature'));
	const rainUnit = $derived(u('mm'));
</script>

{#if !station}
	<div class="hc-panel"><div class="hc-empty"><strong>No weather station has reported yet</strong><span>Its readings show here, large, with the first upload.</span></div></div>
{:else}
	<div class="now">
		<section class="hc-panel"><div class="hc-panel-body cell big">
			<div class="row">
				<span class="hc-eyebrow">Outside</span>
				<span class="hc-small" class:late={stale(station.last_seen)}>{ago(station.last_seen)}</span>
			</div>
			<div class="temp"><b class="hc-num">{value(s, 'temperature')}</b><span>{deg}</span></div>
			<div class="facts">
				<span><span class="hc-label">Humidity</span> <b class="hc-num">{fmt(s.humidity, 0, '%')}</b></span>
				{#if num(s.feels_like) !== undefined}<span
						><span class="hc-label">Feels like</span> <b class="hc-num">{value(s, 'feels_like')}{deg}</b></span
					>{/if}
				{#if num(s.dewpoint) !== undefined}<span
						><span class="hc-label">Dew point</span> <b class="hc-num">{value(s, 'dewpoint')}{deg}</b></span
					>{/if}
				{#if num(s.vpd) !== undefined}<span
						><span class="hc-label">VPD</span> <b class="hc-num">{fmt(s.vpd, 2, ' kPa')}</b></span
					>{/if}
			</div>
		</div></section>

		<section class="hc-panel"><div class="hc-panel-body cell wind">
			<span class="hc-eyebrow">Wind</span>
			<Compass
				dir={s.wind_direction}
				avg={s.wind_direction_avg10m}
				speed={own(s, 'wind_speed')[0]}
				gust={own(s, 'wind_gust')[0]}
				unit={own(s, 'wind_speed')[1]}
			/>
			<span class="hc-small"
				>Strongest today {value(s, 'wind_gust_daily_max')} {unitFor(s, 'wind_gust_daily_max')}</span
			>
		</div></section>

		<section class="hc-panel"><div class="hc-panel-body cell">
			<div class="row">
				<span class="hc-eyebrow">Rain</span>
				{#if rain}<span class="hc-state tag {raining ? 'info' : 'good'}">{raining ? 'Raining' : 'Dry'}</span>{/if}
			</div>
			{#if rain}
				<div class="temp small"><b class="hc-num">{n(r.rain_daily_mm, 'mm')}</b>{#if typeof r.rain_daily_mm === 'number'}<span>{rainUnit} today</span>{/if}</div>
				<dl>
					<dt>Now</dt><dd>{n(r.rain_rate_mm_hr, 'mm/h', 1, ` ${u('mm/h')}`)}</dd>
					<dt>This storm</dt><dd>{n(r.rain_event_mm, 'mm', 1, ` ${rainUnit}`)}</dd>
					<dt>Week</dt><dd>{n(r.rain_weekly_mm, 'mm', 1, ` ${rainUnit}`)}</dd>
					<dt>Month</dt><dd>{n(r.rain_monthly_mm, 'mm', 1, ` ${rainUnit}`)}</dd>
					<dt>Year</dt><dd>{n(r.rain_yearly_mm, 'mm', 1, ` ${rainUnit}`)}</dd>
				</dl>
			{:else}
				<span class="hc-small">No rain gauge.</span>
			{/if}
		</div></section>

		<section class="hc-panel"><div class="hc-panel-body cell">
			<span class="hc-eyebrow">Sky and air</span>
			<dl>
				<dt>Pressure</dt>
				<dd>{value(s, 'pressure', unitFor(s, 'pressure') === 'hPa' ? 0 : 2)} {unitFor(s, 'pressure')}{pressureTrend ? ` · ${pressureTrend}` : ''}</dd>
				<dt>UV index</dt><dd>{fmt(s.uvi, 0)} {uvWords(s.uvi)}</dd>
				<dt>Sunlight</dt><dd>{fmt(s.solar_radiation, 0, ' W/m²')}</dd>
				{#if lightning}
					<dt>Lightning</dt>
					<dd>
						{fmt(lightning.attributes.strike_count, 0, ' strikes')}{Number.isFinite(strikeAt)
							? ` · last ${ago(new Date(strikeAt).toISOString())}, ${n(lightning.attributes.distance_km, 'km', 0, ' ' + u('km'))}`
							: ''}
					</dd>
				{/if}
				{#if indoor}
					<dt>Inside</dt>
					<dd>{value(indoor.attributes, 'temperature')}{inDeg} · {fmt(indoor.attributes.humidity, 0, '%')}</dd>
				{/if}
			</dl>
		</div></section>
	</div>
{/if}

<style>
	.now {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 220px), 1fr));
		gap: var(--space-4);
	}
	.cell {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		height: 100%;
		box-sizing: border-box;
	}
	.row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2);
	}
	.temp {
		display: flex;
		align-items: flex-start;
		gap: var(--space-1);
		line-height: 1;
	}
	.temp b {
		/* style-guard: ok a display numeral */
		font-size: 56px;
		font-weight: 600;
	}
	.temp span {
		font-size: var(--text-section);
		color: var(--ink-muted);
		margin-top: 6px;
	}
	.temp.small b {
		/* style-guard: ok a display numeral */
		font-size: 34px;
	}
	.temp.small span {
		font-size: var(--text-body);
		align-self: flex-end;
		margin: 0 0 4px;
	}
	.facts {
		display: flex;
		flex-wrap: wrap;
		gap: 6px var(--space-4);
		font-size: var(--text-body);
	}
	.facts .hc-label {
		color: var(--ink-muted);
	}
	.wind {
		align-items: center;
	}
	.wind .hc-eyebrow {
		align-self: flex-start;
	}
	dl {
		display: grid;
		grid-template-columns: max-content 1fr;
		gap: var(--space-1) var(--space-3);
		margin: 0;
		font-size: var(--text-body);
	}
	dt {
		color: var(--ink-muted);
	}
	dd {
		margin: 0;
		font-variant-numeric: tabular-nums;
	}
	.late {
		color: var(--state-bad-ink);
	}
</style>
