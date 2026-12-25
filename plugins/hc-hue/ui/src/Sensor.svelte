<svelte:options
	customElement={{
		tag: 'hc-hue-sensor',
		props: { host: { type: 'Object' }, deviceId: { type: 'String', attribute: 'device-id' } }
	}}
/>

<!-- A Hue accessory's panel: a motion sensor's readings and today's motion,
     a remote's buttons and how each was last pressed, a door sensor. -->
<script>
	import { untrack } from 'svelte';
	import { adopt, ago, batteryLow, lastPresses, motionToday, num } from './lib/hue.js';
	import { follow, temperature } from './lib/units.svelte.js';

	let { host: hc, deviceId } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));
	$effect(() => follow(hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const dev = $derived(devices.find((d) => d.device_id === deviceId));
	const a = $derived(dev?.attributes ?? {});
	const kind = $derived(dev?.device_type ?? '');

	// Today's motion, and the remote's presses this week, from history.
	let fetched = $state([]);
	let live = $state([]);
	let wasMoving;
	let presses = $state([]);
	let livePresses = $state([]);
	let pressSeen;
	$effect(() => {
		if (!hc || !deviceId) return;
		// The panel reused for another device: nothing of the last one's stays,
		// and a reply about it that comes late is dropped.
		const id = deviceId;
		live = [];
		fetched = [];
		presses = [];
		livePresses = [];
		wasMoving = undefined;
		pressSeen = undefined;
		const midnight = new Date();
		midnight.setHours(0, 0, 0, 0);
		if (kind === 'motion_sensor')
			void hc.devices.history(id, 'motion', { from: midnight.toISOString(), limit: 2000 }).then((r) => {
				if (id === deviceId) fetched = r.ok ? r.data.filter((p) => p.value === true) : [];
			});
		if (kind === 'button')
			void hc.devices.history(id, 'last_press', { from: new Date(Date.now() - 7 * 86400_000).toISOString(), limit: 500 }).then((r) => {
				if (id === deviceId) presses = r.ok ? r.data : [];
			});
	});
	// Motion since the panel opened, from its live state: each time it
	// starts, without reading history again.
	$effect(() => {
		const moving = a.motion === true;
		if (wasMoving === false && moving) live = [...untrack(() => live), { at: new Date().toISOString(), value: true }];
		wasMoving = moving;
	});
	// A remote's presses since the panel opened, the same way: each new
	// `last_press` (or the same press again, a new `button_event` or time).
	// Only the latest press is in its state, so a button pressed and then
	// another kept only the second, and the first's row stayed as history
	// had it until the panel was opened again.
	$effect(() => {
		const key = a.last_press ? `${a.last_press}|${a.button_event ?? ''}|${a.last_pressed_at ?? ''}` : '';
		if (pressSeen !== undefined && key && key !== pressSeen)
			livePresses = [...untrack(() => livePresses), { at: a.last_pressed_at ?? new Date().toISOString(), value: a.last_press }];
		pressSeen = key;
	});
	// A clock for "… ago" and the day's line, which move on with nothing new.
	let now = $state(new Date());
	$effect(() => {
		const t = setInterval(() => (now = new Date()), 30_000);
		return () => clearInterval(t);
	});
	const motions = $derived(motionToday(fetched, live, now));
	const times = $derived(motions.length === 1 ? '1 time' : `${motions.length} times`);
	const dayFraction = (iso) => {
		const d = new Date(iso);
		return (d.getHours() * 60 + d.getMinutes()) / 1440;
	};

	const buttons = $derived(Array.isArray(a.buttons) ? a.buttons : []);
	/** Each button's last press: from history, those seen since, and now. */
	const lastOf = $derived(
		lastPresses(buttons, presses, livePresses, a.last_press ? [{ at: a.last_pressed_at ?? dev?.last_seen, value: a.last_press }] : [])
	);

	let error = $state('');
	// Another device's panel says nothing of the last one's failure.
	let shown;
	$effect.pre(() => {
		const id = deviceId;
		untrack(() => {
			if (shown !== undefined && id !== shown) error = '';
			shown = id;
		});
	});
	async function send(body) {
		const sensor = deviceId;
		error = '';
		const r = await hc.command(sensor, body);
		if (deviceId === sensor && !r.ok) error = r.error;
	}

	const battery = $derived(num(a.battery_pct));
	const low = $derived(batteryLow(dev, alerts));
	// Hue publishes °C, always; shown in the person's units.
	const temp = $derived(num(a.temperature) === undefined ? undefined : temperature(num(a.temperature)));
	// The sensor's own steps: 0–2 on the first motion sensors, 0–4 on newer
	// ones (the bridge reports the top as motion_sensitivity_max).
	const sens = $derived.by(() => {
		const max = num(a.motion_sensitivity_max) ?? 2;
		if (max === 2) return ['Low', 'Medium', 'High'];
		if (max === 4) return ['Lowest', 'Low', 'Medium', 'High', 'Highest'];
		return Array.from({ length: Math.max(1, max + 1) }, (_, i) => String(i));
	});
</script>

{#if dev}
	<div class="panel">
		<div class="hc-toolbar">
			{#if dev.room}<span class="hc-small">{dev.room}</span>{/if}
			<span class="hc-state {dev.available ? 'good' : 'bad'}">{dev.available ? 'Answering' : 'Not answering'}</span>
			{#if battery !== undefined}
				<span class="hc-state {low ? 'bad' : ''}">Battery {Math.round(battery)}%{low ? ', replace soon' : ''}</span>
			{/if}
		</div>
		{#if error}
			<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>
		{/if}
		{#if low}
			<div class="hc-notice bad">
				<span class="hc-notice-text"
					>Battery low{battery !== undefined ? ` (${Math.round(battery)}%)` : ''}. Hue switches take a CR2032 coin cell; motion sensors take two AAA.</span
				>
			</div>
		{/if}

		{#if kind === 'motion_sensor'}
			<div class="hc-stats">
				<div class="hc-stat">
					<span class="hc-eyebrow">Motion</span>
					<span class="hc-stat-value">{a.motion === true ? 'Now' : 'None'}</span>
					<span class="hc-small"
						>{#if a.motion === true}<span class="hc-state on">Right now</span>{:else}{motions.length ? `Last ${ago(motions.at(-1).at, now)}` : 'None since midnight'}{/if}</span
					>
				</div>
				{#if temp}
					<div class="hc-stat">
						<span class="hc-eyebrow">Temperature</span>
						<span class="hc-stat-value hc-num">{temp.n}°</span>
						<span class="hc-small">{temp.unit}</span>
					</div>
				{/if}
				{#if num(a.illuminance) !== undefined}
					<div class="hc-stat">
						<span class="hc-eyebrow">Light level</span>
						<span class="hc-stat-value hc-num">{Math.round(num(a.illuminance))}</span>
						<span class="hc-small">lux{num(a.illuminance) < 20 ? ' · dark' : num(a.illuminance) < 200 ? ' · dim' : ''}</span>
					</div>
				{/if}
			</div>

			<section class="hc-panel">
				<div class="hc-panel-head"><h3>Motion today</h3><span class="hc-small hc-num">{times}</span></div>
				<div class="hc-panel-body">
					<div class="hc-day">
						<div class="hc-day-bar" role="img" aria-label={`Motion ${times} today`}>
							{#each motions as m, i (i)}<span style:left={`${dayFraction(m.at) * 100}%`}></span>{/each}
							<i style:left={`${dayFraction(now.toISOString()) * 100}%`}></i>
						</div>
						<div class="hc-day-ticks"><span>Midnight</span><span>Noon</span><span>Midnight</span></div>
					</div>
				</div>
			</section>

			<section class="hc-panel">
				<div class="hc-panel-head"><h3>How it senses</h3></div>
				<ul class="hc-list">
					{#if num(a.motion_sensitivity) !== undefined}
						<li class="hc-item">
							<span class="hc-item-body">Sensitivity</span>
							<span class="hc-seg" role="group" aria-label="Sensitivity"
								>{#each sens as label, i (i)}<button aria-pressed={a.motion_sensitivity === i} onclick={() => send({ motion_sensitivity: i })}>{label}</button>{/each}</span
							>
						</li>
					{/if}
					<li class="hc-item">
						<span class="hc-item-body"
							>Motion sensing<span class="hc-small">Pausing stops its motion, temperature and light level together, as the Hue app does.</span></span
						>
						<span class="hc-seg" role="group" aria-label="Motion sensing">
							<button aria-pressed={a.enabled !== false} onclick={() => send({ enabled: true })}>On</button>
							<button aria-pressed={a.enabled === false} onclick={() => send({ enabled: false })}>Paused</button>
						</span>
					</li>
				</ul>
			</section>
		{:else if kind === 'button'}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h3>Its buttons</h3>
					{#if a.last_pressed_at}<span class="hc-small">Last pressed {ago(a.last_pressed_at, now)}</span>{/if}
				</div>
				<div class="hc-panel-body stack">
					<div class="buttons">
						{#each buttons as b (b)}
							<div class="btn" class:last={a.last_button === b}>
								<b>{b}</b>
								<span class="hc-small">{lastOf[b] ? `${lastOf[b].how} · ${ago(lastOf[b].at, now)}` : 'Not pressed yet'}</span>
							</div>
						{/each}
					</div>
					<p class="hc-small">
						Each button is told apart, so an automation can start on “{buttons[1] ?? 'a button'} held” rather than on any press.
					</p>
				</div>
			</section>
		{:else}
			<div class="hc-stats">
				<div class="hc-stat" class:bad={!!a.tampered}>
					<span class="hc-eyebrow">Door</span>
					<span class="hc-stat-value">{a.open === true ? 'Open' : a.open === false ? 'Closed' : 'Not known yet'}</span>
					{#if a.tampered}<span class="hc-small">Tampered with</span>{:else if a.open === true}<span class="hc-small"
							><span class="hc-state on">Open now</span></span
						>{/if}
				</div>
			</div>
		{/if}
	</div>
{/if}

<style>
	.panel,
	.stack {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.stack {
		gap: var(--space-3);
	}
	.hc-item-body .hc-small {
		display: block;
	}
	/* A moment of motion is a mark, not a span of time. */
	.hc-day-bar > span {
		width: 4px;
		margin-left: -2px;
		border: 0;
		background: var(--state-on);
	}
	.buttons {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: var(--space-3);
	}
	.btn {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		padding: var(--space-3);
		border-radius: var(--r-m);
		border: 1px solid var(--line);
	}
	.btn.last {
		border-color: var(--ink);
		box-shadow: inset 0 0 0 1px var(--ink);
	}
</style>
