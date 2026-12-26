<svelte:options customElement={{ tag: 'hc-caseta-page', props: { host: { type: 'Object' } } }} />

<!-- Caséta's plugin page, inside the app's frame (which says the name, the
     version and whether the plugin runs): figures first; what needs a look;
     the bridge's scenes to run, with the automations that use them; and, at
     the foot, what is rarely needed. The devices themselves, and what the
     bridge talks about that nobody set up here, are on the Devices tab
     (Devices.svelte). -->
<script>
	import { adopt, ago, automationsOn, buttonsOf, loadRules } from './lib/lutron.js';
	import {
		byButton,
		heardWords,
		linkWords,
		settingsHref,
		usedByWords,
		usesOf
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
	const goDevices = (show) => hc.ui.navigate(`${settingsHref(hc, 'devices')}${show ? `&show=${show}` : ''}`);
	const listWords = (items) => (items.length <= 1 ? items.join('') : `${items.slice(0, -1).join(', ')} and ${items.at(-1)}`);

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
			show: 'lights',
			value: lights.length,
			detail: lights.length ? `${lights.filter((d) => d.attributes.on === true || (d.attributes.position ?? 0) > 0).length} on or open now` : 'None yet',
			bad: false
		},
		{
			label: 'Keypads and remotes',
			show: unused ? 'unused' : 'picos',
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
			{#if t.show !== undefined}
				<button type="button" class="hc-stat" class:bad={t.bad} onclick={() => goDevices(t.show)}>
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

	{#if heard.length}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>The bridge talks about {heard.length === 1 ? 'something' : `${heard.length} things`} not set up here<span class="hc-small"
					>{listWords(heard.slice(0, 3).map(heardWords))}{heard.length > 3 ? ` and ${heard.length - 3} more` : ''}. Add {heard.length === 1 ? 'it' : 'them'} from the Devices tab.</span
				></span
			>
			<button class="hc-btn small" onclick={() => goDevices('heard')}>See {heard.length === 1 ? 'it' : 'them'}</button>
		</div>
	{/if}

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

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-caseta-devices host={hc}></hc-caseta-devices>{/if}

<style>
	/* Only what the shared parts leave open: the page's rhythm, the scene
	   buttons, and the small drawing of a Pico. The same as hc-lutron's
	   page where the two show the same thing. */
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
	@container (max-width: 520px) {
		.scenes {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
	}
</style>
