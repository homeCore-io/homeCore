<svelte:options
	customElement={{
		tag: 'hc-hue-light',
		props: { host: { type: 'Object' }, deviceId: { type: 'String', attribute: 'device-id' } }
	}}
/>

<!-- A Hue light's panel: brightness; white, colour or its gradient; Hue's
     effects; its room's scenes; and what it is. -->
<script>
	import { untrack } from 'svelte';
	import Wheel from './lib/Wheel.svelte';
	import Scenes from './lib/SceneTiles.svelte';
	import {
		adopt,
		colourName,
		effectName,
		gradientPoints,
		glowOf,
		hexToXy,
		isWhite,
		kelvinToHex,
		num,
		whiteNow,
		scenesOf,
		swatchOf,
		xyToHex
	} from './lib/hue.js';

	let { host: hc, deviceId } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const light = $derived(devices.find((d) => d.device_id === deviceId));
	const a = $derived(light?.attributes ?? {});
	const name = $derived(light ? hc.devices.label(light) : '');

	// What it can do.
	const canColour = $derived(a.supports_color_xy === true);
	const canWhite = $derived(a.supports_color_temp === true);
	const points = $derived(num(a.gradient_points_capable) ?? 0);
	const effects = $derived((Array.isArray(a.effect_values) ? a.effect_values : []).filter((e) => e !== 'no_effect'));
	const kMin = $derived(num(a.color_temp_min) ?? 2000);
	const kMax = $derived(num(a.color_temp_max) ?? 6500);

	const bri = $derived(Math.round(num(a.brightness_pct) ?? 0));

	// Which kind of light it is showing; a person's tab choice wins until the
	// light says otherwise.
	let chosen = $state(null);
	const showing = $derived(a.color_mode === 'gradient' ? 'gradient' : isWhite(a) ? 'white' : 'colour');
	const tab = $derived(chosen ?? showing);
	// Once the light reports another kind (a colour picked, a scene set it
	// white), the tab follows the light again.
	let seen = null;
	$effect(() => {
		if (seen !== null && showing !== seen) chosen = null;
		seen = showing;
	});

	let error = $state('');
	// `to` is the light a change was started for: a send that waited out a
	// debounce goes there, and says nothing once the panel shows another.
	async function send(body, to = deviceId) {
		if (to === deviceId) error = '';
		const r = await hc.command(to, body);
		if (!r.ok && to === deviceId) error = r.error;
	}
	const power = () => send({ on: !a.on });
	// A scene the bridge refused, said only while the panel still shows the
	// light it was tapped on.
	const sceneError = (to) => (e) => {
		if (to === deviceId) error = e;
	};

	let kHeld = $state(null);
	const kelvin = $derived(kHeld ?? num(a.color_temp) ?? 2700);
	// A change waiting out its debounce, sent at once when the panel moves
	// to another light (the next light's change would cancel it).
	let kTimer, kFlush;
	function white(k) {
		kHeld = k;
		clearTimeout(kTimer);
		const to = deviceId;
		kFlush = async () => {
			kFlush = null;
			await send({ on: true, color_temp: k, transition_ms: 400 }, to);
			if (to === deviceId) kHeld = null;
		};
		kTimer = setTimeout(() => kFlush?.(), 150);
	}
	const WHITES = [
		['Candlelight', 2200],
		['Warm', 2700],
		['Neutral', 4000],
		['Cool', 5000],
		['Daylight', 6500]
	];
	const whites = $derived(WHITES.filter(([, k]) => k >= kMin - 100 && k <= kMax + 100));

	const colourNow = $derived(a.color_xy && !isWhite(a) ? xyToHex(a.color_xy.x, a.color_xy.y) : '#ff8a3d');
	const colour = (hex) => send({ on: true, color_xy: hexToXy(hex), transition_ms: 400 });

	// A gradient's points: the light's own, padded to what it can show.
	let point = $state(0);
	const gradient = $derived(
		gradientPoints(Array.isArray(a.gradient_points) ? a.gradient_points.map((p) => xyToHex(p.x, p.y)) : [], points, colourNow)
	);
	function gradientColour(hex) {
		const next = gradient.slice();
		next[point] = hex;
		send({ on: true, gradient_points: next.map(hexToXy) });
	}

	const effect = $derived(typeof a.effect === 'string' ? a.effect : 'no_effect');
	const running = $derived(effect !== 'no_effect');
	let speedHeld = $state(null);
	const speed = $derived(speedHeld ?? Math.round((num(a.dynamic_speed) ?? 0.5) * 100));
	let sTimer, sFlush;
	function setSpeed(v) {
		speedHeld = v;
		clearTimeout(sTimer);
		const to = deviceId;
		// With the running effect: a newer lamp takes an effect's speed only
		// with the effect itself, and alone it did nothing.
		const body = running ? { effect, dynamic_speed: v / 100 } : { dynamic_speed: v / 100 };
		sFlush = async () => {
			sFlush = null;
			await send(body, to);
			if (to === deviceId) speedHeld = null;
		};
		sTimer = setTimeout(() => sFlush?.(), 200);
	}

	// The app reuses this panel for another light: what was held, chosen or
	// said for the last one goes. A change still waiting is sent to the light
	// it was made on now; one waiting when the panel closes is dropped.
	let shown;
	$effect.pre(() => {
		const id = deviceId;
		untrack(() => {
			if (shown !== undefined && id !== shown) {
				clearTimeout(kTimer);
				clearTimeout(sTimer);
				kFlush?.();
				sFlush?.();
				error = '';
				kHeld = null;
				speedHeld = null;
				point = 0;
				chosen = null;
				seen = null;
			}
			shown = id;
		});
	});
	$effect(() => () => {
		clearTimeout(kTimer);
		clearTimeout(sTimer);
	});

	const scenes = $derived(scenesOf(devices, a.room_rid));
	const bridge = $derived(devices.find((d) => d.device_type === 'bridge' && d.attributes.bridge_id === a.bridge_id));
	const update = $derived(
		{ ready_to_install: 'an update is ready in the Hue app', installing: 'updating now', update_pending: 'an update is on its way', no_update: 'up to date' }[a.update_state] ?? ''
	);
	const stateLine = $derived.by(() => {
		if (!light) return '';
		if (!light.available) return 'Not answering the bridge';
		// Off is said by the app's panel above; saying it again here stood alone.
		if (!a.on) return '';
		// What the light shows, not the tab a person has open; a white the
		// light has not reported in Kelvin is just "white".
		const what = running ? effectName(effect) : showing === 'white' ? whiteNow(a) : showing;
		return `On · ${bri}% · ${what}`;
	});
</script>

{#if light}
	<div class="panel">
		<!-- The app's panel above has its name, power, brightness and warmth. -->
		<div class="hc-toolbar">
			<span class="hc-small grow">{[a.product_name, stateLine].filter(Boolean).join(' · ')}</span>
			{#if a.supports_identify}
				<button class="hc-btn small" onclick={() => send({ action: 'identify' })}>Identify</button>
			{/if}
		</div>
		{#if error}
			<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>
		{/if}

		<div class="cols">
			<div class="main">
				{#if (canWhite && canColour) || points > 1 || canColour}
					<section class="hc-panel">
						<div class="hc-panel-head">
							<h3>Light</h3>
							{#if canColour}
								<span class="hc-seg" role="group" aria-label="Kind of light">
									{#if canWhite}<button aria-pressed={tab === 'white'} onclick={() => (chosen = 'white')}>White</button>{/if}
									<button aria-pressed={tab === 'colour'} onclick={() => (chosen = 'colour')}>Color</button>
									{#if points > 1}<button aria-pressed={tab === 'gradient'} onclick={() => (chosen = 'gradient')}>Gradient</button>{/if}
								</span>
							{/if}
						</div>
						<div class="hc-panel-body stack">
							{#if tab === 'white' && canWhite}
								<span class="hc-small">From {kMin} K, warm, to {kMax} K, cool, or one of these:</span>
								<span class="hc-toolbar">
									{#each whites as [label, k] (k)}
										<button class="hc-chip" class:on={Math.abs(kelvin - k) < 150} aria-pressed={Math.abs(kelvin - k) < 150} onclick={() => white(Math.min(kMax, Math.max(kMin, k)))}
											><span class="dot" style:background={kelvinToHex(k)}></span>{label}</button
										>
									{/each}
								</span>
							{:else if tab === 'colour'}
								<div class="colour">
									<Wheel value={colourNow} onpick={colour} />
									<div class="swatches">
										<span class="hc-eyebrow">From its room's scenes</span>
										<span class="grid">
											{#each [...new Set(scenes.flatMap((s) => s.attributes.palette ?? []))].slice(0, 12) as hex (hex)}
												<button class="sw" style:background={hex} aria-label={`Color ${colourName(hex)}`} onclick={() => colour(hex)}></button>
											{/each}
										</span>
									</div>
								</div>
							{:else if tab === 'gradient'}
								<div class="strip" style:background={`linear-gradient(90deg, ${gradient.join(', ')})`}></div>
								<span class="points">
									{#each gradient as hex, i (i)}
										<button class="point" class:on={point === i} aria-pressed={point === i} onclick={() => (point = i)}>
											<span style:background={hex}></span>
											<span class="hc-small">Point {i + 1}</span>
										</button>
									{/each}
								</span>
								<Wheel value={gradient[point]} onpick={gradientColour} />
								<p class="hc-small">This lamp shows up to {points} colors along its length. Tap a point, then its color.</p>
							{/if}
						</div>
					</section>
				{/if}

				{#if effects.length}
					<section class="hc-panel">
						<div class="hc-panel-head">
							<h3>Effects</h3>
							{#if running}<span class="hc-state on">{effectName(effect)}</span>{/if}
						</div>
						<div class="hc-panel-body stack">
							<span class="hc-toolbar">
								<button class="hc-chip" class:on={!running} aria-pressed={!running} onclick={() => send({ effect: 'no_effect' })}>None</button>
								{#each effects as e (e)}
									<button class="hc-chip" class:on={effect === e} aria-pressed={effect === e} onclick={() => send({ on: true, effect: e })}>{effectName(e)}</button>
								{/each}
							</span>
							{#if running}
								<label class="hc-field">
									<span class="speed"><span class="hc-label">Speed</span><span class="hc-small hc-num">{speed}%</span></span>
									<input type="range" min="0" max="100" value={speed} aria-label="Effect speed" oninput={(e) => setSpeed(+e.currentTarget.value)} />
								</label>
							{/if}
						</div>
					</section>
				{/if}
			</div>

			<div class="side">
				{#if scenes.length}
					<section class="hc-panel">
						<div class="hc-panel-head"><h3>{a.room_name ?? 'Its room'}'s scenes</h3></div>
						<div class="hc-panel-body">
							<Scenes {hc} {scenes} onstart={() => (error = '')} onerror={sceneError(deviceId)} />
						</div>
					</section>
				{/if}
				<section class="hc-panel">
					<div class="hc-panel-head"><h3>About it</h3></div>
					<dl class="hc-kv">
						{#if a.product_name}<dt>Model</dt><dd>{a.product_name}{a.model_id ? ` · ${a.model_id}` : ''}</dd>{/if}
						{#if bridge}<dt>Bridge</dt><dd>{hc.devices.label(bridge)}</dd>{/if}
						<dt>Signal</dt>
						<dd>
							<span class="hc-state {light.available ? 'good' : 'bad'}">{light.available ? 'Connected' : 'Not answering'}</span>
							{#if !light.available}<span class="hc-small">Switched off at the wall?</span>{/if}
						</dd>
						{#if a.sw_version}<dt>Software</dt><dd class="hc-num">{a.sw_version}{update ? ` · ${update}` : ''}</dd>{/if}
					</dl>
				</section>
			</div>
		</div>
	</div>
{/if}

<style>
	.panel {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	.cols {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: var(--space-4);
	}
	@container (min-width: 760px) {
		.cols {
			grid-template-columns: minmax(0, 1.7fr) minmax(0, 1fr);
			align-items: start;
		}
	}
	.main,
	.side,
	.stack {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		min-width: 0;
	}
	.stack {
		gap: var(--space-3);
	}
	.grow {
		flex: 1;
		min-width: 0;
	}
	input[type='range'] {
		width: 100%;
	}
	.speed {
		display: flex;
		justify-content: space-between;
		align-items: baseline;
	}
	.dot {
		width: 14px;
		height: 14px;
		border-radius: 50%;
		border: 1px solid var(--card-line);
	}
	.colour {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-5, 20px);
		align-items: center;
	}
	.swatches {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		flex: 1;
		min-width: 200px;
	}
	.grid {
		display: grid;
		grid-template-columns: repeat(6, minmax(0, 1fr));
		gap: var(--space-2);
	}
	.sw {
		height: var(--control);
		border-radius: var(--r-m);
		border: 1px solid var(--card-line);
		cursor: pointer;
	}
	.strip {
		height: 52px;
		border-radius: var(--r-m);
	}
	.points {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(90px, 1fr));
		gap: var(--space-2);
	}
	.point {
		display: flex;
		flex-direction: column;
		gap: 6px;
		padding: var(--space-2);
		border-radius: var(--r-m);
		border: 1px solid var(--line);
		background: var(--surface);
		text-align: left;
		cursor: pointer;
	}
	.point.on {
		border-color: var(--ink);
		box-shadow: inset 0 0 0 1px var(--ink);
	}
	.point span:first-child {
		height: 28px;
		border-radius: var(--r-s);
	}
</style>
