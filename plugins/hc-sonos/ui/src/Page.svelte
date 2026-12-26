<svelte:options customElement={{ tag: 'hc-sonos-page', props: { host: { type: 'Object' } } }} />

<!-- Sonos's Overview, inside the app's frame (which draws the title, the
     state and the tabs): the figures at a glance and what needs a look; the
     favorites and playlists, to play on the speakers you choose; the alarms.
     The speakers themselves are on the Devices tab (Devices.svelte). -->
<script>
	import Art from './lib/Art.svelte';
	import Icon from './lib/Icon.svelte';
	import {
		adopt,
		ago,
		devicesHref,
		favouritesOf,
		playlistsOf,
		isPlaying,
		listWords,
		speakersOf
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
	const favs = $derived(favouritesOf(speakers));
	const lists = $derived(playlistsOf(speakers));
	const canRun = $derived(!!hc?.me.can('devices:command'));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	// When discovery last looked, from the plugin.
	let status = $state(null);
	let statusError = $state('');
	let tick = $state(Date.now());
	// A failed read is said, with its reason.
	async function readStatus() {
		const r = await hc.query('status');
		statusError = r.ok ? (r.data?.status === 'error' ? r.data.error || 'it failed' : '') : r.error || 'no answer';
		if (!statusError) status = r.data;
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
	// The figures the page opens with.
	const playingNow = $derived(speakers.filter((d) => d.available !== false && isPlaying(d)));
	const stats = $derived([
		{
			label: 'Speakers answering',
			value: speakers.length ? `${speakers.length - quiet.length} of ${speakers.length}` : 'None yet',
			detail: quiet.length ? `${listWords(quiet.map(label))} not answering` : speakers.length ? 'All of them' : 'Found on the network',
			bad: quiet.length > 0
		},
		{
			label: 'Playing now',
			value: String(playingNow.length),
			detail: playingNow.length ? listWords(playingNow.map(label)) : 'Nothing playing'
		},
		{
			label: 'Favorites',
			value: String(favs.length),
			detail: lists.length ? plural(lists.length, 'playlist') : 'No playlists'
		},
		{
			label: status?.ssdp === false ? 'Found at the listed addresses' : 'Found on the network',
			value: status?.last_sweep ? ago(status.last_sweep, tick) : statusError ? 'No answer' : status ? 'Not yet' : 'Asking',
			detail: status?.ssdp === false ? `${plural(status?.manual_hosts ?? 0, 'address', 'addresses')} listed in Settings` : 'Looked for again every few minutes'
		}
	]);
	const toDevices = (show) => hc.ui.navigate(devicesHref(hc, show));

	// homeCore's other alerts on the speakers, which the notices do not already say.
	const others = $derived((alerts ?? []).filter((x) => x.kind !== 'offline' && !x.acknowledged));

	const roomless = $derived(speakers.filter((d) => !d.room));
	// Not answering: kept, shown offline, back when they answer.
	const quiet = $derived(speakers.filter((d) => d.available === false));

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

	<section class="hc-stats" aria-label="Sonos at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				{#if t.detail}<span class="hc-small">{t.detail}</span>{/if}
			</div>
		{/each}
	</section>
	<div class="hc-toolbar">
		<span class="hc-small grow sum">{summary}</span>
		{#if speakers.length}<button class="hc-btn" onclick={() => toDevices()}>See the speakers</button>{/if}
	</div>
	{#if statusError}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text">The plugin didn’t answer “status”: {statusError}<span class="hc-small">Trying again every 30 seconds.</span></span>
		</div>
	{/if}

	{#if quiet.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{listWords(quiet.map(label))} {quiet.length === 1 ? "isn't" : "aren't"} answering<span class="hc-small"
					>{quiet.length === 1 ? 'It stays' : 'They stay'} here, shown offline, with {quiet.length === 1 ? 'its room and automations' : 'their rooms and automations'}, and come{quiet.length === 1 ? 's' : ''} back on {quiet.length === 1 ? 'its' : 'their'} own.{admin ? ` Gone for good? Forget ${quiet.length === 1 ? 'it' : 'them'} on the Devices tab.` : ''}</span
				></span
			>
			<button class="hc-btn small" onclick={() => toDevices('quiet')}>Show {quiet.length === 1 ? 'it' : 'them'}</button>
		</div>
	{/if}
	{#if roomless.length}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>{roomless.length === speakers.length ? "Your speakers aren't in a room yet" : `${listWords(roomless.map(label))} ${roomless.length === 1 ? "isn't" : "aren't"} in a room yet`}<span class="hc-small"
					>{listWords(roomless.map(label))} show{roomless.length === 1 ? 's' : ''} under no room on Home.{admin ? ' Open one on the Devices tab to give it a room.' : ''}</span
				></span
			>
			{#if admin}<button class="hc-btn small" onclick={() => toDevices('noroom')}>Place {roomless.length === 1 ? 'it' : 'them'}</button>{/if}
		</div>
	{/if}
	{#each others as x (x.id)}
		<div class="hc-notice" class:bad={x.severity === 'error' || x.severity === 'critical'}>
			<span class="hc-notice-text">{x.message}</span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(x.device_id)}>Open it</button>
		</div>
	{/each}

	{#if !speakers.length}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>No speakers found yet<span class="hc-small">Sonos speakers are found on the network. List their addresses in Settings if they are on another one.</span></span
			>
			<button class="hc-btn small" onclick={() => toDevices()}>Look for speakers</button>
		</div>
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
</div>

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
	@container (max-width: 520px) {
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
