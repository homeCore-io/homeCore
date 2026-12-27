<!-- One thermostat on its plugin's Overview: its dial, its name and room,
     what it is doing, and its temperature over the last 24 hours with the
     times it ran shaded. Pressing it opens the device. The same tile in
     hc-thermostat, hc-nuheat and hc-mysa (see lib/dial.js).

     The history is read once for the thermostat, then each new reading is
     added to the line as it arrives: nothing is read again on a change. -->
<script>
	import { untrack } from 'svelte';
	import Dial from './Dial.svelte';
	import { at, dayLine, runBars, runsOf, scaleOf } from './dial.js';

	let {
		hc,
		deviceId = '',
		name = '',
		room = '',
		/** heat | cool | off | away */
		tone = 'heat',
		/** Running now: the dial lights up. */
		active = false,
		/** The state tag: its look (on, info, off, bad) and its word. */
		tag = 'off',
		word = '',
		/** Said in the dial in place of "set to": "Off", "No answer". */
		dialWord = '',
		caption = '',
		/** °C, as homeCore keeps them. */
		tempC = undefined,
		targetC = undefined,
		/** A temperature in °C as the person reads it: (c) => "70°F". */
		show = (c) => `${c}°C`,
		/** The same for what it is set to, where that reads differently (whole degrees); `show` when not given. */
		showTarget = undefined,
		line = '',
		chips = [],
		note = '',
		/** The attribute whose history says when it ran, and the value that means running. */
		runAttr = '',
		runOn = true
	} = $props();

	const DAY = 86_400_000;
	const W = 300;
	const H = 56;

	// Plain values, so a change elsewhere on the device starts nothing here.
	const id = $derived(deviceId);
	const attr = $derived(runAttr);
	const live = $derived(typeof tempC === 'number' && Number.isFinite(tempC) ? tempC : undefined);
	const set = $derived(typeof targetC === 'number' && Number.isFinite(targetC) ? targetC : undefined);

	let temps = $state.raw([]);
	let ran = $state.raw([]);
	let loaded = $state(false);
	let failed = $state('');
	let now = $state(Date.now());

	$effect(() => {
		if (!hc || !id) return;
		const runs = attr;
		let gone = false;
		let again;
		async function read() {
			const from = new Date(Date.now() - DAY).toISOString();
			const [t, r] = await Promise.all([
				hc.devices.history(id, 'temperature', { from, limit: 2000 }),
				runs ? hc.devices.history(id, runs, { from, limit: 2000 }) : Promise.resolve({ ok: true, data: [] })
			]);
			if (gone) return;
			if (!t.ok || !r.ok) {
				// Said under the dial, and asked again in a minute.
				failed = (!t.ok ? t.error : r.error) || 'homeCore gave no reason';
				again = setTimeout(read, 60_000);
				return;
			}
			failed = '';
			temps = t.data.map((p) => ({ at: Date.parse(p.at), v: p.value })).filter((p) => Number.isFinite(p.at) && typeof p.v === 'number');
			ran = r.data;
			now = Date.now();
			loaded = true;
		}
		loaded = false;
		temps = [];
		ran = [];
		void read();
		return () => {
			gone = true;
			clearTimeout(again);
		};
	});

	// A new reading joins the line; a change of running joins the shading.
	$effect(() => {
		const v = live;
		if (v === undefined || !loaded) return;
		untrack(() => {
			if (temps.at(-1)?.v === v) return;
			now = Date.now();
			temps = [...temps, { at: now, v }];
		});
	});
	let was;
	$effect(() => {
		const on = active;
		if (!loaded || !attr) return;
		untrack(() => {
			const last = ran.at(-1);
			const before = last ? last.value === runOn : (was ?? on);
			was = on;
			if (before === on) return;
			now = Date.now();
			// On since before the history shows it, and off now: the whole stretch ran.
			const lead = !last && before ? [{ at: new Date(now - DAY).toISOString(), value: runOn }] : [];
			ran = [...ran, ...lead, { at: new Date(now).toISOString(), value: on ? runOn : null }];
		});
	});
	// The window slides on, a minute at a time.
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 60_000);
		return () => clearInterval(t);
	});

	const scale = $derived(scaleOf([live, set]));
	const nowAt = $derived(at(live, scale));
	const targetAt = $derived(tone === 'off' ? null : at(set, scale));
	const day = $derived(dayLine(live === undefined ? temps : [...temps, { at: now, v: live }], { from: now - DAY, to: now, width: W, height: H, target: set }));
	const bars = $derived(attr ? runBars(runsOf(ran, (v) => v === runOn, now - DAY, now, active && !ran.length), now - DAY, now, W) : []);
	const nowText = $derived(live === undefined ? '' : show(live));
	const targetText = $derived(set === undefined ? '' : (showTarget ?? show)(set));
	const range = $derived(day.count > 1 ? `${show(day.low)} to ${show(day.high)}` : '');
	const said = $derived(
		[name, room, word, nowText && `now ${nowText}`, tone !== 'off' && targetText && `set to ${targetText}`].filter(Boolean).join(', ')
	);
</script>

<button type="button" class={['tile', tone, { lit: active }]} onclick={() => hc.ui.openDevice(id)} aria-label="{said}. Open it.">
	<span class="in">
	<span class="face">
		<Dial now={nowText} target={tone === 'off' ? '' : targetText} {nowAt} {targetAt} {tone} {active} {caption} word={dialWord} />
	</span>
	<span class="body">
		<span class="head">
			<span class="names">
				<strong>{name}</strong>
				{#if room}<span class="hc-small">{room}</span>{/if}
			</span>
			<span class="hc-state tag {tag}">{word}</span>
		</span>
		{#if note}<span class="note">{note}</span>{/if}
		{#if line}<span class="hc-small line">{line}</span>{/if}
		{#if chips.length}
			<span class="chips">{#each chips as c (c)}<span class="chip">{c}</span>{/each}</span>
		{/if}
		<span class="day">
			<span class="day-head"><span class="hc-eyebrow">Last 24 hours</span>{#if range}<span class="hc-small">{range}</span>{/if}</span>
			<span class="plot">
				<svg viewBox="0 0 {W} {H}" preserveAspectRatio="none" aria-hidden="true">
					{#each bars as b, i (i)}<rect class="ran" x={b.x} width={b.w} y="0" height={H} />{/each}
					{#if day.targetY !== null && tone !== 'off'}<line class="target" x1="0" x2={W} y1={day.targetY} y2={day.targetY} />{/if}
					{#if day.line}
						<path class="area" d={day.area} />
						<path class="temp" d={day.line} />
					{/if}
				</svg>
				{#if failed}
					<span class="say bad" role="alert">Couldn’t read its history: {failed}. Trying again in a minute.</span>
				{:else if !loaded}
					<span class="say">Reading its history</span>
				{:else if day.count < 2}
					<span class="say">No readings in the last 24 hours yet</span>
				{/if}
			</span>
			<span class="ends" aria-hidden="true"><span>24 h ago</span><span>12 h</span><span>now</span></span>
		</span>
	</span>
	</span>
</button>

<style>
	.tile {
		--c: var(--state-on);
		container-type: inline-size;
		display: block;
		min-width: 0;
		padding: 0;
		border: 1px solid var(--line);
		border-radius: var(--r-l);
		background: var(--surface);
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
		overflow: hidden;
		transition: border-color 0.2s;
	}
	.tile.cool {
		--c: var(--state-info);
	}
	.tile.off,
	.tile.away {
		--c: var(--ink-muted);
	}
	.tile:hover {
		border-color: var(--line-strong);
	}
	.tile:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	/* Running: a warm (or cool) wash from the dial's corner. */
	.tile.lit {
		border-color: color-mix(in srgb, var(--c) 45%, var(--line));
		background: radial-gradient(120% 90% at 0% 0%, color-mix(in srgb, var(--c) 14%, transparent), transparent 60%), var(--surface);
	}
	.tile.away {
		border-style: dashed;
	}
	/* The dial above the rest; beside it once the tile is wide enough. */
	.in {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
	}
	.face {
		display: flex;
		justify-content: center;
		padding: var(--space-5) var(--space-4) var(--space-2);
	}
	.body {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		min-width: 0;
		padding: var(--space-2) var(--space-4) var(--space-4);
	}
	@container (min-width: 500px) {
		.in {
			grid-template-columns: auto minmax(0, 1fr);
			align-items: center;
		}
		.face {
			padding: var(--space-5) var(--space-2) var(--space-5) var(--space-6);
		}
		.body {
			padding: var(--space-5) var(--space-5) var(--space-5) var(--space-4);
		}
	}
	.head {
		display: flex;
		align-items: flex-start;
		justify-content: space-between;
		gap: var(--space-3);
	}
	.names {
		display: flex;
		flex-direction: column;
		gap: 2px;
		min-width: 0;
	}
	.names strong {
		font-size: var(--text-row);
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	.hc-state {
		flex: none;
	}
	.line {
		color: var(--ink-2);
	}
	.note {
		font-size: var(--text-small);
		font-weight: 600;
		color: var(--state-bad-ink, var(--state-bad));
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-1) var(--space-2);
	}
	.chip {
		padding: 2px var(--space-2);
		border: 1px solid var(--line);
		border-radius: var(--r-pill);
		font-size: var(--text-small);
		color: var(--ink-2);
	}
	.day {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
	}
	.day-head {
		display: flex;
		justify-content: space-between;
		align-items: baseline;
		gap: var(--space-2);
	}
	.plot {
		position: relative;
		display: block;
		height: 56px;
		border-radius: var(--r-m);
		background: color-mix(in srgb, var(--bg) 60%, var(--surface));
		overflow: hidden;
	}
	.plot svg {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
	}
	.ran {
		fill: color-mix(in srgb, var(--c) 22%, transparent);
	}
	.target {
		stroke: var(--c);
		stroke-width: 1.500;
		stroke-dasharray: 5 5;
		vector-effect: non-scaling-stroke;
		opacity: 0.8;
	}
	.temp {
		fill: none;
		stroke: var(--ink);
		stroke-width: 1.750;
		stroke-linejoin: round;
		stroke-linecap: round;
		vector-effect: non-scaling-stroke;
	}
	.area {
		fill: color-mix(in srgb, var(--c) 12%, transparent);
	}
	.ends {
		display: flex;
		justify-content: space-between;
		font-size: var(--text-label);
		color: var(--ink-muted);
	}
	.say {
		position: absolute;
		inset: 0;
		display: grid;
		place-items: center;
		padding: 0 var(--space-3);
		font-size: var(--text-small);
		color: var(--ink-muted);
		text-align: center;
	}
	.say.bad {
		color: var(--state-bad-ink, var(--state-bad));
	}
</style>
