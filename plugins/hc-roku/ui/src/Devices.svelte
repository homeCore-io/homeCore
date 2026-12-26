<svelte:options customElement={{ tag: 'hc-roku-devices', props: { host: { type: 'Object' } } }} />

<!-- Roku's devices, on its page's Devices tab: a card per Roku with what it
     shows, a state tag, its most used channels to open, its facts, its remote,
     "Refresh channels" and Forget for one that is gone for good; found,
     narrowed and sorted with the app's list tools, with "Look for Rokus". -->
<script>
	import { untrack } from 'svelte';
	import Tile from './lib/Tile.svelte';
	import { adopt, appsOf, ago, inputsOf, mostUsed, nowOf, openApp, rokusOf, settingsHref, stateLine } from './lib/roku.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const rokus = $derived(rokusOf(devices, label));
	const canRun = $derived(!!hc?.me.can('devices:command'));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));
	// homeCore's alerts on the Rokus, live; older apps have none to give.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const alerted = $derived(new Set((alerts ?? []).filter((x) => !x.acknowledged).map((x) => x.device_id)));

	// What the plugin knows of each from memory: model, address, Roku OS…
	let status = $state(null);
	let statusError = $state('');
	let tick = $state(Date.now());
	// A failed read is said, with its reason.
	async function readStatus() {
		const r = await hc.query('status');
		statusError = r.ok ? (r.data?.status === 'error' ? r.data.error || 'it failed' : '') : r.error || 'no answer';
		if (!statusError) status = r.data;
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
	const refuses = (d) => about(d)?.phone_control === 'disabled' && d.available !== false;
	// Forget is for one found on the network that is gone; one listed in Settings is removed there.
	const canForget = (d) => d.available === false && !!about(d) && !about(d).configured;
	const modelOf = (d) => about(d)?.model || d.model || '';
	const heardAt = (d) => about(d)?.last_seen || d.last_seen || '';
	const isTv = (d) => about(d)?.is_tv === true || d.attributes.is_tv === true;

	let error = $state('');
	let busy = $state('');
	async function run(p) {
		error = '';
		const r = await p;
		if (r && !r.ok) error = r.error;
		else if (r?.data?.status === 'error') error = r.data.error;
		return r;
	}
	// Timers cleared when the page goes.
	const timers = new Set();
	$effect(() => () => timers.forEach(clearTimeout));
	let looking = $state(false);
	async function look() {
		looking = true;
		await run(hc.action('discover_devices'));
		const t = setTimeout(() => {
			timers.delete(t);
			looking = false;
			void readStatus();
		}, 6000);
		timers.add(t);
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
	const isOnNow = (d) => d.available !== false && !['off', 'offline'].includes(nowOf(d).kind);
	const showing = (d) => {
		const n = nowOf(d);
		return n.kind === 'app' ? n.app?.name : n.kind === 'input' ? n.name : '';
	};

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'tvs', label: 'TVs' },
		{ id: 'players', label: 'Players' },
		{ id: 'on', label: 'On now' },
		{ id: 'playing', label: 'Playing' },
		{ id: 'quiet', label: 'Not answering', bad: true },
		{ id: 'refusing', label: 'Control disabled', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'model', label: 'Model' },
		{ id: 'address', label: 'Address' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: every Roku, by name.
		if (typeof tools?.view !== 'function') return rokus;
		return tools.view(rokus, {
			text: (d) => [
				label(d),
				isTv(d) ? 'Roku TV' : 'Roku player',
				d.room,
				modelOf(d),
				d.manufacturer,
				about(d)?.address,
				about(d)?.roku_os,
				d.attributes.serial_number,
				stateOf(d)[1],
				showing(d)
			],
			chips: {
				tvs: isTv,
				players: (d) => !isTv(d),
				on: isOnNow,
				playing: (d) => stateOf(d)[0] === 'media',
				quiet: (d) => d.available === false,
				refusing: refuses
			},
			sorts: {
				trouble: (d) => (d.available === false ? 0 : refuses(d) ? 1 : alerted.has(d.device_id) || about(d)?.last_error ? 2 : 3),
				name: label,
				room: (d) => d.room,
				heard: (d) => (heardAt(d) ? -Date.parse(heardAt(d)) || undefined : undefined),
				model: modelOf,
				address: (d) => about(d)?.address
			},
			name: label
		}).rows;
	});
</script>

<div class="page">
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if statusError}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text"
				>The plugin didn’t answer “status”: {statusError}<span class="hc-small"
					>Models, addresses and Roku OS show when it does. Trying again every 15 seconds.</span
				></span
			>
		</div>
	{/if}

	<hc-list-tools bind:this={tools} placeholder="Find a Roku" onchange={() => chose++}>
		{#if canRun}<button class="hc-btn go" disabled={looking} onclick={look}>{looking ? 'Looking' : 'Look for Rokus'}</button>{/if}
	</hc-list-tools>

	{#if rows.length}
		<span class="hc-small">Open one for its remote and every channel</span>
		<div class="grid">
			{#each rows as d (d.device_id)}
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
						{#if modelOf(d)}
							<dt>Model</dt>
							<dd>{modelOf(d)}{isTv(d) ? ' · TV' : ''}</dd>
						{/if}
						{#if s?.address}
							<dt>Address</dt>
							<dd><span class="hc-num">{s.address}</span>{netWords(s.network) ? ` · ${netWords(s.network)}` : ''}</dd>
						{/if}
						{#if s?.roku_os || d.sw_version}
							<dt>Roku OS</dt>
							<dd>{s?.roku_os || d.sw_version}</dd>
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
						{#if heardAt(d)}
							<dt>Last heard</dt>
							<dd>{ago(heardAt(d), tick)}</dd>
						{/if}
					</dl>
					{#if d.available === false && s?.configured}
						<span class="hc-small">Listed in Settings. Gone for good? Remove it there.</span>
					{/if}
					<div class="hc-toolbar foot">
						<button class="hc-btn small" onclick={() => hc.ui.openDevice(d.device_id)}>Open the remote</button>
						{#if canRun}<button class="hc-btn small" disabled={busy === d.device_id || d.available === false} onclick={() => refresh(d)}
								>{busy === d.device_id ? 'Reading' : 'Refresh channels'}</button
							>{/if}
						{#if admin && canForget(d)}<span class="grow"></span><button class="hc-btn small danger" onclick={() => forget(d)}>Forget</button>{/if}
					</div>
				</section>
			{/each}
		</div>
	{:else if !rokus.length}
		<section class="hc-panel">
			<div class="hc-empty">
				<strong>No Rokus yet</strong>
				<span>Rokus on this network are found by themselves. One on another network is added by its address in Settings.</span>
				{#if canRun}<button class="hc-btn go" disabled={looking} onclick={look}>{looking ? 'Looking' : 'Look for Rokus'}</button>{/if}
				{#if admin}<button class="hc-btn" onclick={() => hc.ui.navigate(settingsHref(hc))}>Open Settings</button>{/if}
			</div>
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
	.warn {
		color: var(--state-bad-ink);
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
	.hc-notice-text .hc-small {
		display: block;
		font-weight: 400;
	}
</style>
