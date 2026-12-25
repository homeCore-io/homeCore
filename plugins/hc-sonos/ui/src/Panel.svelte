<svelte:options
	customElement={{
		tag: 'hc-sonos-panel',
		props: { host: { type: 'Object' }, deviceId: { type: 'String', attribute: 'device-id' } }
	}}
/>

<!-- A speaker's panel: what it plays (a track with its progress, or a radio
     station, live), the transport, mute and volume (and the group's), then
     its favorites, its group and its sound. The app draws the speaker's
     name above. -->
<script>
	import Art from './lib/Art.svelte';
	import Icon from './lib/Icon.svelte';
	import Volume from './lib/Volume.svelte';
	import {
		adopt,
		art,
		clock,
		favouritesOf,
		playlistsOf,
		groupIdsOf,
		groupName,
		groupVolumeOf,
		hasMusic,
		inputOf,
		isPlaying,
		isRadio,
		leaderIdOf,
		makeGroup,
		num,
		playbackWord,
		playPause,
		positionNow,
		RESULT_WORDS,
		SLEEP_CHOICES,
		sleepLeft,
		sleepWords,
		speakersOf,
		volumeOf
	} from './lib/sonos.js';

	let { host: hc, deviceId } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const dev = $derived(devices.find((d) => d.device_id === deviceId));
	const a = $derived(dev?.attributes ?? {});
	const speakers = $derived(speakersOf(devices, label));
	const favs = $derived(favouritesOf(speakers));
	const lists = $derived(playlistsOf(speakers));
	const canRun = $derived(!!hc?.me.can('devices:command') && dev?.available !== false);

	// An offline speaker says so; what it was playing is no longer true.
	const gone = $derived(dev?.available === false);
	const radio = $derived(!gone && isRadio(dev));
	const music = $derived(!gone && hasMusic(dev));
	const track = $derived(music && !radio && !inputOf(dev));
	const favNamed = $derived(favs.some((f) => f.title === a.media_title));
	const kind = $derived(music ? playbackWord(dev) : '');
	const input = $derived(gone ? '' : inputOf(dev));
	const sub = $derived(
		gone
			? 'It isn’t answering. It may be unplugged or off the network.'
			: input
			? 'Input'
			: !music
			? favs.length
				? 'Pick a favorite below'
				: ''
			: radio
				? favNamed
					? 'Radio station, a favorite'
					: 'Radio station'
				: [a.media_artist, a.media_album].filter(Boolean).join(' · ')
	);
	const groupIds = $derived(groupIdsOf(dev ?? { device_id: deviceId }));
	const grouped = $derived(groupIds.length > 1);
	const leaderId = $derived(dev ? leaderIdOf(dev) : deviceId);
	const groupWords = $derived(
		grouped ? groupName([leaderId, ...groupIds.filter((id) => id !== leaderId)].map((id) => devices.find((d) => d.device_id === id)).filter(Boolean).map(label)) : ''
	);

	// The progress bar moves on its own between reports.
	let seen = $state(null);
	let now = $state(Date.now());
	$effect(() => {
		const p = num(a.media_position) ?? 0;
		if (!seen || seen.id !== deviceId || seen.pos !== p) seen = { id: deviceId, pos: p, at: Date.now() };
	});
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 1000);
		return () => clearInterval(t);
	});
	const where = $derived(dev ? positionNow(dev, seen, now) : { pos: 0, dur: 0 });

	let error = $state('');
	// A command homeCore took can still fail at the speaker; the plugin then
	// says why on the speaker (`last_command_error`). Shown when it appears
	// after something sent from here.
	let sentAt = $state(0);
	let lastSaid = $state(undefined);
	$effect(() => {
		const said = a.last_command_error ?? null;
		if (lastSaid !== undefined && said && said !== lastSaid && Date.now() - sentAt < 15000) error = said;
		lastSaid = said;
	});
	async function send(body) {
		error = '';
		sentAt = Date.now();
		lastSaid = a.last_command_error ?? null;
		const r = await hc.command(deviceId, body);
		if (!r.ok) error = r.error;
	}

	// The inputs it can be switched to, from its schema's `select_source`.
	let inputs = $state([]);
	$effect(() => {
		if (!hc || !deviceId) return;
		let gone = false;
		hc.fetch(`/devices/${encodeURIComponent(deviceId)}/schema`)
			.then((r) => (r.ok ? r.json() : null))
			.then((schema) => {
				if (gone || !schema) return;
				const act = (schema.actions ?? []).find((x) => x.id === 'select_source');
				const p = act?.params?.find((x) => x.name === 'source');
				inputs = (p?.options ?? []).map((o) => (typeof o === 'string' ? o : o.value)).filter((v) => typeof v === 'string' && v);
			})
			.catch(() => {});
		return () => (gone = true);
	});
	const sleepMins = $derived(dev ? sleepLeft(dev, now) : 0);
	const toggle = async () => {
		error = '';
		const r = await playPause(hc, dev);
		if (!r.ok) error = r.error;
	};
	const nextRepeat = { none: 'all', all: 'one', one: 'none' };
	function seek(e) {
		if (!track || !where.dur || !canRun) return;
		const box = e.currentTarget.getBoundingClientRect();
		const f = Math.min(1, Math.max(0, (e.clientX - box.left) / box.width));
		void send({ action: 'seek', position: Math.round(f * where.dur) });
	}

	let tab = $state('fav');
	// Playlists get their own tab when the household has any.
	const TABS = $derived([
		['fav', 'Favorites'],
		...(lists.length ? [['list', 'Playlists']] : []),
		['group', 'Group'],
		['sound', 'Sound']
	]);

	// The Group tab: the other speakers, ticked when they play this group's
	// music. A tick changes the group at once and says what happened.
	const others = $derived(speakers.filter((d) => d.device_id !== deviceId));
	let busyId = $state('');
	let answers = $state({});
	const nowOf = (d) => (d.available === false ? 'Offline' : hasMusic(d) ? `${inputOf(d) || d.attributes.media_title}, ${playbackWord(d)}` : 'Nothing playing');
	async function tick(o) {
		busyId = o.device_id;
		error = '';
		const inGroup = groupIds.includes(o.device_id);
		let r;
		if (o.device_id === leaderId) {
			// Unticking the leader: this speaker leaves its group.
			r = await hc.command(deviceId, { action: 'unjoin' });
			answers = { ...answers, [o.device_id]: r.ok ? 'left' : 'failed' };
		} else {
			const members = groupIds.filter((id) => id !== leaderId && id !== o.device_id);
			if (!inGroup) members.push(o.device_id);
			const g = await makeGroup(hc, leaderId, members);
			if (!g.ok) error = g.error;
			const mine = g.results.find((x) => x.device_id === o.device_id);
			answers = { ...answers, [o.device_id]: mine?.result ?? (g.ok ? (inGroup ? 'left' : 'joined') : 'failed') };
		}
		busyId = '';
	}
</script>

{#if dev}
	<div class="panel" class:off={dev.available === false}>
		<div class="now">
			<Art src={art(dev)} size={120} radius={12} label={a.media_title ?? ''} />
			<div class="words">
				{#if kind}<span class="hc-eyebrow">{kind}</span>{/if}
				<span class="title">{gone ? 'Offline' : input || (music ? a.media_title : 'Nothing playing')}</span>
				{#if sub}<span class="hc-small">{sub}</span>{/if}
				{#if grouped}<span class="hc-small">Playing together: {groupWords}</span>{/if}
				{#if sleepMins}<span class="hc-small">{sleepWords(sleepMins)}</span>{/if}
			</div>
		</div>

		{#if track && where.dur}
			<div class="progress">
				<button class="bar" aria-label="Seek" disabled={!canRun} onclick={seek}><span class="fill" style:width={`${(where.pos / where.dur) * 100}%`}></span></button>
				<div class="times hc-num"><span>{clock(where.pos)}</span><span>{clock(where.dur)}</span></div>
			</div>
		{:else if radio}
			<div class="hc-state media live">Live, no track to skip</div>
		{/if}

		<!-- Offline: nothing to press, as on its card. -->
		{#if !gone}
		<div class="transport">
			<button class="hc-btn icon round dim" class:active={a.shuffle === true} aria-label="Shuffle" aria-pressed={a.shuffle === true} disabled={!canRun || !track} onclick={() => send({ action: 'set_shuffle', shuffle: !a.shuffle })}
				><Icon name="shuffle" /></button
			>
			<button class="hc-btn icon round" aria-label="Previous" disabled={!canRun || !track} onclick={() => send({ action: 'previous' })}><Icon name="prev" /></button>
			<button class="hc-btn icon main" class:playing={isPlaying(dev)} aria-label={isPlaying(dev) ? 'Pause' : 'Play'} disabled={!canRun || !music} onclick={toggle}
				><Icon name={isPlaying(dev) ? 'pause' : 'play'} size={22} /></button
			>
			<button class="hc-btn icon round" aria-label="Next" disabled={!canRun || !track} onclick={() => send({ action: 'next' })}><Icon name="next" /></button>
			<button
				class="hc-btn icon round dim"
				class:active={a.repeat === 'all' || a.repeat === 'one'}
				aria-label={`Repeat${a.repeat === 'one' ? ' one' : a.repeat === 'all' ? ' all' : ''}`}
				disabled={!canRun || !track}
				onclick={() => send({ action: 'set_repeat', repeat: nextRepeat[a.repeat] ?? 'all' })}
				><Icon name="repeat" />{#if a.repeat === 'one'}<span class="one">1</span>{/if}</button
			>
		</div>

		<div class="volume">
			<button class="hc-btn icon mute" class:on={a.muted === true} aria-label={a.muted ? 'Unmute' : 'Mute'} aria-pressed={a.muted === true} disabled={!canRun} onclick={() => send({ muted: !a.muted })}
				><Icon name={a.muted ? 'muted' : 'volume'} /></button
			>
			<div class="sliders">
				<Volume
					label={grouped && groupVolumeOf(dev) !== undefined ? label(dev) : ''}
					value={volumeOf(dev)}
					disabled={!canRun}
					onset={(v) => send({ volume: v })}
				/>
				{#if grouped && groupVolumeOf(dev) !== undefined}
					<Volume label="Group" strong value={groupVolumeOf(dev)} disabled={!canRun} onset={(v) => send({ action: 'set_group_volume', volume: v })} />
				{/if}
			</div>
		</div>
		{/if}

		<div class="hc-tabs" role="tablist" aria-label="More">
			{#each TABS as [id, name] (id)}
				<button role="tab" class="hc-tab" class:on={tab === id} aria-selected={tab === id} onclick={() => (tab = id)}>{name}</button>
			{/each}
		</div>

		{#if tab === 'fav'}
			{#if favs.length}
				<div class="favs">
					{#each favs as f (f.title)}
						<button class="fav" class:on={music && a.media_title === f.title} disabled={!canRun} onclick={() => send({ action: 'play_favorite', favorite: f.title })}>
							<span class="ring"><Art src={f.image} fill radius={10} label={f.title} /></span>
							<span class="fav-name">{f.title}</span>
						</button>
					{/each}
				</div>
			{:else}
				<div class="hc-empty"><strong>No favorites yet</strong><span>Add some in the Sonos app.</span></div>
			{/if}
		{:else if tab === 'list'}
			<div class="favs">
				{#each lists as f (f.title)}
					<button class="fav" class:on={music && a.media_title === f.title} disabled={!canRun} onclick={() => send({ action: 'play_playlist', playlist: f.title })}>
						<span class="ring"><Art src={f.image} fill radius={10} label={f.title} /></span>
						<span class="fav-name">{f.title}</span>
					</button>
				{/each}
			</div>
		{:else if tab === 'group'}
			<div class="group">
				<span class="hc-small lead">Play {label(dev)}'s music in these rooms too</span>
				{#each others as o (o.device_id)}
					{@const inGroup = groupIds.includes(o.device_id)}
					{@const said = answers[o.device_id]}
					<label class="row">
						<input type="checkbox" checked={inGroup} disabled={!canRun || busyId === o.device_id} onchange={() => tick(o)} />
						<span class="name">{label(o)}</span>
						{#if o.device_id === leaderId && inGroup}<span class="hc-state tag media">Playing from</span>{/if}
						<span class="hc-small what" class:bad={said === 'no_answer' || said === 'failed'}
							>{busyId === o.device_id ? 'Asking' : said ? (RESULT_WORDS[said] ?? said) : nowOf(o)}</span
						>
					</label>
				{/each}
			</div>
		{:else}
			<div class="sound">
				<Volume label="Bass" min={-10} max={10} value={num(a.bass) ?? 0} disabled={!canRun} onset={(v) => send({ action: 'set_bass', bass: v })} />
				<Volume label="Treble" min={-10} max={10} value={num(a.treble) ?? 0} disabled={!canRun} onset={(v) => send({ action: 'set_treble', treble: v })} />
				<label class="loud">
					<span>Loudness<span class="hc-small">Fuller sound at low volume</span></span>
					<input type="checkbox" role="switch" class="hc-switch" checked={a.loudness === true} disabled={!canRun} onchange={(e) => send({ action: 'set_loudness', loudness: e.currentTarget.checked })} />
				</label>
				{#if a.night_mode !== undefined}
					<label class="loud">
						<span>Night mode<span class="hc-small">Quieter loud parts, clearer quiet ones</span></span>
						<input type="checkbox" role="switch" class="hc-switch" checked={a.night_mode === true} disabled={!canRun} onchange={(e) => send({ action: 'set_night_mode', night_mode: e.currentTarget.checked })} />
					</label>
				{/if}
				{#if a.speech_enhancement !== undefined}
					<label class="loud">
						<span>Speech enhancement<span class="hc-small">Voices stand out</span></span>
						<input
							type="checkbox"
							role="switch"
							class="hc-switch"
							checked={a.speech_enhancement === true}
							disabled={!canRun}
							onchange={(e) => send({ action: 'set_speech_enhancement', speech_enhancement: e.currentTarget.checked })}
						/>
					</label>
				{/if}
				<label class="loud">
					<span>Crossfade between tracks{#if grouped}<span class="hc-small">For the group</span>{/if}</span>
					<input type="checkbox" role="switch" class="hc-switch" checked={a.crossfade === true} disabled={!canRun} onchange={(e) => send({ action: 'set_crossfade', crossfade: e.currentTarget.checked })} />
				</label>
				<label class="loud">
					<span>Sleep timer{#if sleepMins}<span class="hc-small">{sleepWords(sleepMins)}</span>{/if}</span>
					<select
						class="hc-select pick"
						disabled={!canRun}
						value={sleepMins ? 'on' : '0'}
						onchange={(e) => {
							const m = Number(e.currentTarget.value);
							if (Number.isFinite(m)) void send({ action: 'set_sleep_timer', minutes: m });
						}}
					>
						{#if sleepMins}<option value="on" disabled>{sleepMins} min left</option>{/if}
						{#each SLEEP_CHOICES as m (m)}<option value={String(m)}>{m ? `${m} min` : 'Off'}</option>{/each}
					</select>
				</label>
				{#if inputs.length}
					<div class="loud">
						<span>Play from</span>
						<span class="hc-toolbar">
							{#each inputs as src (src)}
								<button class="hc-chip" class:on={a.source === src} aria-pressed={a.source === src} disabled={!canRun || a.source === src} onclick={() => send({ action: 'select_source', source: src })}
									>{src}</button
								>
							{/each}
						</span>
					</div>
				{/if}
			</div>
		{/if}

		{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	</div>
{/if}

<style>
	.panel {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.panel.off {
		opacity: 0.6;
	}
	.now {
		display: flex;
		gap: var(--space-4);
		align-items: center;
	}
	.words {
		display: flex;
		flex-direction: column;
		gap: 3px;
		min-width: 0;
	}
	.title {
		font-size: 20px;
		font-weight: 600;
		line-height: 1.25;
	}
	.progress {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
	}
	.bar {
		display: block;
		width: 100%;
		height: 6px;
		padding: 0;
		border: none;
		border-radius: var(--r-s);
		background: color-mix(in srgb, var(--track-off) 45%, var(--surface));
		overflow: hidden;
		cursor: pointer;
	}
	.bar:disabled {
		cursor: default;
	}
	/* What has played is media's purple; amber stays for the action. */
	.fill {
		display: block;
		height: 100%;
		background: var(--state-media);
	}
	.times {
		display: flex;
		justify-content: space-between;
		font-size: var(--text-small);
		color: var(--ink-muted);
	}
	.live {
		align-self: flex-start;
	}
	.transport {
		display: flex;
		align-items: center;
		justify-content: center;
		gap: var(--space-3);
	}
	.round {
		position: relative;
		width: 44px;
		height: 44px;
		border-radius: 999px;
	}
	.round.dim {
		color: var(--ink-muted);
	}
	.round.active {
		color: var(--state-media-ink);
		border-color: var(--state-media);
		background: var(--state-media-bg);
	}
	.one {
		position: absolute;
		right: 7px;
		bottom: 6px;
		font-size: var(--text-label);
		font-weight: 700;
	}
	.main {
		width: 60px;
		height: 60px;
		border-radius: 999px;
	}
	.main.playing:not(:disabled) {
		background: var(--state-media);
		border-color: var(--state-media);
		color: var(--bg);
	}
	.volume {
		display: flex;
		align-items: flex-start;
		gap: var(--space-3);
	}
	.sliders {
		flex: 1;
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		min-width: 0;
		padding-top: var(--space-3);
	}
	.mute {
		flex: none;
		width: 44px;
		height: 44px;
		color: var(--ink-muted);
	}
	.mute.on {
		color: var(--state-bad-ink);
		border-color: var(--alert-line, var(--line));
	}
	.favs {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(112px, 1fr));
		gap: var(--space-3);
	}
	.fav {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		padding: 0;
		border: none;
		background: none;
		color: inherit;
		font: inherit;
		text-align: left;
		min-width: 0;
		cursor: pointer;
	}
	.fav:disabled {
		cursor: default;
	}
	.ring {
		display: block;
		border-radius: 10px;
	}
	/* What plays now is ringed in ink. */
	.fav.on .ring {
		outline: 2px solid var(--ink);
		outline-offset: 2px;
	}
	.fav-name {
		font-size: var(--text-small);
		line-height: 18px;
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	.group {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
	}
	.row {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-height: 44px;
		padding: 0 var(--space-1);
		font-size: var(--text-row);
	}
	.row input {
		width: 18px;
		height: 18px;
		accent-color: var(--accent);
	}
	.row .name {
		flex: 1;
	}
	.what {
		text-align: right;
	}
	.what.bad {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	.sound {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.sound :global(.label) {
		width: 56px;
		font-size: var(--text-body);
		color: var(--ink);
	}
	.loud {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-3);
		min-height: 44px;
		font-size: var(--text-body);
	}
	.loud > span:first-child {
		min-width: 0;
		font-weight: 600;
	}
	.loud .hc-small {
		display: block;
		font-weight: 500;
	}
	.loud .pick {
		flex: none;
		width: auto;
		min-width: 120px;
	}
	@media (max-width: 420px) {
		.now {
			gap: var(--space-3);
		}
		.transport {
			gap: var(--space-2);
		}
	}
</style>
