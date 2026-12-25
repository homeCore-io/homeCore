<!-- A YoLink lock: locked or not, and how it last changed; Lock / Unlock
     (unlocking asks first); the door, the battery, the last problem; and the
     lock's own settings: lock again after, beep volume. -->
<script>
	import { autoChoices, batteryLow, BATTERY_WORDS, failed, hubFailures, lastLine, lastProblem, lockState, num, quarters, SOUND } from './yolink.js';

	let { hc, dev, canRun = false } = $props();
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));

	const a = $derived(dev?.attributes ?? {});
	const label = $derived(dev ? hc.devices.label(dev) : '');
	const off = $derived(dev?.available === false);
	const line = $derived(lastLine(dev));
	const q = $derived(quarters(dev));
	const low = $derived(batteryLow(dev, alerts));
	const problem = $derived(lastProblem(dev));
	const auto = $derived(num(a.auto_lock_secs));
	const sound = $derived(num(a.sound_level));
	const settable = $derived(auto !== undefined || sound !== undefined);

	let error = $state('');
	let busy = $state(false);
	// A command homeCore took can still fail at the hub; the plugin says
	// why on the device, every time (see `hubFailures`).
	const hub = hubFailures();
	$effect(() => {
		const said = hub.seen(a);
		if (said) error = said;
	});

	async function send(body) {
		error = '';
		hub.sent();
		busy = true;
		const r = await hc.command(dev.device_id, body);
		busy = false;
		const why = failed(r);
		if (why) error = why;
		return !why;
	}
	// A setting the hub refused goes back to what the lock has: the select's
	// value is one way, and used to keep showing the refused choice.
	async function setting(e, key, have) {
		const el = e.currentTarget;
		const ok = await send({ [key]: Number(el.value) });
		if (!ok) el.value = String(have);
	}
	async function toggle() {
		if (a.locked === true) {
			const ok = await hc.ui.confirm({ title: `Unlock ${label}?`, body: 'The door opens to anyone.', go: 'Unlock' });
			if (!ok) return;
			await send({ locked: false });
		} else await send({ locked: true });
	}
</script>

<div class="lock">
	<section class="hc-panel">
		<div class="hc-panel-body hero">
			<div class="words">
				<span class="state" class:open={a.locked !== true} class:bad={off}>{off ? 'Not reporting' : lockState(dev)}</span>
				{#if line}<span class="hc-small">{line}</span>{/if}
			</div>
			<button class="hc-btn go large" disabled={!canRun || busy || off} onclick={toggle}>{a.locked === true ? 'Unlock' : 'Lock'}</button>
		</div>
	</section>
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	<div class="tiles">
		<div class="hc-stat">
			<span class="hc-eyebrow">Door</span>
			<span class="hc-stat-value">{a.open === true ? 'Open' : a.open === false ? 'Closed' : 'No door sensor'}</span>
		</div>
		<div class="hc-stat" class:bad={low}>
			<span class="hc-eyebrow">Battery</span>
			<span class="hc-stat-value">{q === undefined ? 'Not reported' : low ? `Low · ${q} of 4` : `${BATTERY_WORDS[q]} · ${q} of 4`}</span>
		</div>
		<div class="hc-stat">
			<span class="hc-eyebrow">Last problem</span>
			{#if problem}
				<span class="hc-stat-value">{problem.what}</span>
				<span class="hc-small">{problem.line}</span>
			{:else}
				<span class="hc-stat-value">None</span>
			{/if}
		</div>
	</div>
	{#if settable}
		<section class="hc-panel">
			<div class="hc-panel-head"><h2>The lock’s own settings</h2></div>
			<div class="hc-panel-body own">
				{#if auto !== undefined}
					<label class="row"
						><span>Lock again after</span><select class="hc-select" value={String(auto)} disabled={!canRun || busy || off} onchange={(e) => setting(e, 'auto_lock_secs', auto)}>
							{#each autoChoices(auto) as [secs, words] (secs)}<option value={String(secs)}>{words}</option>{/each}
						</select></label
					>
				{/if}
				{#if sound !== undefined}
					<label class="row"
						><span>Beep volume</span><select class="hc-select" value={String(sound)} disabled={!canRun || busy || off} onchange={(e) => setting(e, 'sound_level', sound)}>
							{#each SOUND as [level, words] (level)}<option value={String(level)}>{words}</option>{/each}
						</select></label
					>
				{/if}
				<span class="hc-small">The lock keeps these itself, so they work if homeCore is down. Codes and fingerprints stay in the YoLink app.</span>
			</div>
		</section>
	{/if}
</div>

<style>
	.lock {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hero {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-4);
	}
	.words {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		flex: 1 1 200px;
		min-width: 0;
	}
	.state {
		font-size: var(--text-title);
		font-weight: 600;
		line-height: 1.15;
		color: var(--state-good-ink);
	}
	/* Unlocked is on, not wrong; not reporting is wrong. */
	.state.open {
		color: var(--state-on-ink);
	}
	.state.bad {
		color: var(--state-bad-ink);
	}
	.own {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.row {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2) var(--space-3);
	}
	.row .hc-select {
		width: auto;
		min-width: 150px;
		max-width: 100%;
	}
	.tiles {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: var(--space-3);
	}
	.tiles .hc-stat {
		padding: var(--space-3);
	}
	/* A device's panel is narrow: the figures are words, not headline numbers. */
	.tiles .hc-stat-value {
		font-size: var(--text-row);
		line-height: 1.3;
	}
	@media (max-width: 480px) {
		.tiles {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
	}
</style>
