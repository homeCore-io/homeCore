<svelte:options customElement={{ tag: 'hc-caseta-page', props: { host: { type: 'Object' } } }} />

<!-- Caséta's plugin page, inside the app's frame (which says the name, the
     version and whether the plugin runs): figures first; what needs a look;
     the bridge's scenes to run, with the automations that use them; the
     lights and plugs with what each works as (from Settings) and a hint
     where a "switch" dims; each Pico's buttons and what they start; what the
     bridge talks about that nobody set up here; and, at the foot, what is
     rarely needed. -->
<script>
	import { adopt, ago, automationsOn, buttonsOf, loadRules } from './lib/lutron.js';
	import {
		byButton,
		clock,
		heardWords,
		linkWords,
		nowWords,
		settingsHref,
		usedByWords,
		usesOf,
		worksAs
	} from './lib/caseta.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));
	const canRun = $derived(!!hc?.me.can('devices:command'));

	// The session with the bridge, and what it has heard, from the plugin.
	let status = $state(null);
	async function refresh() {
		const r = await hc.query('status');
		status = r.ok ? r.data : { state: 'offline', error: r.error };
	}
	$effect(() => {
		if (!hc) return;
		void refresh();
		const t = setInterval(refresh, 10000);
		return () => clearInterval(t);
	});
	const link = $derived(linkWords(status));

	let rules = $state([]);
	$effect(() => {
		if (hc) void loadRules(hc).then((r) => (rules = r));
	});

	const byName = (x, y) =>
		label(x).localeCompare(label(y)) || (x.room ?? '').localeCompare(y.room ?? '');
	const kindOf = (d) => status?.lights?.find((l) => l.device_id === d.device_id);
	// In the order the settings list them.
	const rank = (list, d) => {
		const i = (list ?? []).findIndex((x) => x.device_id === d.device_id);
		return i < 0 ? 1e6 : i;
	};
	const lights = $derived(
		devices
			.filter((d) => ['light', 'switch', 'fan', 'cover'].includes(d.device_type))
			.sort((x, y) => rank(status?.lights, x) - rank(status?.lights, y) || byName(x, y))
	);
	const onCount = $derived(lights.filter((d) => d.attributes.on === true).length);
	const picos = $derived(
		devices
			.filter((d) => d.device_type === 'pico_remote')
			.sort((x, y) => rank(status?.picos, x) - rank(status?.picos, y) || byName(x, y))
	);
	const scenes = $derived(
		byButton(
			devices.filter((d) => d.device_type === 'scene'),
			status
		)
	);
	const heard = $derived(status?.heard_not_set_up ?? []);
	const picoOf = (d) => status?.picos?.find((p) => p.device_id === d.device_id);

	// What each of a Pico's buttons starts, top to bottom by number.
	const rows = (p) =>
		buttonsOf(p).map((b) => ({ ...b, rules: automationsOn(rules, p.device_id, b.number) }));
	const lastLine = (p) => {
		const last = picoOf(p)?.last;
		if (last) return `${last.name}, ${clock(last.at)}`;
		if (p.attributes.last_button_name) return p.attributes.last_button_name;
		return 'No presses seen yet';
	};

	let running = $state('');
	let error = $state('');
	async function run(s) {
		running = s.device_id;
		error = '';
		const r = await hc.command(s.device_id, { action: 'activate' });
		if (!r.ok) error = r.error;
		setTimeout(() => (running = ''), 1200);
	}
	let reconnecting = $state(false);
	async function reconnect() {
		reconnecting = true;
		const r = await hc.action('reconnect');
		if (!r.ok) error = r.error;
		setTimeout(() => {
			reconnecting = false;
			void refresh();
		}, 2000);
	}
	const go = (tab) => hc.ui.navigate(settingsHref(hc, tab));

	// A light's state as a dot and a word.
	const nowTone = (d) => (d.available === false ? 'bad' : d.attributes.on === true || (d.attributes.position ?? 0) > 0 ? 'on' : 'off');

	// homeCore's alerts on Caséta's devices that nobody has answered.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const open = $derived((alerts ?? []).filter((x) => !x.acknowledged));

	// The figures at the top.
	const unused = $derived(picos.filter((p) => !picoOf(p)?.assumed && rows(p).every((b) => !b.rules.length)).length);
	const stats = $derived([
		{
			label: 'Smart Bridge',
			value: !status ? 'Asking' : link.good ? 'Connected' : status.state === 'connecting' ? 'Connecting' : 'Not connected',
			detail: status && !link.good && status.error ? status.error : [status?.host, status?.last_heard ? `heard ${ago(status.last_heard)}` : ''].filter(Boolean).join(' · '),
			bad: !!status && !link.good && status.state !== 'connecting'
		},
		{
			label: 'Lights and loads',
			value: lights.length,
			detail: lights.length ? `${lights.filter((d) => d.attributes.on === true || (d.attributes.position ?? 0) > 0).length} on or open now` : 'None yet',
			bad: false
		},
		{
			label: 'Keypads and remotes',
			value: picos.length,
			detail: picos.length ? (unused ? `${unused} not used by an automation` : 'Every one starts an automation') : 'None yet',
			bad: false
		},
		{ label: 'Scenes', value: scenes.length, detail: scenes.length ? 'Made in the Lutron app' : 'None yet', bad: false }
	]);
	const openRule = (id) => hc.ui.navigate(`/settings/automations/${encodeURIComponent(id)}`);
</script>

<div class="page">
	<section class="hc-stats" aria-label="Caséta at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
			</div>
		{/each}
	</section>

	{#if status && !link.good && status.state !== 'connecting'}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{link.text}<span class="hc-small"
					>Nothing can be commanded and nothing is heard until it is back. {status.error ?? ''}</span
				></span
			>
			{#if admin}
				<button class="hc-btn small" disabled={reconnecting} onclick={reconnect}
					>{reconnecting ? 'Reconnecting' : 'Reconnect'}</button
				>
			{/if}
		</div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#each open as x (x.id)}
		<div class="hc-notice" class:bad={x.severity === 'error' || x.severity === 'critical'}>
			<span class="hc-notice-text">{x.message}</span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(x.device_id)}>Open it</button>
		</div>
	{/each}

	{#if scenes.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Scenes</h2>
				<span class="hc-small">Made in the Lutron app. The bridge doesn't say which is on.</span>
			</div>
			<div class="hc-panel-body">
				<div class="scenes">
					{#each scenes as s (s.device_id)}
						<button
							class="scene"
							disabled={!canRun || s.available === false || running === s.device_id}
							onclick={() => run(s)}
						>
							<span class="led none"></span>
							<span class="words">
								<b>{label(s)}</b>
								<span class="hc-small"
									>{running === s.device_id ? 'Running' : usedByWords(usesOf(rules, s.device_id).length)}</span
								>
							</span>
						</button>
					{/each}
				</div>
			</div>
		</section>
	{/if}

	{#if lights.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Lights and plugs</h2>
				<span class="hc-small">{onCount} of {lights.length} on</span>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col">Device</th><th scope="col">Room</th><th scope="col">Now</th><th
							scope="col">Works as</th
						></tr
					>
				</thead>
				<tbody>
					{#each lights as d (d.device_id)}
						{@const k = kindOf(d)}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => hc.ui.openDevice(d.device_id)}>
							<td><button class="name">{label(d)}</button></td>
							<td>{d.room ?? ''}</td>
							<td><span class="hc-state {nowTone(d)}">{nowWords(d)}</span></td>
							<td>
								{worksAs(k?.kind)}
								{#if k?.dims_at != null}
									<span class="hc-state tag on">Dims</span>
								{/if}
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
			<div class="hc-panel-body foot">
				<span class="hc-small"
					>“Works as” comes from each device's kind in Settings. A device set to on/off that the
					bridge reports at a part level (say 40%) is marked “Dims”: change it to a dimmer in the
					Lutron app first, then in Settings.</span
				>
				{#if admin}<button class="hc-btn small" onclick={() => go('devices')}>Change kinds</button
					>{/if}
			</div>
		</section>
	{/if}

	{#if picos.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Keypads and remotes</h2>
				<span class="hc-small">Open one for its buttons and what they start</span>
			</div>
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col">Device</th><th scope="col">Room</th><th scope="col">Kind</th><th
							scope="col">Last press</th
						><th scope="col">What its buttons start</th></tr
					>
				</thead>
				<tbody>
					{#each picos as p (p.device_id)}
						{@const info = picoOf(p)}
						{@const n = buttonsOf(p).length}
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => hc.ui.openDevice(p.device_id)}>
							<td>
								<span class="dev">
									<span class="pico" class:tall={n > 2} aria-hidden="true"></span>
									<button class="name">{label(p)}</button>
								</span>
							</td>
							<td>{p.room ?? ''}</td>
							<td>{n ? `${n}-button Pico` : 'Pico'}</td>
							<td class="last">{lastLine(p)}</td>
							<td>
								{#if info?.assumed}
									<span class="hc-small"
										>Set up as the usual 5-button Pico. A 4-button one is put right the first time
										a button is pressed; a 2-button one is set in Settings.</span
									>
								{:else}
									{@const used = rows(p).filter((b) => b.rules.length)}
									{#each used as b (b.number)}
										<span class="use"
											><span class="hc-small">{b.name}</span>
											{#each b.rules as r (r.id)}<button
													class="link"
													onclick={(e) => {
														e.stopPropagation();
														openRule(r.id);
													}}>{r.name}</button
												>{/each}</span
										>
									{:else}
										<span class="hc-small">Not used by an automation</span>
									{/each}
								{/if}
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
			<div class="hc-panel-body foot">
				<span class="hc-small"
					>The bridge runs what a Pico is paired to in the Lutron app; homeCore runs the automations
					listed here as well.</span
				>
			</div>
		</section>
	{/if}

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Heard from the bridge, not set up here</h2>
		</div>
		{#if heard.length}
			<ul class="hc-list">
				{#each heard as h (h.id)}
					<li class="hc-item">
						<span class="hc-item-body"
							>{heardWords(h)}<span class="hc-small">{h.detail} · {ago(h.at)}</span></span
						>
						{#if admin}<button class="hc-btn small" onclick={() => go('devices')}>Add it</button
							>{/if}
					</li>
				{/each}
			</ul>
		{:else}
			<div class="hc-empty">
				<strong>Nothing left over</strong>
				<span>A device the bridge talks about that homeCore doesn't know shows here with “Add it”.</span>
			</div>
		{/if}
	</section>

	{#if !devices.length}
		<div class="hc-panel">
			<div class="hc-empty">
				<strong>No devices yet</strong>
				<span>Paste the integration report in Settings, check the rows, and save.</span>
				{#if admin}<button class="hc-btn go" onclick={() => go('settings')}
						>Paste the integration report</button
					>{/if}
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
						>Connect to the bridge again<span class="hc-small"
							>Drops the session and starts a new one. Use it when the bridge is up but nothing is
							heard from it.</span
						></span
					>
					<button class="hc-btn small" disabled={reconnecting} onclick={reconnect}
						>{reconnecting ? 'Reconnecting' : 'Reconnect'}</button
					>
				</li>
				<li class="hc-item">
					<span class="hc-item-body"
						>Read the bridge's layout again<span class="hc-small"
							>After adding, renaming or moving devices in the Lutron app. You check the rows before
							anything is saved.</span
						></span
					>
					<button class="hc-btn small" onclick={() => go('settings')}>Read the layout</button>
				</li>
			</ul>
		</section>
	{/if}
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm, the scene
	   buttons, and the small drawing of a Pico. The same as hc-lutron's
	   page where the two show the same thing. */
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
	.foot {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-3);
		border-top: 1px solid var(--line);
	}
	.foot .hc-small {
		flex: 1 1 280px;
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
	.use {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 2px var(--space-2);
	}
	.link {
		padding: 0;
		border: 0;
		background: none;
		color: var(--accent);
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.pico {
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
