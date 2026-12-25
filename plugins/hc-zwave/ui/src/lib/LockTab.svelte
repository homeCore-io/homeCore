<!-- A lock: locked or not, and how it last changed; Lock / Unlock (unlocking
     asks first); the door, the battery, the bolt; and how it locks again by
     itself. -->
<script>
	import { failed, lastLine, lowBattery, num, RELOCK_CHOICES, relockBody, relockOf } from './zwave.js';

	let { hc, dev, names = {}, canRun = false, admin = false } = $props();

	const a = $derived(dev?.attributes ?? {});
	const label = $derived(dev ? hc.devices.label(dev) : '');
	const state = $derived(a.jammed === true ? 'Jammed' : a.locked === true ? 'Locked' : a.locked === false ? 'Unlocked' : 'Not sure');
	const line = $derived(lastLine(dev, names));
	const battery = $derived(num(a.battery_pct));
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const low = $derived(lowBattery(undefined, dev, alerts));
	const relock = $derived(relockOf(dev));
	const canRelock = $derived(a.lock_operation_type !== undefined || a.lock_auto_relock_secs !== undefined);
	const choices = $derived(RELOCK_CHOICES.some(([s]) => s === relock) ? RELOCK_CHOICES : [...RELOCK_CHOICES, [relock, `${relock} seconds`]]);

	let error = $state('');
	let busy = $state(false);
	// A command homeCore took can still fail at the lock; the plugin says why
	// on the device (`last_command_error`).
	let sentAt = $state(0);
	let lastSaid = $state(undefined);
	$effect(() => {
		const said = a.last_command_error ?? null;
		if (lastSaid !== undefined && said && said !== lastSaid && Date.now() - sentAt < 30000) error = said;
		lastSaid = said;
	});

	async function send(body) {
		error = '';
		sentAt = Date.now();
		busy = true;
		const r = await hc.command(dev.device_id, body);
		busy = false;
		if (!r.ok) error = r.error;
	}

	async function toggle() {
		// Unknown offers Lock: securing it is the safe thing to offer.
		if (a.locked === true) {
			const ok = await hc.ui.confirm({ title: `Unlock ${label}?`, body: 'The door opens to anyone.', go: 'Unlock' });
			if (!ok) return;
			await send({ locked: false });
		} else await send({ locked: true });
	}
</script>

<div class="lock">
	<div class="hc-panel">
		<div class="hc-panel-body hero">
			<div class="words">
				<span class="state" class:open={a.locked !== true}>{state}</span>
				{#if line}<span class="hc-small">{line}</span>{/if}
			</div>
			<button class="hc-btn go large" disabled={!canRun || busy || dev?.available === false} onclick={toggle}>{a.locked === true ? 'Unlock' : 'Lock'}</button>
		</div>
	</div>
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	<div class="hc-stats">
		<div class="hc-stat" class:bad={a.open === true}>
			<span class="hc-eyebrow">Door</span>
			<span class="hc-stat-value">{a.open === true ? 'Open' : a.open === false ? 'Closed' : 'Not known'}</span>
		</div>
		<div class="hc-stat" class:bad={low}>
			<span class="hc-eyebrow">Battery</span>
			<span class="hc-stat-value">{battery === undefined ? 'Not known' : `${battery}%`}</span>
			{#if low}<span class="hc-small">Change soon</span>{/if}
		</div>
		<div class="hc-stat" class:bad={a.jammed === true}>
			<span class="hc-eyebrow">Bolt</span>
			<span class="hc-stat-value">{a.jammed === true ? 'Jammed' : 'Free'}</span>
			<span class="hc-small">{a.jammed === true ? 'The bolt didn’t move' : 'Not jammed'}</span>
		</div>
	</div>
	{#if canRelock}
		<div class="hc-panel">
			<div class="hc-panel-head"><h3>Locking by itself</h3></div>
			<div class="hc-panel-body card">
			<label class="row"
				><span>Lock again after</span><select
					class="hc-select"
					value={String(relock)}
					disabled={!admin || busy || dev?.available === false}
					onchange={(e) => send(relockBody(dev, Number(e.currentTarget.value)))}
				>
					{#each choices as [secs, words] (secs)}<option value={String(secs)}>{words}</option>{/each}
				</select></label
			>
			<span class="hc-small">The lock does this itself, so it still works if homeCore is down.</span>
			</div>
		</div>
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
		flex: 1 1 160px;
		min-width: 0;
	}
	/* Locked is good; anything else on a lock is something to look at. */
	.state {
		font-size: var(--text-title);
		line-height: 34px;
		font-weight: 700;
		color: var(--state-good-ink);
	}
	.state.open {
		color: var(--state-bad-ink);
	}
	.hc-stats {
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 130px), 1fr));
		gap: var(--space-3);
	}
	.card {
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
		font-size: var(--text-body);
		font-weight: 600;
	}
</style>
