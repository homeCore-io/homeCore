<svelte:options customElement={{ tag: 'hc-lutron-page', props: { host: { type: 'Object' } } }} />

<!-- Lutron RA2's plugin page, inside the app's frame (which says the name,
     the version and whether the plugin runs): figures first; what needs a
     look; the scenes on the repeater's phantom buttons, lit as it lights
     them, to run; the keypads and remotes with their last press; a count of
     everything else; and, at the foot, what is rarely needed. -->
<script>
	import {
		adopt,
		ago,
		buttonsOf,
		ledButtonsIn,
		ledOf,
		listWords,
		pressWord,
		reportsState,
		sceneGroups,
		sceneOn,
		schemaOf,
		settingsHref,
		presses,
		unnamed
	} from './lib/lutron.js';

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

	// Which keypad buttons have lights, from their schemas.
	let lights = $state({});
	$effect(() => {
		for (const k of keypads) void schemaOf(hc, k.device_id).then((s) => (lights = { ...lights, [k.device_id]: ledButtonsIn(s) }));
	});
	const dots = (k) =>
		buttonsOf(k)
			.filter((b) => b.number < 16)
			.map((b) => ({ n: b.number, s: ledOf(k, b.number) ?? ((lights[k.device_id] ?? []).includes(b.number) ? 0 : undefined) }));

	// Each keypad's last press — held or pressed, and when — from history.
	let lastOf = $state({});
	const lastStamp = $derived(keypads.map((k) => `${k.attributes.last_button}:${k.attributes[`button_${k.attributes.last_button}`]}`).join('|'));
	$effect(() => {
		void lastStamp;
		for (const k of keypads) {
			const b = buttonsOf(k).find((x) => x.number === k.attributes.last_button);
			if (b) void presses(hc, k.device_id, [b], 10).then((p) => (lastOf = { ...lastOf, [k.device_id]: p[0] }));
		}
	});
	const lastLine = (k) => {
		const a = k.attributes;
		const p = lastOf[k.device_id];
		if (p) return `${p.name}, ${p.how}, ${ago(p.at)}`;
		if (!a.last_button_name) return 'No presses seen yet';
		return `${a.last_button_name}, ${pressWord(a[`button_${a.last_button}`])}`;
	};
	// A Pico or a visor receiver says its last button, not when.
	const lastOther = (d) => (d.attributes.last_button_name ? `${d.attributes.last_button_name}, ${pressWord(d.attributes[`button_${d.attributes.last_button}`])}` : 'No presses seen yet');

	// Keypads and remotes as one list, narrowed by kind. A kind with nothing
	// in it is not offered.
	const controls = $derived([
		...keypads.map((d) => ({ d, kind: 'keypad', what: buttonsOf(d).filter((b) => b.number < 16).length ? `${buttonsOf(d).filter((b) => b.number < 16).length}-button keypad` : 'Keypad', last: lastLine(d) })),
		...picos.map((d) => ({ d, kind: 'pico', what: buttonsOf(d).length ? `${buttonsOf(d).length}-button Pico` : 'Pico', last: lastOther(d) })),
		...receivers.map((d) => ({ d, kind: 'vcrx', what: 'Visor receiver', last: lastOther(d) }))
	]);
	let picked = $state('all');
	const filters = $derived(
		[
			{ id: 'all', name: 'All', rows: controls },
			{ id: 'keypad', name: 'Keypads', rows: controls.filter((c) => c.kind === 'keypad') },
			{ id: 'pico', name: 'Picos', rows: controls.filter((c) => c.kind === 'pico') },
			{ id: 'vcrx', name: 'Visor receivers', rows: controls.filter((c) => c.kind === 'vcrx') }
		].filter((f) => f.id === 'all' || f.rows.length)
	);
	const filter = $derived(filters.find((f) => f.id === picked) ?? filters[0]);

	// homeCore's alerts on Lutron's devices that nobody has answered.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const open = $derived((alerts ?? []).filter((x) => !x.acknowledged));

	// Everything else, counted, with what is on now.
	const named = (list) => listWords(list.slice(0, 2).map(label)) + (list.length > 2 ? ` and ${list.length - 2} more` : '');
	const kinds = $derived(
		[
			{ t: 'switch', name: 'Switches', now: (l) => `${l.filter((d) => d.attributes.on).length} on now` },
			{ t: 'light', name: 'Dimmers', now: (l) => `${l.filter((d) => d.attributes.on).length} on now` },
			{
				t: 'fan',
				name: 'Fans',
				now: (l) => {
					const on = l.filter((d) => d.attributes.on);
					return on.length ? `${named(on)} running` : 'All off';
				}
			},
			{ t: 'cover', name: 'Shades', now: (l) => `${l.filter((d) => (d.attributes.position ?? 0) > 0).length} open` },
			{
				t: 'occupancy_sensor',
				name: 'Occupancy groups',
				now: (l) => {
					const on = l.filter((d) => d.attributes.occupied === true);
					const room = (d) => d.room ?? label(d).replace(/ Occupancy$/, '');
					return on.length ? `${listWords(on.slice(0, 2).map(room))}${on.length > 2 ? ` and ${on.length - 2} more` : ''} occupied` : 'Nobody anywhere';
				}
			},
			{ t: 'timeclock_event', name: 'Timeclock events', now: (l) => `${l.filter((d) => d.attributes.enabled !== false).length} enabled` }
		]
			.map((k) => ({ ...k, list: of(k.t) }))
			.filter((k) => k.list.length)
	);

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

	// The figures at the top.
	const loads = $derived(devices.filter((d) => ['switch', 'light', 'fan', 'cover'].includes(d.device_type)));
	const stats = $derived([
		{
			label: 'Main repeater',
			value: !link ? 'Asking' : link.connected ? 'Connected' : 'Not connected',
			detail: link && !link.connected && link.error ? link.error : (link?.host ?? ''),
			bad: !!link && !link.connected
		},
		{
			label: 'Lights and loads',
			value: loads.length,
			detail: loads.length ? `${loads.filter((d) => d.attributes.on === true || (d.attributes.position ?? 0) > 0).length} on or open now` : 'None yet',
			bad: false
		},
		{
			label: 'Keypads and remotes',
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
	const goDevices = () => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices`);
</script>

<div class="page">
	<section class="hc-stats" aria-label="Lutron at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
			</div>
		{/each}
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

	{#if controls.length}
		{#if filters.length > 2}
			<div class="hc-toolbar">
				{#each filters as f (f.id)}
					<button class="hc-chip" class:on={filter.id === f.id} aria-pressed={filter.id === f.id} onclick={() => (picked = f.id)}
						>{f.name}<span class="n">{f.rows.length}</span></button
					>
				{/each}
			</div>
		{/if}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Keypads and remotes</h2>
				<span class="hc-small">Open one for its buttons and what they start</span>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr><th scope="col">Device</th><th scope="col">Room</th><th scope="col">Kind</th><th scope="col">Last press</th></tr>
				</thead>
				<tbody>
					{#each filter.rows as c (c.d.device_id)}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => hc.ui.openDevice(c.d.device_id)}>
							<td>
								<span class="dev">
									{#if c.kind === 'keypad'}
										<span class="mini" aria-hidden="true">
											{#each dots(c.d) as d (d.n)}
												<span class="mrow"><span class="dot" class:on={d.s > 0} class:none={d.s === undefined}></span><span class="bar"></span></span>
											{/each}
										</span>
									{:else if c.kind === 'pico'}
										<span class="pico" class:tall={buttonsOf(c.d).length > 2} aria-hidden="true"></span>
									{:else}
										<span class="visor" aria-hidden="true"></span>
									{/if}
									<button class="name">{label(c.d)}</button>
								</span>
							</td>
							<td>{c.d.room ?? ''}</td>
							<td>{c.what}</td>
							<td class="last">{c.last}</td>
						</tr>
					{/each}
				</tbody>
			</table>
		</section>
	{/if}

	{#if kinds.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Everything else</h2>
				<button class="hc-btn small quiet" onclick={goDevices}>See them all</button>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr><th scope="col">Kind</th><th scope="col">Devices</th><th scope="col">Now</th></tr>
				</thead>
				<tbody>
					{#each kinds as k (k.t)}
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={goDevices}>
							<td><button class="name">{k.name}</button></td>
							<td class="hc-num">{k.list.length}</td>
							<td>{k.now(k.list)}</td>
						</tr>
					{/each}
				</tbody>
			</table>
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

<style>
	/* Only what the shared parts leave open: the page's rhythm, the scene
	   buttons, and the small drawings of a keypad, a Pico and a receiver. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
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
	tbody tr {
		cursor: pointer;
	}
	tbody tr:hover {
		background: var(--surface-2);
	}
	.dev {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-width: 0;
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
	.last {
		color: var(--ink-muted);
		font-size: var(--text-small);
	}
	.mini {
		flex: none;
		width: 34px;
		padding: 5px 4px;
		border-radius: var(--r-s);
		background: var(--surface-2);
		border: 1px solid var(--line);
		display: flex;
		flex-direction: column;
		gap: 3px;
		align-items: center;
	}
	.mrow {
		display: flex;
		align-items: center;
		gap: 3px;
	}
	.dot {
		width: 4px;
		height: 4px;
		border-radius: 50%;
		background: var(--track-off);
	}
	.dot.on {
		background: var(--track-on);
	}
	.dot.none {
		background: none;
	}
	.bar {
		width: 16px;
		height: 4px;
		border-radius: var(--r-s);
		background: var(--line);
	}
	.pico,
	.visor {
		flex: none;
		width: 18px;
		height: 24px;
		margin: 0 8px;
		border-radius: var(--r-m);
		background: var(--surface-2);
		border: 1px solid var(--line);
	}
	.pico.tall {
		height: 34px;
	}
	.visor {
		height: 30px;
		border-radius: var(--r-s);
	}
	@container (max-width: 520px) {
		.scenes {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
	}
	/* A phone: the kit stacks the tables as a card per row; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
