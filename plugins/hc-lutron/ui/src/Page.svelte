<svelte:options customElement={{ tag: 'hc-lutron-page', props: { host: { type: 'Object' } } }} />

<!-- Lutron RA2's plugin page, inside the app's frame (which says the name,
     the version and whether the plugin runs): figures first; what needs a
     look; the scenes on the repeater's phantom buttons, lit as it lights
     them, to run; and, at the foot, what is rarely needed. The devices
     themselves are on the Devices tab (Devices.svelte). -->
<script>
	import {
		adopt,
		buttonsOf,
		listWords,
		reportsState,
		sceneGroups,
		sceneOn,
		settingsHref,
		unnamed
	} from './lib/lutron.js';

	import Board from './lib/Board.svelte';
	import Hub from './lib/Hub.svelte';
	import { levelOf, roomsOf } from './lib/board.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const of = (t) => devices.filter((d) => d.device_type === t);
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));
	const canRun = $derived(!!hc?.me.can('devices:command'));

	// The session with the repeater, from the plugin.
	let link = $state(null);
	async function status() {
		const r = await hc.query('status');
		link = r.ok ? r.data : { connected: false, error: r.error };
	}
	$effect(() => {
		if (!hc) return;
		void status();
		const t = setInterval(status, 15000);
		return () => clearInterval(t);
	});

	const scenes = $derived(of('scene'));
	const groups = $derived(sceneGroups(devices));
	const byName = (x, y) => label(x).localeCompare(label(y)) || (x.room ?? '').localeCompare(y.room ?? '');
	const keypads = $derived(of('keypad').sort(byName));
	const picos = $derived(of('pico_remote').sort(byName));
	const receivers = $derived(of('vcrx').sort(byName));

	// Keypad buttons nobody named, keypad by keypad, for the note at the
	// top — the fewest first, since those are the ones someone forgot. A
	// visor receiver's buttons are never engraved, so it is not nagged.
	const nameless = $derived(
		keypads
			.map((d) => ({ d, all: buttonsOf(d).length, missing: buttonsOf(d).filter(unnamed) }))
			.filter((x) => x.missing.length)
			.sort((x, y) => x.missing.length - y.missing.length)
	);
	const namelessWords = $derived(
		listWords(
			nameless.map((x) =>
				x.missing.length === x.all
					? `every button on ${label(x.d)}`
					: `${label(x.d)}'s button${x.missing.length === 1 ? '' : 's'} ${listWords(x.missing.map((b) => String(b.number)))}`
			)
		)
	);

	const controls = $derived([...keypads, ...picos, ...receivers]);

	// homeCore's alerts on Lutron's devices that nobody has answered.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const open = $derived((alerts ?? []).filter((x) => !x.acknowledged));

	let running = $state('');
	let error = $state('');
	async function run(s) {
		running = s.device_id;
		error = '';
		const r = await hc.command(s.device_id, { action: 'activate' });
		if (!r.ok) error = r.error;
		setTimeout(() => (running = ''), 1200);
	}
	const sceneState = (s) => (running === s.device_id ? 'Running' : sceneOn(s) ? 'On now' : 'Run');

	// The house, room by room, as the board draws it.
	const rooms = $derived(roomsOf(devices, label));

	// The figures at the top.
	const loads = $derived(devices.filter((d) => ['switch', 'light', 'fan', 'cover'].includes(d.device_type)));
	const onNow = $derived(loads.filter((d) => d.available !== false && levelOf(d) > 0).length);
	const stats = $derived([
		{
			label: 'Main repeater',
			value: !link ? 'Asking' : link.connected ? 'Connected' : 'Not connected',
			detail: link && !link.connected && link.error ? link.error : (link?.host ?? ''),
			bad: !!link && !link.connected
		},
		{
			label: 'Lights and loads',
			show: '',
			value: loads.length,
			detail: loads.length ? `${onNow} on or open now` : 'None yet',
			share: loads.length ? onNow / loads.length : 0,
			bad: false
		},
		{
			label: 'Keypads and remotes',
			show: nameless.length ? 'nameless' : '',
			value: controls.length,
			detail: nameless.length ? `${nameless.length} with buttons to name` : controls.length ? 'Every keypad button has a name' : 'None yet',
			bad: false
		},
		{
			label: 'Scenes',
			value: scenes.length,
			detail: scenes.length ? `${scenes.filter(sceneOn).length} on now` : 'None yet',
			bad: false
		}
	]);
	const goSettings = () => hc.ui.navigate(settingsHref(hc));
	const goDevices = (show) => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices${show ? `&show=${show}` : ''}`);
</script>

<div class="page">
	<section class="hc-panel hero" aria-label="Lutron at a glance">
		<Hub kind="repeater" state={!link ? 'trying' : link.connected ? 'up' : 'down'} />
		<div class="hero-words" class:bad={stats[0].bad}>
			<span class="hc-eyebrow">{stats[0].label}</span>
			<strong>{stats[0].value}</strong>
			{#if stats[0].detail}<span class="hc-small">{stats[0].detail}</span>{/if}
		</div>
		<div class="figs">
			{#each stats.slice(1) as t (t.label)}
				{#if t.show !== undefined}
					<button type="button" class="hc-stat" onclick={() => goDevices(t.show)}>
						<span class="hc-eyebrow">{t.label}</span>
						<span class="hc-stat-value">{t.value}</span>
						{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
						{#if t.share !== undefined}<span class="meter" aria-hidden="true"><i style:width={`${t.share * 100}%`}></i></span>{/if}
					</button>
				{:else}
					<div class="hc-stat">
						<span class="hc-eyebrow">{t.label}</span>
						<span class="hc-stat-value">{t.value}</span>
						{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
						{#if t.share !== undefined}<span class="meter" aria-hidden="true"><i style:width={`${t.share * 100}%`}></i></span>{/if}
					</div>
				{/if}
			{/each}
		</div>
	</section>

	{#if link && !link.connected}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>The main repeater is not connected<span class="hc-small"
					>Nothing can be commanded and nothing is heard until it is back. {link.error ?? ''}</span
				></span
			>
		</div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#each open as x (x.id)}
		<div class="hc-notice" class:bad={x.severity === 'error' || x.severity === 'critical'}>
			<span class="hc-notice-text">{x.message}</span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(x.device_id)}>Open it</button>
		</div>
	{/each}
	{#if nameless.length}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>Some keypad buttons have no name yet<span class="hc-small">{namelessWords} show as “Button N” in automations. Name them from their engravings.</span></span
			>
			{#if admin}<button class="hc-btn small" onclick={goSettings}>Name them</button>{/if}
		</div>
	{/if}

	{#if rooms.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>The house now</h2>
				<span class="hc-small">Every light and load, room by room. Tap one to open it.</span>
			</div>
			<div class="hc-panel-body">
				<Board {rooms} {label} onopen={(d) => hc.ui.openDevice(d.device_id)} />
			</div>
		</section>
	{/if}

	{#if scenes.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Scenes</h2>
				<span class="hc-small">Phantom buttons on the main repeater. The light shows which is on.</span>
			</div>
			<div class="hc-panel-body groups">
				{#each groups as g (g.name)}
					<div class="group">
						{#if groups.length > 1}<div class="hc-eyebrow">{g.name}</div>{/if}
						<div class="scenes">
							{#each g.scenes as s (s.device_id)}
								<button
									class="scene"
									class:on={sceneOn(s)}
									aria-pressed={reportsState(s) ? sceneOn(s) : undefined}
									disabled={!canRun || s.available === false}
									onclick={() => run(s)}
								>
									<span class="led" class:on={sceneOn(s)} class:none={!reportsState(s)}></span>
									<span class="words">
										<b>{label(s)}</b>
										<span class="hc-small">{sceneState(s)}</span>
									</span>
								</button>
							{/each}
						</div>
					</div>
				{/each}
			</div>
		</section>
	{/if}

	{#if !devices.length}
		<div class="hc-panel">
			<div class="hc-empty">
				<strong>No devices yet</strong>
				<span>Read the repeater's layout in Settings, check the rows, and save.</span>
				{#if admin}<button class="hc-btn go" onclick={goSettings}>Read the repeater's layout</button>{/if}
			</div>
		</div>
	{/if}

	{#if admin}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Upkeep</h2>
				<span class="hc-small">Things you rarely need</span>
			</div>
			<ul class="hc-list">
				<li class="hc-item">
					<span class="hc-item-body"
						>Read the repeater's layout again<span class="hc-small"
							>After adding, renaming or moving devices in the Lutron software. You check the rows before anything is saved.</span
						></span
					>
					<button class="hc-btn small" onclick={goSettings}>Read the layout</button>
				</li>
			</ul>
		</section>
	{/if}
</div>

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-lutron-devices host={hc}></hc-lutron-devices>{/if}

<style>
	/* Only what the shared parts leave open: the page's rhythm, the scene
	   buttons, and the small drawings of a keypad, a Pico and a receiver. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	.hero {
		display: grid;
		grid-template-columns: auto minmax(0, 1fr) minmax(0, 2.2fr);
		align-items: center;
		gap: var(--space-4);
		padding: var(--space-4);
	}
	.hero-words {
		display: flex;
		flex-direction: column;
		gap: 2px;
		min-width: 0;
	}
	.hero-words strong {
		font-size: 1.35rem;
		line-height: 1.2;
	}
	.hero-words.bad strong,
	.hero-words.bad .hc-small {
		color: var(--state-bad-ink);
	}
	.hero-words .hc-small {
		overflow-wrap: anywhere;
	}
	.figs {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: var(--space-3);
	}
	.figs .hc-stat {
		background: var(--surface-2);
		min-width: 0;
	}
	.meter {
		display: block;
		height: 6px;
		border-radius: var(--r-pill);
		background: var(--track-off);
		overflow: hidden;
		margin-top: var(--space-1);
	}
	.meter i {
		display: block;
		height: 100%;
		border-radius: var(--r-pill);
		background: var(--state-on);
		transition: width 0.4s;
	}
	@container (max-width: 760px) {
		.hero {
			grid-template-columns: auto minmax(0, 1fr);
		}
		.figs {
			grid-column: 1 / -1;
		}
	}
	@container (max-width: 460px) {
		.figs {
			grid-template-columns: minmax(0, 1fr);
		}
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
	.hc-notice-text .hc-small,
	.hc-item-body .hc-small {
		display: block;
	}
	.hc-notice-text .hc-small {
		margin-top: 2px;
	}
	.hc-panel {
		overflow: hidden;
	}
	.groups,
	.group {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.group {
		gap: var(--space-2);
	}
	.scenes {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(170px, 1fr));
		gap: var(--space-2);
	}
	.scene {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-height: 56px;
		padding: var(--space-2) var(--space-3);
		border-radius: var(--r-m);
		background: var(--surface-2);
		border: 1px solid var(--line);
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.scene.on {
		background: color-mix(in srgb, var(--track-on) 9%, var(--surface));
		border-color: color-mix(in srgb, var(--track-on) 55%, var(--surface));
	}
	.scene:disabled {
		cursor: default;
	}
	.led {
		flex: none;
		width: 10px;
		height: 10px;
		border-radius: 50%;
		background: var(--track-off);
	}
	.led.on {
		background: var(--track-on);
		box-shadow: 0 0 0 4px color-mix(in srgb, var(--track-on) 28%, transparent);
	}
	.led.none {
		background: none;
		border: 1.5px dashed var(--track-off);
	}
	.words {
		display: flex;
		flex-direction: column;
		align-items: flex-start;
		gap: 2px;
		min-width: 0;
	}
	.words b {
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	@container (max-width: 520px) {
		.scenes {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
	}
</style>
