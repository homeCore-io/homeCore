<svelte:options customElement={{ tag: 'hc-yolink-page', props: { host: { type: 'Object' } } }} />

<!-- YoLink's plugin page, inside the app's frame, drawn: the hub and whether
     its live events are up; every battery and every signal as one mark; a
     board of the doors and locks, of the leak sensors (wet is unmistakable),
     of the temperatures with their last day, and of the plugs; what needs a
     look; and, under Upkeep, asking the hub again. Its devices as a list are
     on the Devices tab (Devices.svelte). -->
<script>
	import {
		adopt,
		ago,
		batteryLow,
		clock,
		failed,
		isDoor,
		isLeak,
		isLock,
		isRelay,
		isTemp,
		isVibration,
		lastLine,
		lastWet,
		leakAutomations,
		listWords,
		lockState,
		lockSubline,
		num,
		quarters,
		quietAfter,
		reporting,
		settingsHref,
		switchWords,
		water,
		when
	} from './lib/yolink.js';
	import { readRules } from './lib/tell.js';
	import { batteryCells, forWords, kinds, signalBars, sinceOf } from './lib/overview.js';
	import Hub from './lib/Hub.svelte';
	import Door from './lib/Door.svelte';
	import Drop from './lib/Drop.svelte';
	import Climate from './lib/Climate.svelte';

	let { host: hc } = $props();
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const me = $host();
	$effect(() => adopt(me, hc));

	// A door or a leak sensor changing while the page is open is noted here,
	// so "for 2 min" is right without reading its history again.
	let flips = $state.raw({});
	const was = new Map();
	function note(list) {
		let next;
		for (const d of list) {
			const v = isLeak(d) && !isLock(d) ? d.attributes.water_detected : isDoor(d) ? d.attributes.open : undefined;
			if (typeof v !== 'boolean') continue;
			const before = was.get(d.device_id);
			was.set(d.device_id, v);
			if (before === undefined || before === v) continue;
			next ??= { ...flips };
			next[d.device_id] = [...(next[d.device_id] ?? []), { at: new Date().toISOString(), value: v }];
		}
		if (next) flips = next;
	}

	let devices = $state([]);
	$effect(() =>
		hc?.devices.subscribe((list) => {
			note(list);
			devices = list;
		})
	);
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
	let automations = $state([]);
	let houseError = $state('');
	async function readHouse() {
		const read = await readRules(hc);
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

	const all = $derived(devices);
	const quietOnes = $derived(all.filter((d) => !reporting(d)).sort(byName));
	const lows = $derived(all.filter((d) => batteryLow(d, alerts)).sort(byName));
	const w = $derived(water(all, tick));
	const valveAutos = $derived(leakAutomations(automations, w.leaks.map((d) => d.device_id)));
	const probeFirst = (d) => (num(d.attributes.humidity) === undefined ? -1 : 0);
	const temps = $derived(all.filter(isTemp).sort((a, b) => probeFirst(a) - probeFirst(b) || byName(a, b)));
	const doors = $derived(all.filter(isDoor).sort((a, b) => (b.attributes.open === true) - (a.attributes.open === true) || byName(a, b)));
	const opened = $derived(doors.filter((d) => d.attributes.open === true).length);
	const locks = $derived(all.filter(isLock).sort(byName));
	const unlocked = $derived(locks.filter((d) => d.attributes.locked === false).length);
	const others = $derived([...all.filter(isRelay), ...all.filter(isVibration)].sort(byName));

	const reportingCount = $derived(all.filter(reporting).length);
	const feedUp = $derived(!!status?.feed?.connected);
	const configured = $derived(!!status?.configured);

	const open = (id) => hc.ui.openDevice(id);
	/** The Devices tab, narrowed to one of its chips when given. */
	const toDevices = (chip) => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices${chip ? `&show=${chip}` : ''}`);

	// ---- the past, read once per device: a sensor's last day, and when a
	// door or a leak sensor last changed. The keys are plain strings, so a
	// reading arriving never asks again. ----
	let past = $state.raw({});
	let pastFailed = $state.raw({});
	const asked = new Set();
	function readPast(id, attribute, opts) {
		if (asked.has(id)) return;
		asked.add(id);
		void hc.devices.history(id, attribute, opts).then((r) => {
			if (r.ok) {
				past = { ...past, [id]: r.data };
				if (pastFailed[id]) {
					const { [id]: _gone, ...rest } = pastFailed;
					pastFailed = rest;
				}
			} else {
				asked.delete(id);
				pastFailed = { ...pastFailed, [id]: r.error || 'it failed' };
			}
		});
	}
	const tempKey = $derived(temps.map((d) => d.device_id).join(','));
	const doorKey = $derived(doors.map((d) => d.device_id).sort().join(','));
	const leakKey = $derived(w.leaks.map((d) => d.device_id).sort().join(','));
	let again = $state(0);
	$effect(() => {
		if (!hc) return;
		void again;
		const from = new Date(Date.now() - 86400000).toISOString();
		for (const id of tempKey ? tempKey.split(',') : []) readPast(id, 'temperature', { from, limit: 1500 });
		for (const id of doorKey ? doorKey.split(',') : []) readPast(id, 'open', { limit: 60 });
		for (const id of leakKey ? leakKey.split(',') : []) readPast(id, 'water_detected', { limit: 200 });
	});
	const pastErrors = $derived(Object.entries(pastFailed));
	const pastWords = $derived(
		pastErrors.length
			? `Couldn’t read the history of ${pastErrors.length === 1 ? (label(all.find((d) => d.device_id === pastErrors[0][0]) ?? { name: 'a device' }) ?? 'a device') : `${pastErrors.length} devices`}: ${pastErrors[0][1]}`
			: ''
	);
	const changes = (id) => [...(past[id] ?? []), ...(flips[id] ?? [])];

	// ---- the boards: plain values per tile, so a change redraws one tile's words ----
	const doorTiles = $derived([
		...doors.map((d) => {
			const quiet = !reporting(d);
			const isOpen = d.attributes.open === true;
			const known = typeof d.attributes.open === 'boolean';
			const since = known ? sinceOf(changes(d.device_id), isOpen) : '';
			const seen = d.attributes.last_seen ? ago(d.attributes.last_seen, tick) : '';
			return {
				id: d.device_id,
				name: label(d),
				open: isOpen,
				lock: null,
				quiet,
				tone: quiet ? 'bad' : isOpen ? 'on' : '',
				state: quiet ? 'Not reporting' : !known ? 'Not reported' : isOpen ? 'Open' : 'Closed',
				sub: quiet ? (seen ? `last heard ${seen}` : '') : forWords(since, tick) || (seen ? `checked in ${seen}` : '')
			};
		}),
		...locks.map((d) => {
			const quiet = !reporting(d);
			const a = d.attributes;
			return {
				id: d.device_id,
				name: label(d),
				open: a.open === true,
				lock: a.locked === true ? true : a.locked === false ? false : null,
				isLock: true,
				quiet,
				tone: quiet ? 'bad' : a.open === true || a.locked === false ? 'on' : a.locked === true ? 'good' : '',
				state: quiet ? 'Not reporting' : `${lockState(d)}${a.open === true ? ', door open' : ''}`,
				sub: lastLine(d, tick) || lockSubline(d, alerts)
			};
		})
	]);
	const leakTiles = $derived(
		w.leaks
			.map((d) => {
				const quiet = !reporting(d);
				const a = d.attributes;
				const wet = a.water_detected === true;
				const points = changes(d.device_id);
				const since = wet ? sinceOf(points, true) : '';
				const spell = wet ? null : lastWet(points);
				const seen = a.last_seen ? ago(a.last_seen, tick) : '';
				const fault = a.probe_fault === true ? 'Probe fault' : a.freeze_warning === true ? 'Freezing' : '';
				return {
					id: d.device_id,
					name: label(d),
					wet,
					quiet,
					fault,
					state: quiet ? 'Not reporting' : wet ? 'Wet' : 'Dry',
					sub: quiet
						? seen
							? `last heard ${seen}`
							: ''
						: wet
							? since
								? `since ${when(since, tick) === clock(since) ? clock(since) : `${when(since, tick)}, ${clock(since)}`}`
								: 'now'
							: fault || (spell?.from ? `last wet ${when(spell.from, tick)}` : seen ? `checked in ${seen}` : '')
				};
			})
			.sort((a, b) => b.wet - a.wet || b.quiet - a.quiet || a.name.localeCompare(b.name))
	);
	const tempTiles = $derived(
		temps.map((d) => ({
			id: d.device_id,
			name: label(d),
			temperature: d.attributes.temperature,
			humidity: d.attributes.humidity,
			quiet: !reporting(d),
			flag: d.attributes.too_cold === true ? 'Too cold' : d.attributes.too_warm === true ? 'Too warm' : ''
		}))
	);
	const flagged = $derived(tempTiles.filter((t) => t.flag).length);
	const otherTiles = $derived(
		others.map((d) => {
			const quiet = !reporting(d);
			const relay = isRelay(d);
			const active = relay ? d.attributes.on === true : d.attributes.vibration === true;
			return {
				id: d.device_id,
				name: label(d),
				relay,
				active,
				quiet,
				state: quiet ? 'Not reporting' : relay ? switchWords(d) : d.attributes.vibration === true ? 'Shaking' : d.attributes.vibration === false ? 'Still' : 'Not reported'
			};
		})
	);

	// ---- the strips ----
	const cells = $derived(batteryCells(all, alerts, label));
	const full = $derived(cells.filter((c) => c.quarters === 4).length);
	const labelOf = (id, fallback) => {
		const d = all.find((x) => x.device_id === id);
		return d ? label(d) : fallback;
	};
	const bars = $derived(signalBars(status, (row) => labelOf(row.device_id, row.name)));
	const poor = $derived(bars.filter((x) => x.tone === 'bad').length);
	const fair = $derived(bars.filter((x) => x.tone === 'warn').length);
	const unmeasured = $derived(Math.max(0, all.length - bars.length));
	const mix = $derived(kinds(all));
	const plural = (n, word) => `${n} ${word}${n === 1 ? '' : word.endsWith('s') ? 'es' : 's'}`;

	// ---- upkeep: ask the hub for every device's state now ----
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
	// Read the device list again: a device paired or renamed in the YoLink app shows without waiting.
	let finding = $state(false);
	let found = $state('');
	async function rescan() {
		error = '';
		finding = true;
		const r = await hc.action('rescan_devices');
		finding = false;
		error = failed(r);
		if (!error) found = 'Reading the device list. New and renamed devices show in a moment.';
		later(() => (found = ''), 8000);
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

	// ---- the hub ----
	const hubModel = $derived(status?.hub?.model ? String(status.hub.model).replace(/-.*$/, '') : '');
	const hubWords = $derived(!status ? '' : !status.configured ? 'Not set up' : status.mode === 'cloud' ? 'YoLink cloud' : `Local hub${hubModel ? ` ${hubModel}` : ''}`);
	const hubState = $derived(!status ? (statusError ? 'bad' : 'idle') : !configured ? 'idle' : feedUp ? 'good' : 'bad');
	const liveTag = $derived(!status ? (statusError ? 'NO ANSWER' : 'ASKING') : !configured ? 'NOT SET UP' : feedUp ? 'LIVE' : 'RECONNECTING');
	// The hub's facts; one with nothing known is left out.
	const facts = $derived(
		!configured
			? []
			: [
					['Address', status.mode === 'cloud' ? '' : (status.hub?.address ?? ''), true],
					['Live events', feedUp ? `connected${status.feed?.since ? ` since ${ago(status.feed.since, tick)}` : ''}` : 'down'],
					['Last event', status.last_event_at ? ago(status.last_event_at, tick) : ''],
					['Every device checked', status.polling ? 'checking now' : status.last_poll_at ? ago(status.last_poll_at, tick) : ''],
					['Quiet after', quietAfter(status) ? `${quietAfter(status)} with nothing` : '']
				].filter(([, v]) => v !== '' && v !== null && v !== undefined)
	);
</script>

<div class="page">
	<section class={['hc-panel', 'hero', { alarm: w.wet.length > 0 }]}>
		<div class="lead">
			<span class="livetag"><i class={hubState}></i>{liveTag}</span>
			{#if !status}
				<h2 class="big">{statusError ? 'The plugin is not answering' : 'Asking the hub'}</h2>
			{:else if !configured}
				<h2 class="big">YoLink isn’t set up yet</h2>
				<p class="hc-small">It needs the hub’s address or your YoLink account before any device shows here.</p>
			{:else if !all.length}
				<h2 class="big">No devices yet</h2>
				<p class="hc-small">Devices on the hub show here once it has been checked.</p>
			{:else if w.wet.length}
				<h2 class="big"><b class="bad">Water</b> at {listWords(w.wet.map(label))}</h2>
				<p class="hc-small">
					{#if valveAutos.length}{listWords(valveAutos.map((a) => `“${a.name}”`))} {valveAutos.length === 1 ? 'is' : 'are'} on.{/if}
					{reportingCount} of {all.length} devices reporting.
				</p>
			{:else}
				<h2 class="big"><b class={{ bad: quietOnes.length > 0 }}>{reportingCount} of {all.length}</b> devices reporting</h2>
				<p class="hc-small">
					{quietOnes.length ? `${listWords(quietOnes.map(label))} ${quietOnes.length === 1 ? 'is' : 'are'} not.` : 'Every one has checked in.'}{w.total ? (w.quiet.length ? ` ${w.total - w.quiet.length} of ${w.total} leak sensors dry.` : ' All dry.') : ''}{doors.length
						? opened
							? ` ${plural(opened, 'door')} open.`
							: ' Every door closed.'
						: ''}
				</p>
			{/if}
			<div class="acts">
				{#if configured}
					{#each w.wet as d (d.device_id)}<button class="hc-btn go" onclick={() => open(d.device_id)}>Open {label(d)}</button>{/each}
					<button class={['hc-btn', { go: !w.wet.length }]} onclick={() => toDevices('')}>All devices</button>
					{#if quietOnes.length}<button class="hc-btn" onclick={() => toDevices('quiet')}>Show what is not reporting</button>{/if}
				{:else if status && admin}
					<button class="hc-btn go" onclick={() => hc.ui.navigate(settingsHref(hc))}>Open Settings</button>
				{/if}
			</div>
		</div>
		<div class="hubbox">
			<Hub state={hubState} mode={status?.mode === 'cloud' ? 'cloud' : 'local'} size={150} />
			<div class="who">
				<span class="hc-eyebrow">Hub</span>
				<strong>{configured ? status.hub?.name || hubWords : status ? 'Not set up' : statusError ? 'No answer' : 'Asking'}</strong>
				{#if configured}
					<span class="hc-state {feedUp ? 'good' : 'bad'}">{hubWords} · {feedUp ? 'live events' : 'live events are down, reconnecting'}</span>
					{#if !feedUp && status.feed?.last_error}<span class="hc-small">{status.feed.last_error}</span>{/if}
				{:else}
					<span class="hc-small">{status ? 'Nothing is known about the hub until YoLink is set up.' : statusError ? statusError : 'Asking the hub'}</span>
				{/if}
			</div>
			{#if facts.length}
				<div class="chips">
					{#each facts as [k, v, mono] (k)}
						<span class="hc-chip"><span class="n">{k}</span><span class:hc-num={mono}>{v}</span></span>
					{/each}
				</div>
			{/if}
		</div>
	</section>

	{#if all.length}
		<section class="three" aria-label="YoLink at a glance">
			<button type="button" class="hc-stat" class:bad={quietOnes.length > 0} onclick={() => toDevices(quietOnes.length ? 'quiet' : '')}>
				<span class="hc-eyebrow">Devices</span>
				<span class="hc-stat-value">{all.length}{#if quietOnes.length}<small class="badk">&nbsp;· {quietOnes.length} not reporting</small>{/if}</span>
				<span class="split" aria-hidden="true">{#each mix as k (k.kind)}<i class={k.kind} style:flex={k.count}></i>{/each}</span>
				<span class="legend">{#each mix as k (k.kind)}<span><i class={k.kind}></i>{k.kind === 'other' ? `${k.count} other` : k.kind === 'climate' ? `${k.count} climate` : plural(k.count, k.label)}</span>{/each}</span>
			</button>
			<div class="hc-stat">
				<span class="hc-eyebrow">Signal</span>
				<span class="hc-stat-value">{poor ? `${poor} poor` : fair ? `${fair} fair` : bars.length ? 'Good' : 'Not measured'}</span>
				<span class="bars" role="img" aria-label="Each device's signal strength, weakest first">
					{#each bars as x (x.id)}<i class={x.tone} style:height="{Math.round(8 + x.share * 92)}%" title="{x.name}: {x.rssi} dBm"></i>{/each}
				</span>
				<span class="hc-small"
					>{bars.length ? `weakest is ${bars[0].name} at ${bars[0].rssi} dBm` : status ? 'The hub has not measured any yet' : 'Asking the hub'}{bars.length && unmeasured
						? ` · ${unmeasured} not measured`
						: ''}</span
				>
			</div>
			{#if cells.length}
				{#if lows.length}
					<button type="button" class="hc-stat bad" onclick={() => toDevices('low')}>
						<span class="hc-eyebrow">Batteries</span>
						<span class="hc-stat-value">{lows.length} low</span>
						<span class="cells" role="img" aria-label="Each battery, lowest first">
							{#each cells as c (c.id)}<i class={c.tone} title="{c.name}: {c.quarters} of 4"><b style:height="{Math.max(8, c.quarters * 25)}%"></b></i>{/each}
						</span>
						<span class="hc-small">{listWords(lows.map(label))}</span>
					</button>
				{:else}
					<div class="hc-stat">
						<span class="hc-eyebrow">Batteries</span>
						<span class="hc-stat-value">Good</span>
						<span class="cells" role="img" aria-label="Each battery, lowest first">
							{#each cells as c (c.id)}<i class={c.tone} title="{c.name}: {c.quarters} of 4"><b style:height="{Math.max(8, c.quarters * 25)}%"></b></i>{/each}
						</span>
						<span class="hc-small">{full === cells.length ? 'All full' : `${cells.length - full} below full · ${full} full · lowest is ${cells[0].name}`}</span>
					</div>
				{/if}
			{/if}
		</section>
	{/if}

	{#if statusError}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">The plugin didn’t answer “status”: {statusError}<span class="hc-small">Trying again every 15 seconds.</span></span></div>
	{/if}
	{#if houseError}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{houseError}</span></div>{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if status && !feedUp && status.configured}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>The hub’s live events are down<span class="hc-small"
					>Devices aren’t updating until it reconnects. It tries every few seconds, then checks every device to catch up.{status.feed?.last_error ? ` (${status.feed.last_error})` : ''}</span
				></span
			>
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
			<button class="hc-btn small" onclick={() => open(d.device_id)}>Open {isLock(d) ? 'the lock' : 'it'}</button>
		</div>
	{/each}

	{#if pastWords}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text">{pastWords}<span class="hc-small">What it reads now still shows. Only its line or how long it has been this way is missing.</span></span>
			<button class="hc-btn small" onclick={() => again++}>Try again</button>
		</div>
	{/if}

	{#if doorTiles.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>{locks.length ? (doors.length ? 'Doors and locks' : 'Locks') : 'Doors'}</h2>
				<span class="headend">
					{#if doors.length}<span class="hc-state tag {opened ? 'on' : 'good'}">{opened ? `${opened} open` : 'All closed'}</span>{/if}
					{#if locks.length}<span class="hc-state tag {unlocked ? 'on' : 'good'}">{unlocked ? `${unlocked} unlocked` : locks.length === 1 ? 'Locked' : 'All locked'}</span>{/if}
					{#if doors.length}<button class="hc-btn small quiet" onclick={() => toDevices('doors')}>In Devices</button>{/if}
				</span>
			</div>
			<div class="board">
				{#each doorTiles as t (t.id)}
					<button type="button" class={['tile', t.tone, { quiet: t.quiet }]} onclick={() => open(t.id)}>
						<Door open={t.open} lock={t.isLock ? t.lock : null} quiet={t.quiet} />
						<span class="words">
							<span class="name">{t.name}</span>
							<span class="st">{t.state}</span>
							{#if t.sub}<span class="hc-small">{t.sub}</span>{/if}
						</span>
					</button>
				{/each}
			</div>
		</section>
	{/if}

	{#if leakTiles.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Water</h2>
				<span class="headend">
					<span class="hc-state tag {w.wet.length || w.quiet.length ? 'bad' : 'good'}"
						>{w.wet.length ? `${w.wet.length} wet` : w.quiet.length ? `${w.total - w.quiet.length} dry · ${w.quiet.length} not reporting` : 'All dry'}</span
					>
					<button class="hc-btn small quiet" onclick={() => toDevices('water')}>In Devices</button>
				</span>
			</div>
			<div class="board">
				{#each leakTiles as t (t.id)}
					<button type="button" class={['tile', { wet: t.wet && !t.quiet, quiet: t.quiet, bad: t.quiet || !!t.fault }]} onclick={() => open(t.id)}>
						<Drop wet={t.wet} quiet={t.quiet} />
						<span class="words">
							<span class="name">{t.name}</span>
							<span class="st">{t.state}</span>
							{#if t.sub}<span class="hc-small">{t.sub}</span>{/if}
						</span>
					</button>
				{/each}
			</div>
		</section>
	{/if}

	{#if tempTiles.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Temperatures</h2>
				<span class="headend">
					{#if flagged}<span class="hc-state tag bad">{flagged} past {flagged === 1 ? 'its' : 'their'} limit</span>{/if}
					<span class="hc-small">Now, and the last day</span>
				</span>
			</div>
			<div class="board wide">
				{#each tempTiles as t (t.id)}
					<Climate {hc} name={t.name} temperature={t.temperature} humidity={t.humidity} points={past[t.id]} flag={t.flag} quiet={t.quiet} units={unitsTick} onopen={() => open(t.id)} />
				{/each}
			</div>
		</section>
	{/if}

	{#if otherTiles.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Plugs and more</h2>
			</div>
			<div class="board">
				{#each otherTiles as t (t.id)}
					<button type="button" class={['tile', { on: t.active && !t.quiet, quiet: t.quiet, bad: t.quiet }]} onclick={() => open(t.id)}>
						<svg class={['glyph', { lit: t.active && !t.quiet }]} width="44" height="44" viewBox="0 0 44 44" fill="none" aria-hidden="true">
							{#if t.relay}
								<rect class="gbody" x="8" y="8" width="28" height="28" rx="8" />
								<path class="gpin" d="M17 17v6M27 17v6" />
								<circle class="gled" cx="22" cy="30" r="2" />
							{:else}
								<rect class="gbody" x="14" y="12" width="16" height="20" rx="4" />
								<path class="gwave" d="M8 15c-2 4-2 10 0 14M36 15c2 4 2 10 0 14" />
								<circle class="gled" cx="22" cy="22" r="2" />
							{/if}
						</svg>
						<span class="words">
							<span class="name">{t.name}</span>
							<span class="st">{t.state}</span>
						</span>
					</button>
				{/each}
			</div>
		</section>
	{/if}

	<div class="pair">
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
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Upkeep</h2>
				<span class="hc-small">Things you rarely need</span>
			</div>
			<ul class="hc-list">
				<li class="hc-item">
					<span class="hc-item-body"
						>Check every device now<span class="hc-small"
							>Asks the hub for every device’s state, a few seconds apart, instead of waiting for the hourly check. Use it when a device looks out of date.</span
						>{#if said}<span class="hc-small" role="status">{said}</span>{/if}</span
					>
					<button class="hc-btn small" disabled={busy || !status?.configured || status?.polling} onclick={checkAll}>{status?.polling ? 'Checking' : 'Check now'}</button>
				</li>
				<li class="hc-item">
					<span class="hc-item-body"
						>Read the device list again<span class="hc-small">Picks up a device you paired or renamed in the YoLink app without waiting for the next scan.</span
						>{#if found}<span class="hc-small" role="status">{found}</span>{/if}</span
					>
					<button class="hc-btn small" disabled={finding || !status?.configured} onclick={rescan}>{finding ? 'Asking' : 'Read again'}</button>
				</li>
			</ul>
		</section>
	</div>
</div>

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-yolink-devices host={hc}></hc-yolink-devices>{/if}

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-notice-text .hc-small,
	.hc-item-body .hc-small {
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
	.hc-state {
		white-space: normal;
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

	/* ---- the hub, and what the page says first ---- */
	.hero {
		display: grid;
		grid-template-columns: minmax(0, 1fr) minmax(0, 1.1fr);
		gap: var(--space-4);
		align-items: center;
		padding: var(--space-4);
		background: radial-gradient(120% 140% at 100% 0%, var(--tint), transparent 60%), var(--surface);
	}
	.hero.alarm {
		border-color: var(--state-bad);
		background: radial-gradient(120% 140% at 0% 0%, var(--state-bad-bg), transparent 70%), var(--surface);
	}
	.lead {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		align-items: flex-start;
		padding: var(--space-2);
		min-width: 0;
	}
	.big {
		margin: 0;
		font-size: clamp(1.5rem, 1rem + 2vw, 2.3rem);
		line-height: 1.15;
		overflow-wrap: anywhere;
	}
	.big b {
		color: var(--state-good-ink);
	}
	.big b.bad {
		color: var(--state-bad-ink);
	}
	.lead p {
		margin: 0;
	}
	.livetag {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		font-size: var(--text-label);
		font-weight: 600;
		letter-spacing: 0.08em;
		color: var(--ink-muted);
	}
	.livetag i {
		width: 8px;
		height: 8px;
		border-radius: var(--r-pill);
		background: var(--track-off);
	}
	.livetag i.bad {
		background: var(--state-bad);
	}
	.livetag i.good {
		background: var(--state-good);
		animation: blink 2s ease-in-out infinite;
	}
	@keyframes blink {
		50% {
			opacity: 0.3;
		}
	}
	.hubbox {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-4);
		min-width: 0;
		padding: var(--space-4);
		border: 1px solid var(--line);
		border-radius: var(--r-l);
		background: var(--bg);
	}
	.who {
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		gap: var(--space-1);
		flex: 1 1 180px;
		min-width: 0;
	}
	.who strong {
		font-size: var(--text-row);
		overflow-wrap: anywhere;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		flex: 1 1 100%;
	}
	.chips .hc-chip {
		cursor: default;
		max-width: 100%;
	}
	.chips .n {
		font-family: inherit;
	}

	/* ---- the strips ---- */
	.three {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 240px), 1fr));
		gap: var(--space-4);
	}
	.badk {
		font-size: var(--text-small);
		font-weight: 600;
		color: var(--state-bad-ink);
	}
	.split {
		display: flex;
		gap: 2px;
		height: 8px;
		margin: var(--space-2) 0 var(--space-1);
		border-radius: var(--r-pill);
		overflow: hidden;
		background: var(--track-off);
	}
	.legend {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-1) var(--space-3);
		font-size: var(--text-small);
		font-weight: 500;
		color: var(--ink-muted);
	}
	.legend span {
		display: inline-flex;
		align-items: center;
		gap: var(--space-1);
		white-space: nowrap;
	}
	.legend i {
		width: 8px;
		height: 8px;
		border-radius: var(--r-pill);
	}
	.doors {
		background: var(--accent);
	}
	.water {
		background: var(--state-media);
	}
	.climate {
		background: var(--state-good);
	}
	.locks {
		background: var(--ink-2);
	}
	.plugs {
		background: var(--ink-muted);
	}
	.other {
		background: var(--line-strong);
	}
	.bars {
		display: flex;
		align-items: flex-end;
		gap: 3px;
		height: 44px;
	}
	.bars i {
		flex: 1;
		max-width: 18px;
		border-radius: var(--r-s) var(--r-s) 0 0;
	}
	.bars .good,
	.cells .good b {
		background: var(--state-good);
	}
	.bars .warn,
	.cells .warn b {
		background: var(--accent);
	}
	.bars .bad,
	.cells .bad b {
		background: var(--state-bad);
	}
	.cells {
		display: flex;
		gap: 3px;
		height: 44px;
		align-items: flex-end;
	}
	.cells i {
		display: flex;
		align-items: flex-end;
		flex: 1 1 0;
		min-width: 5px;
		max-width: 14px;
		height: 30px;
		border: 1.500px solid var(--line-strong);
		border-radius: var(--r-s);
		padding: 1px;
	}
	.cells i.bad {
		border-color: var(--state-bad);
	}
	.cells b {
		width: 100%;
		border-radius: 0;
	}

	/* ---- the boards ---- */
	.headend {
		display: inline-flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-2);
	}
	.board {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 200px), 1fr));
		gap: var(--space-3);
		padding: var(--space-4);
	}
	.board.wide {
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 230px), 1fr));
	}
	.tile {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-width: 0;
		padding: var(--space-3);
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		background: var(--bg);
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.tile:hover {
		border-color: var(--line-strong);
	}
	.words {
		display: flex;
		flex-direction: column;
		gap: 1px;
		min-width: 0;
	}
	.name {
		font-size: var(--text-note);
		font-weight: 500;
		color: var(--ink-2);
		overflow-wrap: anywhere;
	}
	.st {
		font-size: var(--text-row);
		font-weight: 700;
		line-height: 20px;
	}
	.tile.on {
		border-color: var(--accent);
		background: color-mix(in srgb, var(--accent) 8%, var(--bg));
	}
	.tile.good .st {
		color: var(--state-good-ink);
	}
	.tile.bad .st,
	.tile.bad .hc-small {
		color: var(--state-bad-ink);
	}
	.tile.quiet {
		border-style: dashed;
	}
	.tile.wet {
		border-color: var(--state-bad);
		background: var(--state-bad-bg);
		box-shadow: 0 0 0 2px color-mix(in srgb, var(--state-bad) 35%, transparent);
	}
	.tile.wet .st {
		color: var(--state-bad-ink);
		font-size: var(--text-section);
		line-height: 24px;
		text-transform: uppercase;
		letter-spacing: 0.04em;
	}
	.tile.wet .name,
	.tile.wet .hc-small {
		color: var(--state-bad-ink);
	}
	.glyph {
		flex: none;
	}
	.gbody {
		fill: var(--surface-2);
		stroke: var(--line-strong);
		stroke-width: 1.500;
	}
	.gpin,
	.gwave {
		stroke: var(--ink-muted);
		stroke-width: 2.500;
		stroke-linecap: round;
	}
	.gwave {
		stroke-width: 1.800;
		opacity: 0.35;
	}
	.gled {
		fill: var(--track-off);
	}
	.lit .gbody {
		stroke: var(--accent);
		fill: color-mix(in srgb, var(--accent) 16%, var(--surface-2));
	}
	.lit .gled {
		fill: var(--accent);
	}
	.lit .gwave {
		stroke: var(--accent);
		opacity: 1;
	}
	@media (max-width: 860px) {
		.hero {
			grid-template-columns: 1fr;
		}
	}
	@media (max-width: 480px) {
		.board {
			grid-template-columns: repeat(2, minmax(0, 1fr));
			gap: var(--space-2);
			padding: var(--space-3);
		}
		.tile {
			flex-direction: column;
			align-items: flex-start;
			gap: var(--space-2);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.livetag i.good {
			animation: none;
		}
	}
</style>
