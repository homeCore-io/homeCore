<svelte:options customElement={{ tag: 'hc-espresense-devices', props: { host: { type: 'Object' } } }} />

<!-- ESPresense's devices, on its page's Devices tab: the rooms (with each
     one's people and scenes), the people and things tracked, the nodes, and
     what the nodes hear nearby that isn't tracked yet. One toolbar finds,
     narrows and sorts across all four; a chip shows one of them. Enrolling a
     phone or watch opens from the toolbar. -->
<script>
	import { untrack } from 'svelte';
	import { calibrationNote, unconfirmedKeys } from './lib/espresense.js';
	import { adoptShared } from './lib/shared.js';
	import { usePlugin } from './lib/plugin.svelte.js';
	import Answer from './lib/Answer.svelte';
	import Enroll from './lib/Enroll.svelte';
	import Rooms from './lib/Rooms.svelte';
	import People from './lib/People.svelte';
	import Nodes from './lib/Nodes.svelte';
	import Nearby from './lib/Nearby.svelte';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adoptShared(me, hc));

	const plugin = usePlugin(() => hc);
	const status = $derived(plugin.status);
	const statusError = $derived(plugin.statusError);

	// homeCore's own record of each device: its model, and when it was last heard.
	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const byId = $derived(new Map(devices.map((d) => [d.device_id, d])));
	const deviceOf = (id) => byId.get(id);

	let enrolling = $state(false);

	// ---- one list of everything, for the app's list tools ----
	// `kind` is its section; `i` its place there as the plugin gives it
	// (rooms and nodes by room, people by id, seen nearby nearest first).
	const items = $derived([
		...plugin.rooms.map((v, i) => ({ kind: 'rooms', key: `room:${v.room}`, v, i })),
		...plugin.people.map((v, i) => ({ kind: 'people', key: `person:${v.id}`, v, i })),
		...plugin.nodes.map((v, i) => ({ kind: 'nodes', key: `node:${v.room}`, v, i })),
		...plugin.nearby.map((v, i) => ({ kind: 'nearby', key: `near:${v.id}`, v, i }))
	]);
	const KIND_WORDS = { rooms: 'Room', people: 'Person', nodes: 'Node', nearby: 'Nearby' };
	const nameOfItem = (x) => (x.kind === 'nearby' ? (x.v.name ?? x.v.kind ?? x.v.id) : x.v.name);
	/** The room it is (in), by name. */
	function roomOf(x) {
		if (x.kind === 'rooms' || x.kind === 'nodes') return plugin.roomName(x.v.room);
		return x.v.room ? plugin.roomName(x.v.room) : undefined;
	}
	const offline = (x) => x.kind === 'nodes' && x.v.online === false;
	const needsCal = (x) => x.kind === 'people' && !!calibrationNote(x.v.rssi_at_1m);
	/** Trouble first, within its section: 0 needs someone, 1 is worth a look, 2 is fine. */
	function rank(x) {
		const v = x.v;
		if (x.kind === 'nodes') return v.online === false ? 0 : v.update_error || v.configs_error || v.missing_configs?.length || unconfirmedKeys(v).length ? 1 : 2;
		if (x.kind === 'people') return needsCal(x) ? 1 : 2;
		if (x.kind === 'rooms') return v.scene_error || v.rotation_error ? 1 : 2;
		return 2;
	}
	function lastHeard(x) {
		const at = x.kind === 'people' || x.kind === 'nearby' ? x.v.last_seen : deviceOf(x.v.device_id)?.last_seen;
		return at ? -Date.parse(at) || undefined : undefined;
	}
	function words(x) {
		const v = x.v;
		const dev = deviceOf(v.device_id);
		const base = [nameOfItem(x), KIND_WORDS[x.kind], roomOf(x), dev?.model];
		if (x.kind === 'rooms') return [...base, v.room, ...v.present.map((p) => plugin.nameOf(p.id))];
		if (x.kind === 'people') return [...base, v.kind, v.id, v.home ? 'home' : 'away'];
		if (x.kind === 'nodes') return [...base, v.room, v.firmware, v.ip, v.online === false ? 'offline' : ''];
		return [...base, v.kind, v.id];
	}

	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'rooms', label: 'Rooms' },
		{ id: 'people', label: 'People and things' },
		{ id: 'nodes', label: 'Nodes' },
		{ id: 'nearby', label: 'Seen nearby' },
		{ id: 'offline', label: 'Offline', bad: true },
		{ id: 'cal', label: 'Needs calibrating', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'distance', label: 'Distance' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	// An app from before the list tools: everything, as the plugin orders it.
	const hasTools = $derived(typeof tools?.view === 'function');
	const chosen = $derived.by(() => {
		void chose;
		return hasTools ? tools.value : { q: '', chip: 'all', sort: 'trouble', dir: 'asc' };
	});
	const shown = $derived.by(() => {
		void chose;
		if (!hasTools) return items;
		return tools.view(items, {
			text: words,
			chips: {
				rooms: (x) => x.kind === 'rooms',
				people: (x) => x.kind === 'people',
				nodes: (x) => x.kind === 'nodes',
				nearby: (x) => x.kind === 'nearby',
				offline,
				cal: needsCal
			},
			sorts: {
				// Within a section, the plugin's own order after the trouble.
				trouble: (x) => rank(x) * 10000 + x.i,
				name: nameOfItem,
				room: roomOf,
				heard: lastHeard,
				distance: (x) => (typeof x.v.distance_m === 'number' ? x.v.distance_m : undefined)
			},
			name: nameOfItem
		}).rows;
	});
	const of = (kind) => shown.filter((x) => x.kind === kind).map((x) => x.v);
	const shownRooms = $derived(of('rooms'));
	const shownPeople = $derived(of('people'));
	const shownNodes = $derived(of('nodes'));
	const shownNearby = $derived(of('nearby'));
	// A section with nothing in it at all says what puts something there,
	// while nothing is being looked for and its chip (or All) is chosen.
	const emptyShown = (kind, all) => !all.length && !chosen.q.trim() && (chosen.chip === 'all' || chosen.chip === kind);
</script>

<div class="page">
	{#if statusError && !status}
		<div class="hc-notice bad" role="alert"><span class="hc-notice-text">The plugin didn’t answer: {statusError}<span class="hc-small">Trying again every few seconds.</span></span></div>
	{:else if !status}
		<div class="hc-empty"><span>Asking the plugin</span></div>
	{:else}
		{#if statusError}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">Last read failed: {statusError}<span class="hc-small">Trying again every few seconds.</span></span></div>{/if}
		<hc-list-tools bind:this={tools} placeholder="Find a room, person or node" onchange={() => chose++}>
			{#if plugin.canAct && plugin.nodes.length}
				<button class="hc-btn" aria-expanded={enrolling} onclick={() => (enrolling = !enrolling)}>Enroll a phone or watch</button>
			{/if}
		</hc-list-tools>
		<Answer p={plugin} />

		<Enroll p={plugin} open={enrolling} onclose={() => (enrolling = false)} />

		{#if shownRooms.length || emptyShown('rooms', plugin.rooms)}
			<Rooms p={plugin} {hc} rows={shownRooms} none={!plugin.rooms.length} />
		{/if}
		{#if shownPeople.length || emptyShown('people', plugin.people)}
			<People p={plugin} {hc} rows={shownPeople} none={!plugin.people.length} />
		{/if}
		{#if shownNodes.length || emptyShown('nodes', plugin.nodes)}
			<Nodes p={plugin} {hc} rows={shownNodes} none={!plugin.nodes.length} {deviceOf} />
		{/if}
		{#if shownNearby.length || emptyShown('nearby', plugin.nearby)}
			<Nearby p={plugin} rows={shownNearby} none={!plugin.nearby.length} nearest={chosen.sort === 'trouble' || chosen.sort === 'distance'} />
		{/if}
	{/if}
</div>

<style>
	/* Only the screen's rhythm: each section's looks are its own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
</style>
