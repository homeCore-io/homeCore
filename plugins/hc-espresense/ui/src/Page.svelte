<svelte:options customElement={{ tag: 'hc-espresense-page', props: { host: { type: 'Object' } } }} />

<!-- ESPresense's Overview: who is home and where at a glance, what needs a
     look (each with a button to it on the Devices tab), the times of day,
     and, for admins, setting up a node and the logins nodes sign in to
     homeCore's broker with. Rooms, people, nodes and what is seen nearby are
     on the Devices tab (Devices.svelte). -->
<script>
	import { ago, calibrationNote, initials, listWords, periodColor, personColor, unconfirmedKeys } from './lib/espresense.js';
	import { adoptShared } from './lib/shared.js';
	import { usePlugin } from './lib/plugin.svelte.js';
	import Answer from './lib/Answer.svelte';
	import TimesOfDay from './lib/TimesOfDay.svelte';
	import Logins from './lib/Logins.svelte';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adoptShared(me, hc));

	const plugin = usePlugin(() => hc);
	const status = $derived(plugin.status);
	const statusError = $derived(plugin.statusError);
	const now = $derived(plugin.now);
	const nodes = $derived(plugin.nodes);
	const people = $derived(plugin.people);
	const rooms = $derived(plugin.rooms);
	const periods = $derived(plugin.periods);

	// homeCore's alerts on this plugin's devices that nobody has answered yet.
	let alertList = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alertList = list)));
	const alerts = $derived((alertList ?? []).filter((a) => !a.acknowledged));

	// homeCore's own record of each device, for when a node was last heard.
	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const heard = (id) => devices.find((d) => d.device_id === id)?.last_seen;

	const online = $derived(nodes.filter((n) => n.online === true).length);
	const offline = $derived(nodes.filter((n) => n.online === false));
	const home = $derived(people.filter((p) => p.home).length);

	// What needs a look: each one is shown on the Devices tab, narrowed to it.
	const needs = $derived.by(() => {
		const out = [];
		const at = (chip, name) => plugin.href(`?tab=devices&show=${chip}&q=${encodeURIComponent(name)}`);
		for (const n of nodes) {
			const to = at('nodes', n.name);
			if (n.online === false) out.push({ key: `off:${n.room}`, bad: true, title: `${n.name} is offline`, detail: heard(n.device_id) ? `Last heard ${ago(heard(n.device_id), now)}` : 'Not heard since homeCore started', to });
			if (n.update_error) out.push({ key: `upd:${n.room}`, bad: true, title: `${n.name} couldn’t update`, detail: n.update_error, to });
			if (unconfirmedKeys(n).length) out.push({ key: `unc:${n.room}`, title: `${n.name} hasn’t confirmed ${listWords(unconfirmedKeys(n))}`, detail: 'It may have hung. Power cycle it, then send again.', to });
			if (n.configs_error) out.push({ key: `cfg:${n.room}`, bad: true, title: `${n.name}’s pairings couldn’t be checked`, detail: n.configs_error, to });
			else if (n.missing_configs?.length) out.push({ key: `cfg:${n.room}`, title: `${n.name} doesn’t recognize ${n.missing_configs.join(', ')}`, detail: 'It is missing their pairing.', to });
		}
		for (const p of people) {
			if (calibrationNote(p.rssi_at_1m)) out.push({ key: `cal:${p.id}`, title: `${p.name} needs calibrating`, detail: 'Its signal at 1 m looks off, so its distances may read wrong.', to: at('people', p.name) });
		}
		for (const r of rooms) {
			const to = at('rooms', r.name);
			if (r.scene_error) out.push({ key: `scene:${r.room}`, bad: true, title: `${r.name}: its scene didn’t run`, detail: r.scene_error, to });
			if (r.rotation_error) out.push({ key: `rot:${r.room}`, bad: true, title: `${r.name}: its rotation didn’t play`, detail: r.rotation_error, to });
		}
		// homeCore's other alerts on these devices. A node it calls offline is
		// already in the list above, so it is said once.
		const saidOffline = new Set(offline.map((n) => n.device_id));
		for (const a of alerts) {
			if (a.kind === 'offline' && saidOffline.has(a.device_id)) continue;
			out.push({ key: `alert:${a.id}`, bad: a.severity === 'error' || a.severity === 'critical', title: a.message, detail: 'An alert from homeCore', open: a.device_id });
		}
		return out;
	});
	const goDevices = (chip) => hc.ui.navigate(plugin.href(`?tab=devices${chip ? `&show=${chip}` : ''}`));
</script>

<div class="page">
	{#if statusError && !status}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">The plugin didn’t answer: {statusError}<span class="hc-small">Trying again every few seconds.</span></span></div>
	{:else if !status}
		<div class="hc-empty"><span>Asking the plugin</span></div>
	{:else}
		{@const nowPeriod = periods.findIndex((p) => p.id === status.period)}
		{@const inUse = rooms.filter((r) => r.present.length).length}
		<section class="hc-stats" aria-label="Presence at a glance">
			<button type="button" class="hc-stat" onclick={() => goDevices('people')}>
				<span class="hc-eyebrow">Home</span>
				<span class="hc-stat-value">{home}<small> of {people.length}</small></span>
				<span class="faces">
					{#each people.filter((p) => p.home) as p (p.id)}
						<span class="avatar xs" style:--who={personColor(p.id)} title={p.name}>{initials(p.name)}</span>
					{:else}
						<span class="hc-small">{people.length ? 'Everyone’s away' : 'Nobody tracked yet'}</span>
					{/each}
				</span>
			</button>
			<button type="button" class="hc-stat" onclick={() => goDevices('rooms')}>
				<span class="hc-eyebrow">Rooms in use</span>
				<span class="hc-stat-value">{inUse}<small> of {rooms.length}</small></span>
				<span class="hc-small">{inUse ? rooms.filter((r) => r.present.length).map((r) => r.name).join(', ') : 'All empty'}</span>
			</button>
			<button type="button" class="hc-stat" class:bad={nodes.length && online < nodes.length} onclick={() => goDevices(offline.length ? 'offline' : 'nodes')}>
				<span class="hc-eyebrow">Nodes online</span>
				<span class="hc-stat-value">{online}<small> of {nodes.length}</small></span>
				<span class="hc-small">
					{#if !nodes.length}No nodes yet{:else if online === nodes.length}All listening{:else if offline.length === 1 && online === nodes.length - 1}{offline[0].name} offline{:else}{nodes.length - online} not answering{/if}
				</span>
			</button>
			<div class="hc-stat">
				<span class="hc-eyebrow">Time of day</span>
				<span class="hc-stat-value tod">
					{#if nowPeriod >= 0}<span class="swatch" style:--tod={periodColor(periods[nowPeriod].name, nowPeriod)} aria-hidden="true"></span>{/if}{nowPeriod >= 0 ? periods[nowPeriod].name : 'Any time'}
				</span>
				<span class="hc-small">{periods.length ? `${periods.length} set up` : 'None set up'}</span>
			</div>
		</section>
		{#if !status.scenes_access}
			<div class="hc-notice"><span class="hc-notice-text">homeCore hasn’t given the plugin access to scenes yet</span></div>
		{/if}
		{#if statusError}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">Last read failed: {statusError}</span></div>{/if}

		<Answer p={plugin} />

		{#if needs.length}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Needs a look<span class="count">{needs.length}</span></h2>
				</div>
				<ul class="hc-list">
					{#each needs as x (x.key)}
						<li class="hc-item">
							<span class="hc-item-body need"><span class:bad={x.bad}>{x.title}</span><span class="hc-small">{x.detail}</span></span>
							<button class="hc-btn small" onclick={() => (x.open ? hc.ui.openDevice(x.open) : hc.ui.navigate(x.to))}>Show it</button>
						</li>
					{/each}
				</ul>
			</section>
		{/if}

		<TimesOfDay p={plugin} {hc} />

		<Logins p={plugin} {hc} />
	{/if}
</div>

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-espresense-devices host={hc}></hc-espresense-devices>{/if}

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the
	   figures at the top. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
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
	.hc-stat-value small {
		font-size: 0.6em;
		font-weight: 500;
		color: var(--ink-muted);
	}
	.hc-stat-value.tod {
		display: flex;
		align-items: center;
		gap: var(--space-2);
	}
	.faces {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-1);
		min-height: 24px;
		align-items: center;
	}
	.need {
		display: grid;
		gap: 2px;
		min-width: 0;
		font-weight: 500;
	}
	.need .hc-small {
		font-weight: 400;
		overflow-wrap: anywhere;
	}
</style>
