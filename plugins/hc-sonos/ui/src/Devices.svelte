<svelte:options customElement={{ tag: 'hc-sonos-devices', props: { host: { type: 'Object' } } }} />

<!-- Sonos's speakers, on its page's Devices tab: a card per speaker or group
     with its artwork, play or pause and its volumes, each speaker's model and
     software, found, narrowed and sorted with the app's list tools; looking
     for speakers, grouping them and forgetting one that is gone. -->
<script>
	import { untrack } from 'svelte';
	import Art from './lib/Art.svelte';
	import Icon from './lib/Icon.svelte';
	import Volume from './lib/Volume.svelte';
	import Together from './lib/Together.svelte';
	import {
		adopt,
		ago,
		favouritesOf,
		groupsOf,
		groupVolumeOf,
		hasMusic,
		isPlaying,
		makeGroup,
		nowLines,
		art,
		playPause,
		speakersOf,
		volumeOf
	} from './lib/sonos.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	// homeCore's alerts on the speakers, live; older apps have none to give.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const label = (d) => hc.devices.label(d);
	const speakers = $derived(speakersOf(devices, label));
	const groups = $derived(groupsOf(devices, label));
	const favs = $derived(favouritesOf(speakers));
	const canRun = $derived(!!hc?.me.can('devices:command'));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	let tick = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (tick = Date.now()), 30000);
		return () => clearInterval(t);
	});

	// What a speaker or group is doing, as a state tag.
	const stateOf = (d) =>
		d.available === false
			? ['bad', 'Not answering']
			: isPlaying(d)
				? ['media', 'Playing']
				: d.attributes.state === 'paused'
					? ['off', 'Paused']
					: ['off', 'Stopped'];
	const stateWord = (d) => stateOf(d)[1];
	// A speaker's model, software and when it was last heard, where it has them.
	const facts = (d) =>
		[d.model, d.sw_version ? `Software ${d.sw_version}` : '', d.last_seen ? `Heard ${ago(d.last_seen, tick)}` : ''].filter(Boolean).join(' · ');
	const alerted = $derived(new Set((alerts ?? []).filter((x) => !x.acknowledged).map((x) => x.device_id)));

	let error = $state('');
	let said = $state('');
	// Timers cleared when the page goes.
	const timers = new Set();
	$effect(() => () => timers.forEach(clearTimeout));
	function later(fn, ms) {
		const t = setTimeout(() => {
			timers.delete(t);
			fn();
		}, ms);
		timers.add(t);
	}
	async function run(p) {
		error = '';
		const r = await p;
		if (r && !r.ok) error = r.error;
	}
	const setVolume = (d, v) => run(hc.command(d.device_id, { volume: v }));
	const setGroupVolume = (g, v) => run(hc.command(g.leader.device_id, { action: 'set_group_volume', volume: v }));
	const open = (d) => hc.ui.openDevice(d.device_id);

	async function forget(d) {
		const ok = await hc.ui.confirm({
			title: `Forget ${label(d)}?`,
			body: 'For a speaker that is gone for good. One that is only switched off comes back by itself when it answers.',
			lost: ['Its room', 'Its place in automations and on dashboards'],
			go: 'Forget',
			danger: true
		});
		if (!ok) return;
		error = '';
		const r = await hc.action('forget_speaker', { device_id: d.device_id });
		if (!r.ok) error = r.error;
		else if (r.data?.status === 'error') error = r.data.error;
	}

	// The Play together sheet.
	let sheet = $state(null);
	const openSheet = (g) => {
		const lead = g?.leader ?? groups.find((x) => isPlaying(x.leader))?.leader ?? speakers[0];
		sheet = { leader: lead?.device_id, ticked: (g?.members ?? speakers).map((d) => d.device_id) };
	};
	const ungroup = (g) => run(makeGroup(hc, g.leader.device_id, []));

	let looking = $state(false);
	async function rescan() {
		error = '';
		said = '';
		looking = true;
		const r = await hc.action('rediscover_speakers');
		looking = false;
		if (!r.ok) error = r.error;
		else if (r.data?.status === 'error') error = r.data.error;
		else {
			said = 'Looking on the network. A speaker that answers shows here in a few seconds.';
			later(() => (said = ''), 8000);
		}
	}

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'playing', label: 'Playing' },
		{ id: 'grouped', label: 'Grouped' },
		{ id: 'noroom', label: 'No room' },
		{ id: 'quiet', label: 'Not answering', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'group', label: 'Group' },
		{ id: 'volume', label: 'Volume' },
		{ id: 'model', label: 'Model' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	// Which group each speaker is in.
	const groupOf = $derived.by(() => {
		const by = new Map();
		for (const g of groups) for (const m of g.members) by.set(m.device_id, g);
		return by;
	});
	// The speakers that match, in order; a group's card comes where its first
	// matching speaker does, whole, so no speaker shows twice.
	const shown = $derived.by(() => {
		void chose;
		// An app from before the list tools: every group, by its leader.
		if (typeof tools?.view !== 'function') return groups;
		const rows = tools.view(speakers, {
			text: (d) => [label(d), 'Speaker', d.room, d.model, d.manufacturer, d.sw_version, stateWord(d), d.attributes.media_title, d.attributes.media_artist, groupOf.get(d.device_id)?.name],
			chips: {
				playing: (d) => d.available !== false && isPlaying(d),
				grouped: (d) => !!groupOf.get(d.device_id)?.grouped,
				noroom: (d) => !d.room,
				quiet: (d) => d.available === false
			},
			sorts: {
				trouble: (d) => (d.available === false ? 0 : alerted.has(d.device_id) ? 1 : 2),
				name: label,
				room: (d) => d.room,
				heard: (d) => (d.last_seen ? -Date.parse(d.last_seen) || undefined : undefined),
				// The groups by their leader, the leader before its members.
				group: (d) => {
					const g = groupOf.get(d.device_id);
					return g ? `${label(g.leader)} ${g.leader === d ? 0 : 1}` : label(d);
				},
				volume: (d) => volumeOf(d),
				model: (d) => d.model
			},
			name: label
		}).rows;
		const seen = new Set();
		const out = [];
		for (const d of rows) {
			const g = groupOf.get(d.device_id);
			if (!g || seen.has(g.id)) continue;
			seen.add(g.id);
			out.push(g);
		}
		return out;
	});
</script>

<div class="page">
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}

	<hc-list-tools bind:this={tools} placeholder="Find a speaker" onchange={() => chose++}>
		{#if canRun}<button class="hc-btn" disabled={looking} onclick={rescan}>{looking ? 'Looking' : 'Look for speakers'}</button>{/if}
		{#if canRun && speakers.length > 1}<button class="hc-btn go" onclick={() => openSheet(null)}>Group speakers</button>{/if}
	</hc-list-tools>
	{#if said}<span class="hc-small" role="status">{said}</span>{/if}

	{#if shown.length}
		<div class="grid">
			{#each shown as g (g.id)}
				{@const d = g.leader}
				{@const lines = nowLines(d, { empty: favs.length ? 'Pick a favorite' : 'Nothing queued' })}
				{@const st = stateOf(d)}
				<section class="hc-panel spk" class:wide={g.grouped} class:playing={isPlaying(d)} class:away={d.available === false}>
					<div class="spk-head">
						<h3 class="hc-section-title">{g.grouped ? g.name : label(d)}</h3>
						<span class="hc-state tag {st[0]}">{st[1]}</span>
					</div>
					<button class="open" aria-label={`Open ${g.name}`} onclick={() => open(d)}>
						<Art src={art(d)} size={96} label={lines.title} />
						<span class="words">
							<span class="line1">{lines.title}</span>
							<span class="line2 hc-small">{lines.sub}</span>
						</span>
					</button>
					<div class="run">
						<button
							class="hc-btn icon play"
							aria-label={`${isPlaying(d) ? 'Pause' : 'Play'} ${g.name}`}
							disabled={!canRun || !hasMusic(d) || d.available === false}
							onclick={() => run(playPause(hc, d))}><Icon name={isPlaying(d) ? 'pause' : 'play'} size={16} /></button
						>
						<div class="vols">
							{#if g.grouped}
								<Volume label="Group" strong value={groupVolumeOf(d) ?? volumeOf(d)} disabled={!canRun} onset={(v) => setGroupVolume(g, v)} />
							{:else}
								<Volume name={`${label(d)} volume`} value={volumeOf(d)} disabled={!canRun || d.available === false} onset={(v) => setVolume(d, v)} />
							{/if}
						</div>
					</div>
					<!-- Each speaker of the card: its volume in a group, then what it is, and Forget for one that is gone. -->
					<div class="members">
						{#each g.members as m (m.device_id)}
							{@const about = [m.room, facts(m)].filter(Boolean).join(' · ')}
							<div class="member">
								{#if g.grouped}
									<Volume label={label(m)} value={volumeOf(m)} disabled={!canRun || m.available === false} onset={(v) => setVolume(m, v)} />
								{/if}
								<div class="about">
									<span class="hc-small"
										>{#if g.grouped && m.available === false}Not answering · {/if}{about || (m.available === false ? 'Not answering' : 'No room yet')}</span
									>
									<span class="acts">
										{#if g.grouped}<button class="hc-btn small quiet" onclick={() => open(m)}>Open {label(m)}</button>{/if}
										{#if admin && m.available === false}<button class="hc-btn small danger" onclick={() => forget(m)}>Forget</button>{/if}
									</span>
								</div>
							</div>
						{/each}
					</div>
					{#if g.grouped && canRun}
						<div class="hc-toolbar">
							<button class="hc-btn small" onclick={() => openSheet(g)}>Change the group</button>
							<button class="hc-btn small" onclick={() => ungroup(g)}>Ungroup</button>
						</div>
					{/if}
				</section>
			{/each}
		</div>
	{:else if !speakers.length}
		<section class="hc-panel">
			<div class="hc-empty">
				<strong>No speakers found yet</strong>
				<span>Sonos speakers are found on the network. List their addresses in Settings if they are on another one.</span>
				{#if canRun}<button class="hc-btn go" disabled={looking} onclick={rescan}>Look for speakers</button>{/if}
			</div>
		</section>
	{/if}
	{#if speakers.some((d) => d.available === false)}
		<span class="hc-small"
			>A speaker that isn't answering stays here, shown offline, with its room and automations, and comes back on its own.{admin
				? ' Forget is for one that is gone for good.'
				: ''}</span
		>
	{/if}
</div>

{#if sheet}
	<Together {hc} devices={speakers} leader={sheet.leader} ticked={sheet.ticked} onclose={() => (sheet = null)} />
{/if}

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	/* What plays: one panel per speaker or group, artwork always the same square. */
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(240px, 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	.spk {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		padding: var(--space-4);
		min-width: 0;
	}
	.spk.wide {
		grid-column: span 2;
	}
	/* Purple marks playing, here as everywhere. */
	.spk.playing {
		border-color: var(--state-media);
	}
	.spk.away .open,
	.spk.away .run {
		opacity: 0.6;
	}
	.spk-head {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2);
	}
	.spk-head h3 {
		margin: 0;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.open {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-width: 0;
		padding: 0;
		border: none;
		background: none;
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.words {
		display: flex;
		flex-direction: column;
		gap: 2px;
		min-width: 0;
		flex: 1;
	}
	.line1 {
		font-size: var(--text-row);
		line-height: 21px;
		font-weight: 600;
		display: -webkit-box;
		-webkit-line-clamp: 2;
		line-clamp: 2;
		-webkit-box-orient: vertical;
		overflow: hidden;
	}
	.line2 {
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.run {
		display: flex;
		align-items: center;
		gap: var(--space-3);
	}
	.vols {
		flex: 1;
		min-width: 0;
	}
	.play {
		flex: none;
		border-radius: 999px;
	}
	.spk.playing .play:not(:disabled) {
		background: var(--state-media);
		border-color: var(--state-media);
		color: var(--bg);
	}
	.members {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		padding-top: var(--space-3);
		border-top: 1px solid var(--card-line);
	}
	.member {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		min-width: 0;
	}
	.about {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-1) var(--space-3);
	}
	.about .hc-small {
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	@container (max-width: 560px) {
		.spk.wide {
			grid-column: auto;
		}
	}
	@container (max-width: 520px) {
		.grid {
			grid-template-columns: minmax(0, 1fr);
		}
	}
</style>
