<svelte:options customElement={{ tag: 'hc-weather-page', props: { host: { type: 'Object' } } }} />

<!-- hc-weather's Overview, inside the app's plugin frame (which has the
     title, the state and the tabs): for each place, any warnings in force,
     the weather now drawn large and the next 24 hours as bars. The places
     themselves (how fresh each reading is, where it comes from, Details)
     are on the Devices tab (Devices.svelte); reading everything again is
     here, under Upkeep. -->
<script>
	/** @type {{ host: import('../../../../sdk/ui/index.js').Host }} */
	import { ICONS, SCENES, sceneOf } from './lib/sky.js';
	import { adopt, degText, failingAt, readPlaces, skyName as sky } from './lib/places.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	// The person's units (app 0.1.21 and later); without them, homeCore's own.
	let chosen = $state(undefined);
	$effect(() => hc?.units?.subscribe((u) => (chosen = u)));
	function show(v, unit) {
		void chosen;
		if (typeof v !== 'number' || !Number.isFinite(v)) return '';
		return hc?.units ? hc.units.show(v, unit).text : `${Math.round(v * 10) / 10}${unit === '°C' ? '°C' : ` ${unit}`}`;
	}

	// A temperature in whole degrees, as the app's Weather card shows it: "56°F".
	function deg(v) {
		void chosen;
		return degText(hc, v);
	}
	// The same, short, for a bar's label: "56°".
	function short(v) {
		void chosen;
		if (typeof v !== 'number' || !Number.isFinite(v)) return '';
		return `${Math.round(hc?.units ? hc.units.show(v, '°C').value : v)}°`;
	}

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state([]);
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list ?? [])));

	let places = $state(null);
	let trouble = $state('');
	async function load() {
		const r = await readPlaces(hc);
		if (r.ok) {
			places = r.places;
			trouble = '';
		} else trouble = r.error;
	}
	$effect(() => {
		if (!hc) return;
		void load();
		const t = setInterval(load, 30_000);
		return () => clearInterval(t);
	});

	let now = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 10_000);
		return () => clearInterval(t);
	});
	const deviceOf = (p) => devices.find((d) => d.device_id === p.device_id);
	// The sky's outline, from the table the animated card uses.
	function iconOf(a) {
		const k = sceneOf(a?.condition);
		if (a?.is_day === false && (k === 'clear' || k === 'partly')) return ICONS.moon;
		return ICONS[SCENES[k].icon];
	}
	// Rain and snow draw in the info color, everything else in plain ink.
	const wet = (a) => ['rain', 'snow', 'storm'].includes(sceneOf(a?.condition));
	const warningsAt = (p) => alerts.filter((a) => a.device_id === p.device_id);

	// "3 PM", "Sun 3 PM": a time in the viewer's clock, with the day when it isn't today.
	function when(iso) {
		const t = new Date(iso ?? '');
		if (!Number.isFinite(t.getTime())) return '';
		const today = new Date(now).toDateString() === t.toDateString();
		return t.toLocaleString(undefined, {
			weekday: today ? undefined : 'short',
			hour: 'numeric',
			minute: t.getMinutes() ? '2-digit' : undefined
		});
	}
	// Under a bar there is room for the hour only: "3 PM".
	function hourOf(iso) {
		const t = new Date(iso ?? '');
		return Number.isFinite(t.getTime()) ? t.toLocaleString(undefined, { hour: 'numeric' }) : '';
	}
	const LEVEL = ['', 'Advisory', 'Watch', 'Warning'];

	// What's coming: rain soon, tonight's low, tomorrow.
	function coming(a) {
		const out = [];
		if (typeof a.rain_starts_in_min === 'number')
			out.push(a.rain_starts_in_min === 0 ? 'Rain starting now' : `Rain in about ${a.rain_starts_in_min} min`);
		if (typeof a.tonight_low === 'number')
			out.push(`${a.freeze_tonight ? 'Freezing tonight' : 'Tonight'}, low ${deg(a.tonight_low)}`);
		if (typeof a.tomorrow_high === 'number')
			out.push(`Tomorrow ${deg(a.tomorrow_high)} / ${deg(a.tomorrow_low)}`);
		if (typeof a.snow_today_mm === 'number' && a.snow_today_mm > 0) out.push(`Snow today ${show(a.snow_today_mm, 'mm')}`);
		return out;
	}

	// Every third hour of the next 24, each with its bar: how tall (against
	// the coldest and warmest of the eight) and whether it is freezing.
	function hoursOf(a) {
		const all = (Array.isArray(a.forecast_hourly) ? a.forecast_hourly.filter((_, i) => i % 3 === 0) : []).slice(0, 8);
		const temps = all.map((h) => h.temperature).filter((t) => typeof t === 'number' && Number.isFinite(t));
		const lo = Math.min(...temps);
		const span = Math.max(1, Math.max(...temps) - lo);
		return all.map((h) => {
			const t = typeof h.temperature === 'number' && Number.isFinite(h.temperature) ? h.temperature : undefined;
			return {
				time: h.time,
				temp: short(t),
				tall: t === undefined ? 0 : Math.round(20 + ((t - lo) / span) * 80),
				cold: t !== undefined && t <= 0,
				rain: h.precipitation_probability ?? 0
			};
		});
	}

	// A warning's text, opened by "Read it".
	let open = $state({});

	// The figures the page opens with. One with `show` opens the Devices tab:
	// '' for all of it, or narrowed to that chip.
	const list = (names) => names.filter(Boolean).join(', ');
	const stats = $derived.by(() => {
		const all = places ?? [];
		if (!all.length) return [];
		const away = all.filter((p) => deviceOf(p)?.available === false);
		const warned = all.filter((p) => p.warnings?.length);
		const failing = all.filter((p) => failingAt(p) > 0);
		const n = warned.reduce((sum, p) => sum + p.warnings.length, 0);
		return [
			{
				label: 'Places',
				value: all.length,
				detail: away.length ? `${list(away.map((p) => p.name))} not answering` : list(all.map((p) => p.name)),
				bad: away.length > 0,
				show: away.length ? 'offline' : ''
			},
			{
				label: 'Warnings in force',
				value: n,
				detail: n ? list(warned.flatMap((p) => p.warnings.map((x) => x.event))) : 'None',
				show: n ? 'warned' : undefined
			},
			{
				label: 'Readings',
				value: failing.length ? "Can't all be read" : 'Up to date',
				detail: failing.length
					? all.length > 1
						? `${list(failing.map((p) => p.name))}: what is shown may be old`
						: 'What is shown here may be old'
					: 'Every place could be read',
				bad: failing.length > 0,
				show: failing.length ? 'failing' : undefined
			}
		];
	});

	// Read every place again now, rather than on its next turn.
	let busy = $state(false);
	let error = $state('');
	async function refresh() {
		busy = true;
		error = '';
		const r = await hc.action('refresh', {});
		if (!r.ok) error = `Couldn't refresh: ${r.error || 'the plugin gave no reason'}`;
		else if (r.data?.status === 'error') error = `Couldn't refresh: ${r.data.error || 'the plugin gave no reason'}`;
		setTimeout(() => {
			busy = false;
			void load();
		}, 3000);
	}
	const may = $derived(hc?.me?.can?.('devices:write') ?? hc?.me?.isAdmin ?? false);
	const toDevices = (chip) =>
		hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices${chip ? `&show=${chip}` : ''}`);
</script>

<div class="page">
	{#if stats.length}
		<section class="hc-stats" aria-label="Weather at a glance">
			{#each stats as t (t.label)}
				{#snippet figure()}
					<span class="hc-eyebrow">{t.label}</span>
					<span class="hc-stat-value">{t.value}</span>
					<span class="hc-small">{t.detail}</span>
				{/snippet}
				{#if t.show !== undefined}
					<button type="button" class="hc-stat" class:bad={t.bad} onclick={() => toDevices(t.show)}>{@render figure()}</button>
				{:else}
					<div class="hc-stat" class:bad={t.bad}>{@render figure()}</div>
				{/if}
			{/each}
		</section>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if trouble}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text">The plugin didn't answer "status": {trouble}<span class="hc-small">Trying again every 30 seconds.</span></span>
		</div>
	{/if}
	{#if places === null}
		{#if !trouble}<p class="hc-small" role="status">Asking the plugin</p>{/if}
	{:else if places.length === 0}
		<section class="hc-panel">
			<div class="hc-empty">
				<strong>No places yet</strong>
				<span
					>With no places in its settings, the plugin reports the weather at the house, where homeCore's location says it is. If
					nothing shows here, homeCore didn't say: add a place in Settings.</span
				>
			</div>
		</section>
	{/if}

	{#each places ?? [] as p (p.id)}
		{@const d = deviceOf(p)}
		{@const a = d?.attributes ?? {}}
		{@const w = warningsAt(p)}
		{@const hours = hoursOf(a)}
		<section class="place" aria-label={p.name}>
			{#if places.length > 1}
				<div class="hc-toolbar">
					<h2 class="hc-section-title">{p.name}</h2>
					<span class="hc-state" class:good={!failingAt(p)} class:bad={failingAt(p) > 0}>{failingAt(p) ? 'Not all of it can be read' : 'Up to date'}</span>
				</div>
			{/if}

			{#if p.warnings?.length}
				{#each p.warnings as x (x.id)}
					<div class="hc-notice" class:bad={x.level === 3}>
						<svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"
							><path d="M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0zM12 9v4M12 17h.01" /></svg
						>
						<span class="hc-notice-text"
							>{x.event}<span class="hc-small"
								>{LEVEL[x.level] ?? 'Notice'} from {p.warnings_from}{#if x.until}{' · until '}{when(x.until)}{/if}{#if x.since && Date.parse(x.since) > now}{' · from '}{when(x.since)}{/if}</span
							></span
						>
						{#if x.description || x.instruction}
							<button class="hc-btn small" aria-expanded={!!open[x.id]} onclick={() => (open[x.id] = !open[x.id])}>{open[x.id] ? 'Close' : 'Read it'}</button>
						{/if}
						{#if open[x.id]}
							<div class="full">
								{#if x.description}<p class="text">{x.description}</p>{/if}
								{#if x.instruction}<p class="text do">{x.instruction}</p>{/if}
							</div>
						{/if}
					</div>
				{/each}
			{:else}
				{#each w as x (x.id ?? x.reason)}
					<div class="hc-notice" class:bad={x.severity === 'error'}><span class="hc-notice-text">{x.reason ?? x.message}</span></div>
				{/each}
			{/if}

			<div class="row">
				<div class="hc-panel now">
					<svg class="pic" class:wet={wet(a)} viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"
						><path d={iconOf(a)} /></svg
					>
					<div class="read">
						{#if deg(a.temperature)}
							<div class="big"><span class="temp">{deg(a.temperature)}</span><span class="sky">{sky(d)}</span></div>
							{#if typeof a.today_high === 'number'}<div class="hc-small">High {deg(a.today_high)} · low {deg(a.today_low)}</div>{/if}
							{#if coming(a).length}<p class="coming">{coming(a).join('. ')}.</p>{/if}
						{:else}
							<div class="sky">No reading yet</div>
							<div class="hc-small">The weather shows here once the plugin has read it.</div>
						{/if}
					</div>
				</div>
				{#if hours.length}
					<div class="hc-panel next">
						<div class="hc-panel-head">
							<h3>Next 24 hours</h3>
							<span class="hc-small">Bar: temperature · below it: chance of rain or snow</span>
						</div>
						<div class="hours" role="list" aria-label="The next 24 hours">
							{#each hours as h (h.time)}
								<div class="hour" role="listitem">
									<span class="t">{h.temp}</span>
									<span class="track"><span class="bar" class:cold={h.cold} style:height="{h.tall}%"></span></span>
									<span class="rain" class:none={h.rain < 20}>{h.rain}%</span>
									<span class="hc-small at">{hourOf(h.time)}</span>
								</div>
							{/each}
						</div>
					</div>
				{/if}
			</div>

		</section>
	{/each}
	{#if may && places?.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Upkeep</h2>
				<span class="hc-small">Things you rarely need</span>
			</div>
			<ul class="hc-list">
				<li class="hc-item">
					<span class="hc-item-body"
						>Read the weather again<span class="hc-small">Reads every place's weather and warnings now, rather than on their next turn.</span></span
					>
					<button class="hc-btn small" disabled={busy} onclick={refresh}>{busy ? 'Refreshing' : 'Refresh now'}</button>
				</li>
			</ul>
		</section>
	{/if}
	<!-- The data's license asks for its name wherever the data is shown. -->
	<p class="hc-small credit">
		Weather data by <a href="https://open-meteo.com/" target="_blank" rel="noreferrer">Open-Meteo.com</a>
		(<a href="https://creativecommons.org/licenses/by/4.0/" target="_blank" rel="noreferrer">CC BY 4.0</a>).
	</p>
</div>

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-weather-devices host={hc}></hc-weather-devices>{/if}

<style>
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
	.hc-item-body > .hc-small {
		display: block;
	}
	.credit {
		margin: 0;
	}
	.credit a {
		color: inherit;
	}
	.page,
	.place {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.place + .place {
		margin-top: var(--space-4);
	}
	.hc-toolbar h2 {
		margin: 0;
	}
	.row {
		display: flex;
		flex-wrap: wrap;
		align-items: stretch;
		gap: var(--space-4);
	}
	.now {
		flex: 2 1 320px;
		display: flex;
		align-items: center;
		gap: var(--space-6);
		padding: var(--space-6);
	}
	.next {
		flex: 3 1 420px;
	}
	.pic {
		flex: none;
		width: 96px;
		height: 96px;
		color: var(--ink-2);
	}
	.pic.wet {
		color: var(--state-info-ink);
	}
	.read {
		min-width: 0;
	}
	.big {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 0 var(--space-3);
	}
	.temp {
		/* style-guard: ok a display numeral */
		font-size: 60px;
		line-height: 64px;
		font-weight: 700;
	}
	.sky {
		font-size: 20px;
		line-height: 28px;
		font-weight: 600;
	}
	.coming {
		margin: var(--space-2) 0 0;
		font-size: var(--text-body);
		line-height: 21px;
		color: var(--ink-2);
	}
	.hours {
		display: grid;
		grid-template-columns: repeat(8, minmax(0, 1fr));
		gap: var(--space-2);
		padding: var(--space-4);
	}
	.hour {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 6px;
		min-width: 0;
		text-align: center;
	}
	.hour .t {
		font-size: var(--text-small);
		font-weight: 600;
		font-variant-numeric: tabular-nums;
	}
	.track {
		display: flex;
		align-items: flex-end;
		height: 90px;
	}
	.bar {
		display: block;
		width: 28px;
		max-width: 100%;
		border-radius: var(--r-s);
		background: var(--ink-3);
	}
	.bar.cold {
		background: var(--state-info);
	}
	.rain {
		font-size: var(--text-label);
		font-variant-numeric: tabular-nums;
		color: var(--state-info-ink);
	}
	.rain.none {
		color: var(--ink-muted);
	}
	.hour .hc-small {
		white-space: nowrap;
	}
	.hc-notice-text .hc-small {
		display: block;
		font-weight: 400;
	}
	.full {
		flex: 1 1 100%;
		min-width: 0;
	}
	.text {
		white-space: pre-line;
		margin: var(--space-2) 0 0;
		font-size: var(--text-small);
		line-height: 19px;
		font-weight: 400;
	}
	.do {
		font-weight: 600;
	}
	.hc-state {
		white-space: normal;
	}
	/* A phone: the picture above the reading, narrower bars. */
	@media (max-width: 640px) {
		.now {
			padding: var(--space-4);
			gap: var(--space-4);
		}
		.pic {
			width: 64px;
			height: 64px;
		}
		.temp {
			/* style-guard: ok a display numeral */
			font-size: 44px;
			line-height: 48px;
		}
		.hours {
			gap: var(--space-1);
			padding: var(--space-3) var(--space-2);
		}
		.track {
			height: 64px;
		}
		.bar {
			width: 18px;
		}
		.rain,
		.hour .hc-small {
			font-size: 11px;
		}
	}
</style>
