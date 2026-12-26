<svelte:options customElement={{ tag: 'hc-nuheat-devices', props: { host: { type: 'Object' } } }} />

<!-- NuHeat's thermostats, on its page's Devices tab: every one in one table,
     found, narrowed and sorted with the app's list tools, with what it reads
     now, what it is set to, what it is doing, its serial number and anything that
     needs a look. Signing in is on Overview (Page.svelte). -->
<script>
	import { untrack } from 'svelte';
	import { adopt, ago, doing, noteOf as note, offline, readStatus, targetC, targetOf, tempOf, thermostatRows } from './lib/nuheat.js';

	/** @type {{ host: import('../../../../sdk/ui/index.js').Host }} */
	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let status = $state(null);
	let trouble = $state('');
	async function load() {
		const r = await readStatus(hc);
		if (r.ok) {
			status = r.status;
			trouble = '';
		} else trouble = r.error;
	}
	let now = $state(Date.now());
	$effect(() => {
		if (!hc) return;
		void load();
		const t = setInterval(() => {
			now = Date.now();
			void load();
		}, 30_000);
		return () => clearInterval(t);
	});

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state([]);
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list ?? [])));
	// Units: redraw when the person changes them.
	let unitsTick = $state(0);
	$effect(() => hc?.units?.subscribe?.(() => unitsTick++));

	const label = (d) => hc.devices.label(d);
	const nameOf = (r) => (r.d ? label(r.d) : r.t.name || r.t.serial || '');
	const serialOf = (r) => r.t.serial || r.d?.attributes?.serial_number || '';
	const modelOf = (r) => r.d?.model || '';
	const noteOf = (r) => note(alerts, r.t);
	const all = $derived(thermostatRows(status, devices, label));
	const toOverview = () => hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}`);

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	$effect(() => {
		if (!tools) return;
		tools.chips = [
			{ id: 'heating', label: 'Heating' },
			{ id: 'idle', label: 'Idle' },
			{ id: 'off', label: 'Off' },
			{ id: 'offline', label: 'Offline', bad: true },
			{ id: 'look', label: 'Needs a look', bad: true }
		];
		tools.sorts = [
			{ id: 'trouble', label: 'Trouble first' },
			{ id: 'name', label: 'Name' },
			{ id: 'room', label: 'Room' },
			{ id: 'heard', label: 'Last heard' },
			{ id: 'now', label: 'Temperature' },
			{ id: 'set', label: 'Set to' },
			{ id: 'serial', label: 'Serial number' }
		];
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	// Offline first, then anything with a note, then the rest.
	const rank = (r) => (offline(r.t, r.d) ? 0 : noteOf(r) ? 1 : 2);
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, by name as the plugin gives it.
		if (typeof tools?.view !== 'function') return all;
		return tools.view(all, {
			text: (r) => [nameOf(r), r.t.name, r.d?.room, 'Thermostat', modelOf(r), serialOf(r), doing(r.t, r.d)[1], noteOf(r)],
			chips: {
				heating: (r) => r.d?.attributes?.hvac_action === 'heating',
				idle: (r) => !offline(r.t, r.d) && r.d?.attributes?.hvac_mode !== 'off' && r.d?.attributes?.hvac_action === 'idle',
				off: (r) => !offline(r.t, r.d) && r.d?.attributes?.hvac_mode === 'off',
				offline: (r) => offline(r.t, r.d),
				look: (r) => !!noteOf(r)
			},
			sorts: {
				trouble: rank,
				name: nameOf,
				room: (r) => r.d?.room,
				heard: (r) => (r.d?.last_seen ? -Date.parse(r.d.last_seen) || undefined : undefined),
				now: (r) => (typeof r.d?.attributes?.temperature === 'number' ? r.d.attributes.temperature : undefined),
				set: (r) => targetC(r.d),
				serial: serialOf
			},
			name: nameOf
		}).rows;
	});
</script>

<div class="page">
	{#if trouble}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text">The plugin didn't answer "status": {trouble}<span class="hc-small">Trying again every 30 seconds.</span></span>
		</div>
	{/if}
	{#if status && !status.linked}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>Not signed in to NuHeat<span class="hc-small"
					>{all.length
						? 'These thermostats stay in homeCore, without readings or control, until the account is linked again on Overview.'
						: 'Thermostats show here once the NuHeat account is linked on Overview.'}</span
				></span
			>
			<button class="hc-btn small go" onclick={toOverview}>Go to Overview</button>
		</div>
	{/if}

	{#if all.length}
		<hc-list-tools bind:this={tools} placeholder="Find a thermostat" onchange={() => chose++}></hc-list-tools>
		{#if rows.length}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Thermostats</h2>
					<span class="hc-small">Open one to change it</span>
				</div>
				<table class="hc-data hc-table">
					<thead>
						<tr>
							<th scope="col" data-sort="name">Thermostat</th>
							<th scope="col" data-sort="room">Room</th>
							<th scope="col" data-sort="now">Now</th>
							<th scope="col" data-sort="set">Set to</th>
							<th scope="col">Doing</th>
							<th scope="col" data-sort="serial">Serial number</th>
							<th scope="col">Note</th>
							<th scope="col" class="end" data-sort="heard">Last heard</th>
						</tr>
					</thead>
					<tbody>
						{#each rows as r (r.t.device_id ?? r.t.serial)}
							{@const { t, d } = r}
							{@const [tone, words] = doing(t, d)}
							{@const f = noteOf(r)}
							{@const reading = (void unitsTick, tempOf(hc, d))}
							<!-- The name is the button; a click anywhere on the row reaches it too. -->
							<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
							<tr onclick={() => t.device_id && hc.ui.openDevice(t.device_id)}>
								<td><button class="name">{nameOf(r)}</button></td>
								<td>{#if d?.room}{d.room}{:else}<span class="hc-small">No room</span>{/if}</td>
								<td>{#if reading}<span class="temp">{reading}</span>{:else}<span class="hc-small">No reading yet</span>{/if}</td>
								<td>{(void unitsTick, targetOf(hc, d)) || 'Not set'}</td>
								<td><span class="hc-state {tone}">{words}</span></td>
								<td>{#if serialOf(r)}<span class="serial">{serialOf(r)}</span>{:else}<span class="hc-small">Not known</span>{/if}</td>
								<td class:trouble={!!f}>{f || 'Nothing'}</td>
								<td class="end heard">{ago(d?.last_seen, now) || 'Not yet'}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</section>
		{/if}
	{:else if status?.linked}
		<div class="hc-empty">
			<strong>None yet</strong>
			<span>They appear within a minute or two of signing in.</span>
		</div>
	{:else if status === null && !trouble}
		<div class="hc-empty"><span>Asking the plugin</span></div>
	{/if}
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this screen's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-panel {
		overflow: hidden;
	}
	.hc-notice-text .hc-small {
		display: block;
	}
	tbody tr {
		cursor: pointer;
	}
	tbody tr:hover {
		background: var(--surface-2);
	}
	.name {
		display: block;
		max-width: 100%;
		padding: 0;
		border: 0;
		background: none;
		color: inherit;
		font: inherit;
		font-weight: 600;
		text-align: left;
		overflow-wrap: anywhere;
		cursor: pointer;
	}
	/* The reading is the row's headline. */
	.temp {
		font-size: var(--text-title);
		font-weight: 600;
		white-space: nowrap;
	}
	.serial {
		font-family: var(--font-num);
	}
	.trouble {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	.heard {
		font-size: var(--text-small);
		color: var(--ink-muted);
		white-space: nowrap;
	}
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
