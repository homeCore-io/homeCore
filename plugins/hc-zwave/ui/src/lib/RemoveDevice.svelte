<!-- Remove a device by its pairing button. The device that leaves the network
     leaves homeCore too; automations that used it are turned off, as homeCore
     does when a device is deleted. -->
<script>
	import { cancel, follow, listWords, start, turnOffAutomationsUsing } from './zwave.js';

	let { hc, onclose } = $props();
	const WINDOW = 60;

	let dialog = $state();
	let rid = $state(null);
	let stop = null;
	let left = $state(WINDOW);
	let error = $state('');
	let removed = $state(null); // { name, automations }
	// Names as homeCore knew them, from before the device left.
	let known = {};

	$effect(() => {
		dialog?.showModal();
		void begin();
		const t = setInterval(() => {
			if (rid && left > 0) left -= 1;
		}, 1000);
		return () => {
			clearInterval(t);
			stop?.();
		};
	});

	async function begin() {
		error = '';
		removed = null;
		left = WINDOW;
		known = Object.fromEntries(hc.devices.list().map((d) => [d.device_id, hc.devices.label(d)]));
		const r = await start(hc, 'exclude_node');
		if (r.error) {
			error = r.error;
			return;
		}
		rid = r.rid;
		stop = follow(hc, r.rid, onEvent);
	}

	async function onEvent(e) {
		if (e.stage === 'complete') {
			rid = null;
			const id = e.data?.device_id;
			const name = known[id] ?? e.data?.name ?? (id ? `Node ${id.split('.').pop()}` : 'the device');
			removed = { name, automations: null, other: !known[id] };
			removed = { ...removed, automations: id ? await turnOffAutomationsUsing(hc, id) : [] };
		} else if (e.stage === 'error' || e.stage === 'timeout') {
			rid = null;
			error = e.message ?? 'It stopped';
		} else if (e.stage === 'canceled') {
			rid = null;
		}
	}

	async function close() {
		if (rid) await cancel(hc, rid);
		stop?.();
		dialog?.close();
		onclose?.();
	}
	const mmss = (s) => `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
</script>

<dialog bind:this={dialog} class="sheet" onclose={() => onclose?.()} aria-label="Remove a device">
	<div class="body">
		<div class="title">
			<span class="hc-eyebrow">Remove a device</span>
			<button class="hc-btn icon quiet x" aria-label="Close" onclick={close}>×</button>
		</div>
		<div class="hc-panel"><div class="hc-panel-body card">
			<span class="hc-section-title">Press the pairing button on the device to remove</span>
			<span class="lead">The same button you used to add it. Any Z-Wave device can be removed this way, even one from another system.</span>
			{#if rid}
				<div class="wait"><span class="dot"></span><span>Waiting… {mmss(left)} left</span></div>
			{/if}
			{#if removed}
				<div class="note">
					<strong class="hc-state good">Removed {removed.name}</strong>
					{#if removed.automations === null}
						<span class="hc-quiet">Checking its automations…</span>
					{:else}
						{@const off = removed.automations.off}
						{@const on = removed.automations.on}
						{#if off.length}
							<span class="hc-quiet">{off.length} automation{off.length === 1 ? '' : 's'} used it and {off.length === 1 ? 'is' : 'are'} now turned off: {listWords(off)}.</span>
						{/if}
						{#if on.length}
							<span class="hc-quiet">Still on, and missing it: {listWords(on)}. Open {on.length === 1 ? 'it' : 'them'} to choose another device.</span>
						{/if}
						{#if !off.length && !on.length}
							<span class="hc-quiet">{removed.other ? 'It wasn’t one of this house’s devices. It is reset now, ready to add.' : 'No automation used it.'}</span>
						{/if}
					{/if}
				</div>
			{/if}
			{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
			<div class="buttons">
				{#if removed || error}
					<button class="hc-btn" onclick={begin}>{removed ? 'Remove another' : 'Try again'}</button>
					<button class="hc-btn go" onclick={close}>Done</button>
				{:else}
					<button class="hc-btn" onclick={close}>Stop</button>
				{/if}
			</div>
		</div></div>
		<div class="hc-notice">
			<span class="hc-notice-text">A device that’s broken or gone<span class="hc-small">If it can’t press a button any more, open it from the page: once it’s “Not answering”, its Health tab offers “Remove it from the network”, or “Replace it” to put a new one in its place and keep its automations.</span></span>
		</div>
	</div>
</dialog>

<style>
	.sheet {
		border: none;
		padding: 0;
		border-radius: var(--r-l);
		background: var(--bg, var(--surface));
		color: var(--ink);
		width: min(560px, calc(100vw - 32px));
		max-height: calc(100dvh - 48px);
		/* style-guard: ok a shadow has no named value */
		box-shadow: 0 8px 30px rgba(0, 0, 0, 0.18);
	}
	.sheet::backdrop {
		/* style-guard: ok ::backdrop has no tokens before Safari 17.4 */
		background: var(--scrim, rgb(0 0 0 / 0.45));
	}
	.body {
		display: flex;
		flex-direction: column;
		gap: 14px;
		padding: 18px;
	}
	.title {
		display: flex;
		align-items: center;
		justify-content: space-between;
	}
	.x {
		font-size: 20px;
		font-weight: 400;
	}
	.card {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.hc-notice-text .hc-small {
		display: block;
		margin-top: 2px;
	}
	.lead {
		font-size: var(--text-body);
		line-height: 20px;
		color: var(--ink-muted);
	}
	.wait {
		display: flex;
		align-items: center;
		gap: 10px;
		background: var(--surface-2);
		border-radius: var(--r-m);
		padding: 12px 14px;
	}
	.dot {
		width: 10px;
		height: 10px;
		border-radius: 50%;
		background: var(--state-on);
		animation: pulse 1.6s ease-in-out infinite;
	}
	@keyframes pulse {
		50% {
			opacity: 0.35;
		}
	}
	.note {
		display: flex;
		flex-direction: column;
		gap: 4px;
		background: var(--state-good-bg);
		border-radius: var(--r-m);
		padding: var(--space-3);
	}
	.note .hc-state {
		white-space: normal;
	}
	.note .hc-quiet {
		font-size: 14px;
	}
	.buttons {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
		justify-content: flex-end;
	}
</style>
