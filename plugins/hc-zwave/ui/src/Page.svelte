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
	async function readStatus() {
		const r = await hc.query('status');
		if (r.ok && r.data?.status !== 'error') {
			status = r.data;
			statusError = '';
		} else statusError = failed(r);
	}
	$effect(() => {
		if (!hc) return;
		void readStatus();
		const t = setInterval(() => void readStatus(), 10000);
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
	const stats = $derived.by(() => {
		const conn = status?.connection ?? {};
		const sleeping = asleep.length ? ` · ${asleep.length} asleep` : '';
		return [
			{
				label: 'Devices',
				show: dead.length ? 'dead' : '',
				value: status ? String(rows.length) : 'Asking',
				detail: !status ? 'Asking Z-Wave JS…' : dead.length ? `${dead.length} not answering${sleeping}` : rows.length ? `All answering${sleeping}` : 'None in the network yet',
				bad: dead.length > 0
			},
			{
				label: 'Signal',
				show: poor.length || fair.length ? 'signal' : undefined,
				value: poor.length ? `${poor.length} poor` : fair.length ? `${fair.length} fair` : rows.length && unmeasured < rows.length ? 'Good' : 'Not measured',
				detail: poor.length
					? `${fair.length ? `${fair.length} fair · ` : ''}rebuilding routes may help`
					: fair.length
						? 'Rebuilding routes may help'
						: unmeasured
							? `${unmeasured} not measured yet`
							: rows.length
								? 'Every device has a good signal'
								: '',
				bad: poor.length > 0,
				// Advice, not the fault: the count above is what is wrong.
				calm: true
			},
			{ label: 'Controller', value: c.model || 'Not known', detail: c.location ? `In ${c.location}` : (c.rf_region ?? ''), bad: false },
			{
				label: 'Z-Wave JS',
				value: !status ? 'Asking' : connected ? 'Connected' : 'Not answering',
				detail: connected ? (conn.server_version ? `Version ${conn.server_version}` : '') : (conn.last_error ?? ''),
				bad: !!status && !connected
			}
		];
	});

	// The controller's facts; one with nothing known is left out.
	const facts = $derived(
		[
			['Stick', [c.model, c.location].filter(Boolean).join(' · '), false],
			['Home ID', c.home_id ?? '', true],
			['Region', c.rf_region ?? '', false],
			['Firmware', [c.firmware_version, c.sdk_version ? `SDK ${c.sdk_version}` : ''].filter(Boolean).join(' · '), false],
			['Z-Wave JS', [status?.connection?.server_version, status?.connection?.driver_version ? `driver ${status.connection.driver_version}` : ''].filter(Boolean).join(' · '), false]
		].filter(([, v]) => v !== '' && v !== null && v !== undefined)
	);
</script>

<div class="page">
	<section class="hc-stats" aria-label="Z-Wave at a glance">
		{#each stats as t (t.label)}
			{#if t.show !== undefined}
				<button type="button" class="hc-stat" class:bad={t.bad} onclick={() => hc.ui.navigate(devicesHref(hc, t.show))}>
					<span class="hc-eyebrow">{t.label}</span>
					<span class="hc-stat-value">{t.value}</span>
					{#if t.detail}<span class="hc-small" class:calm={t.calm}>{t.detail}</span>{/if}
				</button>
			{:else}
				<div class="hc-stat" class:bad={t.bad}>
					<span class="hc-eyebrow">{t.label}</span>
					<span class="hc-stat-value">{t.value}</span>
					{#if t.detail}<span class="hc-small" class:calm={t.calm}>{t.detail}</span>{/if}
				</div>
			{/if}
		{/each}
	</section>

	{#if statusError}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{statusError}</span></div>{/if}
	{#if status && !connected}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>Every Z-Wave device is offline until Z-Wave JS answers<span class="hc-small"
					>Commands are not kept for later: anything sent while it is away fails and says so. This page fills in again when it is back.</span
				></span
			>
		</div>
	{/if}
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
