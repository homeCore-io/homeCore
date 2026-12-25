<!-- A device's health: whether it answers and when it was last heard, its
     signal and messages, its route, security, power, node and firmware; Ping,
     rebuild its routes, interview it again. A device that stops answering
     offers removing it from the network, or replacing it. -->
<script>
	import AddDevice from './AddDevice.svelte';
	import { ago, failed, num, powerDetail, routeWords, securityWords, SIGNAL_WORDS, STATUS_WORDS } from './zwave.js';

	let { hc, deviceId, node, name = '', admin = false, onchanged } = $props();

	let pinged = $state('');
	let busy = $state('');
	let error = $state('');
	let firmware = $state('');
	let replacing = $state(false);
	let tick = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (tick = Date.now()), 30000);
		return () => clearInterval(t);
	});

	const st = $derived(node?.statistics ?? {});
	const dead = $derived(node?.status === 'dead');
	const statusWord = $derived(STATUS_WORDS[node?.status] ?? 'Not heard yet');
	const heard = $derived(node?.last_seen ? `heard ${ago(node.last_seen, tick)}` : node?.status === 'asleep' ? 'asleep until it next wakes' : '');
	const signalLine = $derived(
		[num(st.rssi) !== undefined ? `${st.rssi} dBm` : '', num(st.rtt_ms) !== undefined ? `${Math.round(st.rtt_ms)} ms round trip` : ''].filter(Boolean).join(' · ') || 'not measured yet'
	);

	async function run(id, word, extra = {}) {
		busy = id;
		error = '';
		const r = await hc.action(id, { device_id: deviceId, ...extra });
		busy = '';
		const err = failed(r);
		if (err) error = err;
		else onchanged?.();
		return err ? null : r.data;
	}

	async function ping() {
		pinged = '';
		const d = await run('ping_node', 'Ping');
		if (d) pinged = d.responded ? `Answered in ${d.ms} ms.` : 'It didn’t answer.';
	}

	async function checkFirmware() {
		firmware = 'Asking…';
		const r = await hc.action('check_firmware', { device_id: deviceId });
		const err = failed(r);
		if (err) firmware = `Couldn’t check: ${err}`;
		else {
			const u = r.data.updates ?? [];
			firmware = u.length ? `Version ${u[0].version} is available${u[0].changelog ? `: ${u[0].changelog}` : ''}. Install it from Z-Wave JS UI.` : 'It’s up to date.';
		}
	}

	async function removeFailed() {
		const ok = await hc.ui.confirm({
			title: `Remove ${name || 'this device'} from the network?`,
			body: 'For a device that is broken or gone. If it comes back to life it will need adding again.',
			lost: ['Its room', 'Its place in automations and on dashboards'],
			go: 'Remove it',
			danger: true
		});
		if (ok) await run('remove_failed_node', 'Remove');
	}

	async function reinterview() {
		const ok = await hc.ui.confirm({
			title: 'Ask it what it can do again?',
			body: 'It is interviewed again, as when it was added. A battery device answers when it next wakes.',
			go: 'Ask again'
		});
		if (ok) await run('reinterview_node', 'Interview');
	}
</script>
{#if node}
	<div class="health">
		<div class="hc-stats">
			<div class="hc-stat" class:bad={dead}>
				<span class="hc-eyebrow">Status</span>
				<span class="hc-stat-value"><span class="hc-state {dead ? 'bad' : node.status === 'unknown' || node.status === 'asleep' ? 'off' : 'good'}">{statusWord}</span></span>
				{#if heard}<span class="hc-small">{heard}</span>{/if}
			</div>
			<div class="hc-stat" class:bad={node.signal === 'poor'}>
				<span class="hc-eyebrow">Signal</span>
				<span class="hc-stat-value">{SIGNAL_WORDS[node.signal] ?? 'Not measured'}</span>
				<span class="hc-small">{signalLine}</span>
			</div>
			<div class="hc-stat" class:bad={!!st.failed}>
				<span class="hc-eyebrow">Messages</span>
				<span class="hc-stat-value">{(st.sent ?? 0).toLocaleString()} sent</span>
				<span class="hc-small">{st.failed ? `${st.failed.toLocaleString()} didn’t arrive` : 'all arrived'}</span>
			</div>
		</div>
		<section class="hc-panel">
			<dl class="hc-kv">
				<dt>Route</dt>
				<dd>{routeWords(node.route)}</dd>
				<dt>Security</dt>
				<dd>{securityWords(node.security)}</dd>
				<dt>Power</dt>
				<dd>{powerDetail(node)}</dd>
				<dt>Node</dt>
				<dd class="hc-num">{node.node_id}</dd>
				<dt>Firmware</dt>
				<dd class="fw">
					<span>{node.firmware ?? 'Not known'}</span>
					<button class="hc-btn small" onclick={checkFirmware}>Check for an update</button>
					{#if firmware}<span class="hc-small said">{firmware}</span>{/if}
				</dd>
			</dl>
		</section>
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h3>Upkeep</h3>
				<span class="hc-small">Things you rarely need</span>
			</div>
			<div class="hc-panel-body acts">
				<div class="btns">
					<button class="hc-btn small" disabled={!!busy} onclick={ping}>{busy === 'ping_node' ? 'Pinging' : 'Ping'}</button>
					{#if admin && !dead}
						<button class="hc-btn small" disabled={!!busy} onclick={() => run('rebuild_node_routes', 'Rebuild')}>{busy === 'rebuild_node_routes' ? 'Rebuilding' : 'Rebuild its routes'}</button>
						<button class="hc-btn small" disabled={!!busy} onclick={reinterview}>Ask it what it can do again</button>
					{/if}
					{#if admin && dead}
						<button class="hc-btn small" disabled={!!busy} onclick={() => (replacing = true)}>Replace it</button>
						<button class="hc-btn small danger" disabled={!!busy} onclick={removeFailed}>Remove it from the network</button>
					{/if}
				</div>
				{#if pinged}<span class="hc-state {pinged.startsWith('It didn') ? 'bad' : 'good'}">{pinged}</span>{/if}
				{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
				{#if busy === 'rebuild_node_routes'}<span class="hc-small">This can take a minute.</span>{/if}
				<span class="hc-small"
					>{dead
						? 'It has stopped answering. Ping it once it has power again. Gone for good? Remove it from the network, or replace it with a new one, which keeps its name, room and automations.'
						: 'A device that stops answering shows here as “Not answering”, with Ping and, if it’s gone for good, “Remove it from the network”.'}</span
				>
			</div>
		</section>
	</div>
	{#if replacing}
		<AddDevice {hc} replace={deviceId} replaceName={name} onclose={() => ((replacing = false), onchanged?.())} />
	{/if}
{:else}
	<p class="hc-small">Asking Z-Wave JS about it…</p>
{/if}

<style>
	.health {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-stats {
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 150px), 1fr));
		gap: var(--space-3);
	}
	.hc-state {
		white-space: normal;
	}
	.fw {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-2) var(--space-3);
	}
	.said {
		flex: 1 1 100%;
	}
	.acts {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.btns {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
</style>
