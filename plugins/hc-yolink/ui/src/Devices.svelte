<svelte:options customElement={{ tag: 'hc-yolink-devices', props: { host: { type: 'Object' } } }} />

<!-- YoLink's devices, on its page's Devices tab: every device in one table,
     found, narrowed and sorted with the app's list tools, with what it says
     now, its battery, its signal, its model and when it was last heard. -->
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
	const w = $derived(water(all, tick));
	const leaks = $derived(w.leaks);
	const valveAutos = $derived(leakAutomations(automations, w.leaks.map((d) => d.device_id)));
	const feedUp = $derived(!!status?.feed?.connected);
	const probeFirst = (d) => (num(d.attributes.humidity) === undefined ? -1 : 0);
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
		return [kindWords(d), d.room].filter(Boolean).join(' · ');
	}
	const SIG = { good: ['good', 'Good'], fair: ['off', 'Fair'], poor: ['bad', 'Poor'] };
	const signalOf = (d) => SIG[statusOf(status, d.device_id)?.signal] ?? null;
	const heard = (d) => (d.attributes.last_seen ? ago(d.attributes.last_seen, tick) : 'Not yet');
	const order = (d) => (!reporting(d) ? 0 : d.attributes.water_detected === true ? 1 : batteryLow(d, alerts) ? 2 : 3);
	const sorted = (list) => [...list].sort((a, b) => order(a) - order(b) || byName(a, b));

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'water', label: 'Water' },
		{ id: 'temps', label: 'Temperatures' },
		{ id: 'doors', label: 'Doors' },
		{ id: 'locks', label: 'Locks' },
		{ id: 'others', label: 'Switches and other' },
		{ id: 'quiet', label: 'Not reporting', bad: true },
		{ id: 'low', label: 'Low battery', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'battery', label: 'Battery' },
		{ id: 'signal', label: 'Signal' },
		{ id: 'model', label: 'Model' },
		{ id: 'heard', label: 'Last heard' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	const SIGNAL_RANK = { good: 0, fair: 1, poor: 2 };
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, trouble first.
		if (typeof tools?.view !== 'function') return sorted(all);
		const chip = tools.value.chip;
		return tools.view(all, {
			text: (d) => [label(d), kindWords(d), d.room, d.model],
			chips: {
				water: isLeak,
				temps: isTemp,
				doors: isDoor,
				locks: isLock,
				others: (d) => isRelay(d) || isVibration(d),
				quiet: (d) => !reporting(d),
				low: (d) => batteryLow(d, alerts)
			},
			sorts: {
				// Within a kind, what matters first: probes before room sensors, open doors before closed.
				trouble: (d) => order(d) * 2 + (chip === 'temps' ? probeFirst(d) + 1 : chip === 'doors' ? Number(d.attributes.open !== true) : 0),
				name: label,
				room: (d) => d.room,
				battery: (d) => quarters(d),
				signal: (d) => SIGNAL_RANK[statusOf(status, d.device_id)?.signal],
				model: (d) => d.model,
				heard: (d) => (d.attributes.last_seen ? -Date.parse(d.attributes.last_seen) || undefined : undefined)
			},
			name: label
		}).rows;
	});
</script>

<div class="page">
	{#if statusError}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">The plugin didn’t answer “status”: {statusError}<span class="hc-small">Trying again every 15 seconds.</span></span></div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	<hc-list-tools bind:this={tools} placeholder="Find a device" onchange={() => chose++}>
		<button class="hc-btn go" disabled={busy || !status?.configured || status?.polling} onclick={checkAll}>{status?.polling ? 'Checking' : 'Check every device now'}</button>
	</hc-list-tools>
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
		{#if rows.length}
			<table class="hc-data hc-table">
				<thead>
					<tr><th scope="col" data-sort="name">Device</th><th scope="col">Now</th><th scope="col" data-sort="battery">Battery</th><th scope="col" data-sort="signal">Signal</th><th scope="col" data-sort="model">Model</th><th scope="col" class="end" data-sort="heard">Last heard</th></tr>
				</thead>
				<tbody>
					{#each rows as d (d.device_id)}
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
							<td><span class="hc-small">{d.model || 'Not known'}</span></td>
							<td class="end heard" class:low={!reporting(d)}>{heard(d)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
		{:else if !all.length}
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
	/* A phone: the kit stacks the table as a card per device; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
