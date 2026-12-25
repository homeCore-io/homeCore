<svelte:options
	customElement={{
		tag: 'hc-lutron-keypad',
		props: { host: { type: 'Object' }, deviceId: { type: 'String', attribute: 'device-id' } }
	}}
/>

<!-- A keypad's panel: the keypad as it is on the wall, its lights live.
     Pick a button to press it or set its light; below, what was pressed
     last and the automations that start on the picked button. The app
     draws the keypad's name and room above. -->
<script>
	import Face from './lib/Face.svelte';
	import {
		adopt,
		ago,
		automationsOn,
		buttonsOf,
		LED_STATES,
		ledButtonsIn,
		ledOf,
		loadRules,
		presses,
		schemaOf
	} from './lib/lutron.js';

	let { host: hc, deviceId } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const dev = $derived(devices.find((d) => d.device_id === deviceId));
	const buttons = $derived(buttonsOf(dev));
	const canPress = $derived(!!hc?.me.can('devices:command') && dev?.available !== false);

	// Which buttons have a light: the schema says, before any has reported.
	let lit = $state([]);
	$effect(() => {
		if (hc && deviceId) void schemaOf(hc, deviceId).then((s) => (lit = ledButtonsIn(s)));
	});
	const led = (n) => ledOf(dev, n) ?? (lit.includes(n) ? 0 : undefined);

	// The button picked, on this keypad: another device starts at the first.
	let picked = $state(null);
	const pick = (n) => (picked = { deviceId, n });
	const sel = $derived(
		buttons.find((b) => picked?.deviceId === deviceId && b.number === picked.n) ?? buttons[0]
	);
	const hasLed = $derived(sel ? led(sel.number) !== undefined : false);

	// What was pressed lately, from history; read again when a press lands.
	let log = $state([]);
	const stamp = $derived(buttons.map((b) => `${dev?.attributes?.[`button_${b.number}`] ?? ''}`).join('|') + (dev?.attributes?.last_button ?? ''));
	$effect(() => {
		void stamp;
		if (!hc || !deviceId || !buttons.length) return;
		const t = setTimeout(() => void presses(hc, deviceId, buttons).then((p) => (log = p.slice(0, 5))), 400);
		return () => clearTimeout(t);
	});

	let rules = $state([]);
	$effect(() => {
		if (hc) void loadRules(hc).then((r) => (rules = r));
	});
	const mine = $derived(sel ? automationsOn(rules, deviceId, sel.number) : []);
	const canWrite = $derived(!!hc?.me.can('automations:write'));

	let busy = $state('');
	let error = $state('');
	async function send(body, what) {
		busy = what;
		error = '';
		const r = await hc.command(deviceId, body);
		if (!r.ok) error = r.error;
		busy = '';
	}
	const press = () => send({ action: 'press_button', button: sel.number }, 'press');
	const setLed = (v) => send({ action: 'set_led', button: sel.number, state: v }, `led${v}`);
</script>

{#if dev}
	<div class="panel">
		{#if buttons.length}
			<div class="top">
				<Face {buttons} {led} selected={sel?.number} onpick={pick} label={`${hc.devices.label(dev)}'s buttons`} />
				{#if sel}
					<div class="side">
						<div class="what">
							<span class="hc-quiet">Button {sel.number}</span>
							<span class="name">{sel.name}</span>
						</div>
						<div class="col">
							<button class="hc-btn go large" disabled={!canPress || busy === 'press'} onclick={press}>{busy === 'press' ? 'Pressing' : 'Press'}</button>
							<span class="hc-small">Does what the keypad does when it's pressed.</span>
						</div>
						{#if hasLed}
							<div class="col">
								<span class="hc-eyebrow">Its light</span>
								<div class="hc-seg" role="radiogroup" aria-label={`${sel.name}'s light`}>
									{#each LED_STATES as c (c.value)}
										<button
											role="radio"
											aria-checked={led(sel.number) === c.value}
											disabled={!canPress || busy !== ''}
											onclick={() => setLed(c.value)}>{c.name}</button
										>
									{/each}
								</div>
								<span class="hc-small">The repeater may change it back when its scene changes.</span>
							</div>
						{:else}
							<span class="hc-small">This button has no light of its own.</span>
						{/if}
					</div>
				{/if}
			</div>
			{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
		{:else}
			<p class="hc-quiet">The plugin hasn't said which buttons this keypad has. Read the repeater's layout in the plugin's settings.</p>
		{/if}

		<div class="col">
			<span class="hc-eyebrow">Last pressed</span>
			{#if log.length}
				<ul class="hc-list box">
					{#each log as p (`${p.at}${p.number}`)}
						<li class="hc-item"><span class="hc-item-body plain">{p.name}, {p.how}</span><span class="hc-small">{ago(p.at)}</span></li>
					{/each}
				</ul>
			{:else}
				<p class="hc-quiet">No presses seen yet.</p>
			{/if}
		</div>

		{#if sel && hc.me.can('automations:read')}
			<div class="col">
				<span class="hc-eyebrow">Automations on this button</span>
				{#each mine as r (r.id)}
					<button class="link-row" onclick={() => hc.ui.navigate(`/settings/automations/${encodeURIComponent(r.id)}`)}
						><span>{r.name}</span><span class="open">Open</span></button
					>
				{:else}
					<p class="hc-quiet">None yet.</p>
				{/each}
				{#if canWrite}
					<button class="hc-btn small start" onclick={() => hc.ui.navigate('/settings/automations/new')}>New automation for {sel.name}</button>
				{/if}
			</div>
		{/if}
	</div>
{/if}

<style>
	.panel {
		display: flex;
		flex-direction: column;
		gap: 18px;
		container-type: inline-size;
	}
	.top {
		display: flex;
		gap: 20px;
		align-items: flex-start;
	}
	.side {
		flex: 1;
		min-width: 0;
		max-width: 340px;
		display: flex;
		flex-direction: column;
		gap: 12px;
	}
	.what {
		display: flex;
		flex-direction: column;
		gap: 2px;
	}
	.what .hc-quiet {
		font-size: 12px;
	}
	.name {
		font-size: var(--text-section);
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	.col {
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
	.hc-seg {
		align-self: flex-start;
	}
	.box {
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		overflow: hidden;
	}
	.plain {
		font-weight: 500;
	}
	.box .hc-small {
		white-space: nowrap;
	}
	.link-row {
		display: flex;
		justify-content: space-between;
		gap: var(--space-3);
		padding: var(--space-3) var(--space-4);
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		background: var(--surface);
		color: inherit;
		font: inherit;
		font-size: var(--text-body);
		text-align: left;
		cursor: pointer;
	}
	.open {
		color: var(--accent);
		font-weight: 600;
	}
	.start {
		align-self: flex-start;
	}
	@container (max-width: 380px) {
		.top {
			flex-direction: column;
			align-items: stretch;
		}
	}
</style>
