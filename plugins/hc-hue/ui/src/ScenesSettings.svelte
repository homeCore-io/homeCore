<svelte:options
	customElement={{
		tag: 'hc-hue-scenes-settings',
		props: { host: { type: 'Object' }, config: { type: 'Object' } }
	}}
/>

<!-- "Hue scenes" settings: what it is called, which rooms, which of their
     scenes, and whether it has an All off. -->
<script>
	import { untrack } from 'svelte';
	import { adopt, cardRooms, groupsOf, isEcho, paletteOf, pickedScenes, scenesOf, toggleCardRoom, toggleScene } from './lib/hue.js';

	let { host: hc, config = {} } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const groups = $derived(groupsOf(devices));

	// A working copy: the config handed in lags a moment behind each save,
	// so quick changes build on this, not on it.
	let draft = $state(null);
	const cfg = $derived(draft ?? { name: '', rooms: [], scenes: [], alloff: true, ...config });
	// What was saved and not yet handed back (the last few).
	let sent = [];
	function save(next) {
		draft = next;
		sent = [...sent.slice(-9), next];
		me.dispatchEvent(new CustomEvent('change', { detail: { config: next } }));
	}
	// The app may reuse this element for another card: a config that is not
	// one of ours coming back (`isEcho`) is that card's, and the working copy
	// of the last one goes. Ours coming back keeps it, as it may be newer.
	$effect.pre(() => {
		const c = config;
		untrack(() => {
			if (!isEcho(sent, c)) {
				draft = null;
				sent = [];
			}
		});
	});
	// The rooms the card shows: with none chosen yet, the one it falls back
	// to, so the settings start from what is on the card.
	const rooms = $derived(cardRooms(cfg, groups).map((g) => g.rid));
	// The last one ticked stays ticked (`toggleCardRoom`).
	const toggleRoom = (rid) => {
		const next = toggleCardRoom(rooms, rid);
		if (next !== rooms) save({ ...cfg, rooms: next });
	};
	const isLast = (rid) => rooms.length === 1 && rooms[0] === rid;
	const offered = $derived(rooms.flatMap((rid) => scenesOf(devices, rid)));
	// null: all of them; a list, empty too: the ones ticked.
	const picked = $derived(pickedScenes(cfg));
	const tick = (id) => save(toggleScene(cfg, offered, id));
	const isPicked = (id) => !picked || picked.includes(id);
</script>

<div class="settings">
	<label class="hc-field"
		><span class="hc-label">Name</span>
		<input class="hc-input" value={cfg.name ?? ''} placeholder="Hue scenes" onchange={(e) => save({ ...cfg, name: e.currentTarget.value })} /></label
	>
	<span class="hc-label">Rooms and zones</span>
	<span class="hc-toolbar">
		{#each groups as g (g.rid)}
			<button
				class="hc-chip"
				class:on={rooms.includes(g.rid)}
				aria-pressed={rooms.includes(g.rid)}
				aria-disabled={isLast(g.rid)}
				title={isLast(g.rid) ? 'A card shows at least one room. Tick another to change it.' : undefined}
				onclick={() => toggleRoom(g.rid)}
				>{g.name}{g.kind === 'zone' ? ' (zone)' : ''}</button
			>
		{/each}
	</span>
	{#if offered.length}
		<span class="hc-label">Scenes: all of them, or the ones you tick</span>
		<div class="list">
			{#each offered as s (s.device_id)}
				<label class="check">
					<input type="checkbox" checked={isPicked(s.device_id)} onchange={() => tick(s.device_id)} />
					<span class="pal">{#each paletteOf(s) as c, i (i)}<span style:background={c}></span>{/each}</span>
					{hc.devices.label(s)}{rooms.length > 1 ? ` · ${s.attributes.group_name}` : ''}
				</label>
			{/each}
		</div>
		{#if picked && !picked.length}<p class="hc-small">None ticked: the card shows no scenes.</p>{/if}
	{/if}
	<label class="check"
		><input type="checkbox" role="switch" class="hc-switch" checked={cfg.alloff !== false} onchange={(e) => save({ ...cfg, alloff: e.currentTarget.checked })} />Show an “All off” button</label
	>
</div>

<style>
	.settings {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.list {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(200px, 1fr));
		gap: var(--space-2) var(--space-4);
	}
	.check {
		display: flex;
		align-items: center;
		gap: var(--space-2);
		font-size: var(--text-body);
	}
	.pal {
		display: inline-flex;
		width: 34px;
		height: 14px;
		border-radius: var(--r-s);
		overflow: hidden;
		flex: none;
	}
	.pal span {
		flex: 1;
	}
</style>
