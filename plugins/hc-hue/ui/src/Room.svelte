<svelte:options
	customElement={{
		tag: 'hc-hue-room',
		props: { host: { type: 'Object' }, deviceId: { type: 'String', attribute: 'device-id' } }
	}}
/>

<!-- A Hue room or zone's panel: its scenes, the whole room at once, and
     each of its lights. -->
<script>
	import { untrack } from 'svelte';
	import Wheel from './lib/Wheel.svelte';
	import Scenes from './lib/SceneTiles.svelte';
	import { adopt, FADES, fadeWords, hexToXy, kelvinToHex, num, runningIn, scenesOf, swatchOf } from './lib/hue.js';

	let { host: hc, deviceId } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const room = $derived(devices.find((d) => d.device_id === deviceId));
	const a = $derived(room?.attributes ?? {});
	const lights = $derived(
		(Array.isArray(a.light_ids) ? a.light_ids : [])
			.map((id) => devices.find((d) => d.device_id === id))
			.filter(Boolean)
	);
	const on = $derived(lights.filter((l) => l.attributes.on).length);
	const scenes = $derived(scenesOf(devices, a.group_rid));
	const running = $derived(runningIn(devices, a.group_rid));

	// The zones its lights are also in (and, for a zone, the rooms), from
	// the plugin: a zone need not be a device to be worth naming.
	let groups = $state([]);
	$effect(() => {
		if (hc) void hc.query('rooms').then((r) => (groups = r.ok ? (r.data.rooms ?? []) : []));
	});
	const mine = $derived(new Set(Array.isArray(a.light_ids) ? a.light_ids : []));
	const overlapping = $derived(
		groups.filter((g) => g.id !== a.group_rid && (g.light_ids ?? []).some((id) => mine.has(id)))
	);

	// Scenes of its own: save how it is now, rename one, delete one.
	let saving = $state(false);
	let newName = $state('');
	let editing = $state(false);
	// A scene being saved: Save takes no second click or Enter until the
	// bridge answers, which made the same scene twice.
	let storing = $state(false);
	async function saveScene() {
		const name = newName.trim();
		if (!name || storing) return;
		storing = true;
		try {
			if (await send(deviceId, { action: 'save_scene', name })) {
				newName = '';
				saving = false;
			}
		} finally {
			storing = false;
		}
	}
	async function rename(s, name) {
		name = name.trim();
		if (name && name !== s.name) await send(s.device_id, { action: 'rename', name });
	}
	async function remove(s) {
		const ok = await hc.ui.confirm({
			title: `Delete “${hc.devices.label(s)}”?`,
			body: 'It goes from the Hue bridge, so the Hue app loses it too. Automations that apply it stop doing so.',
			go: 'Delete',
			danger: true
		});
		if (ok) await send(s.device_id, { action: 'delete' });
	}

	let dynamic = $state(false);
	let fade = $state(400);

	let error = $state('');
	// An answer for a room no longer shown says nothing on this one.
	async function send(id, body) {
		const room = deviceId;
		error = '';
		const r = await hc.command(id, body);
		if (deviceId !== room) return false;
		if (!r.ok) error = r.error;
		return r.ok;
	}
	// The whole room at once, with a short fade of its own: the fade picked
	// is the scenes', and a 30 min one made All off take 30 min.
	const all = (body) => send(deviceId, { ...body, transition_ms: 400 });
	// A scene the bridge refused, said only while the panel still shows the
	// room it was tapped in.
	const sceneError = (room) => (e) => {
		if (room === deviceId) error = e;
	};

	let picking = $state(false);

	// The app reuses this panel for another room: what was being typed,
	// edited or said for the last one goes.
	let shown;
	$effect.pre(() => {
		const id = deviceId;
		untrack(() => {
			if (shown !== undefined && id !== shown) {
				error = '';
				saving = false;
				newName = '';
				editing = false;
				picking = false;
			}
			shown = id;
		});
	});
	const kind = $derived(a.group_kind === 'zone' ? 'Hue zone' : 'Hue room');
</script>

{#if room}
	<div class="panel">
		<!-- The app's panel above has its name, power, brightness and warmth. -->
		<div class="hc-toolbar">
			<span class="hc-small">{kind} · {lights.length} light{lights.length === 1 ? '' : 's'}, {on} on</span>
			{#if running}<span class="hc-state on">{hc.devices.label(running)}</span>{/if}
		</div>
		{#if error}
			<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>
		{/if}

		<div class="cols">
			<div class="main">
				<section class="hc-panel">
					<div class="hc-panel-head">
						<h3>Scenes</h3>
						<span class="hc-toolbar">
							<button class="hc-btn small" aria-expanded={saving} onclick={() => (saving = !saving)}>Save as a scene</button>
							{#if scenes.length}
								<button class="hc-btn small" class:quiet={!editing} onclick={() => (editing = !editing)}>{editing ? 'Done' : 'Rename or delete'}</button>
							{/if}
						</span>
					</div>
					<div class="hc-panel-body stack">
						{#if saving}
							<form
								class="hc-toolbar"
								onsubmit={(e) => {
									e.preventDefault();
									void saveScene();
								}}
							>
								<input class="hc-input grow" bind:value={newName} placeholder="Its name" aria-label="Name of the new scene" />
								<button class="hc-btn go" type="submit" disabled={storing}>{storing ? 'Saving' : 'Save how it is now'}</button>
							</form>
						{/if}
						{#if !scenes.length}
							<p class="hc-small">No scenes yet: set its lights as you like them and save them as one.</p>
						{:else if editing}
							<ul class="edit">
								{#each scenes as s (s.device_id)}
									<li>
										{#if s.attributes.smart}
											<span class="grow"><b>{hc.devices.label(s)}</b><span class="hc-small">A smart scene: change it in the Hue app</span></span>
										{:else}
											<input
												class="hc-input grow"
												value={s.name}
												aria-label={`Name of ${s.name}`}
												onchange={(e) => rename(s, e.currentTarget.value)}
											/>
											<button class="hc-btn small danger" onclick={() => remove(s)}>Delete</button>
										{/if}
									</li>
								{/each}
							</ul>
						{:else}
							<Scenes {hc} {scenes} columns={4} options={{ dynamic, transition_ms: fade }} onstart={() => (error = '')} onerror={sceneError(deviceId)} />
						{/if}
						{#if scenes.length}
							<span class="hc-toolbar">
								<label class="check"><input type="checkbox" role="switch" class="hc-switch" bind:checked={dynamic} />Keep their colors moving</label>
								<label class="check"
									>Fade in over
									<select class="hc-select" bind:value={fade}>
										{#each FADES as ms (ms)}<option value={ms}>{fadeWords(ms)}</option>{/each}
									</select></label
								>
							</span>
						{/if}
					</div>
				</section>

				<section class="hc-panel">
					<div class="hc-panel-head"><h3>All its lights</h3></div>
					<div class="hc-panel-body stack">
						<span class="hc-toolbar">
							<button class="hc-btn" onclick={() => all({ on: false })}>All off</button>
							{#if a.supports_color_temp}
								<button class="hc-btn" onclick={() => all({ on: true, color_temp: 2700 })}><span class="dot" style:background={kelvinToHex(2700)}></span>All warm white</button>
								<button class="hc-btn" onclick={() => all({ on: true, color_temp: 5000 })}><span class="dot" style:background={kelvinToHex(5000)}></span>All cool white</button>
							{/if}
							{#if a.supports_color_xy}
								<button class="hc-btn" aria-expanded={picking} onclick={() => (picking = !picking)}><span class="dot rainbow"></span>All one color</button>
							{/if}
						</span>
						{#if picking}
							<Wheel onpick={(hex) => all({ on: true, color_xy: hexToXy(hex) })} />
						{/if}
					</div>
				</section>
			</div>

			<div class="side">
				<section class="hc-panel">
					<div class="hc-panel-head"><h3>Its lights</h3><span class="hc-small hc-num">{lights.length}</span></div>
					<ul class="hc-list">
						{#each lights as l (l.device_id)}
							<li class="hc-item">
								<span class="sw" style:background={swatchOf(l.attributes)}></span>
								<span class="hc-item-body">
									<button class="link" onclick={() => hc.ui.openDevice(l.device_id)}>{hc.devices.label(l)}</button>
									<span class="hc-state {!l.available ? 'bad' : l.attributes.on ? 'on' : ''}"
										>{!l.available ? 'Not answering' : l.attributes.on ? `On · ${Math.round(num(l.attributes.brightness_pct) ?? 0)}%` : 'Off'}</span
									>
								</span>
								<input
									type="checkbox"
									role="switch"
									class="hc-switch"
									checked={!!l.attributes.on}
									aria-label={`${hc.devices.label(l)}`}
									onchange={(e) => {
										// The switch shows what the light says, not the click.
										e.currentTarget.checked = !!l.attributes.on;
										send(l.device_id, { on: !l.attributes.on });
									}}
								/>
							</li>
						{/each}
					</ul>
				</section>
				{#if overlapping.length}
					<section class="hc-panel">
						<div class="hc-panel-head"><h3>{a.group_kind === 'zone' ? 'Its lights are in' : 'Also in zones'}</h3></div>
						<ul class="hc-list">
							{#each overlapping as g (g.id)}
								<li class="hc-item">
									<span class="hc-item-body">
										{#if g.device_id}<button class="link" onclick={() => hc.ui.openDevice(g.device_id)}>{g.name}</button>{:else}{g.name}{/if}
										<span class="hc-small">{g.kind} · {(g.light_ids ?? []).filter((id) => mine.has(id)).length} of these lights</span>
									</span>
								</li>
							{/each}
						</ul>
						<p class="hc-small note">A Hue zone groups lights across rooms; each has its own scenes.</p>
					</section>
				{/if}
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
	.check {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		font-size: var(--text-body);
	}
	.dot {
		width: 14px;
		height: 14px;
		border-radius: 50%;
		border: 1px solid var(--card-line);
	}
	.rainbow {
		/* style-guard: data */
		background: conic-gradient(#f00, #ff0, #0f0, #0ff, #00f, #f0f, #f00);
	}
	.edit {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}
	.edit li {
		display: flex;
		align-items: center;
		gap: var(--space-3);
	}
	.edit .hc-small,
	.hc-item-body .hc-small,
	.hc-item-body .hc-state {
		display: flex;
		font-size: var(--text-small);
		font-weight: 500;
	}
	.sw {
		width: 32px;
		height: 32px;
		border-radius: var(--r-m);
		border: 1px solid var(--card-line);
		flex: none;
	}
	.link {
		display: block;
		border: none;
		background: none;
		padding: 0;
		font: inherit;
		font-weight: 600;
		color: inherit;
		text-align: left;
		cursor: pointer;
	}
	.link:hover {
		color: var(--accent);
	}
	.note {
		padding: 0 var(--space-4) var(--space-3);
	}
</style>
