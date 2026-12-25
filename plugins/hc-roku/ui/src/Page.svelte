<svelte:options customElement={{ tag: 'hc-roku-page', props: { host: { type: 'Object' } } }} />

<!-- Roku's plugin page, inside the app's frame: a stats row (how many, what
     is on, whether they take commands, discovery); notices for one that isn't
     answering or refuses control; a panel per Roku with what it shows, a state
     tag, its most used channels to open, its facts, its remote and "Refresh
     channels"; and Upkeep, to forget one that is gone for good. -->
<script>
	import Tile from './lib/Tile.svelte';
	import {
		adopt,
		appsOf,
		ago,
		every,
		inputsOf,
		listWords,
		mostUsed,
		nowOf,
		openApp,
		rokusOf,
		settingsHref,
		stateLine
	} from './lib/roku.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const rokus = $derived(rokusOf(devices, label));
	const canRun = $derived(!!hc?.me.can('devices:command'));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	// What the plugin knows of each from memory: model, address, Roku OS…
	let status = $state(null);
	let tick = $state(Date.now());
	async function readStatus() {
		const r = await hc.query('status');
		if (r.ok) status = r.data;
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
	const about = (d) => status?.rokus?.find((x) => x.hc_id === d.device_id) ?? null;
	const quiet = $derived(rokus.filter((d) => d.available === false));
	const refusing = $derived(
		rokus.filter((d) => about(d)?.phone_control === 'disabled' && d.available !== false)
	);

	let error = $state('');
	let busy = $state('');
	async function run(p) {
		error = '';
		const r = await p;
		if (r && !r.ok) error = r.error;
		else if (r?.data?.status === 'error') error = r.data.error;
		return r;
	}
	let looking = $state(false);
	async function look() {
		looking = true;
		await run(hc.action('discover_devices'));
		setTimeout(() => {
			looking = false;
			void readStatus();
		}, 6000);
	}
	async function refresh(d) {
		busy = d.device_id;
		const r = await run(hc.action('refresh_catalog', { hc_id: d.device_id }));
		const said = r?.ok ? r.data?.devices?.[d.device_id] : null;
		if (said?.error) error = `${label(d)}: ${said.error}`;
		busy = '';
		void readStatus();
	}
	async function forget(d) {
		const ok = await hc.ui.confirm({
			title: `Forget ${label(d)}?`,
			body: 'For a Roku that is gone for good. One that is only switched off or unplugged comes back by itself when it answers.',
			lost: ['Its room', 'Its place in automations and on dashboards'],
			go: 'Forget',
			danger: true
		});
		if (ok) await run(hc.action('forget_device', { hc_id: d.device_id }));
	}

	// homeCore's alerts on the Rokus, live; older apps have none to give.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const mine = $derived(new Set(rokus.map((d) => d.device_id)));
	const others = $derived(
		(alerts ?? []).filter((x) => mine.has(x.device_id) && x.kind !== 'offline' && !x.acknowledged)
	);

	const playing = $derived(rokus.filter((d) => nowOf(d).kind === 'app' && nowOf(d).playing));
	const on = $derived(rokus.filter((d) => !['off', 'offline'].includes(nowOf(d).kind)));
	const looks = $derived(
		status
			? status.discovery
				? `Looks ${every(status.discovery_interval_secs)}${status.last_sweep ? ` · last ${ago(status.last_sweep, tick)}` : ''}`
				: 'Discovery is off · the Rokus in Settings are asked directly'
			: 'Found on the network'
	);
	const stats = $derived([
		{
			label: 'Rokus',
			value: `${rokus.length}`,
			note: !rokus.length ? 'None yet' : quiet.length ? `${quiet.length} not answering` : 'All answering',
			bad: quiet.length > 0
		},
		{
			label: 'On now',
			value: `${on.length}`,
			note: playing.length ? `${listWords(playing.map(label))} playing` : on.length ? 'Nothing playing' : 'All off'
		},
		{
			label: 'Control',
			value: refusing.length ? `${refusing.length} refusing` : 'Allowed',
			note: refusing.length ? listWords(refusing.map(label)) : 'Every Roku takes commands',
			bad: refusing.length > 0
		},
		{ label: 'Discovery', value: status ? (status.discovery ? 'On' : 'Off') : 'Reading', note: looks }
	]);

	// The tag beside a Roku's name: one word for what it is doing.
	const stateOf = (d) => {
		const n = nowOf(d);
		if (n.kind === 'offline' || d.available === false) return ['bad', 'Not answering'];
		if (n.kind === 'off') return ['off', 'Off'];
		if (n.kind === 'app' && n.playing) return ['media', 'Playing'];
		if (n.kind === 'app') return ['on', 'On'];
		if (n.kind === 'input') return ['on', 'On an input'];
		return ['on', 'On'];
	};
	const netWords = (net) => (net === 'ethernet' ? 'Ethernet' : net === 'wifi' ? 'Wi-Fi' : net);
	const channelsWords = (d) => {
		const apps = appsOf(d).length;
		const inputs = inputsOf(d).length;
		if (!apps && !inputs) return 'Read when it next answers';
		return inputs ? `${apps} · inputs ${inputs}` : `${apps}`;
	};
	const forgettable = $derived(quiet.filter((d) => about(d) && !about(d).configured));
</script>

<div class="page">
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}

	<section class="hc-stats" aria-label="Roku at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				<span class="hc-small" class:warn={t.bad}>{t.note}</span>
			</div>
		{/each}
	</section>

	{#if quiet.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{listWords(quiet.map(label))} {quiet.length === 1 ? "isn't" : "aren't"} answering<span class="hc-small"
					>{quiet.length === 1 ? 'It stays' : 'They stay'} here, shown offline, and {quiet.length === 1 ? 'comes' : 'come'} back when {quiet.length === 1 ? 'it answers' : 'they answer'}. A Roku that changes address is found again by its serial number and keeps its name, room and automations.{quiet.some((d) => about(d)?.configured) ? ' One listed in Settings is removed there.' : ''}</span
				></span
			>
		</div>
	{/if}
	{#if refusing.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{listWords(refusing.map(label))} {refusing.length === 1 ? 'says' : 'say'} “Control by mobile apps: disabled”<span class="hc-small"
					>On the Roku: Settings › System › Advanced system settings › Control by mobile apps › Network access: Default (or Permissive).</span
				></span
			>
		</div>
	{/if}
	{#each others as x (x.id)}
		<div class="hc-notice" class:bad={x.severity === 'error' || x.severity === 'critical'}>
			<span class="hc-notice-text">{x.message}</span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(x.device_id)}>Open it</button>
		</div>
	{/each}

	{#if rokus.length}
		<div class="hc-toolbar">
			<span class="hc-small grow sum">{rokus.length} Roku{rokus.length === 1 ? '' : 's'} · open one for its remote and every channel</span>
			{#if canRun}<button class="hc-btn go" disabled={looking} onclick={look}>{looking ? 'Looking' : 'Look for Rokus'}</button>{/if}
		</div>
		<div class="grid">
			{#each rokus as d (d.device_id)}
				{@const s = about(d)}
				{@const n = nowOf(d)}
				{@const strip = mostUsed(d, 5)}
				{@const st = stateOf(d)}
				<section class="hc-panel roku" class:playing={st[0] === 'media'} class:away={d.available === false}>
					<div class="roku-head">
						<h3 class="hc-section-title">{label(d)}</h3>
						<span class="hc-state tag {st[0]}">{st[1]}</span>
					</div>
					<button class="open" aria-label={`Open ${label(d)}`} onclick={() => hc.ui.openDevice(d.device_id)}>
						<span class="pic">
							{#if n.kind === 'app'}
								<Tile {hc} app={n.app} radius={12} />
							{:else}
								<span class="plain"
									>{n.kind === 'input' ? n.name : n.kind === 'off' ? 'Off' : n.kind === 'home' ? 'Home' : ''}</span
								>
							{/if}
						</span>
						<span class="words">
							<span class="line1"
								>{n.kind === 'app' ? n.app?.name : n.kind === 'input' ? n.name : n.kind === 'home' ? 'Home screen' : n.kind === 'off' ? 'Off (standby)' : 'Not answering'}</span
							>
							<span class="line2 hc-small"
								>{n.kind === 'off'
									? s?.can_wake || s?.power_mode === 'Ready'
										? 'Can be woken'
										: (d.room ?? 'Not in a room')
									: stateLine(d, tick)}</span
							>
						</span>
					</button>
					{#if strip.length}
						<div class="strip" role="group" aria-label={`Channels on ${label(d)}`}>
							{#each strip as app (app.id)}
								<button
									class="chan"
									aria-label={`Open ${app.name} on ${label(d)}`}
									title={app.name}
									disabled={!canRun || d.available === false}
									onclick={() => run(openApp(hc, d, app))}><Tile {hc} {app} radius={8} lit={n.app?.id === app.id} /></button
								>
							{/each}
						</div>
					{/if}
					<dl class="hc-kv facts">
						<dt>Room</dt>
						<dd>{d.room ?? 'Not in a room'}</dd>
						{#if s?.model}
							<dt>Model</dt>
							<dd>{s.model}{s.is_tv ? ' · TV' : ''}</dd>
						{/if}
						{#if s?.address}
							<dt>Address</dt>
							<dd><span class="hc-num">{s.address}</span>{netWords(s.network) ? ` · ${netWords(s.network)}` : ''}</dd>
						{/if}
						{#if s?.roku_os}
							<dt>Roku OS</dt>
							<dd>{s.roku_os}</dd>
						{/if}
						{#if s?.phone_control === 'allowed' || s?.phone_control === 'disabled'}
							<dt>Control</dt>
							<dd
								><span class="hc-state {s.phone_control === 'allowed' ? 'good' : 'bad'}"
									>{s.phone_control === 'allowed' ? 'Allowed' : 'Disabled on the Roku'}</span
								></dd
							>
						{/if}
						<dt>Channels</dt>
						<dd>{channelsWords(d)}</dd>
						{#if s?.last_error}
							<dt>Last error</dt>
							<dd class="warn">{s.last_error}</dd>
						{/if}
					</dl>
					<div class="hc-toolbar foot">
						<button class="hc-btn small" onclick={() => hc.ui.openDevice(d.device_id)}>Open the remote</button>
						{#if canRun}<button class="hc-btn small" disabled={busy === d.device_id || d.available === false} onclick={() => refresh(d)}
								>{busy === d.device_id ? 'Reading' : 'Refresh channels'}</button
							>{/if}
					</div>
				</section>
			{/each}
		</div>
	{:else}
		<section class="hc-panel">
			<div class="hc-empty">
				<strong>No Rokus yet</strong>
				<span>Rokus on this network are found by themselves. One on another network is added by its address in Settings.</span>
				{#if canRun}<button class="hc-btn go" disabled={looking} onclick={look}>{looking ? 'Looking' : 'Look for Rokus'}</button>{/if}
				{#if admin}<button class="hc-btn" onclick={() => hc.ui.navigate(settingsHref(hc))}>Open Settings</button>{/if}
			</div>
		</section>
	{/if}

	{#if rokus.length && !refusing.length}
		<p class="hc-small tip">
			If a Roku says “Control by mobile apps: disabled”, it shows here and as an alert. The fix is on the Roku: Settings › System › Advanced
			system settings › Control by mobile apps › Network access: Default (or Permissive).
		</p>
	{/if}

	{#if admin && forgettable.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Upkeep</h2>
				<span class="hc-small">Rarely needed</span>
			</div>
			<ul class="hc-list">
				{#each forgettable as d (d.device_id)}
					<li class="hc-item">
						<span class="hc-item-body"
							>Forget {label(d)}<span class="hc-small"
								>For a Roku that is gone for good. One that is only switched off or unplugged comes back by itself when it answers.</span
							></span
						>
						<button class="hc-btn small danger" onclick={() => forget(d)}>Forget</button>
					</li>
				{/each}
			</ul>
		</section>
	{/if}
</div>

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4, 16px);
		container-type: inline-size;
	}
	.hc-stat.bad {
		border-color: color-mix(in srgb, var(--state-bad) 45%, var(--line));
	}
	.warn {
		color: var(--state-bad-ink);
	}
	/* The summary keeps a readable width; the button wraps under it on a phone. */
	.sum {
		flex-basis: 220px;
	}
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 320px), 1fr));
		gap: var(--space-4, 16px);
		align-items: start;
	}
	.roku {
		display: flex;
		flex-direction: column;
		gap: var(--space-3, 12px);
		padding: var(--space-4, 16px);
		min-width: 0;
	}
	.roku.playing {
		border-color: var(--state-media);
	}
	.roku.away .open,
	.roku.away .strip {
		opacity: 0.6;
	}
	.roku-head {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2, 8px);
		min-width: 0;
	}
	.roku-head h3 {
		margin: 0;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.open {
		display: flex;
		align-items: center;
		gap: var(--space-3, 12px);
		padding: 0;
		border: none;
		background: none;
		text-align: left;
		min-width: 0;
		color: inherit;
		font: inherit;
		cursor: pointer;
	}
	.pic {
		flex: none;
		width: 96px;
	}
	.pic :global(.tile) {
		width: 96px;
		height: 72px;
		aspect-ratio: auto;
	}
	.plain {
		display: flex;
		align-items: center;
		justify-content: center;
		width: 96px;
		height: 72px;
		border-radius: var(--r-m, 10px);
		background: var(--surface-2);
		border: 1px solid var(--line);
		box-sizing: border-box;
		color: var(--ink-muted);
		font-size: var(--text-small, 12px);
		font-weight: 600;
		text-align: center;
		padding: 4px;
		overflow-wrap: anywhere;
	}
	.words {
		flex: 1;
		display: flex;
		flex-direction: column;
		gap: 2px;
		min-width: 0;
	}
	.line1 {
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	.strip {
		display: grid;
		grid-template-columns: repeat(5, minmax(0, 1fr));
		gap: var(--space-2, 8px);
	}
	.chan {
		padding: 0;
		border: none;
		background: none;
		min-width: 0;
		cursor: pointer;
	}
	.chan:disabled {
		cursor: default;
	}
	.facts {
		padding: var(--space-3, 12px) 0 0;
		border-top: 1px solid var(--line);
		font-size: var(--text-small, 13px);
	}
	.foot {
		margin-top: auto;
	}
	.tip {
		margin: 0;
	}
	.hc-item-body .hc-small,
	.hc-notice-text .hc-small {
		display: block;
		font-weight: 400;
	}
</style>
