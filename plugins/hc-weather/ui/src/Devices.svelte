<svelte:options customElement={{ tag: 'hc-weather-devices', props: { host: { type: 'Object' } } }} />

<!-- hc-weather's places, on its page's Devices tab. Each place is one
     `weather` device: its name, what it says now in one line, how fresh each
     of its four readings is (or why one can't be read), where the data comes
     from, Details, and Refresh now for all of them. The weather itself, drawn
     large, is on Overview (Page.svelte). -->
<script>
	import { untrack } from 'svelte';
	import { adopt, agoText, degText, failingAt, readPlaces, skyName, SOURCES } from './lib/places.js';

	/** @type {{ host: import('../../../../sdk/ui/index.js').Host }} */
	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	// The person's units: redraw when they change them.
	let chosen = $state(undefined);
	$effect(() => hc?.units?.subscribe?.((u) => (chosen = u)));
	const deg = (v) => (void chosen, degText(hc, v));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);

	let places = $state(null);
	let trouble = $state('');
	async function load() {
		const r = await readPlaces(hc);
		if (r.ok) {
			places = r.places;
			trouble = '';
		} else trouble = r.error;
	}
	let now = $state(Date.now());
	$effect(() => {
		if (!hc) return;
		void load();
		const t = setInterval(load, 30_000);
		const c = setInterval(() => (now = Date.now()), 10_000);
		return () => {
			clearInterval(t);
			clearInterval(c);
		};
	});

	// One row per place: the ones the plugin lists, each with its device, then
	// any weather device homeCore holds that the plugin doesn't name (its
	// place was taken out of Settings, or the plugin hasn't answered).
	const all = $derived.by(() => {
		const listed = (places ?? []).map((p) => ({ p, d: devices.find((d) => d.device_id === p.device_id) }));
		const seen = new Set(listed.map((r) => r.p.device_id));
		const rest = devices.filter((d) => !seen.has(d.device_id)).map((d) => ({ p: null, d }));
		return [...listed, ...rest];
	});
	const idOf = (r) => r.p?.device_id ?? r.d?.device_id ?? r.p?.id;
	const nameOf = (r) => (r.d ? label(r.d) : (r.p?.name ?? ''));
	const offline = (r) => r.d?.available === false;
	const warned = (r) => (r.p?.warnings?.length ?? 0) > 0;
	// What it says now, in one line: "56°F, Partly cloudy · High 60°F, low 41°F".
	function nowLine(r) {
		const a = r.d?.attributes ?? {};
		const t = deg(a.temperature);
		if (!t) return 'No reading yet';
		const out = [[t, skyName(r.d)].filter(Boolean).join(', ')];
		if (typeof a.today_high === 'number') out.push(`High ${deg(a.today_high)}, low ${deg(a.today_low)}`);
		const n = r.p?.warnings?.length ?? 0;
		if (n) out.push(n === 1 ? '1 warning in force' : `${n} warnings in force`);
		return out.join(' · ');
	}
	// When any of its readings last came.
	function heardAt(r) {
		const times = [...Object.values(r.p?.updated ?? {}), r.d?.last_seen].map((t) => Date.parse(t ?? '')).filter(Number.isFinite);
		return times.length ? Math.max(...times) : undefined;
	}
	/** Its state as a tone and words. */
	function stateOf(r) {
		if (offline(r)) return ['bad', 'Not answering'];
		if (!r.p) return ['off', places === null ? 'Asking the plugin' : 'Not in Settings'];
		return failingAt(r.p) ? ['bad', 'Not all of it can be read'] : ['good', 'Up to date'];
	}

	let busy = $state(false);
	let error = $state('');
	async function refresh() {
		busy = true;
		error = '';
		const r = await hc.action('refresh', {});
		if (!r.ok) error = `Couldn't refresh: ${r.error || 'the plugin gave no reason'}`;
		setTimeout(() => {
			busy = false;
			void load();
		}, 3000);
	}
	const may = $derived(hc?.me?.can?.('devices:write') ?? hc?.me?.isAdmin ?? false);
	const settings = () => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=settings`);

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	$effect(() => {
		if (!tools) return;
		tools.chips = [
			{ id: 'warned', label: 'Warnings in force' },
			{ id: 'failing', label: "Can't be read", bad: true },
			{ id: 'offline', label: 'Not answering', bad: true }
		];
		tools.sorts = [
			{ id: 'trouble', label: 'Trouble first' },
			{ id: 'name', label: 'Name' },
			{ id: 'room', label: 'Room' },
			{ id: 'heard', label: 'Last heard' },
			{ id: 'temp', label: 'Temperature' }
		];
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	// Not answering, then readings that fail, then warnings in force, then the rest.
	const rank = (r) => (offline(r) ? 0 : failingAt(r.p) ? 1 : warned(r) ? 2 : 3);
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, as the plugin gives it.
		if (typeof tools?.view !== 'function') return all;
		return tools.view(all, {
			text: (r) => [nameOf(r), r.p?.name, r.d?.room, 'Weather', 'Place', r.d?.model, skyName(r.d), r.p?.country, r.p?.warnings_from, ...(r.p?.warnings ?? []).map((w) => w.event)],
			chips: { warned, failing: (r) => failingAt(r.p) > 0, offline },
			sorts: {
				trouble: rank,
				name: nameOf,
				room: (r) => r.d?.room,
				heard: (r) => (heardAt(r) === undefined ? undefined : -heardAt(r)),
				temp: (r) => (typeof r.d?.attributes?.temperature === 'number' ? r.d.attributes.temperature : undefined)
			},
			name: nameOf
		}).rows;
	});
</script>

<div class="page">
	{#if trouble}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text"
				>The plugin didn't answer "status": {trouble}<span class="hc-small"
					>So how fresh each reading is isn't shown. Trying again every 30 seconds.</span
				></span
			>
		</div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}

	{#if all.length}
		<hc-list-tools bind:this={tools} placeholder="Find a place" onchange={() => chose++}>
			{#if may}<button class="hc-btn" disabled={busy} onclick={refresh}>{busy ? 'Refreshing' : 'Refresh now'}</button>{/if}
		</hc-list-tools>

		{#each rows as r (idOf(r))}
			{@const p = r.p}
			{@const [tone, words] = stateOf(r)}
			<section class="hc-panel" aria-label={nameOf(r)}>
				<div class="hc-panel-head">
					<div class="who">
						<h2>{nameOf(r)}</h2>
						<span class="hc-small">{[r.d?.room, nowLine(r)].filter(Boolean).join(' · ')}</span>
					</div>
					<span class="hc-state tag {tone}">{words}</span>
				</div>
				{#if p}
					<div class="cols">
						<div>
							<h3 class="hc-eyebrow">How fresh it is</h3>
							<div class="hc-list">
								{#each SOURCES as [k, what] (k)}
									<div class="hc-item">
										<span class="hc-item-body">{what}</span>
										{#if p.failing?.[k]}
											<span class="hc-state bad">Can't read it: {p.failing[k]}</span>
										{:else}
											<span class="hc-small">{agoText(p.updated?.[k], now)}</span>
										{/if}
									</div>
								{/each}
							</div>
						</div>
						<div>
							<h3 class="hc-eyebrow">Where it comes from</h3>
							<dl class="hc-kv">
								<dt>Place</dt>
								<dd>{p.name} <span class="hc-small">{p.latitude.toFixed(3)}, {p.longitude.toFixed(3)}</span></dd>
								<dt>Warnings from</dt>
								<dd>{p.warnings_from}</dd>
							</dl>
						</div>
					</div>
				{/if}
				{#if r.d}
					<div class="foot">
						<button class="hc-btn small" onclick={() => hc.ui.openDevice(r.d.device_id)}>Details</button>
					</div>
				{/if}
			</section>
		{/each}

		<p class="hc-small credit">
			Weather data by <a href="https://open-meteo.com/" target="_blank" rel="noreferrer">Open-Meteo.com</a>
			(<a href="https://creativecommons.org/licenses/by/4.0/" target="_blank" rel="noreferrer">CC BY 4.0</a>). Warnings from the US
			National Weather Service and
			<a href="https://meteoalarm.org/" target="_blank" rel="noreferrer">MeteoAlarm</a>.
		</p>
	{:else if places !== null}
		<section class="hc-panel">
			<div class="hc-empty">
				<strong>No places yet</strong>
				<span>A place is added in Settings. With none there, the plugin uses the house, where homeCore's location says it is.</span>
				<button class="hc-btn" onclick={settings}>Open Settings</button>
			</div>
		</section>
	{:else if !trouble}
		<p class="hc-small" role="status">Asking the plugin</p>
	{/if}
</div>

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-panel {
		overflow: hidden;
	}
	.hc-notice-text .hc-small {
		display: block;
	}
	.who {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		flex: 1;
		min-width: 0;
	}
	.who .hc-small {
		overflow-wrap: anywhere;
	}
	.cols {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 320px), 1fr));
		gap: 0 var(--space-4);
	}
	.cols h3 {
		margin: 0;
		padding: var(--space-3) var(--space-4) 0;
	}
	.hc-state {
		white-space: normal;
	}
	.foot {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		padding: var(--space-3) var(--space-4);
		border-top: 1px solid var(--line);
	}
	.credit {
		margin: 0;
	}
	.credit a {
		color: inherit;
	}
</style>
