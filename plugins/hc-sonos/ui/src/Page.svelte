<svelte:options customElement={{ tag: 'hc-sonos-page', props: { host: { type: 'Object' } } }} />

<!-- Sonos's plugin page, inside the app's frame (which draws the title, the
     state and the tabs): what is playing first, a panel per group with its
     artwork, play or pause and its volumes; the favorites and playlists, to
     play on the speakers you choose; the alarms; and the Play together sheet. -->
<script>
	import Art from './lib/Art.svelte';
	import Icon from './lib/Icon.svelte';
	import Volume from './lib/Volume.svelte';
	import Together from './lib/Together.svelte';
	import {
		adopt,
		ago,
		devicesHref,
		favouritesOf,
		playlistsOf,
		groupsOf,
		groupVolumeOf,
		hasMusic,
		isPlaying,
		listWords,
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
	const lists = $derived(playlistsOf(speakers));
	const canRun = $derived(!!hc?.me.can('devices:command'));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	// When discovery last looked, from the plugin.
	let status = $state(null);
	let tick = $state(Date.now());
	async function readStatus() {
		const r = await hc.query('status');
		if (r.ok) status = r.data;
	}
	$effect(() => {
		if (!hc) return;
		void readStatus();
		const t = setInterval(() => {
			tick = Date.now();
			void readStatus();
		}, 30000);
		return () => clearInterval(t);
	});
	const found = $derived(
		status?.last_sweep ? `${status.ssdp === false ? 'Found at the listed addresses' : 'Found on the network'} ${ago(status.last_sweep, tick)}` : ''
	);

	const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
	// The line the page opens with: how many, and when they were last found.
	const summary = $derived(
		[
			!speakers.length ? 'No speakers yet' : quiet.length ? `${speakers.length - quiet.length} of ${speakers.length} speakers answering` : plural(speakers.length, 'speaker'),
			favs.length ? plural(favs.length, 'favorite') : '',
			lists.length ? plural(lists.length, 'playlist') : '',
			found
		]
			.filter(Boolean)
			.join(' · ')
	);
	// What a speaker or group is doing, as a state tag.
	const stateOf = (d) =>
		d.available === false
			? ['bad', 'Not answering']
			: isPlaying(d)
				? ['media', 'Playing']
				: d.attributes.state === 'paused'
					? ['off', 'Paused']
					: ['off', 'Stopped'];
	// homeCore's other alerts on the speakers, which the notices do not already say.
	const others = $derived((alerts ?? []).filter((x) => x.kind !== 'offline' && !x.acknowledged));

	const roomless = $derived(speakers.filter((d) => !d.room));
	// Not answering: kept, shown offline, back when they answer.
	const quiet = $derived(speakers.filter((d) => d.available === false));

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

	// The household's alarms.
	let alarms = $state([]);
	let alarmBusy = $state('');
	async function readAlarms() {
		const r = await hc.query('list_alarms');
		if (r.ok && Array.isArray(r.data?.alarms)) alarms = r.data.alarms;
	}
	$effect(() => {
		if (!hc) return;
		void readAlarms();
		const t = setInterval(readAlarms, 120000);
		return () => clearInterval(t);
	});
	async function switchAlarm(al, enabled) {
		alarmBusy = al.id;
		error = '';
		const r = await hc.action('set_alarm', { id: al.id, enabled });
		if (!r.ok) error = r.error;
		else if (r.data?.status === 'error') error = r.data.error;
		await readAlarms();
		alarmBusy = '';
	}

	let error = $state('');
	async function run(p) {
		error = '';
		const r = await p;
		if (r && !r.ok) error = r.error;
	}
	const setVolume = (d, v) => run(hc.command(d.device_id, { volume: v }));
	const setGroupVolume = (g, v) => run(hc.command(g.leader.device_id, { action: 'set_group_volume', volume: v }));

	// Something to play (a favorite or a playlist) and the speakers it plays on.
	let pickedFav = $state(null);
	let pickedKind = $state('fav');
	const fav = $derived(
		pickedKind === 'list'
			? (lists.find((f) => f.title === pickedFav) ?? lists[0])
			: (favs.find((f) => f.title === pickedFav) ?? favs[0])
	);
	const pick = (kind, title) => {
		pickedKind = kind;
		pickedFav = title;
	};
	let targets = $state(null);
	const chosen = $derived(targets ?? speakers.filter((d) => isPlaying(d)).map((d) => d.device_id).slice(0, 1));
	const toggleTarget = (id) => (targets = chosen.includes(id) ? chosen.filter((x) => x !== id) : [...chosen, id]);
	let playing = $state(false);
	async function playFav() {
		if (!fav || !chosen.length) return;
		playing = true;
		error = '';
		// A grouped speaker's favorite plays on its whole group; say it once.
		const leaders = new Set();
		const sends = [];
		for (const id of chosen) {
			const d = devices.find((x) => x.device_id === id);
			const lead = d?.attributes?.group_coordinator ?? id;
			if (leaders.has(lead)) continue;
			leaders.add(lead);
			sends.push(
				hc.command(
					id,
					pickedKind === 'list' ? { action: 'play_playlist', playlist: fav.title } : { action: 'play_favorite', favorite: fav.title }
				)
			);
		}
		const out = await Promise.all(sends);
		const bad = out.find((r) => !r.ok);
		if (bad) error = bad.error;
		setTimeout(() => (playing = false), 800);
	}

	// The Play together sheet.
	let sheet = $state(null);
	const openSheet = (g) => {
		const lead = g?.leader ?? groups.find((x) => isPlaying(x.leader))?.leader ?? speakers[0];
		sheet = { leader: lead?.device_id, ticked: (g?.members ?? speakers).map((d) => d.device_id) };
	};
	const ungroup = (g) => run(makeGroup(hc, g.leader.device_id, []));

	async function rescan() {
		error = '';
		const r = await hc.action('rediscover_speakers');
		if (!r.ok) error = r.error;
		setTimeout(readStatus, 4000);
	}

	// Read the favorites and playlists again now; the speakers' new lists
	// arrive with their state.
	let refreshing = $state(false);
	async function refreshCatalog() {
		error = '';
		refreshing = true;
		const r = await hc.action('refresh_favourites');
		refreshing = false;
		if (!r.ok) error = r.error;
		else if (r.data?.status === 'error') error = r.data.error;
	}
</script>

<div class="page">
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}

	<div class="hc-toolbar">
		<span class="hc-small grow sum">{summary}</span>
		{#if canRun}<button class="hc-btn" onclick={rescan}>Look for speakers</button>{/if}
		{#if canRun && speakers.length > 1}<button class="hc-btn go" onclick={() => openSheet(null)}>Group speakers</button>{/if}
	</div>

	{#if quiet.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{listWords(quiet.map(label))} {quiet.length === 1 ? "isn't" : "aren't"} answering<span class="hc-small"
					>{quiet.length === 1 ? 'It stays' : 'They stay'} here, shown offline, with {quiet.length === 1 ? 'its room and automations' : 'their rooms and automations'}, and come{quiet.length === 1 ? 's' : ''} back on {quiet.length === 1 ? 'its' : 'their'} own.{admin ? ` Gone for good? Forget ${quiet.length === 1 ? 'it' : 'them'} under Upkeep.` : ''}</span
				></span
			>
		</div>
	{/if}
	{#if roomless.length}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>{roomless.length === speakers.length ? "Your speakers aren't in a room yet" : `${listWords(roomless.map(label))} ${roomless.length === 1 ? "isn't" : "aren't"} in a room yet`}<span class="hc-small"
					>{listWords(roomless.map(label))} show{roomless.length === 1 ? 's' : ''} under no room on Home.</span
				></span
			>
			{#if admin}<button class="hc-btn small" onclick={() => hc.ui.navigate(devicesHref(hc))}>Place them</button>{/if}
		</div>
	{/if}
	{#each others as x (x.id)}
		<div class="hc-notice" class:bad={x.severity === 'error' || x.severity === 'critical'}>
			<span class="hc-notice-text">{x.message}</span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(x.device_id)}>Open it</button>
		</div>
	{/each}

	{#if speakers.length}
		<div class="grid">
			{#each groups as g (g.id)}
				{@const d = g.leader}
				{@const lines = nowLines(d, { empty: favs.length ? 'Pick a favorite below' : 'Nothing queued' })}
				{@const st = stateOf(d)}
				<section class="hc-panel spk" class:wide={g.grouped} class:playing={isPlaying(d)} class:away={d.available === false}>
					<div class="spk-head">
						<h3 class="hc-section-title">{g.grouped ? g.name : label(d)}</h3>
						<span class="hc-state tag {st[0]}">{st[1]}</span>
					</div>
					<button class="open" aria-label={`Open ${g.name}`} onclick={() => hc.ui.openDevice(d.device_id)}>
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
					{#if g.grouped}
						<div class="members">
							{#each g.members as m (m.device_id)}
								<Volume label={label(m)} value={volumeOf(m)} disabled={!canRun || m.available === false} onset={(v) => setVolume(m, v)} />
							{/each}
						</div>
						{#if canRun}
							<div class="hc-toolbar">
								<button class="hc-btn small" onclick={() => openSheet(g)}>Change the group</button>
								<button class="hc-btn small" onclick={() => ungroup(g)}>Ungroup</button>
							</div>
						{/if}
					{/if}
				</section>
			{/each}
		</div>
	{:else}
		<section class="hc-panel">
			<div class="hc-empty">
				<strong>No speakers found yet</strong>
				<span>Sonos speakers are found on the network. List their addresses in Settings if they are on another one.</span>
				{#if canRun}<button class="hc-btn go" onclick={rescan}>Look for speakers</button>{/if}
			</div>
		</section>
	{/if}

	{#if speakers.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<div>
					<h2>Favorites</h2>
					<p class="hc-small">{favs.length ? 'From the Sonos app · choose one, then where it plays' : 'None yet · add some in the Sonos app'}</p>
				</div>
				{#if canRun}<button class="hc-btn small" disabled={refreshing} onclick={refreshCatalog}>{refreshing ? 'Refreshing' : 'Refresh'}</button>{/if}
			</div>
			{#if favs.length}
				<div class="favs">
					{#each favs as f (f.title)}
						{@const on = pickedKind === 'fav' && fav?.title === f.title}
						<button class="fav" class:on aria-pressed={on} onclick={() => pick('fav', f.title)} title={f.title}>
							<span class="ring"><Art src={f.image} fill radius={10} label={f.title} /></span>
							<span class="fav-name">{f.title}</span>
						</button>
					{/each}
				</div>
			{/if}
			<div class="sub-head">
				<h3 class="hc-eyebrow">Playlists</h3>
				<span class="hc-small">{lists.length ? 'Saved in the Sonos app' : 'None yet · playlists saved in the Sonos app show here'}</span>
			</div>
			{#if lists.length}
				<div class="favs">
					{#each lists as f (f.title)}
						{@const on = pickedKind === 'list' && fav?.title === f.title}
						<button class="fav" class:on aria-pressed={on} onclick={() => pick('list', f.title)} title={f.title}>
							<span class="ring"><Art src={f.image} fill radius={10} label={f.title} /></span>
							<span class="fav-name">{f.title}</span>
						</button>
					{/each}
				</div>
			{/if}
			{#if fav && canRun}
				<div class="bar hc-toolbar">
					<span class="bar-title">Play {fav.title} on</span>
					{#each speakers as d (d.device_id)}
						<button class="hc-chip" class:on={chosen.includes(d.device_id)} aria-pressed={chosen.includes(d.device_id)} onclick={() => toggleTarget(d.device_id)}
							>{label(d)}</button
						>
					{/each}
					<span class="grow"></span>
					<button class="hc-btn go playfav" disabled={!chosen.length || playing} onclick={playFav}><Icon name="play" size={14} />{playing ? 'Playing' : 'Play'}</button>
				</div>
			{/if}
		</section>
	{/if}

	{#if alarms.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Alarms</h2>
				<span class="hc-small">Set in the Sonos app · switch one off for a day off</span>
			</div>
			<ul class="hc-list">
				{#each alarms as al (al.id)}
					<li class="hc-item" class:offal={!al.enabled}>
						<span class="when hc-num">{al.time}</span>
						<span class="hc-item-body"
							>{al.room ?? 'Another speaker'} · {al.repeats}<span class="hc-small">{al.plays}{al.volume != null ? ` at volume ${al.volume}` : ''}</span></span
						>
						<input
							type="checkbox"
							role="switch"
							class="hc-switch"
							checked={al.enabled}
							disabled={!canRun || alarmBusy === al.id}
							aria-label={`Alarm at ${al.time}`}
							onchange={(e) => switchAlarm(al, e.currentTarget.checked)}
						/>
					</li>
				{/each}
			</ul>
		</section>
	{/if}

	{#if admin && quiet.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>Upkeep</h2>
				<span class="hc-small">Rarely needed</span>
			</div>
			<ul class="hc-list">
				{#each quiet as d (d.device_id)}
					<li class="hc-item">
						<span class="hc-item-body"
							>Forget {label(d)}<span class="hc-small">For a speaker that is gone for good. One that is only switched off comes back by itself.</span></span
						>
						<button class="hc-btn small danger" onclick={() => forget(d)}>Forget</button>
					</li>
				{/each}
			</ul>
		</section>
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
	.hc-notice-text > .hc-small,
	.hc-item-body > .hc-small {
		display: block;
		font-weight: 500;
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
		gap: var(--space-2);
		padding-top: var(--space-3);
		border-top: 1px solid var(--card-line);
	}
	/* Favorites and playlists: square artwork, the name under it. */
	.favs {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(132px, 1fr));
		gap: var(--space-4);
		padding: var(--space-4);
	}
	.fav {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		min-width: 0;
		padding: 0;
		border: none;
		background: none;
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	.ring {
		display: block;
		border-radius: 10px;
	}
	/* The chosen one is ringed in ink; amber stays for the action. */
	.fav.on .ring {
		outline: 2px solid var(--ink);
		outline-offset: 2px;
	}
	.fav-name {
		font-size: var(--text-small);
		line-height: 18px;
		font-weight: 600;
		overflow-wrap: anywhere;
		display: -webkit-box;
		-webkit-box-orient: vertical;
		-webkit-line-clamp: 2;
		line-clamp: 2;
		overflow: hidden;
	}
	.sub-head {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		justify-content: space-between;
		gap: var(--space-1) var(--space-3);
		padding: var(--space-3) var(--space-4);
		border-top: 1px solid var(--card-line);
	}
	.sub-head h3 {
		margin: 0;
	}
	.bar {
		padding: var(--space-3) var(--space-4);
		border-top: 1px solid var(--card-line);
	}
	.bar-title {
		font-size: var(--text-body);
		font-weight: 600;
	}
	.when {
		flex: none;
		min-width: 58px;
		font-size: var(--text-row);
		font-weight: 600;
	}
	.offal .when,
	.offal .hc-item-body {
		color: var(--ink-muted);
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
		.favs {
			grid-template-columns: repeat(2, minmax(0, 1fr));
			gap: var(--space-3);
			padding: var(--space-3);
		}
		.bar .grow {
			display: none;
		}
		.playfav {
			width: 100%;
			justify-content: center;
		}
	}
	/* The summary keeps a readable width; the buttons wrap under it on a phone. */
	.sum {
		min-width: min(100%, 220px);
	}
</style>
