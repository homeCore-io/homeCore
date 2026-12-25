<svelte:options customElement={{ tag: 'hc-yolink-page', props: { host: { type: 'Object' } } }} />

<!-- YoLink's plugin page, inside the app's frame: figures at a glance
     (devices reporting, the hub and its live feed, the water, batteries,
     doors); what needs a look; every device in one table, filtered by kind,
     with what it says now, its battery, its signal and when it was last
     heard; the hub; and the rarely needed. -->
<script>
	import { untrack } from 'svelte';
	import {
		adopt,
		ago,
		batteries,
		batteryLow,
		BATTERY_WORDS,
		day,
		failed,
		isDoor,
		isLeak,
		isLock,
		isRelay,
		isTemp,
		isVibration,
		leakAutomations,
		leakLine,
		listWords,
		lockState,
		num,
		lockSubline,
		quarters,
		quietAfter,
		reporting,
		settingsHref,
		statusOf,
		switchWords,
		temp,
		water
	} from './lib/yolink.js';
	import { readRules, rulesFor, tellsWords } from './lib/tell.js';

	let { host: hc } = $props();
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const byName = (a, b) => label(a).localeCompare(label(b));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	// Units: redraw when the person changes them.
	let unitsTick = $state(0);
	$effect(() => hc?.units?.subscribe?.(() => unitsTick++));

	let status = $state(null);
	let statusError = $state('');
	let tick = $state(Date.now());
	// A failed read is said; the page used to sit on "Asking the hub…".
	async function readStatus() {
		const r = await hc.query('status');
		statusError = failed(r);
		if (!statusError) status = r.data;
	}
	$effect(() => {
		if (!hc) return;
		void readStatus();
		const t = setInterval(() => {
			tick = Date.now();
			void readStatus();
		}, 15000);
		return () => clearInterval(t);
	});

	// The house's alert rules and automations, where this person may read them.
	let rules = $state([]);
	let automations = $state([]);
	let houseError = $state('');
	async function readHouse() {
		const read = await readRules(hc);
		rules = read.rules;
		const problems = read.error && read.error !== 'forbidden' ? [`the alert rules (${read.error})`] : [];
		try {
			const r = await hc.fetch('/automations');
			if (!r.ok && r.status !== 403) throw new Error(`HTTP ${r.status}`);
			const body = r.ok ? await r.json() : [];
			automations = Array.isArray(body) ? body : (body.rules ?? []);
		} catch (e) {
			automations = [];
			problems.push(`the automations (${e?.message || 'it failed'})`);
		}
		houseError = problems.length ? `Couldn’t read ${listWords(problems)}, so what homeCore does about these isn’t shown.` : '';
	}
	$effect(() => {
		if (hc) void readHouse();
	});

	// When each vibration sensor last shook: read once each, and again only
	// for the one that changes. Any one shaking used to read every sensor's
	// history again.
	let shook = $state({});
	const shakeKey = $derived(devices.filter(isVibration).map((d) => `${d.device_id}:${d.attributes.vibration}`).join(','));
	const shakeRead = new Map();
	$effect(() => {
		if (!hc || !shakeKey) return;
		const changed = untrack(() => devices.filter(isVibration)).filter((d) => {
			const v = d.attributes.vibration;
			if (shakeRead.has(d.device_id) && shakeRead.get(d.device_id) === v) return false;
			shakeRead.set(d.device_id, v);
			return true;
		});
		for (const d of changed) {
			void hc.devices.history(d.device_id, 'vibration', { limit: 500 }).then((r) => {
				if (!r.ok) {
					// Read again at its next change.
					shakeRead.delete(d.device_id);
					return;
				}
				const last = [...r.data].reverse().find((p) => p.value === true);
				shook = { ...shook, [d.device_id]: last?.at ?? null };
			});
		}
	});

	const all = $derived(devices);
	const quietOnes = $derived(all.filter((d) => !reporting(d)).sort(byName));
	const lows = $derived(all.filter((d) => batteryLow(d, alerts)).sort(byName));
	const w = $derived(water(all, tick));
	const leaks = $derived([...w.leaks].sort(byName));
	const valveAutos = $derived(leakAutomations(automations, w.leaks.map((d) => d.device_id)));
	const probeFirst = (d) => (num(d.attributes.humidity) === undefined ? -1 : 0);
	const temps = $derived(all.filter(isTemp).sort((a, b) => probeFirst(a) - probeFirst(b) || byName(a, b)));
	const doors = $derived(all.filter(isDoor).sort((a, b) => (b.attributes.open === true) - (a.attributes.open === true) || byName(a, b)));
	const opened = $derived(doors.filter((d) => d.attributes.open === true).length);
	const locks = $derived(all.filter(isLock).sort(byName));
	const others = $derived([...all.filter(isRelay), ...all.filter(isVibration)].sort(byName));
	const batts = $derived(batteries(all));
	const full = $derived(all.filter((d) => quarters(d) === 4).length);

	const reportingCount = $derived(all.filter(reporting).length);
	const allReporting = $derived(all.length > 0 && reportingCount === all.length);
	const feedUp = $derived(!!status?.feed?.connected);

	let busy = $state(false);
	let error = $state('');
	let said = $state('');
	async function checkAll() {
		error = '';
		busy = true;
		const r = await hc.action('poll_now');
		busy = false;
		error = failed(r);
		if (!error) said = r.data?.already ? 'Already checking, a few seconds per device.' : 'Checking every device, a few seconds apart.';
		later(() => (said = ''), 8000);
		later(readStatus, 5000);
	}
	// Timers cleared when the page goes.
	const timers = new Set();
	$effect(() => () => timers.forEach(clearTimeout));
	function later(fn, ms) {
		const t = setTimeout(() => {
			timers.delete(t);
			fn();
		}, ms);
		timers.add(t);
	}

	function otherWords(d) {
		if (isVibration(d)) {
			const at = shook[d.device_id];
			const now = d.attributes.vibration === true ? 'Shaking' : 'Quiet';
			return at ? `${now} · last shook ${day(at, tick)}` : now;
		}
		return switchWords(d);
	}
	const open = (d) => hc.ui.openDevice(d.device_id);

	// ---- one row per device, and the filters over them ----
	const kindWords = (d) =>
		isLeak(d) ? 'Leak sensor' : isTemp(d) ? 'Temperature sensor' : isDoor(d) ? 'Door sensor' : isLock(d) ? 'Lock' : isVibration(d) ? 'Vibration sensor' : isRelay(d) ? 'Switch' : 'Device';
	/** What it says now: a tone for the dot ('' = plain words) and the words. */
	function nowState(d) {
		if (!reporting(d)) return ['bad', 'Not reporting'];
		const a = d.attributes;
		if (isLeak(d)) return a.water_detected === true ? ['bad', 'Wet'] : ['good', 'Dry'];
		if (isTemp(d)) {
			const h = num(a.humidity);
			return ['', [temp(hc, a.temperature), h !== undefined ? `${Math.round(h)}%` : ''].filter(Boolean).join(' · ')];
		}
		if (isDoor(d)) return a.open === true ? ['on', 'Open'] : ['off', 'Closed'];
		if (isLock(d)) return a.locked === true ? ['good', 'Locked'] : a.locked === false ? ['on', 'Unlocked'] : ['off', 'Not sure'];
		const w = otherWords(d);
		return [a.on === true || a.vibration === true ? 'on' : 'off', w];
	}
	/** The small line under the name: its kind, and what homeCore does about it. */
	function subLine(d) {
		void unitsTick;
		if (isTemp(d)) {
			const tells = tellsWords(hc, rulesFor(rules, d.device_id));
			return tells ? `Temperature sensor · tells you when ${tells}` : 'Temperature sensor';
		}
		if (isLock(d)) return ['Lock', lockSubline(d, alerts)].filter(Boolean).join(' · ');
		return kindWords(d);
	}
	const SIG = { good: ['good', 'Good'], fair: ['off', 'Fair'], poor: ['bad', 'Poor'] };
	const signalOf = (d) => SIG[statusOf(status, d.device_id)?.signal] ?? null;
	const heard = (d) => (d.attributes.last_seen ? ago(d.attributes.last_seen, tick) : 'Not yet');
	const order = (d) => (!reporting(d) ? 0 : d.attributes.water_detected === true ? 1 : batteryLow(d, alerts) ? 2 : 3);
	const sorted = (list) => [...list].sort((a, b) => order(a) - order(b) || byName(a, b));

	const filters = $derived(
		[
			{ id: 'all', name: 'All', rows: sorted(all) },
			{ id: 'water', name: 'Water', rows: leaks },
			{ id: 'temps', name: 'Temperatures', rows: temps },
			{ id: 'doors', name: 'Doors', rows: doors },
			{ id: 'locks', name: 'Locks', rows: locks },
			{ id: 'others', name: 'Switches and other', rows: others },
			{ id: 'quiet', name: 'Not reporting', rows: quietOnes, bad: true },
			{ id: 'low', name: 'Low battery', rows: lows, bad: true }
		].filter((f) => f.id === 'all' || f.rows.length)
	);
	let picked = $state('all');
	const filter = $derived(filters.find((f) => f.id === picked) ?? filters[0]);

	const hubWords = $derived(
		!status ? '' : !status.configured ? 'Not set up' : status.mode === 'cloud' ? 'YoLink cloud' : `Local hub${status.hub?.model ? ` ${String(status.hub.model).replace(/-.*$/, '')}` : ''}`
	);
	const stats = $derived(
		[
			{
				label: 'Devices',
				value: String(all.length),
				detail: !all.length ? 'None yet' : allReporting ? 'All reporting' : `${all.length - reportingCount} not reporting`,
				bad: quietOnes.length > 0
			},
			{
				label: 'Hub',
				value: status ? hubWords : statusError ? 'No answer' : 'Asking',
				detail: !status?.configured
					? ''
					: feedUp
						? `Live events${status.last_event_at ? ` · last ${ago(status.last_event_at, tick)}` : ''}`
						: 'Live events are down, reconnecting',
				bad: !!statusError || (!!status?.configured && !feedUp)
			},
			leaks.length && {
				label: 'Water',
				value: w.wet.length ? `${w.wet.length} wet` : w.quiet.length ? `${w.total - w.quiet.length} dry` : 'All dry',
				detail: w.wet.length
					? listWords(w.wet.map(label))
					: `${w.total} leak sensor${w.total === 1 ? '' : 's'}${w.quiet.length ? ` · ${w.quiet.length} not reporting` : ''}`,
				bad: w.wet.length > 0 || w.quiet.length > 0
			},
			doors.length && { label: 'Doors', value: opened ? `${opened} open` : 'All closed', detail: `${doors.length} door sensor${doors.length === 1 ? '' : 's'}`, bad: false },
			batts.length + full > 0 && {
				label: 'Batteries',
				value: lows.length ? `${lows.length} low` : 'Good',
				detail: batts.length ? `${batts.length} below full · ${full} full` : 'All full',
				bad: lows.length > 0
			}
		].filter(Boolean)
	);
	const facts = $derived(
		!status?.configured
			? []
			: [
					['Connection', hubWords],
					['Hub', status.hub?.name ?? ''],
					['Address', status.mode === 'cloud' ? '' : (status.hub?.address ?? ''), true],
					['Live events', feedUp ? `Connected${status.feed?.since ? ` since ${ago(status.feed.since, tick)}` : ''}` : `Down${status.feed?.last_error ? `: ${status.feed.last_error}` : ''}`],
					['Last event', status.last_event_at ? ago(status.last_event_at, tick) : ''],
					['Every device checked', status.last_poll_at ? ago(status.last_poll_at, tick) : ''],
					['Quiet after', quietAfter(status) ? `${quietAfter(status)} with nothing` : '']
				].filter(([, v]) => v !== '' && v !== null && v !== undefined)
	);
</script>

<div class="page">
	<section class="hc-stats" aria-label="YoLink at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
			</div>
		{/each}
	</section>

	{#if statusError}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">The plugin didn’t answer “status”: {statusError}<span class="hc-small">Trying again every 15 seconds.</span></span></div>
	{/if}
	{#if houseError}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{houseError}</span></div>{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if status && !status.configured}
		<div class="hc-notice">
			<span class="hc-notice-text">YoLink isn’t set up yet<span class="hc-small">It needs the hub’s address or your YoLink account before any device shows here.</span></span>
			{#if admin}<button class="hc-btn small" onclick={() => hc.ui.navigate(settingsHref(hc))}>Open Settings</button>{/if}
		</div>
	{/if}
	{#if status && !feedUp && status.configured}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>The hub’s live events are down<span class="hc-small"
					>Devices aren’t updating until it reconnects. It tries every few seconds, then checks every device to catch up.{status.feed?.last_error ? ` (${status.feed.last_error})` : ''}</span
				></span
			>
		</div>
	{/if}
	{#if w.wet.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>Water at {listWords(w.wet.map(label))}{#if valveAutos.length}<span class="hc-small"
						>{listWords(valveAutos.map((a) => `“${a.name}”`))} {valveAutos.length === 1 ? 'is' : 'are'} on.</span
					>{/if}</span
			>
			<span class="acts">{#each w.wet as d (d.device_id)}<button class="hc-btn small" onclick={() => open(d)}>Open {label(d)}</button>{/each}</span>
		</div>
	{/if}
	{#each lows as d (d.device_id)}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>{label(d)}’s battery is low<span class="hc-small"
					>YoLink reports {quarters(d) ?? '1'} of 4.{isLock(d)
						? ' A lock with flat batteries can’t be locked from homeCore. Change them soon.'
						: isLeak(d)
							? ' A leak sensor with a flat battery can’t tell you about water. Change it soon.'
							: ' Change it soon.'}</span
				></span
			>
			<button class="hc-btn small" onclick={() => open(d)}>Open {isLock(d) ? 'the lock' : 'it'}</button>
		</div>
	{/each}

	<div class="hc-toolbar">
		{#if filters.length > 1}
			{#each filters as f (f.id)}
				<button class="hc-chip" class:on={filter.id === f.id} aria-pressed={filter.id === f.id} onclick={() => (picked = f.id)}
					>{f.name}<span class="n" class:bad={f.bad && filter.id !== f.id}>{f.rows.length}</span></button
				>
			{/each}
		{/if}
		<span class="grow"></span>
		<button class="hc-btn go" disabled={busy || !status?.configured || status?.polling} onclick={checkAll}>{status?.polling ? 'Checking' : 'Check every device now'}</button>
	</div>
	{#if said}<span class="hc-small" role="status">{said}</span>{/if}

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Devices</h2>
			<span class="hc-small"
				>{leaks.length && valveAutos.length && !w.wet.length
					? `If a leak sensor gets wet, ${listWords(valveAutos.map((a) => `“${a.name}”`))} ${valveAutos.length === 1 ? 'runs' : 'run'}`
					: 'Open one for its history and settings'}</span
			>
		</div>
		{#if filter.rows.length}
			<table class="hc-data hc-table">
				<thead>
					<tr><th scope="col">Device</th><th scope="col">Now</th><th scope="col">Battery</th><th scope="col">Signal</th><th scope="col" class="end">Last heard</th></tr>
				</thead>
				<tbody>
					{#each filter.rows as d (d.device_id)}
						{@const [tone, words] = (void unitsTick, nowState(d))}
						{@const q = quarters(d)}
						{@const sig = signalOf(d)}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => open(d)}>
							<td class="dev"><button class="name">{label(d)}</button><span class="hc-small">{subLine(d)}</span></td>
							<td>{#if tone}<span class="hc-state {tone}">{words}</span>{:else}{words}{/if}</td>
							<td>
								{#if q === undefined}
									<span class="hc-small">Mains</span>
								{:else}
									<span class="batt" class:low={batteryLow(d, alerts)}
										><span class="bars" aria-hidden="true">{#each [0, 1, 2, 3] as i (i)}<span class:on={i < q} class:bad={batteryLow(d, alerts)}></span>{/each}</span
										>{batteryLow(d, alerts) ? 'Low, change soon' : BATTERY_WORDS[q]}</span
									>
								{/if}
							</td>
							<td>{#if sig}<span class="hc-state {sig[0]}">{sig[1]}</span>{:else}<span class="hc-small">Not measured</span>{/if}</td>
							<td class="end heard" class:low={!reporting(d)}>{heard(d)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
		{:else}
			<div class="hc-empty">
				{#if status || statusError}
					<strong>No devices yet</strong>
					<span>Devices on the hub show here once YoLink is set up and has been checked.</span>
				{:else}
					<span>Asking the hub</span>
				{/if}
			</div>
		{/if}
		<div class="hc-panel-body foot">
			<span class="hc-small"
				>YoLink counts batteries in quarters, not exact percentages. A sensor that misses its regular check-in{quietAfter(status) ? ` (${quietAfter(status)} with nothing)` : ''} shows as not reporting
				and goes offline, so a leak sensor with dead batteries is never shown as dry.</span
			>
		</div>
	</section>

	<div class="pair">
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Hub</h2>
				<span class="hc-state tag {!status ? (statusError ? 'bad' : 'info') : !status.configured ? 'off' : feedUp ? 'good' : 'bad'}"
					>{!status ? (statusError ? 'No answer' : 'Asking') : !status.configured ? 'Not set up' : feedUp ? 'Live' : 'Reconnecting'}</span
				>
			</div>
			{#if facts.length}
				<dl class="hc-kv">
					{#each facts as [k, v, mono] (k)}
						<dt>{k}</dt>
						<dd class:hc-num={mono}>{v}</dd>
					{/each}
				</dl>
			{:else}
				<div class="hc-panel-body"><span class="hc-small">{status ? 'Nothing is known about the hub until YoLink is set up.' : 'Asking the hub'}</span></div>
			{/if}
		</section>

		{#if status?.not_bridged?.length}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>On the hub, not in homeCore yet</h2>
					<span class="hc-small">{status.not_bridged.length}</span>
				</div>
				<ul class="hc-list">
					{#each status.not_bridged as x (x.name + x.yolink_type)}
						<li class="hc-item"><span class="hc-item-body">{x.name}<span class="hc-small">{x.yolink_type}</span></span></li>
					{/each}
				</ul>
				<div class="hc-panel-body foot">
					<span class="hc-small"
						>This plugin doesn’t support {status.not_bridged.length === 1 ? 'that kind' : 'those kinds'} of YoLink device yet, so {status.not_bridged.length === 1 ? 'it isn’t' : 'they aren’t'} added.</span
					>
				</div>
			</section>
		{/if}
	</div>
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
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.hc-panel {
		overflow: hidden;
	}
	tbody tr {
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
		cursor: pointer;
	}
	.low {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	.heard {
		font-size: var(--text-small);
		color: var(--ink-muted);
		white-space: nowrap;
	}
	.heard.low {
		color: var(--state-bad-ink);
	}
	.hc-state {
		white-space: normal;
	}
	.batt {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
	}
	.bars {
		display: inline-flex;
		gap: 3px;
		flex: none;
	}
	.bars span {
		width: 5px;
		height: 14px;
		border-radius: var(--r-s);
		background: var(--track-off);
	}
	.bars span.on {
		background: var(--ink-muted);
	}
	.bars span.on.bad {
		background: var(--state-bad);
	}
	.foot {
		border-top: 1px solid var(--line);
	}
	.pair {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	/* A phone: the kit stacks the table as a card per device; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
