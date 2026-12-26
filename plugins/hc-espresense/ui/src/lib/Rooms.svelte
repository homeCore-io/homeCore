<!-- The rooms: who is in each now, who has it, the scene that followed them,
     and each room's "People and scenes" editor (the ranking, and a scene and
     rotation per person and time of day). -->
<script>
	import { KEEP, ago, anyScene, appliesNow, cellOf, initials, move, periodColor, personColor, rulesWords, sceneList, setupOf, toSend, unrank, withCell } from './espresense.js';

	/** `rows`: the rooms to show, in order; `none`: there are no rooms at all. */
	let { p: plugin, hc, rows, none } = $props();
	const canAct = $derived(plugin.canAct);
	const now = $derived(plugin.now);
	const busy = $derived(plugin.busy);
	const people = $derived(plugin.people);
	const periods = $derived(plugin.periods);
	const act = (...a) => plugin.act(...a);
	const nameOf = (id) => plugin.nameOf(id);
	const periodName = (id) => plugin.periodName(id);

	let scenes = $state([]);
	let scenesError = $state('');
	async function readScenes() {
		try {
			const r = await hc.fetch('/scenes');
			if (!r.ok) throw new Error(`HTTP ${r.status}`);
			scenes = sceneList(await r.json());
			scenesError = '';
		} catch (e) {
			scenesError = `The scenes couldn’t be read (${e?.message || 'it failed'}), so none can be chosen.`;
		}
	}
	$effect(() => {
		if (hc) void readScenes();
	});

	// Rotations a room can also play, beside its scene.
	let rotations = $state([]);
	let rotationsError = $state('');
	async function readRotations() {
		try {
			const r = await hc.fetch('/rotations');
			if (!r.ok) throw new Error(`HTTP ${r.status}`);
			rotations = sceneList(await r.json());
			rotationsError = '';
		} catch (e) {
			rotationsError = `The rotations couldn’t be read (${e?.message || 'it failed'}), so none can be chosen.`;
		}
	}
	$effect(() => {
		if (hc) void readRotations();
	});

	const ON_CHANGE = [
		['unless_changed', 'Change scenes, unless someone changed the room by hand'],
		['follow', 'Always change to the new time’s scene'],
		['on_arrival', 'Leave it; the new scenes apply when someone next comes in']
	];
	function setCell(period, who, value, kind = 'scene') {
		draft = withCell(draft, period, who, value, kind);
		if (value && value !== KEEP && !draft.follow) draft.follow = true;
	}
	const sceneName = (id) => scenes.find((s) => s.id === id)?.name ?? id;

	// One room's editor at a time.
	let editing = $state('');
	let draft = $state(null);
	// The setup as it was when editing began, to tell what changed.
	let draftWas = null;
	let adding = $state('');
	function edit(room) {
		editing = room.room;
		draft = setupOf(room);
		draftWas = setupOf(room);
	}
	// Said in the room's own card, where it was edited.
	let roomSaved = $state(null);
	async function saveRoom() {
		const room = editing;
		if (await act('room', 'set_room', { room, setup: toSend(draft), apply_now: appliesNow(draftWas, draft) })) {
			roomSaved = { room, at: Date.now() };
			editing = '';
			draft = null;
		}
	}
	const hasScenes = anyScene;
	const unranked = $derived(draft ? people.filter((p) => !draft.ranks.includes(p.id)) : []);
	function toggleOverride(id) {
		draft.overrides = draft.overrides.includes(id) ? draft.overrides.filter((o) => o !== id) : [...draft.overrides, id];
	}
</script>

<section class="hc-panel">
	<div class="hc-panel-head">
		<h2>Rooms{#if rows.length}<span class="count">{rows.length}</span>{/if}</h2>
		<span class="hc-small">Who is where now, and the scenes that follow them</span>
	</div>
	{#if none}
		<div class="hc-empty"><span>A room appears here when its node first signs in.</span></div>
	{:else}
		<div class="hc-panel-body card-grid">
			{#each rows as r (r.room)}
				{@const setup = setupOf(r)}
				{@const lit = setup.follow && r.present.length}
				<article class="card room" class:occupied={r.present.length} class:open={editing === r.room}>
					<div class="card-top room-top">
						<h3>{r.name}</h3>
						{#if setup.follow}
							<span class="hc-state tag scene" class:on={lit} title={r.last_scene ? `Last scene ${ago(r.last_scene_at, now)}` : 'Scenes follow the room’s people'}>
								{r.last_scene ? sceneName(r.last_scene) : 'Scenes on'}
							</span>
						{:else if hasScenes(setup)}
							<span class="hc-state tag scene info">Chosen, but off</span>
						{:else}
							<span class="hc-state tag scene">Scenes off</span>
						{/if}
					</div>
					<div class="who">
						{#each r.present as p (p.id)}
							<span class="person-chip" class:holder={p.id === r.holder} style:--who={personColor(p.id)}>
								<span class="avatar xs">{initials(nameOf(p.id))}</span>{nameOf(p.id)}
							</span>
						{:else}
							<span class="hc-small">Empty</span>
						{/each}
					</div>
					<div class="card-notes">
						{#if r.holder}<div class="hc-small">Follows {nameOf(r.holder)} since {ago(r.holder_since, now)}</div>{/if}
						{#if r.held}<div class="hc-small">Changed by hand; kept until someone comes or goes</div>{/if}
						{#if r.scene_error}<div class="hc-small bad">{r.scene_error}</div>{/if}
						{#if r.rotation_error}<div class="hc-small bad">{r.rotation_error}</div>{/if}
						{#if roomSaved?.room === r.room && now - roomSaved.at < 8000}<div class="hc-small good" role="status">Saved.</div>{/if}
					</div>
					<div class="card-actions">
						{#if canAct}
							<button class="hc-btn small" aria-expanded={editing === r.room} onclick={() => (editing === r.room ? ((editing = ''), (draft = null)) : edit(r))}>
								{editing === r.room ? 'Close' : 'People and scenes'}
							</button>
						{/if}
						{#if r.device_id}<button class="hc-btn small" aria-label={`Open ${r.name}`} onclick={() => hc.ui.openDevice(r.device_id)}>Open</button>{/if}
					</div>
				</article>
				{#if editing === r.room && draft}
					<div class="hc-panel edit">
						<div class="hc-panel-head"><h3>{r.name}: people and scenes</h3></div>
						<div class="hc-panel-body edit-body">
							<div class="editor">
								<div class="col">
									<label class="check">
										<input type="checkbox" role="switch" class="hc-switch" bind:checked={draft.follow} />
										Scenes follow the room’s people
									</label>
									{#if hasScenes(draft) && !draft.follow}<p class="hc-small warn">Scenes are chosen but don’t run while this is off.</p>{/if}
									<h3 class="hc-eyebrow">People, first has the room</h3>
									{#if !draft.ranks.length}<p class="hc-small">No one ranked: whoever comes in first has the room.</p>{/if}
									<ol class="ranks">
										{#each draft.ranks as id, i (id)}
											<li>
												<div class="rank-row">
													<span class="rank-who" style:--who={personColor(id)}><span class="avatar xs">{initials(nameOf(id))}</span>{nameOf(id)}</span>
													<span class="rank-tools">
														<button class="hc-btn icon small quiet" disabled={i === 0} onclick={() => (draft.ranks = move(draft.ranks, id, -1))} aria-label={`Move ${nameOf(id)} up`}>↑</button>
														<button class="hc-btn icon small quiet" disabled={i === draft.ranks.length - 1} onclick={() => (draft.ranks = move(draft.ranks, id, 1))} aria-label={`Move ${nameOf(id)} down`}>↓</button>
														<button class="hc-btn icon small quiet danger" aria-label={`Remove ${nameOf(id)}`} title="Remove" onclick={() => (draft = unrank(draft, id))}>✕</button>
													</span>
												</div>
												<label class="check hc-small">
													<input type="checkbox" checked={draft.overrides.includes(id)} onchange={() => toggleOverride(id)} />
													Takes the room from anyone ranked lower
												</label>
											</li>
										{/each}
									</ol>
									{#if unranked.length}
										<div class="hc-field">
											<span class="hc-label">Add a person</span>
											<span class="inline">
												<select class="hc-select" aria-label="Add a person" bind:value={adding}>
													<option value="">Choose…</option>
													{#each unranked as p (p.id)}<option value={p.id}>{p.name}</option>{/each}
												</select>
												<button
													class="hc-btn"
													disabled={!adding}
													onclick={() => {
														if (adding && !draft.ranks.includes(adding)) draft.ranks = [...draft.ranks, adding];
														adding = '';
													}}>Add</button>
											</span>
										</div>
									{/if}
								</div>
								<div class="col">
									<p class="hc-small">{rulesWords(draft, nameOf)}</p>
									{#if periods.length}
										<fieldset class="choice">
											<legend class="hc-eyebrow">When the time of day changes with someone here</legend>
											{#each ON_CHANGE as [value, words] (value)}
												<label class="hc-small"><input type="radio" name="on_change_{r.room}" {value} bind:group={draft.on_change} />{words}</label>
											{/each}
										</fieldset>
									{/if}
								</div>
							</div>
							<div class="grid-wrap">
								<table class="hc-data hc-table scenes" style:--cols={draft.ranks.length + 1}>
									<thead>
										<tr>
											<th>Time of day</th>
											{#each [...draft.ranks, null] as who (who ?? '')}<th>{who ? nameOf(who) : 'Empty'}</th>{/each}
										</tr>
									</thead>
									<tbody>
										{#each [null, ...periods.map((p) => p.id)] as period (period ?? '')}
											<tr>
												<th scope="row">
													{#if period}{@const pi = periods.findIndex((x) => x.id === period)}<span class="swatch inline" style:--tod={periodColor(periodName(period), pi)}></span>{/if}{period ? periodName(period) : 'Any time'}
												</th>
												{#each [...draft.ranks, null] as who (who ?? '')}
													{@const value = cellOf(draft, period, who)}
													{@const rotationOf = cellOf(draft, period, who, 'rotation')}
													<td data-who={who ? nameOf(who) : 'Empty'}>
														<select
															class="hc-select"
															aria-label="{period ? periodName(period) : 'Any time'}, {who ? nameOf(who) : 'empty'}"
															{value}
															onchange={(e) => setCell(period, who, e.currentTarget.value)}
														>
															{#if period}
																<option value="">As any time</option>
																<option value={KEEP}>Leave as is</option>
															{:else}
																<option value="">No scene</option>
															{/if}
															{#if value && value !== KEEP && !scenes.some((s) => s.id === value)}<option {value}>A scene that no longer exists</option>{/if}
															{#each scenes as s (s.id)}<option value={s.id}>{s.name}</option>{/each}
														</select>
														{#if rotations.length || rotationOf}
															<select
																class="hc-select also"
																aria-label="{period ? periodName(period) : 'Any time'}, {who ? nameOf(who) : 'empty'}, also play"
																value={rotationOf}
																onchange={(e) => setCell(period, who, e.currentTarget.value, 'rotation')}
															>
																{#if period}
																	<option value="">Also play: as any time</option>
																	<option value={KEEP}>Also play: nothing</option>
																{:else}
																	<option value="">Also play: nothing</option>
																{/if}
																{#if rotationOf && rotationOf !== KEEP && !rotations.some((x) => x.id === rotationOf)}<option value={rotationOf}>A rotation that no longer exists</option>{/if}
																{#each rotations as x (x.id)}<option value={x.id}>Also play {x.name}</option>{/each}
															</select>
														{/if}
													</td>
												{/each}
											</tr>
										{/each}
									</tbody>
								</table>
							</div>
							{#if !periods.length}
								<p class="hc-small">
									Add times of day to choose different scenes for mornings, evenings and nights.
									<button class="link" onclick={() => hc.ui.navigate(plugin.href())}>Times of day, on Overview</button>
								</p>
							{/if}
							{#if scenesError}<p class="hc-small bad">{scenesError}</p>{/if}
							{#if rotationsError}<p class="hc-small bad">{rotationsError}</p>{/if}
							<p class="hc-small">
								A rotation plays after the scene: music, a playlist, the TV’s next pick. To run an automation when someone arrives, trigger it on their room.
								<button class="link" onclick={() => hc.ui.navigate('/settings/automations/new')}>New automation</button>
							</p>
							<div class="acts">
								<button class="hc-btn go" disabled={busy === 'room'} onclick={saveRoom}>Save</button>
								<button class="hc-btn" onclick={() => ((editing = ''), (draft = null))}>Cancel</button>
							</div>
						</div>
					</div>
				{/if}
			{/each}
		</div>
	{/if}
</section>

<style>
	.room.open {
		border-color: var(--line-strong);
		box-shadow: inset 0 0 0 1px var(--line-strong);
	}
	.room.occupied {
		border-color: var(--state-on);
		background: var(--state-on-bg);
	}
	.room-top {
		justify-content: space-between;
		align-items: flex-start;
	}
	.room h3 {
		margin: 0;
		font-size: var(--text-row);
		line-height: 22px;
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	.scene {
		max-width: 60%;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.who {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		min-height: 30px;
		align-items: center;
	}
	.person-chip {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		padding: 2px var(--space-3) 2px 3px;
		border-radius: var(--r-pill);
		font-size: 13px;
		background: color-mix(in srgb, var(--who) 16%, var(--surface));
	}
	.person-chip.holder {
		font-weight: 600;
		box-shadow: inset 0 0 0 1px var(--who);
	}
	.inline {
		display: flex;
		gap: var(--space-2);
	}
	.inline .hc-select {
		flex: 1;
	}
	.check {
		display: flex;
		align-items: center;
		gap: var(--space-2);
	}
	.editor {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 16rem), 1fr));
		gap: var(--space-4) var(--space-8);
		/* Contained, the editor takes the panel's width; only the grid of
		   scenes scrolls when its columns don't fit. */
		contain: inline-size;
	}
	.editor .col {
		display: grid;
		gap: var(--space-2);
		align-content: start;
	}
	ol.ranks {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: var(--space-2);
		counter-reset: rank;
	}
	ol.ranks li {
		counter-increment: rank;
		display: grid;
		gap: var(--space-1);
		padding: var(--space-2) var(--space-3);
		border-radius: var(--r-m);
		border: 1px solid var(--line);
		background: var(--surface-2);
	}
	.rank-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2);
	}
	.rank-who {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		font-weight: 600;
		min-width: 0;
	}
	.rank-who::before {
		content: counter(rank);
		color: var(--ink-muted);
		font-variant-numeric: tabular-nums;
		min-width: 0.8rem;
	}
	.rank-tools {
		display: inline-flex;
		gap: 2px;
	}
	fieldset.choice {
		border: 0;
		margin: 0;
		padding: 0;
		display: grid;
		gap: var(--space-2);
	}
	fieldset.choice label {
		display: flex;
		align-items: flex-start;
		gap: var(--space-2);
	}
	fieldset.choice input {
		flex: none;
		margin-top: 3px;
	}
	fieldset.choice legend {
		margin-bottom: var(--space-2);
		padding: 0;
	}

	/*
		The scenes grid: one row per time of day, one column per person (and
		Empty). A house has more times of day than people ranked in a room, so
		it grows down, not across. Columns share the width and keep 10rem
		each; past that the grid scrolls, not the page.
	*/
	.grid-wrap {
		container-type: inline-size;
		overflow-x: auto;
		border: 1px solid var(--line);
		border-radius: var(--r-m);
	}
	.scenes {
		table-layout: fixed;
		min-width: calc(8rem + var(--cols, 2) * 10rem);
	}
	.scenes th[scope='row'],
	.scenes thead th:first-child {
		width: 8rem;
	}
	.scenes th[scope='row'] {
		text-align: left;
		overflow-wrap: anywhere;
	}
	.scenes select {
		width: 100%;
		min-width: 0;
		text-overflow: ellipsis;
	}
	.scenes select.also {
		margin-top: var(--space-1);
	}
	/* Narrow (a phone): each time of day is a block, its choices labeled. */
	@container (max-width: 34rem) {
		.scenes {
			min-width: 0;
		}
		.scenes thead {
			display: none;
		}
		.scenes,
		.scenes tbody,
		.scenes tr,
		.scenes th[scope='row'],
		.scenes td {
			display: block;
			width: auto;
		}
		.scenes tr {
			padding: var(--space-2) var(--space-3);
			border-top: 1px solid var(--card-line);
		}
		.scenes tr:first-child {
			border-top: 0;
		}
		.scenes th[scope='row'] {
			padding: 0 0 var(--space-1);
			border: 0;
		}
		.scenes td {
			display: grid;
			grid-template-columns: 7rem 1fr;
			align-items: center;
			gap: var(--space-2);
			padding: 3px 0;
			border: 0;
		}
		/* The rotation sits under the scene, beside the same name. */
		.scenes select.also {
			grid-column: 2;
			margin-top: 0;
		}
		.scenes td::before {
			content: attr(data-who);
			display: block;
			font-size: var(--text-small);
			font-weight: 500;
			color: var(--ink-muted);
			overflow: hidden;
			text-overflow: ellipsis;
			white-space: nowrap;
		}
	}
	@media (max-width: 640px) {
		.grid-wrap {
			max-width: calc(100vw - 4rem);
		}
	}
</style>
