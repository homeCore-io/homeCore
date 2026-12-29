<svelte:options customElement={{ tag: 'hc-weather-full', props: { host: { type: 'Object' } } }} />

<!-- The Weather page, under Everywhere in the app (`app.page`): one place at
     a time, chosen at the top. Its warnings; the weather now; a map with
     radar or clouds over it, played through the last two hours; the next 24
     hours and seven days as charts; then wind, air, humidity, UV, pressure,
     rain and the sun. Everything is read from the place's device and the
     plugin's `map` action; the map itself is the app's <hc-map>. -->
<script>
	/** @type {{ host: import('../../../../sdk/ui/index.js').Host }} */
	import { ICONS, SCENES, sceneOf } from './lib/sky.js';
	import { adopt, agoText } from './lib/places.js';
	import { along, compassWord, daysChart, frameAge, hoursChart, sunPath, trend, uvWord } from './lib/full.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	// The person's units; without them (an old app), homeCore's own.
	let chosen = $state(undefined);
	$effect(() => hc?.units?.subscribe((u) => (chosen = u)));
	const fin = (v) => typeof v === 'number' && Number.isFinite(v);
	function show(v, unit) {
		void chosen;
		if (!fin(v)) return '';
		return hc?.units ? hc.units.show(v, unit).text : `${Math.round(v * 10) / 10} ${unit}`;
	}
	function deg(v) {
		void chosen;
		if (!fin(v)) return '';
		return `${Math.round(hc?.units ? hc.units.show(v, '°C').value : v) || 0}°`;
	}

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state([]);
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list ?? [])));

	// The places, their warnings in full and their maps, read every minute:
	// a new radar frame arrives every ten.
	let places = $state(null);
	let maps = $state([]);
	let trouble = $state('');
	// The plugin looks its places up as it starts: until it has, an empty
	// list is "not yet", and it is asked again in a few seconds.
	let starting = $state(false);
	// The plugin is asking a weather service right now.
	let reading = $state(false);
	async function load() {
		const [s, m] = await Promise.all([hc.query('status', {}), hc.query('map', {})]);
		if (s.ok) {
			places = s.data.places ?? [];
			starting = s.data.started === false;
			reading = s.data.reading === true;
			trouble = '';
		} else trouble = s.error || 'it gave no reason';
		// A plugin from before the map answers with an error: no map, the rest as it is.
		maps = m.ok ? (m.data.places ?? []) : [];
	}
	$effect(() => {
		if (hc) void load();
	});
	// Again every minute; every few seconds while the plugin is starting or
	// has no map pictures yet, so the page fills in as they arrive.
	// Quicker still while it is fetching, so the progress moves.
	const fetchingAny = $derived(maps.some((m) => m.layers?.some((l) => l.fetching)));
	const settled = $derived(!starting && !trouble && maps.some((m) => m.layers?.some((l) => l.frames?.length)));
	// Refresh: every reading and the map's pictures now, not on their next turn.
	let asked = $state(false);
	let refreshTrouble = $state('');
	async function refresh() {
		asked = true;
		refreshTrouble = '';
		const r = await hc.action('refresh', {});
		if (!r.ok || r.data?.status === 'error') refreshTrouble = (r.ok ? r.data?.error : r.error) || 'the plugin gave no reason';
		void load();
		// Long enough to be seen, and for the first read to have begun.
		setTimeout(() => (asked = false), 4000);
	}
	const refreshing = $derived(asked || reading || fetchingAny);
	$effect(() => {
		if (!hc) return;
		const t = setInterval(load, refreshing ? 2_000 : settled ? 60_000 : 6_000);
		return () => clearInterval(t);
	});

	let now = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 30_000);
		return () => clearInterval(t);
	});

	// ---- which place ----
	const KEPT = 'hc-weather-place';
	let picked = $state('');
	$effect(() => {
		try {
			picked = localStorage.getItem(KEPT) ?? '';
		} catch {
			// Private browsing: the first place each time.
		}
	});
	function pick(id) {
		picked = id;
		frame = -1;
		try {
			localStorage.setItem(KEPT, id);
		} catch {
			// Not kept; chosen for this visit.
		}
	}
	const place = $derived(places?.find((p) => p.id === picked) ?? places?.[0]);
	const device = $derived(place && devices.find((d) => d.device_id === place.device_id));
	const a = $derived(device?.attributes ?? {});
	const warnings = $derived(place?.warnings ?? []);
	const LEVEL = ['', 'Advisory', 'Watch', 'Warning'];
	let open = $state({});

	// ---- words and times ----
	const clock = (iso, opts = { hour: 'numeric', minute: '2-digit' }) => {
		const t = new Date(iso ?? '');
		return Number.isFinite(t.getTime()) ? t.toLocaleTimeString(undefined, opts) : '';
	};
	// The forecast's hours and days, and the sun's times, are the place's own
	// clock, wherever the person looking is: its "6 PM" is evening there.
	// Each comes with the place's offset (`2026-12-29T07:17:00-05:00`), so the
	// wall time is read straight from it.
	function wall(iso) {
		const m = /^(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d)/.exec(typeof iso === 'string' ? iso : '');
		return m ? new Date(Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5])) : undefined;
	}
	const there = (iso, opts) => wall(iso)?.toLocaleTimeString(undefined, { ...opts, timeZone: 'UTC' }) ?? '';
	const hourOf = (iso) => there(iso, { hour: 'numeric' });
	const sunAt = (iso) => there(iso, { hour: 'numeric', minute: '2-digit' });
	function dayOf(iso, i) {
		if (i === 0) return 'Today';
		return wall(iso)?.toLocaleDateString(undefined, { weekday: 'short', timeZone: 'UTC' }) ?? '';
	}
	// Whether the place keeps another clock than the person looking.
	const elsewhere = $derived.by(() => {
		const iso = a.sunrise ?? a.forecast_hourly?.[0]?.time;
		const w = wall(iso);
		const real = Date.parse(iso ?? '');
		if (!w || !Number.isFinite(real)) return false;
		// The place's offset from UTC, against this browser's at that moment.
		return Math.round((w.getTime() - real) / 60_000) !== -new Date(real).getTimezoneOffset();
	});
	function when(iso) {
		const t = new Date(iso ?? '');
		if (!Number.isFinite(t.getTime())) return '';
		const today = new Date(now).toDateString() === t.toDateString();
		return t.toLocaleString(undefined, { weekday: today ? undefined : 'short', hour: 'numeric', minute: '2-digit' });
	}
	function iconOf(condition, day = true) {
		const k = sceneOf(condition);
		if (!day && (k === 'clear' || k === 'partly')) return ICONS.moon;
		return ICONS[SCENES[k].icon];
	}
	const wet = (condition) => ['rain', 'snow', 'storm'].includes(sceneOf(condition));

	// What is coming, in a line under the temperature.
	const coming = $derived.by(() => {
		if (fin(a.rain_starts_in_min)) return a.rain_starts_in_min === 0 ? 'Rain starting now' : `Rain in about ${a.rain_starts_in_min} min`;
		if (a.freeze_tonight === true && fin(a.tonight_low)) return `Freezing tonight, low ${deg(a.tonight_low)}`;
		if (fin(a.tomorrow_high)) return `Tomorrow ${deg(a.tomorrow_high)} / ${deg(a.tomorrow_low)}`;
		return '';
	});

	// ---- the charts ----
	const hours = $derived(hoursChart(a.forecast_hourly));
	const days = $derived(daysChart(a.forecast));
	const sun = $derived(sunPath(a.sunrise, a.sunset, now));

	// Pressure over the last day, from homeCore's history of the device.
	let pressure = $state({ line: '', word: '' });
	$effect(() => {
		const id = device?.device_id;
		if (!id || !hc?.devices?.history) return;
		let live = true;
		void hc.devices.history(id, 'pressure', { from: new Date(Date.now() - 24 * 3600_000).toISOString(), limit: 300 }).then((r) => {
			if (live) pressure = r.ok ? trend(r.data, 1) : { line: '', word: '' };
		});
		return () => (live = false);
	});

	// ---- the map ----
	const hasMap = typeof customElements !== 'undefined' && !!customElements.get('hc-map');
	const map = $derived(maps.find((m) => m.id === place?.id));
	let layer = $state('radar');
	const layers = $derived(map?.layers ?? []);
	const shownLayer = $derived(layers.find((l) => l.id === layer) ?? layers[0]);
	const frames = $derived(shownLayer?.frames ?? []);
	// -1: the newest, whichever that is as frames arrive.
	let frame = $state(-1);
	const at = $derived(frame < 0 || frame >= frames.length ? frames.length - 1 : frame);
	let playing = $state(false);
	$effect(() => {
		if (!playing || frames.length < 2) return;
		// Each frame for a moment, the newest for longer, then round again.
		const t = setTimeout(() => (frame = at >= frames.length - 1 ? 0 : at + 1), at >= frames.length - 1 ? 1600 : 450);
		return () => clearTimeout(t);
	});
	function choose(id) {
		layer = id;
		frame = -1;
	}

	let mapEl = $state(undefined);
	let streets = $state('');
	// A browser that can't draw maps at all: the newest picture alone, and why.
	let noMap = $state('');
	$effect(() => {
		if (!mapEl) return;
		const failed = (e) => {
			if (e.detail?.drawn === false) noMap = e.detail?.why ?? 'no reason given';
			else streets = e.detail?.why ?? 'no reason given';
		};
		const ready = () => (streets = '');
		mapEl.addEventListener('fail', failed);
		mapEl.addEventListener('ready', ready);
		return () => {
			mapEl.removeEventListener('fail', failed);
			mapEl.removeEventListener('ready', ready);
		};
	});
	// Where the map looks: the place, close enough to see its county and the
	// weather on its way. Set when the place changes, not on every reading,
	// so a person's own panning and zooming is left alone.
	$effect(() => {
		if (!mapEl || !place) return;
		mapEl.view = { center: [place.longitude, place.latitude], zoom: 6.4 };
		mapEl.markers = [{ lon: place.longitude, lat: place.latitude, label: place.name }];
	});
	$effect(() => {
		if (!mapEl) return;
		const bounds = map?.bounds;
		mapEl.images = bounds ? frames.map((f) => ({ id: f.file, url: hc.fileUrl(f.file), bounds })) : [];
	});
	$effect(() => {
		if (!mapEl) return;
		mapEl.opacity = shownLayer?.id === 'clouds' ? 0.8 : 0.68;
		mapEl.shown = frames[at]?.file ?? null;
	});
	$effect(() => {
		if (!mapEl) return;
		mapEl.shapes = (map?.shapes ?? []).map((s) => ({ id: s.id, geojson: s.shape, tone: s.level >= 3 ? 'danger' : 'warning' }));
	});

	// Radar's colors as NOAA draws them, light to heavy.
	// style-guard: data
	const RADAR = ['#5a78c8', '#3fb0d8', '#2fb84a', '#1f8a2c', '#f2e230', '#f2a030', '#e5402d', '#c020a0'];
	// The US air quality index's six bands, and the UV index's five.
	// style-guard: data
	const AQI = ['#3fbf6a', '#e6c84a', '#f2953a', '#e5604d', '#9a5fd0', '#8a3a4a'];
	// style-guard: data
	const UV = ['#3fbf6a', '#e6c84a', '#f2953a', '#e5604d', '#9a5fd0'];
	const AQI_WORDS = {
		good: 'Good',
		moderate: 'Moderate',
		unhealthy_sensitive: 'Unhealthy for sensitive groups',
		unhealthy: 'Unhealthy',
		very_unhealthy: 'Very unhealthy',
		hazardous: 'Hazardous'
	};
	const aqiWord = $derived(typeof a.aqi_category === 'string' ? (AQI_WORDS[a.aqi_category] ?? a.aqi_category.replace(/_/g, ' ')) : '');
	const updated = $derived(place?.updated?.now);
</script>

{#snippet sky(condition, day, size)}
	<svg class="ico" class:wet={wet(condition)} viewBox="0 0 24 24" width={size} height={size} fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"
		><path d={iconOf(condition, day)} /></svg
	>
{/snippet}

<div class="wx">
	<header class="top">
		<div>
			<h1>Weather</h1>
			{#if place}
				<p class="hc-small" aria-live="polite">
					{place.name}{#if refreshing}{' · '}<span class="busy"><i class="spin" aria-hidden="true"></i>{fetchingAny && !reading && !asked ? 'Fetching map pictures' : 'Refreshing'}</span>{:else if updated}{' · updated '}{agoText(updated, now).toLowerCase()}{/if}
				</p>
			{/if}
		</div>
		<div class="chips">
			{#if places && places.length > 1}
				<div class="chips" role="group" aria-label="Place">
					{#each places as p (p.id)}
						<button type="button" class="hc-btn small" aria-pressed={p.id === place?.id} onclick={() => pick(p.id)}>{p.name}</button>
					{/each}
				</div>
			{/if}
			{#if place}
				<button type="button" class="hc-btn small" disabled={refreshing} onclick={refresh}>{refreshing ? 'Refreshing' : 'Refresh'}</button>
			{/if}
		</div>
	</header>

	{#if refreshTrouble}
		<p class="hc-notice bad" role="alert"><span class="hc-notice-text">Couldn't refresh: {refreshTrouble}</span></p>
	{/if}

	{#if trouble}
		<p class="hc-notice bad" role="alert"><span class="hc-notice-text">The Weather plugin did not answer: {trouble}<span class="hc-small">Asked again every minute.</span></span></p>
	{/if}

	{#if (places === null && !trouble) || (starting && !place)}
		<p class="hc-small">Reading the weather</p>
	{:else if places && places.length === 0}
		<section class="hc-panel"><div class="hc-empty">No place yet. Set the house's location in Settings, or add a place in the Weather plugin's settings.</div></section>
	{:else if place}
		{#each warnings as x (x.id)}
			<div class="hc-notice" class:bad={x.level >= 3} role="alert">
				<svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"
					><path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0zM12 9v4M12 17h.01" /></svg
				>
				<span class="hc-notice-text"
					>{x.event}<span class="hc-small"
						>{LEVEL[x.level] ?? 'Notice'} from {place.warnings_from}{#if x.until}{' · until '}{when(x.until)}{/if}</span
					>
					{#if open[x.id]}
						<span class="full">{x.description ?? x.headline}{#if x.instruction}{'\n\n'}{x.instruction}{/if}</span>
					{/if}
				</span>
				{#if x.description || x.instruction}
					<button type="button" class="hc-btn small quiet" aria-expanded={!!open[x.id]} onclick={() => (open[x.id] = !open[x.id])}>{open[x.id] ? 'Close' : 'Read it'}</button>
				{/if}
			</div>
		{/each}

		<div class="lead">
			<!-- Now -->
			<section class="hc-panel now" aria-label="Now">
				{#if !device || !fin(a.temperature)}
					<div class="hc-empty">{device ? 'No reading yet. The first arrives within a minute of the plugin starting.' : 'This place has no device yet.'}</div>
				{:else}
					<!-- The sky now as a moving scene: the plugin's own animated card. -->
					<hc-weather-sky class="scene" host={hc} form="large" config={{ device_id: device.device_id, name: place.name }}></hc-weather-sky>
					<dl class="facts">
						<div><dt>Feels like</dt><dd>{deg(a.feels_like)}</dd></div>
						<div><dt>High</dt><dd>{deg(a.today_high)}</dd></div>
						<div><dt>Low</dt><dd>{deg(a.today_low)}</dd></div>
						<div><dt>Rain</dt><dd>{fin(a.rain_chance_pct) ? `${a.rain_chance_pct}%` : ''}</dd></div>
					</dl>
					{#if coming}<p class="coming">{coming}</p>{/if}
				{/if}
			</section>

			<!-- Map -->
			<section class="hc-panel mapbox" aria-label="Map">
				<div class="maptop">
					<div class="chips" role="group" aria-label="Map layer">
						{#each layers as l (l.id)}
							<button type="button" class="hc-btn small" aria-pressed={l.id === shownLayer?.id} onclick={() => choose(l.id)}>{l.label}</button>
						{/each}
					</div>
					{#if frames.length}<span class="hc-small stamp">{clock(frames[at]?.time)} · {frameAge(frames[at]?.time, now)}</span>{/if}
				</div>
				<div class="mapview">
					{#if shownLayer?.fetching}
						<div
							class="fetch"
							role="progressbar"
							aria-label="Fetching {shownLayer.label.toLowerCase()} pictures"
							aria-valuemin="0"
							aria-valuemax={shownLayer.fetching.want}
							aria-valuenow={shownLayer.fetching.have}
						>
							<i style:width="{Math.round((shownLayer.fetching.have / Math.max(1, shownLayer.fetching.want)) * 100)}%"></i>
						</div>
					{/if}
					{#if hasMap && !noMap}
						<hc-map bind:this={mapEl}></hc-map>
					{:else if frames.length && map?.bounds}
						<img class="still" src={hc.fileUrl(frames[at].file)} alt="{shownLayer.label} around {place.name}" />
						<span class="here" aria-hidden="true"><i></i>{place.name}</span>
					{/if}
					{#if !hasMap}
						<p class="over hc-small">This version of the app has no map. Update the app to see streets under the picture and to move around it.</p>
					{:else if noMap}
						<p class="over hc-small">No streets under the picture: {noMap}.</p>
					{:else if shownLayer && !frames.length}
						<p class="over hc-small">{shownLayer.failing ?? (shownLayer.fetching ? `Fetching ${shownLayer.label.toLowerCase()} pictures, ${shownLayer.fetching.have} of ${shownLayer.fetching.want}` : `The first ${shownLayer.label.toLowerCase()} pictures are on their way.`)}</p>
					{:else if !layers.length}
						<p class="over hc-small">Radar and cloud pictures are turned off in the Weather plugin's settings, or it is older than the map.</p>
					{/if}
				</div>
				{#if frames.length > 1}
					<div class="strip">
						<button type="button" class="hc-btn small" aria-pressed={playing} onclick={() => (playing = !playing)} aria-label={playing ? 'Pause' : 'Play the last two hours'}>
							<svg viewBox="0 0 24 24" width="16" height="16" fill="currentColor" aria-hidden="true"><path d={playing ? 'M7 5h4v14H7zM13 5h4v14h-4z' : 'M8 5v14l11-7z'} /></svg>
						</button>
						<input
							class="scrub"
							type="range"
							min="0"
							max={frames.length - 1}
							step="1"
							value={at}
							aria-label="Time"
							aria-valuetext="{clock(frames[at]?.time)}, {frameAge(frames[at]?.time, now)}"
							oninput={(e) => {
								playing = false;
								frame = Number(e.currentTarget.value);
							}}
						/>
						<span class="hc-small ends">{clock(frames[0]?.time)} to {clock(frames.at(-1)?.time)}</span>
					</div>
				{/if}
				<div class="mapfoot hc-small">
					{#if shownLayer?.id === 'radar'}
						<span class="legend" aria-hidden="true">
							<span>Light</span>
							{#each RADAR as c (c)}<i style:background={c}></i>{/each}
							<span>Heavy</span>
						</span>
					{:else}
						<span>Clouds as the satellite sees them, about an hour behind.</span>
					{/if}
					<span class="credit">
						{#if shownLayer?.fetching && frames.length}Fetching pictures, {shownLayer.fetching.have} of {shownLayer.fetching.want}.{' '}{/if}
						{#if shownLayer?.failing && frames.length}{shownLayer.label} is behind: {shownLayer.failing}.{' '}{/if}
						{#if streets}No street map: {streets}.{' '}{/if}
						{#if shownLayer}{shownLayer.label} from {shownLayer.credit}{/if}
					</span>
				</div>
			</section>
		</div>

		<!-- Next 24 hours -->
		{#if hours.hours.length}
			<section class="hc-panel" aria-label="Next 24 hours">
				<div class="hc-panel-head"><h2 class="hc-eyebrow">Next 24 hours</h2></div>
				<div class="day24">
					<div class="curve">
						<svg viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true">
							<polygon class="fill" points={hours.area} />
							<polyline class="line" points={hours.line} />
						</svg>
						{#each hours.hours as h, i (i)}
							{#if i % 3 === 0 && h.y !== undefined}
								<span class="tlabel" class:tight={i % 6 === 3} style:left="{((i + 0.5) / hours.hours.length) * 100}%" style:top="{h.y}%">{deg(h.temperature)}</span>
							{/if}
						{/each}
					</div>
					<div class="cols" style:--n={hours.hours.length}>
						{#each hours.hours as h, i (i)}
							<div class="col" class:tight={i % 6 === 3} title="{hourOf(h.time)}: {deg(h.temperature)}, {h.chance}% chance of rain">
								<span class="bar"><i style:height="{h.chance}%"></i></span>
								{#if i % 3 === 0}
									{@render sky(h.condition, true, 18)}
									<span class="hr">{hourOf(h.time)}</span>
								{/if}
							</div>
						{/each}
					</div>
					<p class="hc-small key"><i class="swatch"></i> Chance of rain or snow each hour</p>
				</div>
			</section>
		{/if}

		<div class="pair" class:solo={!days.length}>
			<!-- Seven days -->
			{#if days.length}
				<section class="hc-panel" aria-label="Seven days">
					<div class="hc-panel-head"><h2 class="hc-eyebrow">Seven days</h2></div>
					<ul class="week">
						{#each days as d, i (i)}
							<li>
								<span class="dname">{dayOf(d.time, i)}</span>
								{@render sky(d.condition, true, 22)}
								<span class="chance" class:some={d.chance >= 30}>{d.chance}%</span>
								<span class="lo">{deg(d.low)}</span>
								<span class="range"><i style:left="{d.from}%" style:width="{Math.min(d.width, 100 - d.from)}%"></i></span>
								<span class="hi">{deg(d.high)}</span>
							</li>
						{/each}
					</ul>
				</section>
			{/if}

			<div class="tiles">
				<!-- Wind -->
				<section class="hc-panel tile" aria-label="Wind">
					<h2 class="hc-eyebrow">Wind</h2>
					<div class="row">
						<svg class="dial" viewBox="0 0 100 100" aria-hidden="true">
							<circle cx="50" cy="50" r="42" />
							<text x="50" y="16">N</text><text x="88" y="54">E</text><text x="50" y="92">S</text><text x="12" y="54">W</text>
							{#if fin(a.wind_direction)}
								<!-- The arrow flies with the wind: from where it comes to where it goes. -->
								<g transform="rotate({a.wind_direction + 180} 50 50)"><path class="arrow" d="M50 22 L58 46 L50 41 L42 46 Z M50 41 V74" /></g>
							{/if}
						</svg>
						<div>
							<div class="big">{show(a.wind_speed, 'm/s')}</div>
							<div class="hc-small">{#if compassWord(a.wind_direction)}From the {compassWord(a.wind_direction)}{/if}</div>
							{#if fin(a.wind_gust)}<div class="hc-small">Gusts {show(a.wind_gust, 'm/s')}</div>{/if}
						</div>
					</div>
				</section>

				<!-- Air quality -->
				<section class="hc-panel tile" aria-label="Air quality">
					<h2 class="hc-eyebrow">Air quality</h2>
					{#if fin(a.aqi)}
						<div class="big">{a.aqi}<span class="word">{aqiWord}</span></div>
						<div class="scale" aria-hidden="true">
							{#each AQI as c (c)}<i style:background={c}></i>{/each}
							<b style:left="{along(a.aqi, 300)}%"></b>
						</div>
						<div class="hc-small">{#if fin(a.pm25_ugm3)}PM2.5 {a.pm25_ugm3} µg/m³{/if}{#if fin(a.ozone_ugm3)}{' · '}Ozone {a.ozone_ugm3} µg/m³{/if}</div>
					{:else}<div class="hc-small">No reading</div>{/if}
				</section>

				<!-- Humidity -->
				<section class="hc-panel tile" aria-label="Humidity">
					<h2 class="hc-eyebrow">Humidity</h2>
					{#if fin(a.humidity)}
						<div class="big">{Math.round(a.humidity)}%</div>
						<div class="meter" aria-hidden="true"><i style:width="{along(a.humidity, 100)}%"></i></div>
						<div class="hc-small">{#if fin(a.dewpoint)}Dew point {deg(a.dewpoint)}{/if}{#if fin(a.cloud_cover_pct)}{' · '}Cloud cover {Math.round(a.cloud_cover_pct)}%{/if}</div>
					{:else}<div class="hc-small">No reading</div>{/if}
				</section>

				<!-- UV -->
				<section class="hc-panel tile" aria-label="UV index">
					<h2 class="hc-eyebrow">UV index</h2>
					{#if fin(a.uvi)}
						<div class="big">{a.uvi}<span class="word">{uvWord(a.uvi)}</span></div>
						<div class="scale" aria-hidden="true">
							{#each UV as c (c)}<i style:background={c}></i>{/each}
							<b style:left="{along(a.uvi, 12)}%"></b>
						</div>
						<div class="hc-small">Today's highest</div>
					{:else}<div class="hc-small">No reading</div>{/if}
				</section>

				<!-- Pressure -->
				<section class="hc-panel tile" aria-label="Pressure">
					<h2 class="hc-eyebrow">Pressure</h2>
					{#if fin(a.pressure)}
						<div class="big">{show(a.pressure, 'hPa')}</div>
						{#if pressure.line}
							<svg class="spark" viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true"><polyline points={pressure.line} /></svg>
							<div class="hc-small">{pressure.word} over the last three hours</div>
						{:else}<div class="hc-small">Its trend shows once a few hours are recorded</div>{/if}
					{:else}<div class="hc-small">No reading</div>{/if}
				</section>

				<!-- Rain and snow -->
				<section class="hc-panel tile" aria-label="Rain and snow">
					<h2 class="hc-eyebrow">Rain and snow</h2>
					<div class="big">{show(a.forecast?.[0]?.precipitation_mm ?? 0, 'mm')}<span class="word">today</span></div>
					<div class="hc-small">
						{#if fin(a.rain_starts_in_min)}{a.rain_starts_in_min === 0 ? 'Raining now' : `Starts in about ${a.rain_starts_in_min} min`}{:else if fin(a.rain_next_hour_mm) && a.rain_next_hour_mm > 0}{show(a.rain_next_hour_mm, 'mm')} in the next hour{:else}None in the next two hours{/if}
					</div>
					<div class="hc-small">{#if fin(a.snow_today_mm) && a.snow_today_mm > 0}Snow {show(a.snow_today_mm, 'mm')} today{:else}No snow today{/if}{#if a.freeze_tonight === true}{' · '}Freezing tonight{/if}</div>
				</section>

				<!-- Sun -->
				{#if sun}
					<section class="hc-panel tile" aria-label="Sun">
						<h2 class="hc-eyebrow">Sun</h2>
						<svg class="arc" viewBox="0 0 100 52" aria-hidden="true">
							<path class="sky" d="M6 48 A44 44 0 0 1 94 48" />
							<line x1="2" y1="48" x2="98" y2="48" />
							{#if sun.up}
								<circle class="orb" cx={50 - 44 * Math.cos(Math.PI * sun.at)} cy={48 - 44 * Math.sin(Math.PI * sun.at)} r="5" />
							{/if}
						</svg>
						<div class="ends2"><span>{sunAt(a.sunrise)}</span><span>{sunAt(a.sunset)}</span></div>
						<div class="hc-small">{sun.length} of daylight</div>
					</section>
				{/if}
			</div>
		</div>

		<p class="hc-small sources">
			{#if elsewhere}Hours, days and the sun's times are {place.name}'s own clock{' · '}{/if}Weather and air quality from Open-Meteo{#if place.warnings_from && place.warnings_from !== 'none'}{' · '}Warnings from the {place.warnings_from}{/if}{' · '}Radar from NOAA{' · '}Clouds from NASA GIBS
		</p>
	{/if}
</div>

<style>
	:host {
		display: block;
		color: var(--ink);
		font-family: var(--font);
	}
	.wx {
		display: grid;
		gap: var(--space-4);
		max-width: 1500px;
	}
	.top {
		display: flex;
		flex-wrap: wrap;
		align-items: end;
		justify-content: space-between;
		gap: var(--space-3);
	}
	h1 {
		margin: 0;
		font-size: var(--text-title);
		font-weight: 600;
	}
	.top p {
		margin: 2px 0 0;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.busy {
		vertical-align: bottom;
		display: inline-flex;
		align-items: center;
		gap: 6px;
		color: var(--ink);
	}
	.spin {
		width: 11px;
		height: 11px;
		border-radius: 999px;
		border: 2px solid color-mix(in srgb, var(--ink) 20%, transparent);
		border-top-color: var(--accent);
		animation: wx-spin 0.9s linear infinite;
	}
	@keyframes wx-spin {
		to {
			transform: rotate(360deg);
		}
	}
	.fetch {
		position: absolute;
		z-index: 3;
		inset: 0 0 auto 0;
		height: 3px;
		background: color-mix(in srgb, var(--ink) 12%, transparent);
	}
	.fetch i {
		display: block;
		height: 100%;
		background: var(--accent);
		transition: width 0.4s ease;
	}
	@media (prefers-reduced-motion: reduce) {
		.spin {
			animation: none;
		}
		.fetch i {
			transition: none;
		}
	}
	.hc-notice-text .hc-small {
		display: block;
	}
	.full {
		display: block;
		margin-top: var(--space-2);
		white-space: pre-wrap;
		font-weight: 400;
	}

	/* Now beside the map; under it on a narrow screen. */
	.lead {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: var(--space-4);
		align-items: stretch;
	}
	.now {
		display: grid;
		grid-template-rows: minmax(220px, 1fr) auto auto;
		gap: var(--space-4);
		padding: var(--space-3);
	}
	.scene {
		display: block;
		min-height: 220px;
		border-radius: var(--r-m);
		overflow: hidden;
	}
	.facts,
	.coming {
		padding-inline: var(--space-2);
	}
	.facts {
		display: grid;
		grid-template-columns: repeat(4, minmax(0, 1fr));
		gap: var(--space-2);
		margin: 0;
	}
	.facts dt {
		font-size: var(--text-note);
		color: var(--ink-muted);
	}
	.facts dd {
		margin: 2px 0 0;
		font-family: var(--font-num);
		font-size: var(--text-section);
	}
	.coming {
		margin: 0;
		padding-top: var(--space-3);
		border-top: 1px solid var(--line);
		color: var(--ink-muted);
		font-size: var(--text-small);
	}

	.mapbox {
		display: grid;
		grid-template-rows: auto minmax(0, 1fr) auto auto;
		gap: var(--space-3);
		padding: var(--space-3);
		min-width: 0;
	}
	.maptop,
	.strip,
	.mapfoot {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-2) var(--space-3);
	}
	.maptop,
	.mapfoot {
		justify-content: space-between;
	}
	.stamp {
		font-family: var(--font-num);
	}
	.mapview {
		position: relative;
		min-height: 300px;
		border-radius: var(--r-m);
		overflow: hidden;
		background: color-mix(in srgb, var(--ink) 8%, transparent);
	}
	hc-map,
	.still {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
	}
	.still {
		object-fit: contain;
	}
	/* The place is the middle of every picture. */
	.here {
		position: absolute;
		left: 50%;
		top: 50%;
		display: flex;
		align-items: center;
		gap: var(--space-2);
		transform: translate(-6px, -50%);
		font-size: var(--text-small);
		font-weight: 600;
	}
	.here i {
		width: 12px;
		height: 12px;
		border-radius: 50%;
		background: var(--accent);
		box-shadow: 0 0 0 3px var(--bg);
	}
	.over {
		position: absolute;
		left: var(--space-3);
		right: var(--space-3);
		bottom: var(--space-3);
		margin: 0;
		padding: var(--space-2) var(--space-3);
		border-radius: var(--r-s);
		background: var(--surface);
		border: 1px solid var(--line);
	}
	.scrub {
		flex: 1 1 160px;
		min-width: 0;
		accent-color: var(--accent);
	}
	.ends {
		font-family: var(--font-num);
	}
	.legend {
		display: inline-flex;
		align-items: center;
		gap: 2px;
	}
	.legend span {
		margin: 0 var(--space-1);
	}
	.legend i {
		width: 16px;
		height: 8px;
	}
	.credit {
		text-align: right;
	}

	/* The next 24 hours: a line of temperatures over a row of rain bars. */
	.day24 {
		padding: 0 var(--space-4) var(--space-4);
	}
	.curve {
		position: relative;
		height: 120px;
	}
	.curve svg {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
	}
	.curve .line {
		fill: none;
		stroke: var(--accent);
		stroke-width: 2;
		vector-effect: non-scaling-stroke;
		stroke-linejoin: round;
	}
	.curve .fill {
		fill: color-mix(in srgb, var(--accent) 12%, transparent);
	}
	.tlabel {
		position: absolute;
		transform: translate(-50%, -150%);
		font-family: var(--font-num);
		font-size: var(--text-small);
	}
	.cols {
		display: grid;
		grid-template-columns: repeat(var(--n), minmax(0, 1fr));
		gap: 2px;
	}
	.col {
		display: grid;
		justify-items: center;
		align-content: start;
		gap: var(--space-1);
		min-width: 0;
	}
	.bar {
		display: flex;
		align-items: end;
		width: 100%;
		height: 36px;
		border-radius: 3px; /* style-guard: ok a thin bar's corners */
		background: color-mix(in srgb, var(--ink) 8%, transparent);
	}
	.bar i {
		display: block;
		width: 100%;
		border-radius: 3px; /* style-guard: ok a thin bar's corners */
		background: var(--state-info);
	}
	.hr {
		font-size: var(--text-note);
		color: var(--ink-muted);
		white-space: nowrap;
	}
	.key {
		display: flex;
		align-items: center;
		gap: var(--space-2);
		margin: var(--space-3) 0 0;
	}
	.swatch {
		width: 10px;
		height: 10px;
		border-radius: 2px; /* style-guard: ok a small key square */
		background: var(--state-info);
	}

	/* Seven days beside the tiles; above them on a narrow screen. */
	.pair {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: var(--space-4);
		align-items: start;
	}
	.week {
		list-style: none;
		margin: 0;
		padding: 0 var(--space-4) var(--space-3);
	}
	.week li {
		display: grid;
		grid-template-columns: 48px 24px 40px 36px minmax(40px, 1fr) 36px;
		align-items: center;
		gap: var(--space-2);
		min-height: var(--row);
		border-top: 1px solid var(--line);
	}
	.week li:first-child {
		border-top: 0;
	}
	.dname {
		font-weight: 600;
	}
	.chance {
		font-family: var(--font-num);
		font-size: var(--text-small);
		color: var(--ink-muted);
		text-align: right;
	}
	.chance.some {
		color: var(--state-info-ink);
	}
	.lo,
	.hi {
		font-family: var(--font-num);
		text-align: right;
	}
	.lo {
		color: var(--ink-muted);
	}
	.range {
		position: relative;
		height: 6px;
		border-radius: var(--r-pill);
		background: color-mix(in srgb, var(--ink) 8%, transparent);
	}
	.range i {
		position: absolute;
		top: 0;
		bottom: 0;
		border-radius: var(--r-pill);
		background: linear-gradient(90deg, var(--state-info), var(--accent));
	}

	.tiles {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(220px, 100%), 1fr));
		gap: var(--space-4);
	}
	.tile {
		display: grid;
		align-content: start;
		gap: var(--space-2);
		padding: var(--space-4);
	}
	.tile h2 {
		margin: 0;
	}
	.row {
		display: flex;
		align-items: center;
		gap: var(--space-3);
	}
	.big {
		font-family: var(--font-num);
		font-size: 28px;
		line-height: 1.1;
		white-space: nowrap;
	}
	.row .big {
		font-size: 20px;
	}
	.word {
		margin-left: var(--space-2);
		font-family: var(--font);
		font-size: var(--text-small);
		color: var(--ink-muted);
	}
	.dial {
		flex: none;
		width: 76px;
		height: 76px;
	}
	.dial circle {
		fill: none;
		stroke: var(--line-strong);
		stroke-width: 1.5;
	}
	.dial text {
		fill: var(--ink-muted);
		font-size: 11px;
		text-anchor: middle;
	}
	.dial .arrow {
		fill: var(--accent);
		stroke: var(--accent);
		stroke-width: 3;
		stroke-linecap: round;
		stroke-linejoin: round;
	}
	.scale {
		position: relative;
		display: flex;
		gap: 2px;
		height: 8px;
		margin: var(--space-2) 0;
	}
	.scale i {
		flex: 1;
		border-radius: 2px; /* style-guard: ok a thin bar's corners */
	}
	.scale b {
		position: absolute;
		top: -4px;
		width: 4px;
		height: 16px;
		margin-left: -2px;
		border-radius: 2px; /* style-guard: ok a marker's corners */
		background: var(--ink);
		box-shadow: 0 0 0 2px var(--surface);
	}
	.meter {
		height: 8px;
		margin: var(--space-2) 0;
		border-radius: var(--r-pill);
		background: color-mix(in srgb, var(--ink) 8%, transparent);
		overflow: hidden;
	}
	.meter i {
		display: block;
		height: 100%;
		background: var(--state-info);
	}
	.spark {
		width: 100%;
		height: 44px;
	}
	.spark polyline {
		fill: none;
		stroke: var(--accent);
		stroke-width: 2;
		vector-effect: non-scaling-stroke;
	}
	.arc {
		width: 100%;
		max-height: 90px;
	}
	.arc .sky {
		fill: none;
		stroke: var(--line-strong);
		stroke-width: 1.5;
		stroke-dasharray: 3 3;
	}
	.arc line {
		stroke: var(--line-strong);
		stroke-width: 1;
	}
	.arc .orb {
		fill: var(--accent);
	}
	.ends2 {
		display: flex;
		justify-content: space-between;
		font-family: var(--font-num);
		font-size: var(--text-small);
	}
	.sources {
		margin: 0;
		color: var(--ink-muted);
	}

	/* A phone has room for every sixth hour's name, not every third. */
	@media (max-width: 600px) {
		.tlabel.tight,
		.col.tight .hr,
		.col.tight .ico {
			display: none;
		}
	}
	@media (min-width: 901px) {
		.lead {
			grid-template-columns: minmax(260px, 340px) minmax(0, 1fr);
		}
		.pair:not(.solo) {
			grid-template-columns: minmax(280px, 420px) minmax(0, 1fr);
		}
		.mapview {
			min-height: 380px;
		}
	}
</style>
