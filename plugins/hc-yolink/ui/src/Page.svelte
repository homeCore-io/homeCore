<svelte:options customElement={{ tag: 'hc-yolink-page', props: { host: { type: 'Object' } } }} />

<!-- YoLink's plugin page, inside the app's frame: figures at a glance
     (devices reporting, the hub and its live feed, the water, batteries,
     doors); what needs a look; and the hub. Its devices are on the Devices
     tab (Devices.svelte). -->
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

	const open = (d) => hc.ui.openDevice(d.device_id);
	/** The Devices tab, narrowed to one of its chips when given. */
	const toDevices = (chip) => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices${chip ? `&show=${chip}` : ''}`);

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

	const hubWords = $derived(
		!status ? '' : !status.configured ? 'Not set up' : status.mode === 'cloud' ? 'YoLink cloud' : `Local hub${status.hub?.model ? ` ${String(status.hub.model).replace(/-.*$/, '')}` : ''}`
	);
	// `show`: the tile opens the Devices tab ('' for all of it, or one chip).
	const stats = $derived(
		[
			{
				label: 'Devices',
				value: String(all.length),
				detail: !all.length ? 'None yet' : allReporting ? 'All reporting' : `${all.length - reportingCount} not reporting`,
				bad: quietOnes.length > 0,
				show: quietOnes.length ? 'quiet' : ''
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
				bad: w.wet.length > 0 || w.quiet.length > 0,
				show: 'water'
			},
			doors.length && { label: 'Doors', value: opened ? `${opened} open` : 'All closed', detail: `${doors.length} door sensor${doors.length === 1 ? '' : 's'}`, bad: false, show: 'doors' },
			batts.length + full > 0 && {
				label: 'Batteries',
				value: lows.length ? `${lows.length} low` : 'Good',
				detail: batts.length ? `${batts.length} below full · ${full} full` : 'All full',
				bad: lows.length > 0,
				show: lows.length ? 'low' : undefined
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
			{#if t.show !== undefined}
				<button type="button" class="hc-stat" class:bad={t.bad} onclick={() => toDevices(t.show)}>
					<span class="hc-eyebrow">{t.label}</span>
					<span class="hc-stat-value">{t.value}</span>
					{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
				</button>
			{:else}
				<div class="hc-stat" class:bad={t.bad}>
					<span class="hc-eyebrow">{t.label}</span>
					<span class="hc-stat-value">{t.value}</span>
					{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
				</div>
			{/if}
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
	.foot {
		border-top: 1px solid var(--line);
	}
	.pair {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
		gap: var(--space-4);
		align-items: start;
	}
</style>
