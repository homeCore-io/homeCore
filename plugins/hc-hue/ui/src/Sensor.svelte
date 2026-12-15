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
		<header class="titles">
			<span class="hc-quiet"
				>{[dev.room, battery !== undefined ? `battery ${Math.round(battery)} %${low ? ', replace soon' : ''}` : '', dev.available ? '' : 'not answering']
					.filter(Boolean)
					.join(' · ')}</span
			>
		</header>
		{#if error}<p class="err" role="alert">{error}</p>{/if}

		{#if kind === 'motion_sensor'}
			<section class="hc-card">
				<div class="tiles">
					<div class="tile" class:now={a.motion === true}>
						<span class="hc-label">Motion</span>
						<b class="hc-num">{a.motion === true ? 'Now' : 'None'}</b>
						<span class="hc-quiet">{a.motion === true ? 'right now' : motions.length ? `last ${ago(motions.at(-1).at, now)}` : 'none since midnight'}</span>
					</div>
					{#if temp}
						<div class="tile">
							<span class="hc-label">Temperature</span>
							<b class="hc-num">{temp.n}°</b>
							<span class="hc-quiet">{temp.unit}</span>
						</div>
					{/if}
					{#if num(a.illuminance) !== undefined}
						<div class="tile">
							<span class="hc-label">Light level</span>
							<b class="hc-num">{Math.round(num(a.illuminance))}</b>
							<span class="hc-quiet">lux{num(a.illuminance) < 20 ? ' · dark' : num(a.illuminance) < 200 ? ' · dim' : ''}</span>
						</div>
					{/if}
				</div>
				<div class="hc-head"><span class="hc-label">Motion today</span><span class="hc-num">{times}</span></div>
				<div class="day" aria-label={`Motion ${times} today`}>
					{#each motions as m, i (i)}<span style:left={`${dayFraction(m.at) * 100}%`}></span>{/each}
					<i style:left={`${dayFraction(now.toISOString()) * 100}%`}></i>
				</div>
				<div class="hc-head"><span class="hc-quiet">midnight</span><span class="hc-quiet">noon</span><span class="hc-quiet">now</span></div>
			</section>

			<section class="hc-card">
				<h3>How it senses</h3>
				{#if num(a.motion_sensitivity) !== undefined}
					<div class="hc-head">
						<span>Sensitivity</span>
						<span class="hc-row"
							>{#each sens as label, i (i)}<button class="hc-pill" class:go={a.motion_sensitivity === i} aria-pressed={a.motion_sensitivity === i} onclick={() => send({ motion_sensitivity: i })}>{label}</button>{/each}</span
						>
					</div>
				{/if}
				<div class="hc-head">
					<span>Motion sensing</span>
					<span class="hc-row">
						<button class="hc-pill" class:go={a.enabled !== false} aria-pressed={a.enabled !== false} onclick={() => send({ enabled: true })}>On</button>
						<button class="hc-pill" class:go={a.enabled === false} aria-pressed={a.enabled === false} onclick={() => send({ enabled: false })}>Paused</button>
					</span>
				</div>
				<p class="hc-quiet">Pausing stops its motion, temperature and light level together, as the Hue app does.</p>
			</section>
		{:else if kind === 'button'}
			<section class="hc-card">
				<div class="hc-head"><h3>Its buttons</h3><span class="hc-quiet">{a.last_pressed_at ? `last pressed ${ago(a.last_pressed_at, now)}` : ''}</span></div>
				<div class="buttons">
					{#each buttons as b (b)}
						<div class="btn" class:last={a.last_button === b}>
							<b>{b}</b>
							<span class="hc-quiet">{lastOf[b] ? `${lastOf[b].how} · ${ago(lastOf[b].at, now)}` : '—'}</span>
						</div>
					{/each}
				</div>
				<p class="hc-quiet">
					Each button is told apart, so an automation can start on “{buttons[1] ?? 'a button'} held” rather than on any press.
				</p>
			</section>
		{:else}
			<section class="hc-card">
				<div class="tiles">
					<div class="tile" class:now={a.open === true}>
						<span class="hc-label">Door</span>
						<b>{a.open === true ? 'Open' : a.open === false ? 'Closed' : '—'}</b>
						{#if a.tampered}<span class="hc-quiet">tampered with</span>{/if}
					</div>
				</div>
			</section>
		{/if}

		{#if low}
			<section class="hc-card warn">
				<h3>Battery low</h3>
				<p>{battery !== undefined ? `${Math.round(battery)} %. ` : ''}Hue switches take a CR2032 coin cell; motion sensors take two AAA.</p>
			</section>
		{/if}
	</div>
{/if}

<style>
	.panel {
		display: flex;
		flex-direction: column;
		gap: 16px;
	}
	.titles {
		display: flex;
		flex-direction: column;
		gap: 2px;
	}
	h2 {
		margin: 0;
		font-size: 22px;
	}
	h3 {
		margin: 0;
		font-size: 16px;
	}
	.err {
		margin: 0;
		color: var(--alert);
	}
	.tiles {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(140px, 1fr));
		gap: 10px;
	}
	.tile {
		display: flex;
		flex-direction: column;
		gap: 4px;
		padding: 12px;
		border-radius: 12px;
		border: 1px solid var(--card-line);
	}
	.tile b {
		font-size: 30px;
		font-weight: 500;
		line-height: 1.1;
	}
	.tile.now {
		background: var(--lit-bg);
		border-color: var(--lit-card-line, var(--card-line));
		color: var(--lit-ink, var(--ink));
	}
	.day {
		position: relative;
		height: 40px;
		border-radius: 8px;
		background: var(--bg);
	}
	.day span {
		position: absolute;
		top: 7px;
		bottom: 7px;
		width: 4px;
		margin-left: -2px;
		border-radius: 2px;
		background: var(--track-on, var(--accent));
	}
	.day i {
		position: absolute;
		top: 2px;
		bottom: 2px;
		width: 2px;
		background: var(--ink-muted);
	}
	.buttons {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 10px;
	}
	.btn {
		display: flex;
		flex-direction: column;
		gap: 3px;
		padding: 12px;
		border-radius: 12px;
		border: 1px solid var(--line);
	}
	.btn.last {
		border-color: var(--accent);
		box-shadow: inset 0 0 0 1px var(--accent);
	}
	.warn {
		background: var(--alert-bg);
		border-color: var(--alert-line);
	}
	.warn h3 {
		color: var(--alert);
	}
	.warn p {
		margin: 0;
	}
</style>
