<svelte:options customElement={{ tag: 'hc-zwave-page', props: { host: { type: 'Object' } } }} />

<!-- Z-Wave's plugin page, inside the frame the app draws (title, state, tabs,
     About): the figures first (devices answering, signal, the controller,
     Z-Wave JS); what needs someone (a low battery, a device not answering,
     one no longer in the network); the controller; and, under Upkeep,
     rebuilding routes and backing up the stick. The devices themselves, with
     adding and removing, are on the Devices tab (Devices.svelte). Built from
     the app's shared parts (host.theme.sheet). -->
<script>
	import {
		adopt,
		devicesHref,
		downloadBackup,
		failed,
		follow,
		gone,
		listWords,
		lowBattery,
		rowsOf,
		start,
		cancel
	} from './lib/zwave.js';
	import RouteMap from './lib/RouteMap.svelte';
	import Stick from './lib/Stick.svelte';
	import { hopCounts, rssiShare } from './lib/routes.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const label = (d) => hc.devices.label(d);
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	let status = $state(null);
	let statusError = $state('');
	// A dot travels a device's route when it has just been heard or told something.
	let pulses = $state([]);
	let counts = new Map();
	let pulseKey = 0;
	function heard(nodes) {
		const next = new Map();
		const fresh = [];
		for (const n of nodes) {
			if (n.is_controller) continue;
			const now = { sent: n.statistics?.sent ?? 0, received: n.statistics?.received ?? 0 };
			const was = counts.get(n.node_id);
			if (was && now.received > was.received) fresh.push({ key: ++pulseKey, id: n.node_id, back: true });
			else if (was && now.sent > was.sent) fresh.push({ key: ++pulseKey, id: n.node_id, back: false });
			next.set(n.node_id, now);
		}
		counts = next;
		if (fresh.length) pulses = fresh.slice(0, 8);
	}
	async function readStatus() {
		const r = await hc.query('status');
		if (r.ok && r.data?.status !== 'error') {
			heard(r.data.nodes ?? []);
			status = r.data;
			statusError = '';
		} else statusError = failed(r);
	}
	$effect(() => {
		if (!hc) return;
		void readStatus();
		const t = setInterval(() => void readStatus(), 5000);
		return () => clearInterval(t);
	});

	// A device added or removed: ask again at once, so the list and the
	// network agree.
	const idsKey = $derived(devices.map((d) => d.device_id).sort().join(','));
	$effect(() => {
		if (hc && idsKey) void readStatus();
	});
	const connected = $derived(status?.connection?.state === 'connected');
	const rows = $derived(
		rowsOf(status, devices).sort((a, b) => (a.device ? label(a.device) : a.node.name ?? '').localeCompare(b.device ? label(b.device) : b.node.name ?? ''))
	);
	const answering = $derived(rows.filter((r) => r.node.status !== 'dead').length);
	const c = $derived(status?.controller ?? {});
	const lows = $derived(rows.filter((r) => lowBattery(r.node, r.device, alerts)));
	const dead = $derived(rows.filter((r) => r.node.status === 'dead'));
	const leftover = $derived(gone(status, devices));
	const nameOf = (r) => (r.device ? label(r.device) : r.node.name || `Node ${r.node.node_id}`);

	let error = $state('');

	// Rebuilding routes, with each device's progress.
	let rebuild = $state(null); // { rid, percent, message, done }
	async function rebuildRoutes() {
		error = '';
		const r = await start(hc, 'rebuild_routes');
		if (r.error) {
			error = r.error;
			return;
		}
		rebuild = { rid: r.rid, percent: 0, message: 'Starting' };
		follow(hc, r.rid, (e) => {
			if (e.stage === 'progress') rebuild = { ...rebuild, percent: e.percent ?? rebuild.percent, message: e.message ?? rebuild.message };
			else if (e.stage === 'complete') {
				const d = e.data ?? {};
				rebuild = { done: true, message: `Done: ${d.done ?? 0} rebuilt${d.skipped ? `, ${d.skipped} asleep (they update when they wake)` : ''}${d.failed ? `, ${d.failed} didn’t answer` : ''}.` };
				void readStatus();
			} else if (e.stage === 'error' || e.stage === 'timeout') rebuild = { done: true, message: e.message ?? 'It stopped' };
			else if (e.stage === 'canceled') rebuild = null;
		});
	}
	const stopRebuild = () => rebuild?.rid && cancel(hc, rebuild.rid);

	// The controller backup.
	let backingUp = $state('');
	let backedUp = $state('');
	async function backup() {
		error = '';
		backedUp = '';
		backingUp = 'Reading the stick…';
		const err = await downloadBackup(hc, (i, n) => (backingUp = `Downloading… ${Math.round((i / n) * 100)}%`));
		backingUp = '';
		if (err) error = err;
		else backedUp = 'Saved. Keep it somewhere safe.';
	}

	// The figures the page opens with.
	const asleep = $derived(rows.filter((r) => r.node.status === 'asleep'));
	const poor = $derived(rows.filter((r) => r.node.signal === 'poor'));
	const fair = $derived(rows.filter((r) => r.node.signal === 'fair'));
	const unmeasured = $derived(rows.filter((r) => !['good', 'fair', 'poor'].includes(r.node.signal)).length);
	// ---- the figures drawn ----
	const hops = $derived(hopCounts(status?.nodes ?? []));
	const hopTotal = $derived(Math.max(1, hops[0] + hops[1] + hops[2]));
	// Each device's signal strength, weakest first, as a bar.
	const strengths = $derived(
		rows
			.map((r) => ({ id: r.node.device_id, name: nameOf(r), share: r.node.status === 'dead' ? 0.04 : rssiShare(r.node.statistics?.rssi), rssi: r.node.statistics?.rssi, tone: r.node.status === 'dead' || r.node.signal === 'poor' ? 'bad' : r.node.signal === 'fair' ? 'warn' : 'good' }))
			.filter((x) => x.share !== null)
			.sort((a, b) => a.share - b.share)
	);
	const batteries = $derived(rows.filter((r) => typeof r.node.battery_pct === 'number').sort((a, b) => a.node.battery_pct - b.node.battery_pct));
	const lowCount = $derived(batteries.filter((r) => r.node.battery_pct <= 20).length);
	const mains = $derived(rows.filter((r) => r.node.power === 'mains').length);
	const open = (node) => (node.device_id ? hc.ui.openDevice(node.device_id) : hc.ui.navigate(devicesHref(hc)));
	const mapName = (node) => {
		const dev = devices.find((x) => x.device_id === node.device_id);
		return dev ? label(dev) : node.name || `Node ${node.node_id}`;
	};
	// The stick's own traffic, and how quiet the air is around it.
	const traffic = $derived.by(() => {
		const t = c.statistics;
		if (!t || typeof t.messagesTX !== 'number') return null;
		const sent = t.messagesTX;
		const lost = (t.messagesDroppedTX ?? 0) + (t.timeoutACK ?? 0) + (t.timeoutResponse ?? 0) + (t.timeoutCallback ?? 0) + (t.NAK ?? 0);
		return { sent, received: t.messagesRX ?? 0, lostPct: sent ? (lost / sent) * 100 : 0 };
	});
	const noise = $derived(
		Object.entries(c.statistics?.backgroundRSSI ?? {})
			.filter(([k, v]) => k.startsWith('channel') && typeof v?.average === 'number')
			.map(([k, v]) => ({ n: Number(k.slice(7)) + 1, dbm: v.average, share: Math.max(0.04, Math.min(1, (v.average + 110) / 50)), tone: v.average >= -75 ? 'bad' : v.average >= -88 ? 'warn' : 'good' }))
	);
	const count = (v) => (v >= 10000 ? `${(v / 1000).toFixed(1)}k` : String(v));

	// The controller's facts; one with nothing known is left out.
	const facts = $derived(
		[
			['Home ID', c.home_id ?? '', true],
			['Region', c.rf_region ?? '', false],
			['Firmware', [c.firmware_version, c.sdk_version ? `SDK ${c.sdk_version}` : ''].filter(Boolean).join(' · '), false],
			['Z-Wave JS', [status?.connection?.server_version, status?.connection?.driver_version ? `driver ${status.connection.driver_version}` : ''].filter(Boolean).join(' · '), false]
		].filter(([, v]) => v !== '' && v !== null && v !== undefined)
	);
</script>

<div class="page">
	<section class={['hc-panel', 'hero', { off: status && !connected }]}>
		<div class="lead">
			<span class="livetag"><i class={{ on: connected }}></i>{!status ? 'ASKING' : connected ? 'LIVE' : 'NOT CONNECTED'}</span>
			{#if !status}
				<h2 class="big">Asking Z-Wave JS</h2>
			{:else if !connected}
				<h2 class="big">Z-Wave JS is not answering</h2>
				<p class="hc-small">{status.connection?.last_error ?? 'Every Z-Wave device is offline until it is back.'}</p>
			{:else if rows.length}
				<h2 class="big"><b class={{ bad: dead.length > 0 }}>{answering} of {rows.length}</b> devices answering</h2>
				<p class="hc-small">{dead.length ? `${listWords(dead.map(nameOf))} ${dead.length === 1 ? 'is' : 'are'} not.` : 'Everything is in reach.'}{asleep.length ? ` ${asleep.length} asleep to save their batteries.` : ''}</p>
			{:else}
				<h2 class="big">No devices yet</h2>
				<p class="hc-small">Add your first on the Devices tab.</p>
			{/if}
			<div class="acts">
				<button class="hc-btn go" onclick={() => hc.ui.navigate(devicesHref(hc))}>{rows.length ? 'All devices' : 'Add a device'}</button>
				{#if dead.length}<button class="hc-btn" onclick={() => hc.ui.navigate(devicesHref(hc, 'dead'))}>Show what is not answering</button>{/if}
			</div>
			{#if rows.length}
				<ul class="key" aria-label="What the map shows">
					<li><i class="k disc"></i>Mains, repeats for others</li>
					<li><i class="k ringk"></i>Battery</li>
					<li><i class="k good"></i>Good</li>
					<li><i class="k warn"></i>Fair</li>
					<li><i class="k bad"></i>Poor or not answering</li>
				</ul>
			{/if}
		</div>
		{#if connected && rows.length}
			<div class="mapbox"><RouteMap nodes={status.nodes} nameOf={mapName} {pulses} onopen={open} /></div>
		{/if}
	</section>

	{#if connected && rows.length}
		<section class="four" aria-label="Z-Wave at a glance">
			<button type="button" class="hc-stat" onclick={() => hc.ui.navigate(devicesHref(hc, dead.length ? 'dead' : ''))}>
				<span class="hc-eyebrow">Devices</span>
				<span class="hc-stat-value">{rows.length}{#if dead.length}<small class="badk">&nbsp;· {dead.length} not answering</small>{/if}</span>
				<span class="split" aria-hidden="true"><i class="s-mains" style:flex={mains}></i><i class="s-batt" style:flex={rows.length - mains}></i></span>
				<span class="hc-small">{mains} mains · {rows.length - mains} battery</span>
			</button>
			<button type="button" class="hc-stat" onclick={() => hc.ui.navigate(devicesHref(hc, 'signal'))}>
				<span class="hc-eyebrow">Signal</span>
				<span class="hc-stat-value">{poor.length ? `${poor.length} poor` : fair.length ? `${fair.length} fair` : strengths.length ? 'Good' : 'Not measured'}</span>
				<span class="bars" role="img" aria-label="Each device's signal strength, weakest first">
					{#each strengths as x (x.id)}<i class={x.tone} style:height="{Math.round(8 + x.share * 92)}%" title="{x.name}: {x.rssi ?? '?'} dBm"></i>{/each}
				</span>
				<span class="hc-small">{strengths.length ? 'each device, weakest first' : `${unmeasured} not measured yet`}</span>
			</button>
			<div class="hc-stat">
				<span class="hc-eyebrow">Batteries</span>
				{#if batteries.length}
					<span class="hc-stat-value">{batteries.length - lowCount} fine{#if lowCount}<small class="badk">&nbsp;· {lowCount} low</small>{/if}</span>
					<span class="cells" role="img" aria-label="Each battery, lowest first">
						{#each batteries as r (r.node.device_id)}<i class={r.node.battery_pct <= 20 ? 'bad' : r.node.battery_pct <= 40 ? 'warn' : 'good'} title="{nameOf(r)}: {r.node.battery_pct}%"><b style:height="{Math.max(8, r.node.battery_pct)}%"></b></i>{/each}
					</span>
					<span class="hc-small">lowest is {nameOf(batteries[0])} at {batteries[0].node.battery_pct}%</span>
				{:else}
					<span class="hc-stat-value">None</span>
					<span class="hc-small">No battery devices</span>
				{/if}
			</div>
			<div class="hc-stat">
				<span class="hc-eyebrow">Routes</span>
				<span class="hc-stat-value">{hops[0]} direct</span>
				<span class="split" aria-hidden="true"><i class="h0" style:flex={hops[0]}></i><i class="h1" style:flex={hops[1]}></i><i class="h2" style:flex={hops[2]}></i></span>
				<span class="hc-small">{hops[1]} through one repeater · {hops[2]} through more{hopTotal < rows.length ? ` · ${rows.length - hopTotal} not known yet` : ''}</span>
			</div>
		</section>
	{/if}

	{#if statusError}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{statusError}</span></div>{/if}
	{#each lows as r (r.node.device_id)}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>{nameOf(r)}’s battery is at {r.node.battery_pct}%<span class="hc-small"
					>{r.device?.device_type === 'lock' ? 'Locks stop answering well below 20%. Change the batteries soon.' : 'Change the battery soon.'}</span
				></span
			>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(r.node.device_id)}>Open {r.device?.device_type === 'lock' ? 'the lock' : 'it'}</button>
		</div>
	{/each}
	{#if dead.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{listWords(dead.map(nameOf))} {dead.length === 1 ? 'isn’t' : 'aren’t'} answering<span class="hc-small"
					>Shown offline, kept with {dead.length === 1 ? 'its' : 'their'} room and automations. Open {dead.length === 1 ? 'it' : 'one'} to ping it. If it’s gone for good, remove or replace it.</span
				></span
			>
			<span class="acts">{#each dead as r (r.node.device_id)}<button class="hc-btn small" onclick={() => hc.ui.openDevice(r.node.device_id)}>Open {nameOf(r)}</button>{/each}</span>
		</div>
	{/if}
	{#if leftover.length}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>{listWords(leftover.map(label))} {leftover.length === 1 ? 'is' : 'are'} no longer in the Z-Wave network<span class="hc-small"
					>Removed with another app, or reset. homeCore keeps {leftover.length === 1 ? 'it' : 'them'} until you say. Remove {leftover.length === 1 ? 'it' : 'each'} on its row in Devices.</span
				></span
			>
			<button class="hc-btn small" onclick={() => hc.ui.navigate(devicesHref(hc, 'gone'))}>Show {leftover.length === 1 ? 'it' : 'them'} in Devices</button>
		</div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}

	<div class="pair">
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Controller</h2>
				<span class="hc-state tag {!status ? 'info' : connected ? 'good' : 'bad'}">{!status ? 'Asking' : connected ? 'Connected' : 'Not answering'}</span>
			</div>
			{#if facts.length}
				<div class="stickrow">
					<Stick state={connected ? 'good' : 'bad'} size={112} />
					<div class="who">
						<strong>{c.model || 'Z-Wave controller'}</strong>
						{#if c.location}<span class="hc-small">In {c.location}</span>{/if}
						<span class="chips">
							{#if c.rf_region}<span class="hc-chip">{c.rf_region}</span>{/if}
							{#if c.firmware_version}<span class="hc-chip">Firmware {c.firmware_version}</span>{/if}
							{#if c.sdk_version}<span class="hc-chip">SDK {c.sdk_version}</span>{/if}
						</span>
					</div>
				</div>
				{#if traffic || noise.length}
					<div class="health">
						{#if traffic}
							<div class="meter">
								<span class="hc-eyebrow">Traffic</span>
								<span class="mv">{count(traffic.sent)} sent · {count(traffic.received)} heard</span>
								<span class="track"><i class={traffic.lostPct >= 5 ? 'bad' : traffic.lostPct >= 1 ? 'warn' : 'good'} style:width="{Math.max(2, 100 - traffic.lostPct * 10)}%"></i></span>
								<span class="hc-small">{traffic.lostPct < 0.1 ? 'Nothing lost' : `${traffic.lostPct.toFixed(1)}% not delivered`}</span>
							</div>
						{/if}
						{#if noise.length}
							<div class="meter">
								<span class="hc-eyebrow">Air around the stick</span>
								<span class="mv">{noise.some((x) => x.tone === 'bad') ? 'Noisy' : noise.some((x) => x.tone === 'warn') ? 'Some noise' : 'Quiet'}</span>
								<span class="noise" role="img" aria-label="Background noise on each channel">
									{#each noise as x (x.n)}<i class={x.tone} style:height="{Math.round(x.share * 100)}%" title="Channel {x.n}: {x.dbm} dBm"></i>{/each}
								</span>
								<span class="hc-small">{noise.map((x) => `${x.dbm} dBm`).join(' · ')}{noise.some((x) => x.tone !== 'good') ? '. A USB extension cable moves the stick away from the noise.' : ''}</span>
							</div>
						{/if}
					</div>
				{/if}
				<dl class="hc-kv">
					{#each facts as [k, v, mono] (k)}
						<dt>{k}</dt>
						<dd class:hc-num={mono}>{v}</dd>
					{/each}
				</dl>
			{:else}
				<div class="hc-panel-body"><span class="hc-small">{status ? 'Nothing is known about the stick until Z-Wave JS answers.' : 'Asking Z-Wave JS…'}</span></div>
			{/if}
		</section>

		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Upkeep</h2>
				<span class="hc-small">Things you rarely need</span>
			</div>
			<ul class="hc-list">
				<li class="hc-item">
					<span class="hc-item-icon" aria-hidden="true"
						><svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"
							><path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8"></path><path d="M21 3v5h-5"></path></svg
						></span
					>
					<span class="hc-item-body"
						>Rebuild routes<span class="hc-small"
							>Each device finds its best path to the controller again. Useful after moving devices. Takes a few minutes; battery devices update when they next wake.</span
						></span
					>
					{#if rebuild && !rebuild.done}
						<button class="hc-btn small" onclick={stopRebuild}>Stop</button>
						<div class="more">
							<div class="bar" role="progressbar" aria-label="Rebuilding routes" aria-valuemin="0" aria-valuemax="100" aria-valuenow={rebuild.percent}><div style:width={`${rebuild.percent}%`}></div></div>
							<span class="hc-small">{rebuild.message}</span>
						</div>
					{:else}
						{#if admin}<button class="hc-btn small" disabled={!connected} onclick={rebuildRoutes}>Rebuild</button>{/if}
						{#if rebuild?.done}<div class="more"><span class="hc-state good">{rebuild.message}</span></div>{/if}
					{/if}
				</li>
				<li class="hc-item">
					<span class="hc-item-icon" aria-hidden="true"
						><svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"
							><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"></path><path d="M7 10l5 5 5-5"></path><path d="M12 15V3"></path></svg
						></span
					>
					<span class="hc-item-body"
						>Back up the controller<span class="hc-small"
							>Saves the stick’s memory, every device and its pairing, to a file. Keep it somewhere safe; it rebuilds the network on a new stick.</span
						></span
					>
					{#if admin}<button class="hc-btn small" disabled={!connected || !!backingUp} onclick={backup}>Download</button>{/if}
					{#if backingUp}<div class="more"><span class="hc-small">{backingUp}</span></div>{/if}
					{#if backedUp}<div class="more"><span class="hc-state good">{backedUp}</span></div>{/if}
				</li>
			</ul>
		</section>
	</div>
</div>

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-zwave-devices host={hc}></hc-zwave-devices>{/if}

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-notice-text .hc-small,
	.hc-item-body .hc-small {
		display: block;
	}
	.hc-notice-text .hc-small {
		margin-top: 2px;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.hc-panel {
		overflow: hidden;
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
	.hc-stat.bad .calm {
		color: var(--ink-muted);
	}
	.hc-state {
		white-space: normal;
	}
	.hero {
		display: grid;
		grid-template-columns: minmax(0, 1fr) minmax(0, 1.25fr);
		gap: var(--space-4);
		align-items: center;
		padding: var(--space-4);
		background: radial-gradient(120% 140% at 100% 0%, var(--tint), transparent 60%), var(--surface);
	}
	.hero.off {
		grid-template-columns: 1fr;
	}
	.lead {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		align-items: flex-start;
		padding: var(--space-2);
	}
	.big {
		margin: 0;
		font-size: clamp(1.5rem, 1rem + 2vw, 2.3rem);
		line-height: 1.15;
	}
	.big b {
		color: var(--state-good-ink);
	}
	.big b.bad {
		color: var(--state-bad-ink);
	}
	.lead p {
		margin: 0;
	}
	.livetag {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		font-size: var(--text-label);
		font-weight: 600;
		letter-spacing: 0.08em;
		color: var(--ink-muted);
	}
	.livetag i {
		width: 8px;
		height: 8px;
		border-radius: var(--r-pill);
		background: var(--state-bad);
	}
	.livetag i.on {
		background: var(--state-good);
		animation: blink 2s ease-in-out infinite;
	}
	@keyframes blink {
		50% {
			opacity: 0.3;
		}
	}
	.mapbox {
		min-width: 0;
		border: 1px solid var(--line);
		border-radius: var(--r-l);
		background: var(--bg);
		padding: var(--space-2);
	}
	.key {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2) var(--space-3);
		font-size: var(--text-small);
		color: var(--ink-muted);
	}
	.key li {
		display: inline-flex;
		align-items: center;
		gap: var(--space-1);
	}
	.k {
		width: 10px;
		height: 10px;
		border-radius: var(--r-pill);
		background: var(--ink-muted);
	}
	.k.ringk {
		background: none;
		border: 2.500px solid var(--ink-muted);
	}
	.k.good,
	.bars .good,
	.noise .good,
	.track .good,
	.cells .good b {
		background: var(--state-good);
	}
	.k.warn,
	.bars .warn,
	.noise .warn,
	.track .warn,
	.cells .warn b {
		background: var(--accent);
	}
	.k.bad,
	.bars .bad,
	.noise .bad,
	.track .bad,
	.cells .bad b {
		background: var(--state-bad);
	}
	.four {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 210px), 1fr));
		gap: var(--space-4);
	}
	.badk {
		font-size: var(--text-small);
		font-weight: 600;
		color: var(--state-bad-ink);
	}
	.split {
		display: flex;
		gap: 2px;
		height: 8px;
		border-radius: var(--r-pill);
		overflow: hidden;
		background: var(--track-off);
	}
	.s-mains,
	.h0 {
		background: var(--state-good);
	}
	.s-batt,
	.h1 {
		background: var(--state-media);
	}
	.h2 {
		background: var(--accent);
	}
	.bars,
	.noise {
		display: flex;
		align-items: flex-end;
		gap: 3px;
		height: 44px;
	}
	.bars i,
	.noise i {
		flex: 1;
		max-width: 18px;
		border-radius: var(--r-s) var(--r-s) 0 0;
	}
	.cells {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-1);
		height: 44px;
		align-items: flex-end;
	}
	.cells i {
		display: flex;
		align-items: flex-end;
		width: 14px;
		height: 30px;
		border: 1.500px solid var(--line-strong);
		border-radius: var(--r-s);
		padding: 1px;
	}
	.cells i.bad {
		border-color: var(--state-bad);
	}
	.cells b {
		width: 100%;
		border-radius: 0;
	}
	.stickrow {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-4);
		padding: var(--space-4);
	}
	.who {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		flex: 1 1 160px;
		min-width: 0;
	}
	.who strong {
		font-size: 15px;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		margin-top: var(--space-2);
	}
	.hc-chip {
		white-space: nowrap;
	}
	.health {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 200px), 1fr));
		gap: var(--space-4);
		padding: 0 var(--space-4) var(--space-4);
	}
	.meter {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
	}
	.mv {
		font-weight: 600;
	}
	.track {
		height: 8px;
		border-radius: var(--r-pill);
		background: var(--track-off);
		overflow: hidden;
	}
	.track i {
		display: block;
		height: 100%;
	}
	.noise {
		height: 36px;
	}
	.noise i {
		max-width: 40px;
	}
	@media (max-width: 860px) {
		.hero {
			grid-template-columns: 1fr;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.livetag i.on {
			animation: none;
		}
	}
	.pair {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	.more {
		flex: 1 1 100%;
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		min-width: 0;
	}
	.bar {
		height: 8px;
		border-radius: var(--r-pill);
		background: var(--track-off);
		overflow: hidden;
	}
	.bar div {
		height: 100%;
		background: var(--accent);
		transition: width 0.4s;
	}
</style>
