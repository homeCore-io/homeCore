<svelte:options customElement={{ tag: 'hc-zwave-devices', props: { host: { type: 'Object' } } }} />

<!-- Z-Wave's devices, on its page's Devices tab: every device in one table
     (the controller is on Overview), found, narrowed and sorted with the app's list
     tools, each with its model, room, what it is doing, its power, its signal
     and when it was last heard. Adding and removing devices open sheets; a
     device that left the network is removed from homeCore on its own row. -->
<script>
	import { untrack } from 'svelte';
	import AddDevice from './lib/AddDevice.svelte';
	import RemoveDevice from './lib/RemoveDevice.svelte';
	import { adopt, ago, failed, listOf, lowBattery, modelLine, nowWords, num, powerWords, SIGNAL_WORDS } from './lib/zwave.js';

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
	let tick = $state(Date.now());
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
		const t = setInterval(() => {
			tick = Date.now();
			void readStatus();
		}, 10000);
		return () => clearInterval(t);
	});

	// A device added or removed: ask again at once, so the list and the
	// network agree.
	const idsKey = $derived(devices.map((d) => d.device_id).sort().join(','));
	$effect(() => {
		if (hc && idsKey) void readStatus();
	});
	const connected = $derived(status?.connection?.state === 'connected');
	const all = $derived(listOf(status, devices));
	const nameOf = (r) => (r.device ? label(r.device) : r.node?.name || `Node ${r.node?.node_id}`);

	let error = $state('');
	let adding = $state(null); // null | { replace }
	let removing = $state(false);

	async function forget(d) {
		const ok = await hc.ui.confirm({
			title: `Remove ${label(d)} from homeCore?`,
			body: 'It is no longer in the Z-Wave network, so it can’t come back by itself.',
			lost: ['Its room', 'Its place in automations and on dashboards'],
			go: 'Remove',
			danger: true
		});
		if (!ok) return;
		const r = await hc.action('forget_device', { device_id: d.device_id });
		error = failed(r);
		void readStatus();
	}

	const attrs = (r) => r.device?.attributes ?? {};
	const isController = (r) => r.node?.is_controller === true;
	// Not answering: the network says so, or (with nothing from the network) homeCore has it offline.
	const dead = (r) => (r.node ? r.node.status === 'dead' : !r.left && r.device?.available === false);
	const low = (r) => !isController(r) && lowBattery(r.node, r.device, alerts);
	const weak = (r) => r.node?.signal === 'poor' || r.node?.signal === 'fair';
	const asleep = (r) => r.node?.status === 'asleep';
	// Still being asked what it can do, after being added or asked again.
	const interviewing = (n) => n.ready === false && !!n.interview_stage && !['Complete', 'Unknown'].includes(n.interview_stage);

	/** What a device is doing, as a state: its color's job and its words.
	 *  Red is a problem, amber is on, green is good, blue is in progress. */
	function nowState(r) {
		const n = r.node;
		const a = attrs(r);
		if (r.left) return ['bad', 'No longer in the network'];
		if (dead(r)) return ['bad', 'Not answering'];
		if (n && interviewing(n)) return ['info', 'Getting to know it'];
		const words = nowWords(r.device);
		if (!words) return !n ? ['off', 'Not known yet'] : n.status === 'asleep' ? ['off', 'Asleep'] : n.status === 'unknown' ? ['off', 'Not heard yet'] : ['good', 'Answering'];
		if (r.device?.device_type === 'lock' || a.locked !== undefined)
			return [a.jammed === true || a.locked === false || a.open === true ? 'bad' : a.locked === true ? 'good' : 'off', words];
		if (a.on !== undefined) return [a.on ? 'on' : 'off', words];
		if (a.water_detected !== undefined) return [a.water_detected ? 'bad' : 'off', words];
		if (a.open !== undefined) return [a.open ? 'on' : 'off', words];
		if (a.motion !== undefined) return [a.motion ? 'on' : 'off', words];
		return ['off', words];
	}
	const battery = (r) => num(r.node?.battery_pct ?? attrs(r).battery_pct);
	/** "Mains", "Battery 80% · sleeps"; from homeCore's own figure when the network has said nothing. */
	const power = (r) => (r.node ? powerWords(r.node) : battery(r) !== undefined ? `Battery ${battery(r)}%` : '');
	const sigTone = (s) => (s === 'good' ? 'good' : s === 'poor' ? 'bad' : 'off');
	const sigWords = (s) => (s === 'good' || s === 'fair' || s === 'poor' ? SIGNAL_WORDS[s] : 'Not measured');
	const lastSeen = (r) => r.node?.last_seen ?? r.device?.last_seen ?? null;
	const heard = (r) => (lastSeen(r) ? ago(lastSeen(r), tick) : asleep(r) ? 'Asleep' : 'Not yet');
	const software = (r) => r.node?.firmware ?? r.device?.sw_version ?? '';
	const maker = (r) => [r.node?.manufacturer ?? r.device?.manufacturer, r.node?.model ?? r.device?.model].filter(Boolean).join(' ');
	/** Under the name: "Zooz ZEN15 · plug · firmware 1.6". */
	const subLine = (r) =>
		[modelLine(r.node ?? { manufacturer: r.device?.manufacturer, model: r.device?.model }, r.device), software(r) ? `firmware ${software(r)}` : ''].filter(Boolean).join(' · ');
	// Trouble first: not answering, gone from the network, a low battery, then the signal.
	const order = (r) => (dead(r) ? 0 : r.left ? 1 : low(r) ? 2 : r.node?.signal === 'poor' ? 3 : r.node?.signal === 'fair' ? 4 : 5);

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'asleep', label: 'Asleep' },
		{ id: 'dead', label: 'Not answering', bad: true },
		{ id: 'battery', label: 'Low battery', bad: true },
		{ id: 'signal', label: 'Weak signal', bad: true },
		{ id: 'gone', label: 'No longer in the network', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'battery', label: 'Battery' },
		{ id: 'signal', label: 'Signal' },
		{ id: 'model', label: 'Model' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	const SIGNAL_RANK = { poor: 0, fair: 1, good: 2 };
	const byName = (a, b) => nameOf(a).localeCompare(nameOf(b));
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, trouble first.
		if (typeof tools?.view !== 'function') return [...all].sort((a, b) => order(a) - order(b) || byName(a, b));
		return tools.view(all, {
			text: (r) => [nameOf(r), r.device?.room, subLine(r), maker(r), isController(r) ? 'controller' : '', r.node ? `node ${r.node.node_id}` : '', r.node?.location],
			chips: { asleep, dead, battery: low, signal: weak, gone: (r) => r.left },
			sorts: {
				trouble: order,
				name: nameOf,
				room: (r) => r.device?.room,
				heard: (r) => (lastSeen(r) ? -Date.parse(lastSeen(r)) || undefined : undefined),
				battery,
				signal: (r) => SIGNAL_RANK[r.node?.signal],
				model: maker
			},
			name: nameOf
		}).rows;
	});
</script>

<div class="page">
	{#if statusError}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text">The plugin didn’t answer “status”: {statusError}<span class="hc-small">Trying again every 10 seconds. Until then this shows what homeCore last knew.</span></span>
		</div>
	{/if}
	{#if status && !connected}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>Every Z-Wave device is offline until Z-Wave JS answers<span class="hc-small">Adding and removing devices wait for it too. This fills in again when it is back.</span></span
			>
		</div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	<hc-list-tools bind:this={tools} placeholder="Find a device" onchange={() => chose++}>
		{#if admin}
			<button class="hc-btn" disabled={!connected} onclick={() => (removing = true)}>Remove a device</button>
			<button class="hc-btn go" disabled={!connected} onclick={() => (adding = { replace: null })}>Add a device</button>
		{/if}
	</hc-list-tools>

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Devices</h2>
			<span class="hc-small">Open one for its health and settings</span>
		</div>
		{#if rows.length}
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col" data-sort="name">Device</th><th scope="col" data-sort="room">Room</th><th scope="col">Now</th><th scope="col" data-sort="battery">Power</th><th
							scope="col"
							data-sort="signal">Signal</th
						><th scope="col" class="end" data-sort="heard">Last heard</th></tr
					>
				</thead>
				<tbody>
					{#each rows as r (r.id)}
						{@const [tone, words] = nowState(r)}
						<!-- The name is the button; a click anywhere on the row reaches it too. -->
						<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
						<tr onclick={() => hc.ui.openDevice(r.id)}>
							<td class="dev"><button class="name">{nameOf(r)}</button><span class="hc-small">{subLine(r)}</span></td>
							<td>{r.device?.room ?? ''}</td>
							<td><span class="hc-state {tone}">{words}</span></td>
							<td class:low={low(r)}>{power(r)}</td>
							<td
								>{#if isController(r)}<span class="hc-small">The controller</span>{:else}<span class="hc-state {sigTone(r.node?.signal)}">{sigWords(r.node?.signal)}</span>{/if}</td
							>
							<td class="end heard"
								>{#if r.left && admin}<button
										class="hc-btn small danger"
										onclick={(e) => {
											e.stopPropagation();
											void forget(r.device);
										}}>Remove</button
									>{:else}{heard(r)}{/if}</td
							>
						</tr>
					{/each}
				</tbody>
			</table>
		{:else if !all.length}
			<div class="hc-empty">
				{#if status}
					<strong>No devices in the network yet</strong>
					<span>Add one with “Add a device”.</span>
				{:else if statusError}
					<strong>No devices to show</strong>
					<span>homeCore has none from Z-Wave, and the plugin hasn’t said what is in the network.</span>
				{:else}
					<span>Asking Z-Wave JS…</span>
				{/if}
			</div>
		{/if}
	</section>
</div>

{#if adding}
	<AddDevice
		{hc}
		replace={adding.replace}
		onclose={() => {
			adding = null;
			void readStatus();
		}}
	/>
{/if}
{#if removing}
	<RemoveDevice
		{hc}
		onclose={() => {
			removing = false;
			void readStatus();
		}}
	/>
{/if}

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-notice-text .hc-small,
	.dev .hc-small {
		display: block;
	}
	.hc-notice-text .hc-small {
		margin-top: 2px;
	}
	.hc-panel {
		overflow: hidden;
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
	.low {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	.heard {
		font-size: var(--text-small);
		color: var(--ink-muted);
		white-space: nowrap;
	}
	.hc-state {
		white-space: normal;
	}
	/* A phone: the kit stacks the table as a card per device; give the cards
	   the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
