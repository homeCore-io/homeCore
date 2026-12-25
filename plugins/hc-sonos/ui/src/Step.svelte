<svelte:options
	customElement={{
		tag: 'hc-sonos-step',
		props: {
			host: { type: 'Object' },
			deviceIds: { type: 'Array', attribute: 'device-ids' },
			value: { type: 'Object' }
		},
		extend: (C) =>
			class extends C {
				/** A step this form can say: a favorite, a volume, pause, a group. */
				static accepts(value) {
					return kindOf(value) !== null;
				}
				/** The step in words, for the automation's sentence. */
				static describe(h, ids, value) {
					return sentence(value, (id) => {
						const d = h.devices.get(id);
						return d ? h.devices.label(d) : id;
					});
				}
			}
	}}
/>

<!-- The automation editor's step on a speaker: play a favorite (and set
     the volume), set the volume, pause, or make its group: one `group` on
     the speaker that leads, the listed ones joining and the rest leaving. -->
<script module>
	import { kindOf, sentence } from './lib/step.js';
</script>

<script>
	import Art from './lib/Art.svelte';
	import { build, stateOf, stored } from './lib/step.js';
	import { adopt, favouritesOf, playlistsOf, num, speakersOf } from './lib/sonos.js';

	let { host: hc, deviceIds = [], value = {} } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const speakers = $derived(speakersOf(devices, label));
	const favs = $derived(favouritesOf(speakers));
	const lists = $derived(playlistsOf(speakers));

	// The step being edited, kept here so quick changes build on each other.
	let draft = $state(null);
	const v = $derived(draft?.state ?? value ?? {});
	const ids = $derived(draft?.ids ?? deviceIds);
	const kind = $derived(kindOf(v) ?? 'fav');
	const opts = $derived({
		favorite: v.favorite ?? favs[0]?.title,
		playlist: v.playlist ?? lists[0]?.title,
		volume: num(v.volume) ?? 20,
		withVolume: kind === 'fav' ? num(v.volume) !== undefined : true,
		members: Array.isArray(v.members) ? v.members : typeof v.members === 'string' && v.members ? [v.members] : []
	});

	function set(nextIds, kindNow, o) {
		const state = stateOf(kindNow, o);
		draft = { ids: nextIds, state };
		me.dispatchEvent(new CustomEvent('change', { detail: { action: build(nextIds, state) } }));
	}
	const change = (patch) => set(ids, kind, { ...opts, ...patch });
	const mode = (k) => k !== kind && set(ids, k, { ...opts, withVolume: k === 'fav' ? kind === 'vol' : opts.withVolume });
	const pickSpeaker = (id) => set([id], kind, { ...opts, members: opts.members.filter((m) => m !== id) });
	const toggleMember = (id) => change({ members: opts.members.includes(id) ? opts.members.filter((m) => m !== id) : [...opts.members, id] });

	// A new step says what it will do from the start.
	$effect(() => {
		if (!draft && hc && kindOf(value) === 'fav' && !value?.favorite && favs[0]) set(ids, 'fav', { ...opts, withVolume: true });
	});

	const names = $derived(ids.map((id) => devices.find((d) => d.device_id === id)).filter(Boolean).map(label));
	const said = $derived.by(() => {
		const s = sentence(stateOf(kind, opts), (id) => {
			const d = devices.find((x) => x.device_id === id);
			return d ? label(d) : id;
		});
		const who = names.length <= 2 ? names.join(' and ') : `${names.slice(0, -1).join(', ')} and ${names.at(-1)}`;
		return s ? s.replace('{devices}', who || 'the speaker').replace(/^./, (c) => c.toUpperCase()) : '';
	});
	const others = $derived(speakers.filter((d) => !ids.includes(d.device_id)));
	let dragVol = $state(null);
	// Playlists only when the household has some (or this step already plays one).
	const MODES = $derived([
		['fav', 'Play a favorite'],
		...(lists.length || kind === 'list' ? [['list', 'Play a playlist']] : []),
		['vol', 'Volume'],
		['pause', 'Pause'],
		['group', 'Group']
	]);
</script>

<div class="step">
	{#if said}<div class="hc-notice"><span class="hc-notice-text">{said}</span></div>{/if}

	<span class="hc-seg" role="group" aria-label="What to do">
		{#each MODES as [k, name] (k)}
			<button class:on={kind === k} aria-pressed={kind === k} onclick={() => mode(k)}>{name}</button>
		{/each}
	</span>

	{#if ids.length === 1}
		<label class="hc-field"
			><span class="hc-label">Speaker</span>
			<select value={ids[0]} onchange={(e) => pickSpeaker(e.currentTarget.value)}>
				{#each speakers as d (d.device_id)}<option value={d.device_id}>{label(d)}</option>{/each}
			</select></label
		>
	{:else}
		<p class="hc-small">On {names.join(', ')}.</p>
	{/if}

	{#if kind === 'fav'}
		<div class="part">
			<span class="hc-label">Favorite</span>
			{#if favs.length}
				<div class="favs" role="radiogroup" aria-label="Favorite">
					{#each favs as f (f.title)}
						<button class="fav" class:on={opts.favorite === f.title} role="radio" aria-checked={opts.favorite === f.title} onclick={() => change({ favorite: f.title })}>
							<span class="ring"><Art src={f.image} fill radius={10} label={f.title} /></span>
							<span class="name">{f.title}</span>
						</button>
					{/each}
				</div>
			{:else}
				<p class="hc-small">The speakers have no favorites yet.</p>
			{/if}
		</div>
	{/if}

	{#if kind === 'list'}
		<div class="part">
			<span class="hc-label">Playlist</span>
			{#if lists.length}
				<div class="favs" role="radiogroup" aria-label="Playlist">
					{#each lists as f (f.title)}
						<button class="fav" class:on={opts.playlist === f.title} role="radio" aria-checked={opts.playlist === f.title} onclick={() => change({ playlist: f.title })}>
							<span class="ring"><Art src={f.image} fill radius={10} label={f.title} /></span>
							<span class="name">{f.title}</span>
						</button>
					{/each}
				</div>
			{:else}
				<p class="hc-small">The speakers have no playlists now.</p>
			{/if}
		</div>
	{/if}

	{#if kind === 'fav' || kind === 'vol'}
		<div class="part">
			{#if kind === 'fav'}
				<label class="check"
					><input type="checkbox" checked={opts.withVolume} onchange={(e) => change({ withVolume: e.currentTarget.checked })} /><span>And set the volume to</span></label
				>
			{:else}
				<span class="hc-label">Volume</span>
			{/if}
			<div class="vol">
				<input
					type="range"
					min="0"
					max="100"
					step="1"
					value={dragVol ?? opts.volume}
					disabled={kind === 'fav' && !opts.withVolume}
					aria-label="Volume"
					oninput={(e) => (dragVol = Number(e.currentTarget.value))}
					onchange={(e) => {
						change({ volume: Number(e.currentTarget.value), withVolume: true });
						dragVol = null;
					}}
				/>
				<span class="hc-num n">{dragVol ?? opts.volume}</span>
			</div>
		</div>
	{/if}

	{#if kind === 'group'}
		<div class="part">
			<span class="hc-label">Play the speaker's music on these too</span>
			{#each others as d (d.device_id)}
				<label class="check row"><input type="checkbox" checked={opts.members.includes(d.device_id)} onchange={() => toggleMember(d.device_id)} /><span>{label(d)}</span></label>
			{/each}
			<span class="hc-small">Speakers left unticked leave the group. Ticking none plays it on its own.</span>
		</div>
	{/if}

	<div class="stored">
		<span class="hc-eyebrow">Stored as</span>
		<code>{stored(stateOf(kind, opts))}</code>
	</div>
</div>

<style>
	.step {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.step > * {
		max-width: 560px;
	}
	.step > .hc-notice,
	.step > .hc-field,
	.step > .part,
	.step > .stored {
		width: 100%;
	}
	.hc-seg {
		flex-wrap: wrap;
	}
	.hc-field select {
		min-height: 44px;
		border-radius: var(--radius-chip, 11px);
		padding: 0 var(--space-3);
	}
	.part {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}
	.favs {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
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
	.ring {
		display: block;
		border-radius: 10px;
	}
	/* The chosen one is ringed in ink; amber stays for the action. */
	.fav.on .ring {
		outline: 2px solid var(--ink);
		outline-offset: 2px;
	}
	.name {
		font-size: var(--text-small);
		line-height: 18px;
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	.check {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		font-size: var(--text-body);
	}
	.check.row {
		min-height: 44px;
		font-size: var(--text-row);
	}
	.check input {
		width: 18px;
		height: 18px;
		accent-color: var(--accent);
	}
	.vol {
		display: flex;
		align-items: center;
		gap: var(--space-3);
	}
	.vol input {
		flex: 1;
		accent-color: var(--accent);
	}
	.n {
		font-size: var(--text-small);
		width: 28px;
		text-align: right;
	}
	.stored {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}
	code {
		font-family: var(--font-num, monospace);
		font-size: var(--text-small);
		padding: var(--space-3);
		border-radius: var(--r-m);
		background: var(--surface-2);
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
</style>
