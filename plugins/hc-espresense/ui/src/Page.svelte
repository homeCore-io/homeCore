<svelte:options customElement={{ tag: 'hc-espresense-page', props: { host: { type: 'Object' } } }} />

<!-- ESPresense's plugin page: where everyone is; each room's people, who has
     it, and the scenes that follow them; the times of day; the people
     tracked; the nodes, with enrolling and their settings; for admins, the
     logins nodes sign in to homeCore's broker with; and the Bluetooth
     devices seen nearby. -->
<script>
	import { untrack } from 'svelte';
	// The app's own time picker, in an app that has one (v0.1.113 on); else the browser's.
	const appPicker = typeof customElements !== 'undefined' && !!customElements.get('hc-time-input');
	import { DAYS, KEEP, STARTER_PERIODS, anyScene, atWords, cellOf, dayPlan, dayWords, initials, minuteTime, nearness, periodColor, personColor, periodId, periodsProblem, withCell, adopt, ago, bySection, calibrationFrom, calibrationNote, distance, failed, loginUser, move, nodeAfter, roomsMatching, rulesWords, sceneList, settingsChanges, settingsDraft, settingsDrift, setupOf, signalsFor, toSend, unrank, uptime, appliesNow, calibrationOk } from './lib/espresense.js';

	let { host: hc } = $props();
	// A time of day in the person's clock (6:30 PM or 18:30), in an app that says which.
	const timeText = (t) => (typeof hc?.units?.time === 'function' ? hc.units.time(t) : t);
	const me = $host();
	$effect(() => adopt(me, hc));

	const admin = $derived(!!(hc?.me.isAdmin));
	const canAct = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	let status = $state(null);
	let statusError = $state('');
	let now = $state(Date.now());
	// Reads can overlap (the poll, and one after each action): only the
	// newest one asked for is shown.
	let statusAsked = 0;
	// The poll waits for its last read: a plugin that answers slower than
	// the poll would otherwise have every answer, failures too, replaced by
	// a newer read before it is shown, and the page would freeze silently.
	let reading = false;
	async function readStatus() {
		const n = ++statusAsked;
		reading = true;
		const r = await hc.query('status').finally(() => {
			if (n === statusAsked) reading = false;
		});
		if (n !== statusAsked) return;
		statusError = failed(r);
		if (!statusError) status = r.data;
	}
	$effect(() => {
		if (!hc) return;
		void readStatus();
		const t = setInterval(() => {
			now = Date.now();
			if (!reading) void readStatus();
		}, 3000);
		return () => clearInterval(t);
	});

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

	// homeCore's modes, for a time of day that follows one.
	let modes = $state([]);
	let modesError = $state('');
	async function readModes() {
		try {
			const r = await hc.fetch('/devices');
			if (!r.ok) throw new Error(`HTTP ${r.status}`);
			const d = await r.json();
			modes = (Array.isArray(d) ? d : (d.devices ?? []))
				.filter((x) => x.device_id?.startsWith('core.mode_'))
				.map((x) => ({ id: x.device_id, name: x.name || x.device_id }))
				.sort((a, b) => a.name.localeCompare(b.name));
			modesError = '';
		} catch (e) {
			modesError = `homeCore’s modes couldn’t be read (${e?.message || 'it failed'}), so none can be chosen.`;
		}
	}
	$effect(() => {
		if (hc) void readModes();
	});
	const modeName = (id) => modes.find((m) => m.id === id)?.name ?? id;

	const periods = $derived(status?.periods ?? []);
	const periodName = (id) => periods.find((p) => p.id === id)?.name ?? id;
	// Today, Monday 0, and the minute of the day, for the timeline.
	const weekday = $derived((new Date(now).getDay() + 6) % 7);
	const nowMinute = $derived(new Date(now).getHours() * 60 + new Date(now).getMinutes());
	const hourText = (h) => timeText(minuteTime(h * 60)).replace(':00', '');
	// The times of day being edited, or null.
	let periodsDraft = $state(null);
	const periodsIssue = $derived(periodsDraft ? periodsProblem(periodsDraft) : '');
	function editPeriods(start) {
		periodsDraft = $state.snapshot(start ?? periods).map((p) => ({
			...p,
			mode: p.mode ?? '',
			starts: p.starts.map((st) => (st.at === 'sun' ? { ...st, before: Number(st.offset_min) < 0 } : st))
		}));
	}
	function addPeriod() {
		const taken = periodsDraft.map((p) => p.id);
		periodsDraft = [...periodsDraft, { id: periodId('New time', taken), name: '', starts: [{ days: [0, 1, 2, 3, 4, 5, 6], at: 'clock', time: '12:00' }], mode: '', fresh: true }];
	}
	function movePeriod(i, by) {
		const j = i + by;
		if (j < 0 || j >= periodsDraft.length) return;
		const out = [...periodsDraft];
		[out[i], out[j]] = [out[j], out[i]];
		periodsDraft = out;
	}
	function toggleDay(start, d) {
		start.days = start.days.includes(d) ? start.days.filter((x) => x !== d) : [...start.days, d].sort((a, b) => a - b);
	}
	function startKind(start, kind) {
		if (kind === 'clock') {
			start.at = 'clock';
			start.time = start.time ?? '12:00';
		} else {
			start.at = 'sun';
			start.event = start.event ?? 'sunset';
			start.offset_min = start.offset_min ?? 0;
			start.before = Number(start.offset_min) < 0;
		}
	}
	async function savePeriods() {
		const taken = [];
		const out = periodsDraft.map((p) => {
			// A new time's id comes from its name.
			const id = p.fresh ? periodId(p.name, [...taken, ...periodsDraft.filter((q) => !q.fresh).map((q) => q.id)]) : p.id;
			taken.push(id);
			return {
				id,
				name: p.name.trim(),
				starts: p.starts.map((st) =>
					st.at === 'clock' ? { days: st.days, at: 'clock', time: st.time } : { days: st.days, at: 'sun', event: st.event, offset_min: Math.round(Number(st.offset_min)) || 0 }
				),
				...(p.mode ? { mode: p.mode } : {})
			};
		});
		if (await act('periods', 'set_periods', { periods: out }, 'Times of day saved.')) {
			periodsDraft = null;
			void readModes();
		}
	}

	const ON_CHANGE = [
		['unless_changed', 'Change scenes, unless someone changed the room by hand'],
		['follow', 'Always change to the new time’s scene'],
		['on_arrival', 'Leave it; the new scenes apply when someone next comes in']
	];
	function setCell(period, who, value, kind = 'scene') {
		draft = withCell(draft, period, who, value, kind);
		if (value && value !== KEEP && !draft.follow) draft.follow = true;
	}

	const nodes = $derived(status?.nodes ?? []);
	const people = $derived(status?.people ?? []);
	const rooms = $derived(status?.rooms ?? []);
	const nearby = $derived(status?.nearby ?? []);
	// Seen nearby can run to dozens: the nearest few, unless asked for all.
	const NEARBY_SHOWN = 12;
	let allNearby = $state(false);
	const nameOf = (id) => people.find((p) => p.id === id)?.name ?? id;
	const roomName = (r) => rooms.find((x) => x.room === r)?.name ?? nodes.find((n) => n.room === r)?.name ?? r;
	const sceneName = (id) => scenes.find((s) => s.id === id)?.name ?? id;
	const online = $derived(nodes.filter((n) => n.online === true).length);
	const home = $derived(people.filter((p) => p.home).length);

	let busy = $state('');
	let said = $state('');
	let problem = $state('');
	async function act(what, id, params, done) {
		busy = what;
		problem = '';
		said = '';
		const r = await hc.action(id, params);
		busy = '';
		const e = failed(r);
		if (e) problem = e;
		else {
			if (done) {
				said = done;
				setTimeout(() => {
					if (said === done) said = '';
				}, 5000);
			}
			await readStatus();
		}
		return !e;
	}

	// Nodes asked to restart or update, by room, followed until they're back.
	let nodeWork = $state({});
	let nodeShown = $state({});
	async function nodeDo(n, kind) {
		const pending = { kind, at: Date.now(), uptime: n.uptime_s ?? null, offline: false };
		if (await act('node', 'node_command', { room: n.room, command: { action: kind } })) nodeWork = { ...nodeWork, [n.room]: pending };
	}
	$effect(() => {
		for (const [room, pending] of Object.entries(nodeWork)) {
			const node = nodes.find((x) => x.room === room);
			if (node?.online === false && !pending.offline) pending.offline = true;
			const after = nodeAfter(pending, node, now);
			const shown = untrack(() => nodeShown);
			nodeShown = { ...shown, [room]: { ...after, until: after.done ? now + 15_000 : null } };
			if (after.done) {
				const { [room]: _, ...rest } = untrack(() => nodeWork);
				nodeWork = rest;
			}
		}
	});
	const nodeNote = (room) => {
		const s = nodeShown[room];
		return s && (s.until == null || s.until > now) ? s : null;
	};

	// One room's editor at a time.
	let editing = $state('');
	let roomFilter = $state('');
	const shownRooms = $derived(roomsMatching(rooms, roomFilter, nameOf));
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

	// Renaming and calibrating a person.
	let renaming = $state('');
	let newName = $state('');
	let calibrating = $state('');
	let calValue = $state(-59);
	// The node the person is held beside: picked, or the strongest at first.
	let calRoom = $state('');
	// The nodes' order when the panel opened, kept: rows that swapped as
	// signals moved would put a different node under the finger.
	let calOrder = $state([]);
	const inCalOrder = (signals) =>
		[...signals].sort((a, b) => {
			const i = (s) => (calOrder.includes(s.room) ? calOrder.indexOf(s.room) : calOrder.length);
			return i(a) - i(b);
		});
	function calFrom(p, room) {
		calRoom = room;
		const c = calibrationFrom(p, room);
		if (c) calValue = c.rssi;
	}

	// Enrolling: on which node, and for whom.
	let enrollRoom = $state('');
	// The chosen node went offline: choose again, rather than send to it.
	$effect(() => {
		if (enrollRoom && enrollLeft <= 0 && !nodes.some((n) => n.room === enrollRoom && n.online)) enrollRoom = '';
	});
	let enrollName = $state('');
	let enrollStarted = $state(0);
	// The node pairing is open on, which the select may have moved off.
	let enrollingRoom = $state('');
	// The plugin says which device enrolled last; a new one ends the wait.
	// Compared with what it said before, not by clock: the browser's and
	// homeCore's clocks may differ.
	let enrollBefore = $state('');
	let enrolled = $state(null);
	const enrollLeft = $derived(enrollStarted ? Math.max(0, 120 - Math.round((now - enrollStarted) / 1000)) : 0);
	$effect(() => {
		if (enrollStarted && enrollLeft === 0) enrollStarted = 0;
	});
	$effect(() => {
		const last = status?.last_enrolled;
		if (enrollStarted && last && last.at !== enrollBefore) {
			enrolled = last;
			enrollStarted = 0;
		}
	});
	async function enroll() {
		const name = enrollName.trim();
		const before = status?.last_enrolled?.at ?? '';
		if (await act('enroll', 'node_command', { room: enrollRoom, command: { action: 'enroll', ...(name ? { name } : {}) } })) {
			enrollBefore = before;
			enrolled = null;
			enrollingRoom = enrollRoom;
			enrollStarted = Date.now();
		}
	}
	async function cancelEnroll() {
		if (await act('enroll', 'node_command', { room: enrollingRoom || enrollRoom, command: { action: 'cancel_enroll' } })) {
			enrollStarted = 0;
		}
	}

	// A node's own settings: everything on its Settings page (admins).
	let tuning = $state('');
	let nodeSet = $state(null);
	let nodeDraft = $state({});
	let nodeSetError = $state('');
	async function tune(n) {
		if (tuning === n.room) return closeTune();
		tuning = n.room;
		nodeSet = null;
		nodeSetError = '';
		const r = await hc.action('node_settings', { room: n.room });
		if (tuning !== n.room) return;
		const e = failed(r);
		if (e) nodeSetError = e;
		else {
			nodeSet = { fields: r.data.fields, settings: r.data.settings };
			nodeDraft = settingsDraft(r.data.fields, r.data.settings);
		}
	}
	function closeTune() {
		tuning = '';
		nodeSet = null;
		nodeSetError = '';
	}
	const nodeChanges = $derived(nodeSet ? settingsChanges(nodeSet.fields, nodeSet.settings, nodeDraft) : null);
	const nodeDrift = $derived(nodeSet ? settingsDrift(nodeSet.fields, nodeSet.settings) : {});
	// Live settings alone changed: they can be used at once without saving.
	const canUseNow = $derived(!!nodeChanges && !nodeChanges.errors.length && !nodeChanges.restarts && Object.keys(nodeChanges.live).length > 0);
	const canKeep = $derived(!!nodeChanges && !nodeChanges.errors.length && Object.keys(nodeChanges.board).length > 0);
	/** A field's value with its unit, as the drift note says it. */
	function withUnit(f, v) {
		return v == null ? 'its default' : f.unit ? `${v} ${f.unit}` : String(v);
	}
	// In use at once, over MQTT; the node doesn't save it, so a restart undoes it.
	async function useNow(n) {
		const ch = nodeChanges;
		if (!canUseNow || !ch) return;
		if (await act('tune', 'node_command', { room: n.room, command: ch.live })) {
			const words = `${n.name}: sent. It shows under the node once the node confirms it; Save and restart keeps it after a restart.`;
			said = words;
			setTimeout(() => {
				if (said === words) said = '';
			}, 8000);
			closeTune();
		}
	}
	// Saved on the node's own page (it restarts to take it), live ones sent
	// at once as well so they apply while it does.
	async function saveTune(n) {
		const ch = nodeChanges;
		if (!canKeep || !ch) return;
		if (Object.keys(ch.live).length && !(await act('tune', 'node_command', { room: n.room, command: ch.live }))) return;
		const pending = { kind: 'restart', at: Date.now(), uptime: n.uptime_s ?? null, offline: false };
		if (await act('tune', 'save_node_settings', { room: n.room, settings: ch.board }, `${n.name}: saved. It restarts to take them.`)) {
			nodeWork = { ...nodeWork, [n.room]: pending };
			closeTune();
		}
	}

	// Node logins (admins).
	let logins = $state([]);
	let loginsError = $state('');
	let brokerAsks = $state(null);
	async function readLogins() {
		if (!admin) return;
		try {
			const r = await hc.fetch('/mqtt/logins?profile=espresense');
			if (!r.ok) throw new Error(`HTTP ${r.status}`);
			const body = await r.json();
			logins = body.logins ?? [];
			brokerAsks = body.broker_asks ?? null;
			loginsError = '';
		} catch (e) {
			loginsError = `The node logins couldn’t be read (${e?.message || 'it failed'}).`;
		}
	}
	$effect(() => {
		if (hc && admin) void readLogins();
	});
	let newLoginRoom = $state('');
	let made = $state(null);
	// Which of the made login's values was just copied, for a moment.
	let copied = $state('');
	async function copy(what, text) {
		try {
			// The clipboard API needs https; homeCore is often plain http on
			// the home network, where only the older copy command works.
			if (navigator.clipboard && window.isSecureContext) await navigator.clipboard.writeText(text);
			else {
				const area = document.createElement('textarea');
				area.value = text;
				area.setAttribute('readonly', '');
				area.style.position = 'fixed';
				area.style.opacity = '0';
				document.body.appendChild(area);
				area.select();
				const ok = document.execCommand('copy');
				area.remove();
				if (!ok) throw new Error('refused');
			}
			copied = what;
			setTimeout(() => {
				if (copied === what) copied = '';
			}, 2000);
		} catch {
			problem = 'The browser wouldn’t copy it. Select the text and copy it instead.';
		}
	}
	async function makeLogin() {
		const user = loginUser(newLoginRoom);
		if (!user) return;
		problem = '';
		try {
			const r = await hc.fetch('/mqtt/logins', {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ profile: 'espresense', user, label: `ESPresense node, ${newLoginRoom.trim()}` })
			});
			const body = await r.json().catch(() => ({}));
			if (!r.ok) throw new Error(body.error || `HTTP ${r.status}`);
			made = body;
			newLoginRoom = '';
			await readLogins();
		} catch (e) {
			problem = `The login couldn’t be made: ${e?.message || 'it failed'}`;
		}
	}
	async function removeLogin(user) {
		const ok = await hc.ui.confirm({
			title: `Remove ${user}?`,
			body: 'A node signing in with it is turned away from then on.',
			go: 'Remove',
			danger: true
		});
		if (!ok) return;
		try {
			const r = await hc.fetch(`/mqtt/logins/${encodeURIComponent(user)}`, { method: 'DELETE' });
			if (!r.ok) problem = `It couldn’t be removed (HTTP ${r.status}).`;
		} catch (e) {
			problem = `It couldn’t be removed (${e?.message || 'homeCore didn’t answer'}).`;
		}
		await readLogins();
	}
	const brokerHost = $derived(typeof location !== 'undefined' ? location.hostname : '');
</script>

<div class="page">
	{#if statusError && !status}
		<p class="hc-card bad">The plugin didn’t answer: {statusError}</p>
	{:else if !status}
		<p class="hc-quiet">Asking the plugin…</p>
	{:else}
		{@const nowPeriod = periods.findIndex((p) => p.id === status.period)}
		{@const inUse = rooms.filter((r) => r.present.length).length}
		<header class="sum">
			<div class="stat">
				<span class="stat-label">Home</span>
				<span class="stat-value">{home}<small>/{people.length}</small></span>
				<span class="faces">
					{#each people.filter((p) => p.home) as p (p.id)}
						<span class="avatar xs" style:--who={personColor(p.id)} title={p.name}>{initials(p.name)}</span>
					{:else}
						<span class="hc-quiet small">{people.length ? 'Everyone’s away' : 'Nobody tracked yet'}</span>
					{/each}
				</span>
			</div>
			<div class="stat">
				<span class="stat-label">Rooms in use</span>
				<span class="stat-value">{inUse}<small>/{rooms.length}</small></span>
				<span class="hc-quiet small">{inUse ? rooms.filter((r) => r.present.length).map((r) => r.name).join(', ') : 'All empty'}</span>
			</div>
			<div class="stat" class:alert={nodes.length && online < nodes.length}>
				<span class="stat-label">Nodes online</span>
				<span class="stat-value">{online}<small>/{nodes.length}</small></span>
				<span class="hc-quiet small">
					{#if !nodes.length}No nodes yet{:else if online === nodes.length}<span class="pulse" aria-hidden="true"></span>All listening{:else}{nodes.length - online} not answering{/if}
				</span>
			</div>
			<div class="stat" style:--tod={nowPeriod >= 0 ? periodColor(periods[nowPeriod].name, nowPeriod) : 'var(--line)'}>
				<span class="stat-label">Time of day</span>
				<span class="stat-value tod">{nowPeriod >= 0 ? periods[nowPeriod].name : 'Any time'}</span>
				<span class="hc-quiet small">{periods.length ? `${periods.length} set up` : 'None set up'}</span>
			</div>
		</header>
		{#if !status.scenes_access}
			<p class="hc-tag warn">homeCore hasn’t given the plugin access to scenes yet</p>
		{/if}
		{#if statusError}<p class="bad">Last read failed: {statusError}</p>{/if}
		{#if problem || said}
			<!-- Kept in view: an action's answer, from a row far down the page. -->
			<div class="answer">
				{#if problem}<p class="bad" role="alert">{problem} <button class="hc-pill" onclick={() => (problem = '')}>Dismiss</button></p>{/if}
				{#if said}<p class="good" role="status">{said}</p>{/if}
			</div>
		{/if}

		<!-- Rooms -->
		<section>
			<div class="hc-row between">
				<div class="sec-head">
					<h2 class="hc-head">Rooms</h2>
					{#if rooms.length}<span class="count">{rooms.length}</span>{/if}
				</div>
				{#if rooms.length > 8 || roomFilter}
					<input class="filter" type="search" placeholder="Find a room or person" aria-label="Find a room or person" bind:value={roomFilter} />
				{/if}
			</div>
			{#if !rooms.length}
				<p class="hc-quiet">A room appears here when its node first signs in.</p>
			{:else if !shownRooms.length}
				<p class="hc-quiet">No room matches.</p>
			{:else}
				<div class="room-grid">
					{#each shownRooms as r (r.room)}
						{@const setup = setupOf(r)}
						{@const lit = setup.follow && r.present.length}
						<article class="room" class:occupied={r.present.length} class:open={editing === r.room}>
							<div class="room-top">
								<h3>{r.name}</h3>
								{#if setup.follow}
									<span class="chip" class:on={lit} title={r.last_scene ? `Last scene ${ago(r.last_scene_at, now)}` : 'Scenes follow the room’s people'}>
										<span class="bulb" aria-hidden="true"></span>{r.last_scene ? sceneName(r.last_scene) : 'Scenes on'}
									</span>
								{:else if hasScenes(setup)}
									<span class="chip warn">Chosen, but off</span>
								{:else}
									<span class="chip">Scenes off</span>
								{/if}
							</div>
							<div class="who">
								{#each r.present as p (p.id)}
									<span class="person-chip" class:holder={p.id === r.holder} style:--who={personColor(p.id)}>
										<span class="avatar xs">{initials(nameOf(p.id))}</span>{nameOf(p.id)}
									</span>
								{:else}
									<span class="hc-quiet">Empty</span>
								{/each}
							</div>
							<div class="room-notes">
								{#if r.holder}<div class="hc-quiet small">Follows {nameOf(r.holder)} since {ago(r.holder_since, now)}</div>{/if}
								{#if r.held}<div class="hc-quiet small">Changed by hand; kept until someone comes or goes</div>{/if}
								{#if r.scene_error}<div class="bad small">{r.scene_error}</div>{/if}
								{#if r.rotation_error}<div class="bad small">{r.rotation_error}</div>{/if}
								{#if roomSaved?.room === r.room && now - roomSaved.at < 8000}<div class="good small" role="status">Saved.</div>{/if}
							</div>
							{#if canAct}
								<button class="card-action" aria-expanded={editing === r.room} onclick={() => (editing === r.room ? ((editing = ''), (draft = null)) : edit(r))}>
									{editing === r.room ? 'Close' : 'People and scenes'}
								</button>
							{/if}
						</article>
						{#if editing === r.room && draft}
							<div class="hc-card panel">
								<h3 class="panel-head">{r.name}: people and scenes</h3>
								<div class="editor">
							<div class="col">
								<label class="hc-row">
									<input type="checkbox" bind:checked={draft.follow} />
									Scenes follow the room’s people
								</label>
								{#if hasScenes(draft) && !draft.follow}<p class="warn small">Scenes are chosen but don’t run while this is off.</p>{/if}
								<h3 class="hc-label">People, first has the room</h3>
								{#if !draft.ranks.length}<p class="hc-quiet">No one ranked: whoever comes in first has the room.</p>{/if}
								<ol class="ranks">
									{#each draft.ranks as id, i (id)}
										<li>
											<div class="hc-row between">
												<span class="rank-who" style:--who={personColor(id)}><span class="avatar xs">{initials(nameOf(id))}</span>{nameOf(id)}</span>
												<span class="rank-tools">
													<button class="icon" disabled={i === 0} onclick={() => (draft.ranks = move(draft.ranks, id, -1))} aria-label={`Move ${nameOf(id)} up`}>↑</button>
													<button class="icon" disabled={i === draft.ranks.length - 1} onclick={() => (draft.ranks = move(draft.ranks, id, 1))} aria-label={`Move ${nameOf(id)} down`}>↓</button>
													<button class="icon remove" aria-label={`Remove ${nameOf(id)}`} title="Remove" onclick={() => (draft = unrank(draft, id))}>✕</button>
												</span>
											</div>
											<label class="hc-row small">
												<input type="checkbox" checked={draft.overrides.includes(id)} onchange={() => toggleOverride(id)} />
												Takes the room from anyone ranked lower
											</label>
										</li>
									{/each}
								</ol>
								{#if unranked.length}
									<label class="hc-field">
										<span class="hc-label">Add a person</span>
										<span class="hc-row">
											<select bind:value={adding}>
												<option value="">Choose…</option>
												{#each unranked as p (p.id)}<option value={p.id}>{p.name}</option>{/each}
											</select>
											<button
												class="hc-pill"
												disabled={!adding}
												onclick={() => {
													if (adding && !draft.ranks.includes(adding)) draft.ranks = [...draft.ranks, adding];
													adding = '';
												}}>Add</button>
										</span>
									</label>
								{/if}
							</div>
							<div class="col">
								<p class="hc-quiet">{rulesWords(draft, nameOf)}</p>
								{#if periods.length}
									<fieldset class="choice">
										<legend class="hc-label">When the time of day changes with someone here</legend>
										{#each ON_CHANGE as [value, words] (value)}
											<label class="hc-row small"><input type="radio" name="on_change_{r.room}" {value} bind:group={draft.on_change} />{words}</label>
										{/each}
									</fieldset>
								{/if}
							</div>
						</div>
						<div class="grid-wrap">
							<table class="hc-table scenes" style:--cols={draft.ranks.length + 1}>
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
															class="also"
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
						{#if !periods.length}<p class="hc-quiet small">Add times of day below to choose different scenes for mornings, evenings and nights.</p>{/if}
						{#if scenesError}<p class="bad">{scenesError}</p>{/if}
						{#if rotationsError}<p class="bad">{rotationsError}</p>{/if}
						<p class="hc-quiet small">
							A rotation plays after the scene: music, a playlist, the TV’s next pick. To run an automation when someone arrives, trigger it on their room.
							<button class="link" onclick={() => hc.ui.navigate('/settings/automations/new')}>New automation</button>
						</p>
						<div class="hc-row">
							<button class="hc-pill go" disabled={busy === 'room'} onclick={saveRoom}>Save</button>
							<button class="hc-pill" onclick={() => ((editing = ''), (draft = null))}>Cancel</button>
						</div>
							</div>
						{/if}
					{/each}
				</div>
			{/if}
		</section>

		{#snippet sunIcon()}
			<svg class="sun" viewBox="0 0 16 16" aria-hidden="true"
				><circle cx="8" cy="8" r="3" /><path d="M8 1.5v1.8M8 12.7v1.8M1.5 8h1.8M12.7 8h1.8M3.4 3.4l1.3 1.3M11.3 11.3l1.3 1.3M3.4 12.6l1.3-1.3M11.3 4.7l1.3-1.3" /></svg
			>
		{/snippet}
		{#snippet timeline(list, live)}
			{@const plan = dayPlan(list, weekday, status?.sun)}
			{#if plan.length}
				<div
					class="tl"
					role="img"
					aria-label={`Today: ${plan.map((g) => `${list.find((p) => p.id === g.id)?.name || 'none'} from ${timeText(minuteTime(g.from))}`).join(', ')}`}
				>
					<div class="tl-bar">
						{#each plan as g (g.from)}
							{@const i = list.findIndex((p) => p.id === g.id)}
							{@const name = list[i]?.name || ''}
							<span
								class="tl-seg"
								class:none={i < 0}
								class:now={live && nowMinute >= g.from && nowMinute < g.to}
								style:left={`${(g.from / 1440) * 100}%`}
								style:width={`${((g.to - g.from) / 1440) * 100}%`}
								style:--tod={i < 0 ? 'transparent' : periodColor(name, i)}
								title={`${name || 'None'}: ${timeText(minuteTime(g.from))} to ${timeText(minuteTime(g.to))}`}
							>
								{#if g.to - g.from >= 100}<span class="tl-label">{name}</span>{/if}
							</span>
						{/each}
						{#if live}<span class="tl-now" style:left={`${(nowMinute / 1440) * 100}%`}></span>{/if}
					</div>
					<div class="tl-ticks" aria-hidden="true">
						{#each [0, 6, 12, 18, 24] as h (h)}<span style:left={`${(h / 24) * 100}%`}>{hourText(h)}</span>{/each}
					</div>
				</div>
			{/if}
		{/snippet}

		<!-- Times of day -->
		<section>
			<div class="hc-row between">
				<h2 class="hc-head">Times of day</h2>
				{#if canAct && !periodsDraft}
					<button class="hc-pill" onclick={() => editPeriods()}>{periods.length ? 'Change' : 'Set up'}</button>
				{/if}
			</div>
			{#if !periodsDraft}
				{#if !periods.length}
					<p class="hc-quiet">Rooms use the same scenes at any hour. Set up times of day (morning, evening, night) to give each its own scenes.</p>
				{:else}
					{@render timeline(periods, true)}
					<ul class="periods">
						{#each periods as p, i (p.id)}
							<li class:now={status.period === p.id} style:--tod={periodColor(p.name, i)}>
								<span class="swatch" aria-hidden="true"></span>
								<span class="tod-name">
									<strong>{p.name}</strong>
									{#if status.period === p.id}<span class="hc-tag good">Now</span>{/if}
								</span>
								<span class="tod-starts">
									{#each p.starts as st, k (k)}
										<span class="tod-start">
											<span class="hc-quiet">{dayWords(st.days)}</span>
											<span class="tod-at">{#if st.at === 'sun'}{@render sunIcon()}{/if}{atWords(st, timeText)}</span>
										</span>
									{/each}
									{#if p.mode}<span class="tod-start mode"><span class="hc-quiet">While</span> <span class="tod-at">{modeName(p.mode)}</span> <span class="hc-quiet">is on</span></span>{/if}
								</span>
							</li>
						{/each}
					</ul>
					{#if periods.some((p) => p.starts.some((st) => st.at === 'sun')) && !status.sun}
						<p class="warn small">Sunrise and sunset aren’t known yet (homeCore’s Day Mode tells them), so times that start by the sun wait.</p>
					{:else if status.sun}
						<p class="hc-quiet small">Today: sunrise {timeText(status.sun.rise)}, sunset {timeText(status.sun.set)}.</p>
					{/if}
				{/if}
			{:else}
				<div class="periods-edit">
					{#if !periodsDraft.length}
						<p class="hc-quiet">
							No times of day yet.
							<button class="hc-pill" onclick={() => editPeriods(STARTER_PERIODS)}>Start with Morning, Day, Evening and Night</button>
						</p>
					{/if}
					{#if periodsDraft.length}
						{@render timeline(periodsDraft, false)}
						<p class="hc-quiet small">
							Each time of day lasts until the next one starts, across midnight and the week. Starts can differ by day: a later morning at
							weekends, say. A time that follows a mode takes over while the mode is on, whatever the clock says; the first in the list wins if
							several are on.
						</p>
					{/if}
					{#each periodsDraft as p, i (i)}
						{@const label = p.name || 'this time of day'}
						<div class="hc-card period" style:--tod={periodColor(p.name, i)}>
							<div class="period-head">
								<span class="swatch" aria-hidden="true"></span>
								<input class="period-name" type="text" maxlength="40" bind:value={p.name} placeholder="Name, like Morning" aria-label="Name" />
								<span class="period-tools">
									<button class="icon" disabled={i === 0} onclick={() => movePeriod(i, -1)} aria-label={`Move ${label} up`} title="Move up">↑</button>
									<button class="icon" disabled={i === periodsDraft.length - 1} onclick={() => movePeriod(i, 1)} aria-label={`Move ${label} down`} title="Move down">↓</button>
									<button class="icon remove" aria-label={`Remove ${label}`} title="Remove" onclick={() => (periodsDraft = periodsDraft.filter((_, j) => j !== i))}>✕</button>
								</span>
							</div>
							<div class="starts">
								<span class="hc-label">Starts</span>
								{#each p.starts as st, k (k)}
									<div class="start">
										<span class="days" role="group" aria-label={`Days: ${dayWords(st.days) || 'none'}`}>
											{#each DAYS as d, n (d)}
												<button class="day" class:on={st.days.includes(n)} aria-pressed={st.days.includes(n)} aria-label={d} onclick={() => toggleDay(st, n)}>{d.slice(0, 2)}</button>
											{/each}
										</span>
										<span class="seg" role="group" aria-label="Starts by">
											<button class:on={st.at === 'clock'} aria-pressed={st.at === 'clock'} onclick={() => startKind(st, 'clock')}>At a time</button>
											<button class:on={st.at === 'sun'} aria-pressed={st.at === 'sun'} onclick={() => startKind(st, 'sun')}>{@render sunIcon()}By the sun</button>
										</span>
										<span class="when">
											{#if st.at === 'clock'}
												{#if appPicker}
													<hc-time-input value={st.time} label="Time" step="5" onchange={(e) => (st.time = e.currentTarget.value)}></hc-time-input>
												{:else}
													<input type="time" aria-label="Time" bind:value={st.time} />
												{/if}
											{:else}
												<input
													class="mins"
													type="number"
													min="0"
													max="240"
													step="5"
													aria-label="Minutes"
													value={Math.abs(Number(st.offset_min) || 0)}
													oninput={(e) => (st.offset_min = (st.before ? -1 : 1) * Math.abs(Number(e.currentTarget.value) || 0))}
												/>
												<select
													aria-label="Before or after"
													value={st.before ? 'before' : 'after'}
													onchange={(e) => {
														st.before = e.currentTarget.value === 'before';
														st.offset_min = (st.before ? -1 : 1) * Math.abs(Number(st.offset_min) || 0);
													}}
												>
													<option value="before">min before</option>
													<option value="after">min after</option>
												</select>
												<select aria-label="Sun" bind:value={st.event}>
													<option value="sunrise">sunrise</option>
													<option value="sunset">sunset</option>
												</select>
											{/if}
										</span>
										<button class="icon remove" aria-label={`Remove this start of ${label}`} title="Remove this start" onclick={() => (p.starts = p.starts.filter((_, j) => j !== k))}>✕</button>
									</div>
								{/each}
							</div>
							<div class="period-mode">
								<button class="add" onclick={() => (p.starts = [...p.starts, { days: [5, 6], at: 'clock', time: '08:00' }])}>+ Add a start</button>
								<label class="mode-pick">
									<span class="hc-quiet small">Or while a mode is on</span>
									<select bind:value={p.mode}>
										<option value="">No mode</option>
										{#if p.mode && !modes.some((m) => m.id === p.mode)}<option value={p.mode}>{p.mode}</option>{/if}
										{#each modes as m (m.id)}<option value={m.id}>{m.name}</option>{/each}
									</select>
								</label>
								{#if modesError}<span class="bad small">{modesError}</span>{/if}
							</div>
						</div>
					{/each}
					<button class="add big" onclick={addPeriod}>+ Add a time of day</button>
					{#if periodsIssue}<p class="warn small">{periodsIssue}</p>{/if}
					<div class="hc-row end">
						<button class="hc-pill" onclick={() => (periodsDraft = null)}>Cancel</button>
						<button class="hc-pill go" disabled={busy === 'periods' || !!periodsIssue} onclick={savePeriods}>Save</button>
					</div>
				</div>
			{/if}
		</section>

		<!-- People -->
		<section>
			<div class="sec-head">
				<h2 class="hc-head">People and things tracked</h2>
				{#if people.length}<span class="count">{people.length}</span>{/if}
			</div>
			{#if !people.length}
				<p class="hc-quiet">Enroll a phone or watch below, or track something from Seen nearby.</p>
			{:else}
				<div class="people-grid">
					{#each people as p (p.id)}
						{@const near = nearness(p.distance_m)}
						<article class="person" class:away={!p.home} style:--who={personColor(p.id)}>
							<div class="person-top">
								<span class="avatar">{initials(p.name)}</span>
								<div class="person-name">
									{#if renaming === p.id}
										<input
											bind:value={newName}
											aria-label={`New name for ${p.name}`}
											onkeydown={async (e) => {
												if (e.key === 'Escape') renaming = '';
												if (e.key === 'Enter' && busy !== 'rename' && (await act('rename', 'rename', { id: p.id, name: newName }))) renaming = '';
											}}
										/>
										<button class="hc-pill go" disabled={busy === 'rename'} onclick={async () => { if (await act('rename', 'rename', { id: p.id, name: newName })) renaming = ''; }}>Save</button>
										<button class="hc-pill" onclick={() => (renaming = '')}>Cancel</button>
										{:else}
											<strong>{p.name}</strong>
											<span class="hc-quiet small">{p.kind}</span>
										{/if}
								</div>
							</div>
							<div class="where">
								<span class="where-room">{p.room ? roomName(p.room) : p.home ? 'Home, no room' : 'Away'}</span>
								<span class="hc-quiet small">heard {ago(p.last_seen, now)}</span>
							</div>
							{#if p.distance_m != null}
								<div class="meter" title="Distance to the nearest node">
									<span class="meter-bar"><span style:width={`${Math.round(near * 100)}%`}></span></span>
									<span class="meter-value">{distance(p.distance_m)}</span>
								</div>
							{/if}
							{#if calibrationNote(p.rssi_at_1m)}<span class="warn small">{calibrationNote(p.rssi_at_1m)}</span>{/if}
							<div class="card-actions">
									{#if canAct}
										<button class="hc-pill" onclick={() => ((renaming = p.id), (newName = p.name))}>Rename</button>
										<button
											class="hc-pill"
											onclick={() => {
												calibrating = p.id;
												calOrder = signalsFor(p, nodes).map((s) => s.room);
												const near = calibrationFrom(p);
												calRoom = near?.room ?? '';
												calValue = near?.rssi ?? p.rssi_at_1m ?? -59;
											}}>Calibrate</button>
										<button
											class="hc-pill danger"
											onclick={async () => {
												if (await hc.ui.confirm({ title: `Stop tracking ${p.name}?`, body: 'Their device goes from homeCore, and they leave every room’s ranking.', go: 'Stop tracking', danger: true }))
													await act('untrack', 'untrack', { id: p.id });
											}}>Stop tracking</button>
									{/if}
							</div>
						</article>
						{#if calibrating === p.id}
							{@const signals = inCalOrder(signalsFor(p, nodes))}
							{@const cal = calRoom ? calibrationFrom(p, calRoom) : null}
							<div class="hc-card panel calib">
								<h3 class="panel-head">Calibrate {p.name}</h3>
											<p>
												Hold {p.name} 1 m (about 3 ft) from a node, in the open, for half a minute, and choose that node below.
												Its signal there is saved with every node, so its distance reads true. Signals change by a few dBm from
												one reading to the next; these refresh every few seconds.
											</p>
											<table class="hc-table">
												<thead><tr><th>1 m from</th><th>Node</th><th>Signal</th><th>Distance now</th><th>Heard</th></tr></thead>
												<tbody>
													{#each signals as s (s.room)}
														<tr class:dim={s.rssi == null}>
															<td>
																<input
																	type="radio"
																	name="cal-node"
																	aria-label={`1 m from ${s.name}`}
																	checked={calRoom === s.room}
																	disabled={s.rssi == null}
																	onchange={() => calFrom(p, s.room)}
																/>
															</td>
															<td>{s.name}{s.online === false ? ' (offline)' : ''}</td>
															<td class="hc-num">{s.rssi != null ? `${s.rssi} dBm` : 'Doesn’t hear it'}</td>
															<td class="hc-num">{s.distance != null ? distance(s.distance) : ''}</td>
															<td>{s.at ? ago(s.at, now) : ''}</td>
														</tr>
													{/each}
												</tbody>
											</table>
											<p class="hc-quiet">
												{cal ? `1 m from ${roomName(cal.room)}: ${cal.rssi} dBm now.` : 'Choose the node it is held 1 m from.'}
												{p.rssi_at_1m != null ? ` Saved: ${p.rssi_at_1m} dBm.` : ''}
											</p>
											<div class="hc-row">
												<label class="hc-field"><span class="hc-label">Signal at 1 m (dBm)</span><input type="number" min="-100" max="0" bind:value={calValue} /></label>
												{#if cal}<button class="hc-pill" onclick={() => calFrom(p, calRoom)}>Use {roomName(cal.room)} now</button>{/if}
												<button class="hc-pill go" disabled={busy === 'cal' || !calibrationOk(calValue)} onclick={async () => { if (calibrationOk(calValue) && (await act('cal', 'calibrate', { id: p.id, rssi_at_1m: calValue }, `${p.name} calibrated.`))) calibrating = ''; }}>Save</button>
												<button class="hc-pill" onclick={() => (calibrating = '')}>Cancel</button>
											</div>
											{#if !calibrationOk(calValue)}<p class="warn small">Give the signal at 1 m, from -100 to -10 dBm.</p>
											{:else if calibrationNote(calValue)}<p class="warn small">{calibrationNote(calValue)}</p>{/if}
										</div>
						{/if}
					{/each}
				</div>
			{/if}
		</section>

		<!-- Enroll -->
		{#if canAct && nodes.length}
			<section>
				<h2 class="hc-head">Enroll a phone or watch</h2>
				<div class="hc-card howto">
				<p class="hc-quiet">An iPhone or Apple Watch hides its address; enrolling lets the nodes know it.</p>
				<ol class="steps">
					<li><strong>Choose the node</strong> nearest the phone or watch, and name it.</li>
					<li><strong>Start enrolling.</strong> For two minutes the node offers to pair as a heart rate monitor.</li>
					<li><strong>Pair on the phone:</strong> open Bluetooth near that node and pair with it.</li>
				</ol>
				<div class="hc-row wrap">
					<label class="hc-field">
						<span class="hc-label">Node</span>
						<select bind:value={enrollRoom} disabled={enrollLeft > 0}>
							<option value="">Choose…</option>
							{#each nodes.filter((n) => n.online) as n (n.room)}<option value={n.room}>{n.name}</option>{/each}
						</select>
					</label>
					<label class="hc-field"><span class="hc-label">Name it</span><input bind:value={enrollName} placeholder="Alex’s phone" /></label>
					{#if enrollLeft > 0}
						<span class="hc-tag warn">Pairing open, {enrollLeft} s left</span>
						<button class="hc-pill" onclick={cancelEnroll}>Stop</button>
					{:else}
						{#if enrolled && enrolled.known}
							<span class="hc-tag warn">Same key as before for {enrolled.name || enrolled.id}</span>
						{:else if enrolled}<span class="hc-tag good">Enrolled {enrolled.name || enrolled.id}</span>{/if}
						<button class="hc-pill go" disabled={!enrollRoom || busy === 'enroll'} onclick={enroll}>Start enrolling</button>
					{/if}
				</div>
				{#if enrolled?.known && !enrollLeft}
					<p class="hc-quiet">
						The device that paired gave the key the nodes already had. If it was this phone or watch, nothing changed and
						it is still enrolled. If it didn’t show the node as connected, another Apple device paired instead: forget the
						node in its Bluetooth settings and enroll again.
					</p>
				{/if}
				<p class="hc-quiet small">Android phones are tracked by the beacon the homeCore or Home Assistant companion app sends: find it in Seen nearby.</p>
				</div>
			</section>
		{/if}

		<!-- Nodes -->
		<section>
			<div class="sec-head">
				<h2 class="hc-head">Nodes</h2>
				{#if nodes.length}<span class="count">{nodes.length}</span>{/if}
			</div>
			{#if !nodes.length}
				<p class="hc-quiet">No node has signed in yet. Set one up below.</p>
			{:else}
				<div class="node-grid">
					{#each nodes as n (n.room)}
						<article class="node" class:off={n.online === false}>
							<div class="node-top">
								<span class="hc-dot {n.online === true ? 'good live' : n.online === false ? 'bad' : ''}" aria-hidden="true"></span>
								<div class="node-name">
									<strong>{n.name}</strong>
									<span class="hc-quiet small">{n.online === true ? `Up ${uptime(n.uptime_s)}` : n.online === false ? 'Offline' : 'Not said'}</span>
								</div>
								{#if n.firmware}<span class="chip">{n.firmware}</span>{/if}
							</div>
							<dl class="node-stats">
								<div><dt>Hears</dt><dd>{n.devices_heard ?? 0}</dd></div>
								<div><dt>Reach</dt><dd>{n.settings?.max_distance_m != null ? distance(n.settings.max_distance_m) : 'Any'}</dd></div>
								<div><dt>Here</dt><dd>{rooms.find((r) => r.room === n.room)?.present.length ?? 0}</dd></div>
							</dl>
							<div class="room-notes">
									{#if nodeNote(n.room)}<div class="small {nodeNote(n.room).tone}" role="status">{nodeNote(n.room).text}</div>{/if}
									{#if n.update_error}<div class="bad small">{n.update_error}</div>{/if}
									{#if n.unconfirmed?.length}<div class="warn small">Hasn’t confirmed {n.unconfirmed.join(', ')}: it may have hung. Power cycle it, then send again.</div>{/if}
									{#if n.configs_error}<div class="bad small">Couldn’t check its pairings: {n.configs_error}</div>
									{:else if n.missing_configs?.length}<div class="warn small">Doesn’t recognise {n.missing_configs.join(', ')}: it is missing their pairing</div>{/if}
							</div>
							<div class="card-actions">
									{#if canAct && n.online}
										{#if admin}<button class="hc-pill" aria-expanded={tuning === n.room} onclick={() => tune(n)}>{tuning === n.room ? 'Close' : 'Settings'}</button>{/if}
										<button class="hc-pill" disabled={busy === 'node' || !!nodeWork[n.room]} aria-label={`Restart ${n.name}`} onclick={() => nodeDo(n, 'restart')}>Restart</button>
										<button class="hc-pill" disabled={busy === 'node' || !!nodeWork[n.room]} aria-label={`Update ${n.name}`} onclick={() => nodeDo(n, 'update')}>Update</button>
									{:else if admin && n.online !== true && !nodeWork[n.room]}
										<button
											class="hc-pill danger"
											onclick={async () => {
												if (await hc.ui.confirm({ title: `Forget ${n.name}?`, body: 'Its node and room devices go from homeCore. If it comes back it is added again.', go: 'Forget', danger: true }))
													await act('forget', 'forget_node', { room: n.room });
											}}>Forget</button>
									{/if}
							</div>
						</article>
						{#if tuning === n.room}
							<div class="hc-card panel">
								<h3 class="panel-head">{n.name}: settings</h3>
										{#if nodeSetError}
											<p class="bad">{nodeSetError}</p>
										{:else if !nodeSet}
											<p class="hc-quiet">Asking {n.name} for its settings…</p>
										{:else}
											<div class="nodeset">
												{#each bySection(nodeSet.fields) as [section, fields] (section)}
													<details open={section === 'Filtering' || section === 'Calibration'}>
														<summary>{section}</summary>
														<div class="fields">
															{#each fields as f (f.key)}
																{@const def = nodeSet.settings.defaults?.[f.key]}
																<label class="hc-field" class:wide={f.kind === 'words'}>
																	<span class="hc-label">{f.label}{f.unit ? ` (${f.unit})` : ''}</span>
																	{#if f.kind === 'words'}
																		<input type="text" spellcheck="false" bind:value={nodeDraft[f.key]} placeholder="None" />
																	{:else}
																		<input type="number" step={f.kind === 'int' ? 1 : 0.1} min={f.min} max={f.max} bind:value={nodeDraft[f.key]} placeholder={def != null ? `${def} (default)` : 'Default'} />
																	{/if}
																	<span class="hc-quiet small">{f.help}{f.live ? ' Can be used at once.' : ''}</span>
																	{#if nodeDrift[f.key]}
																		<span class="warn small">
																			In use {withUnit(f, nodeDrift[f.key].inUse)}; the node has {withUnit(f, nodeDrift[f.key].saved)} saved and goes back to it when it restarts. Save and restart to keep {withUnit(f, nodeDrift[f.key].inUse)}.
																		</span>
																	{/if}
																</label>
															{/each}
														</div>
													</details>
												{/each}
												<p class="hc-quiet small">
													Leave a field empty for the node’s default. Wi-Fi, the broker login and the room’s name are on
													{#if n.ip}<a href="http://{n.ip}/" target="_blank" rel="noopener noreferrer">the node’s own page</a>{:else}the node’s own page{/if}.
												</p>
												<div class="hc-row">
													{#if canUseNow}
														<button class="hc-pill go" disabled={busy === 'tune'} onclick={() => useNow(n)}>Use now</button>
													{/if}
													<button class="hc-pill" class:go={!canUseNow} disabled={busy === 'tune' || !canKeep} onclick={() => saveTune(n)}>Save and restart</button>
													<button class="hc-pill" onclick={closeTune}>Cancel</button>
													{#each nodeChanges?.errors ?? [] as e (e)}<span class="bad small">{e}</span>{/each}
													{#if canUseNow}
														<span class="hc-quiet small">Use now changes it at once, until the node restarts. Save and restart keeps it; the node misses about 15 seconds.</span>
													{:else if canKeep}
														<span class="hc-quiet small">The node restarts to take these, and misses about 15 seconds.</span>
													{/if}
												</div>
											</div>
										{/if}
							</div>
						{/if}
					{/each}
				</div>
			{/if}
		</section>

		<!-- Node logins -->
		{#if admin}
			<section>
				<h2 class="hc-head">Set up a node</h2>
				<div class="hc-card howto">
				<ol class="steps">
					<li><strong>Flash ESPresense</strong> onto an ESP32 from espresense.com, join it to your Wi-Fi, and open its page.</li>
					<li><strong>Make a login</strong> below for the room it is in. Each node gets its own.</li>
					<li>
						<strong>On the node’s page,</strong> under MQTT give server <code>{brokerHost}</code>, port <code>{status?.broker_port ?? 1883}</code>
						and the login; under Room, the room. There is no topic to set, as ESPresense always uses its own. Turn off Home Assistant
						discovery: homeCore doesn’t read it.
					</li>
				</ol>
				{#if brokerAsks === false}
					<p class="warn">homeCore’s broker doesn’t ask for logins yet, so a node signs in without one.</p>
				{/if}
				{#if loginsError}<p class="bad">{loginsError}</p>{/if}
				{#if made}
					<div class="hc-card made" role="status">
						<p>Login made. Enter these under MQTT on the node’s page. <strong>The password is shown only this once.</strong></p>
						<dl class="creds">
							{#each [['server', 'Server', brokerHost], ['port', 'Port', String(status?.broker_port ?? 1883)], ['user', 'Username', made.user], ['password', 'Password', made.password]] as [key, label, value] (key)}
								<dt>{label}</dt>
								<dd>
									<code class="value">{value}</code>
									<button class="hc-pill" aria-label="Copy the {label.toLowerCase()}" onclick={() => copy(key, value)}>{copied === key ? 'Copied' : 'Copy'}</button>
								</dd>
							{/each}
						</dl>
						<p class="hc-quiet small">These are the server and port this page and the plugin use. A node on another network may need different ones.</p>
						<div class="hc-row"><button class="hc-pill" onclick={() => (made = null)}>Done, I’ve entered it</button></div>
					</div>
				{/if}
				<div class="hc-row wrap">
					<label class="hc-field"><span class="hc-label">Room the node is in</span><input bind:value={newLoginRoom} placeholder="Office" /></label>
					<button class="hc-pill go" disabled={!loginUser(newLoginRoom)} onclick={makeLogin}>Make a login</button>
					{#if loginUser(newLoginRoom)}<span class="hc-quiet small">{loginUser(newLoginRoom)}</span>{/if}
				</div>
				</div>
				{#if logins.length}
					<ul class="rows">
						{#each logins as l (l.user)}
							<li>
								<span class="key-icon" aria-hidden="true">
									<svg viewBox="0 0 16 16"><circle cx="5" cy="8" r="3" /><path d="M8 8h6M12 8v2.5M14 8v2" /></svg>
								</span>
								<span class="row-main"><code>{l.user}</code><span class="hc-quiet small">{l.label}</span></span>
								<span class="hc-quiet small row-when">{l.last_login ? `Signed in ${ago(l.last_login, now)}` : 'Not since homeCore started'}</span>
								<button class="hc-pill danger" aria-label={`Remove ${l.user}`} onclick={() => removeLogin(l.user)}>Remove</button>
							</li>
						{/each}
					</ul>
				{/if}
			</section>
		{/if}

		<!-- Seen nearby -->
		<section>
			<div class="sec-head">
				<h2 class="hc-head">Seen nearby</h2>
				{#if nearby.length}<span class="count">{nearby.length}</span>{/if}
			</div>
			{#if !nearby.length}
				<p class="hc-quiet">Nothing untracked heard in the last ten minutes.</p>
			{:else}
				<p class="hc-quiet small">Bluetooth devices the nodes hear that aren’t tracked, nearest first. Track one to give it a room.</p>
				<ul class="rows nearby">
					{#each allNearby ? nearby : nearby.slice(0, NEARBY_SHOWN) as d (d.id)}
						<li>
							<span class="row-main">
								<span>{d.name ?? d.kind}</span>
								<code class="hc-quiet small">{d.id}</code>
							</span>
							<span class="row-room">{roomName(d.room)}</span>
							<span class="meter small-meter" title="Distance to the nearest node">
								<span class="meter-bar"><span style:width={`${Math.round(nearness(d.distance_m) * 100)}%`}></span></span>
								<span class="meter-value">{distance(d.distance_m)}</span>
							</span>
							<span class="hc-quiet small row-when">{ago(d.last_seen, now)}</span>
							{#if canAct}<button class="hc-pill" aria-label={`Track ${d.name ?? d.id}`} disabled={busy === 'track'} onclick={() => act('track', 'track', { id: d.id }, `Tracked ${d.name ?? d.id}.`)}>Track</button>{/if}
						</li>
					{/each}
				</ul>
				{#if nearby.length > NEARBY_SHOWN}
					<button class="add big" onclick={() => (allNearby = !allNearby)}>{allNearby ? 'Show fewer' : `Show all ${nearby.length}`}</button>
				{/if}
			{/if}
		</section>
	{/if}
</div>

<style>
	.page {
		display: grid;
		gap: 1.25rem;
	}
	.answer {
		position: sticky;
		top: 0;
		z-index: 2;
		background: var(--bg, Canvas);
		padding: 0.25rem 0;
	}
	section {
		display: grid;
		gap: 0.5rem;
	}
	.between {
		justify-content: space-between;
	}
	.wrap {
		flex-wrap: wrap;
		align-items: end;
		gap: 0.5rem;
	}
	.filter {
		max-width: 16rem;
	}
	.editor {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(16rem, 1fr));
		gap: 1rem 2rem;
		padding: 0.25rem 0;
	}
	.editor .col {
		display: grid;
		gap: 0.5rem;
		align-content: start;
	}
	.editor p {
		margin: 0;
	}
	.nodeset {
		display: grid;
		gap: 0.6rem;
	}
	.nodeset details summary {
		cursor: pointer;
		font-weight: 600;
		padding: 0.2rem 0;
	}
	.nodeset p {
		margin: 0;
	}
	.fields {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(14rem, 1fr));
		gap: 0.75rem 1.25rem;
		padding: 0.4rem 0 0.6rem;
	}
	.fields .wide {
		grid-column: 1 / -1;
	}
	.editor ol {
		margin: 0;
		padding-left: 1.2rem;
		display: grid;
		gap: 0.6rem;
	}
	.small {
		font-size: 0.85em;
	}
	/*
		The editor sits in a cell of the rooms table, and a cell grows to its
		content: wide scene names stretched the table, and the page, past the
		window. Contained, the editor and the grid take the table's width
		instead, and only the grid scrolls when its columns don't fit.
	*/
	.editor {
		contain: inline-size;
	}
	.grid-wrap {
		container-type: inline-size;
		overflow-x: auto;
		margin: 0.75rem 0 0.5rem;
	}
	/*
		One row per time of day, one column per person (and Empty): a house
		has more times of day than people ranked in a room, so the grid
		grows down, not across. Columns share the width and keep 10rem each;
		past that the grid scrolls, not the page.
	*/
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
		margin-top: 0.25rem;
		font-size: 0.9em;
	}
	.link {
		border: none;
		background: none;
		padding: 0;
		color: var(--accent);
		font: inherit;
		cursor: pointer;
	}
	/* Narrow (a phone): each time of day is a block, its choices labelled. */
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
			padding: 0.5rem 0;
		}
		.scenes th[scope='row'] {
			padding: 0 0 0.25rem;
			border: 0;
		}
		.scenes td {
			display: grid;
			grid-template-columns: 7rem 1fr;
			align-items: center;
			gap: 0.5rem;
			padding: 0.2rem 0;
			border: 0;
		}
		/* The rotation sits under the scene, beside the same name. */
		.scenes select.also {
			grid-column: 2;
			margin-top: 0;
		}
		.scenes td::before {
			content: attr(data-who);
			font-size: 0.85em;
			opacity: 0.7;
			overflow: hidden;
			text-overflow: ellipsis;
			white-space: nowrap;
		}
	}
	fieldset.choice {
		border: 0;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 0.45rem;
	}
	fieldset.choice label {
		display: flex;
		flex-wrap: nowrap;
		align-items: flex-start;
		gap: 0.5rem;
	}
	fieldset.choice input {
		flex: none;
		margin-top: 0.2rem;
	}
	fieldset.choice legend {
		margin-bottom: 0.4rem;
	}
	ol.ranks {
		list-style: none;
		padding: 0;
		counter-reset: rank;
	}
	ol.ranks li {
		counter-increment: rank;
		display: grid;
		gap: 0.3rem;
		padding: 0.5rem 0.6rem;
		border-radius: 10px;
		background: color-mix(in srgb, var(--ink) 4%, transparent);
	}
	.rank-who {
		display: inline-flex;
		align-items: center;
		gap: 0.5rem;
		font-weight: 600;
	}
	.rank-who::before {
		content: counter(rank);
		color: var(--ink-muted);
		font-variant-numeric: tabular-nums;
		min-width: 0.8rem;
	}
	.rank-who .avatar.xs {
		background: var(--who);
	}
	.rank-tools {
		display: inline-flex;
		gap: 0.15rem;
	}
	.swatch.inline {
		display: inline-block;
		margin-right: 0.45rem;
		vertical-align: 0.05rem;
	}
	/* Times of day: a timeline of today, then each with its starts. */
	.tl {
		margin: 0.25rem 0 1rem;
	}
	.tl-bar {
		position: relative;
		height: 2.1rem;
		border-radius: 10px;
		overflow: hidden;
		background: color-mix(in srgb, var(--ink) 6%, transparent);
		border: 1px solid var(--line);
	}
	.tl-seg {
		position: absolute;
		top: 0;
		bottom: 0;
		display: flex;
		align-items: center;
		padding: 0 0.5rem;
		overflow: hidden;
		background: color-mix(in srgb, var(--tod) 78%, var(--surface));
		border-right: 1px solid color-mix(in srgb, var(--surface) 70%, transparent);
	}
	.tl-seg.none {
		background: transparent;
	}
	.tl-label {
		font-size: 0.78rem;
		font-weight: 600;
		color: #15171c;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.tl-now {
		position: absolute;
		top: 0;
		bottom: 0;
		width: 2px;
		margin-left: -1px;
		background: #15171c;
	}
	.tl-now::before {
		content: '';
		position: absolute;
		top: -1px;
		left: -3px;
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: #15171c;
	}
	.tl-ticks {
		position: relative;
		height: 1.1rem;
		margin-top: 0.25rem;
		font-size: 0.72rem;
		color: var(--ink-muted);
	}
	.tl-ticks span {
		position: absolute;
		transform: translateX(-50%);
		white-space: nowrap;
	}
	.tl-ticks span:first-child {
		transform: none;
	}
	.tl-ticks span:last-child {
		transform: translateX(-100%);
	}
	.swatch {
		flex: none;
		width: 0.7rem;
		height: 0.7rem;
		border-radius: 50%;
		background: var(--tod);
	}
	ul.periods {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		border-top: 1px solid var(--line);
	}
	ul.periods li {
		display: grid;
		grid-template-columns: auto minmax(8rem, 12rem) 1fr;
		gap: 0.75rem;
		align-items: center;
		padding: 0.6rem 0.5rem;
		border-bottom: 1px solid var(--line);
	}
	ul.periods li.now {
		background: color-mix(in srgb, var(--tod) 10%, transparent);
	}
	.tod-name {
		display: flex;
		gap: 0.5rem;
		align-items: center;
	}
	.tod-starts {
		display: flex;
		flex-wrap: wrap;
		gap: 0.4rem;
	}
	.tod-start {
		display: inline-flex;
		gap: 0.4rem;
		align-items: center;
		padding: 0.2rem 0.6rem;
		border-radius: 999px;
		border: 1px solid var(--line);
		font-size: 0.85rem;
		white-space: nowrap;
	}
	.tod-start.mode {
		border-style: dashed;
		gap: 0.25rem;
	}
	.tod-at {
		display: inline-flex;
		gap: 0.25rem;
		align-items: center;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
	}
	svg.sun {
		width: 0.95rem;
		height: 0.95rem;
		fill: none;
		stroke: currentColor;
		stroke-width: 1.4;
		stroke-linecap: round;
		vertical-align: -0.15rem;
	}
	/* The editor. */
	.periods-edit {
		display: grid;
		gap: 0.75rem;
	}
	.period {
		display: grid;
		gap: 0.75rem;
		border-left: 4px solid var(--tod);
	}
	.period-head {
		display: flex;
		gap: 0.6rem;
		align-items: center;
	}
	.period-head .swatch {
		display: none;
	}
	input.period-name {
		flex: 1;
		min-width: 0;
		max-width: 22rem;
		font-size: 1.05rem;
		font-weight: 600;
	}
	.period-tools {
		margin-left: auto;
		display: inline-flex;
		gap: 0.25rem;
	}
	button.icon {
		width: 2rem;
		height: 2rem;
		border-radius: 8px;
		border: 1px solid transparent;
		background: transparent;
		color: var(--ink-muted);
	}
	button.icon:hover:not(:disabled) {
		border-color: var(--line);
		color: var(--ink);
	}
	button.icon.remove:hover:not(:disabled) {
		color: var(--alert);
	}
	button.icon:disabled {
		opacity: 0.3;
		cursor: default;
	}
	.starts {
		display: grid;
		gap: 0.4rem;
	}
	.start {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem 0.75rem;
		align-items: center;
		padding: 0.5rem 0.6rem;
		border-radius: 10px;
		background: color-mix(in srgb, var(--ink) 4%, transparent);
	}
	.start > button.icon {
		margin-left: auto;
	}
	.days,
	.seg {
		display: inline-flex;
		border: 1px solid var(--line);
		border-radius: 9px;
		overflow: hidden;
	}
	.days button,
	.seg button {
		border: 0;
		background: var(--surface);
		color: var(--ink-muted);
		padding: 0.35rem 0.55rem;
		font-size: 0.85rem;
		display: inline-flex;
		gap: 0.3rem;
		align-items: center;
	}
	.days button + button,
	.seg button + button {
		border-left: 1px solid var(--line);
	}
	.days button {
		min-width: 2.3rem;
		justify-content: center;
	}
	.days button.on,
	.seg button.on {
		background: color-mix(in srgb, var(--accent) 22%, var(--surface));
		color: var(--ink);
		font-weight: 600;
	}
	.when {
		display: inline-flex;
		flex-wrap: wrap;
		gap: 0.4rem;
		align-items: center;
	}
	.mins {
		width: 4.5rem;
	}
	.when hc-time-input {
		min-width: 8.5rem;
	}
	button.add {
		justify-self: start;
		border: 0;
		background: transparent;
		color: var(--accent);
		padding: 0.25rem 0;
		font-weight: 600;
	}
	button.add.big {
		justify-self: stretch;
		padding: 0.6rem;
		border: 1px dashed var(--line);
		border-radius: 12px;
	}
	.period-mode {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem 1rem;
		align-items: center;
		justify-content: space-between;
	}
	.mode-pick {
		display: inline-flex;
		gap: 0.5rem;
		align-items: center;
	}
	.hc-row.end {
		justify-content: flex-end;
	}
	@media (max-width: 600px) {
		ul.periods li {
			grid-template-columns: auto 1fr;
		}
		.tod-starts {
			grid-column: 2;
		}
		.tod-start {
			white-space: normal;
		}
	}
	.actions {
		text-align: right;
		white-space: nowrap;
	}
	/* A phone: a wide table scrolls on its own, and never the whole page. */
	@media (max-width: 600px) {
		.hc-table {
			display: block;
			max-width: 100%;
			overflow-x: auto;
		}
		.actions {
			white-space: normal;
		}
		.grid-wrap {
			max-width: calc(100vw - 3rem);
		}
	}
	.bad {
		color: var(--hc-bad, #c0392b);
	}
	.good {
		color: var(--hc-good, #2e7d32);
	}
	tr.dim td {
		opacity: 0.55;
	}
	.warn {
		color: var(--hc-warn, #b26a00);
	}
	.made {
		display: grid;
		gap: 0.6rem;
	}
	.made p {
		margin: 0;
	}
	.creds {
		display: grid;
		grid-template-columns: max-content 1fr;
		gap: 0.5rem 1rem;
		align-items: center;
		margin: 0;
	}
	.creds dt {
		font-weight: 600;
	}
	.creds dd {
		display: flex;
		gap: 0.5rem;
		align-items: center;
		margin: 0;
		min-width: 0;
	}
	.creds .value {
		flex: 1;
		min-width: 0;
		font-size: 1.05em;
		padding: 0.35rem 0.6rem;
		border: 1px solid var(--hc-border, rgba(127, 127, 127, 0.35));
		border-radius: 6px;
		background: var(--hc-surface-2, rgba(127, 127, 127, 0.08));
		user-select: all;
		overflow-wrap: anywhere;
	}
	.calib p {
		margin: 0 0 0.4rem;
	}

	/* ── The look: a summary strip, then cards. ─────────────────────── */
	.page {
		gap: 2rem;
	}
	.sec-head {
		display: flex;
		align-items: center;
		gap: 0.6rem;
	}
	.count {
		font-size: 0.75rem;
		font-weight: 600;
		padding: 0.1rem 0.5rem;
		border-radius: 999px;
		background: color-mix(in srgb, var(--ink) 9%, transparent);
		color: var(--ink-muted);
	}
	header.sum {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(11rem, 1fr));
		gap: 0.75rem;
	}
	.stat {
		position: relative;
		display: grid;
		gap: 0.2rem;
		align-content: start;
		padding: 0.9rem 1rem;
		border-radius: var(--radius, 14px);
		border: 1px solid var(--card-line, var(--line));
		background:
			radial-gradient(120% 140% at 100% 0%, color-mix(in srgb, var(--tod, var(--accent)) 16%, transparent), transparent 60%),
			var(--surface);
		overflow: hidden;
	}
	.stat.alert {
		--tod: var(--alert);
		border-color: color-mix(in srgb, var(--alert) 45%, var(--line));
	}
	.stat-label {
		font-size: 0.72rem;
		font-weight: 600;
		letter-spacing: 0.06em;
		text-transform: uppercase;
		color: var(--ink-muted);
	}
	.stat-value {
		font-size: 1.9rem;
		font-weight: 700;
		line-height: 1.1;
		font-variant-numeric: tabular-nums;
	}
	.stat-value small {
		font-size: 0.55em;
		font-weight: 500;
		color: var(--ink-muted);
	}
	.stat-value.tod {
		font-size: 1.45rem;
		padding: 0.15rem 0;
		color: color-mix(in srgb, var(--tod) 75%, var(--ink));
	}
	.faces {
		display: flex;
		flex-wrap: wrap;
		gap: 0.25rem;
		min-height: 1.4rem;
		align-items: center;
	}
	.pulse,
	.hc-dot.live {
		position: relative;
	}
	.pulse {
		display: inline-block;
		width: 0.5rem;
		height: 0.5rem;
		margin-right: 0.4rem;
		border-radius: 50%;
		background: var(--good, #4caf50);
		vertical-align: 0.05rem;
	}
	.pulse::after,
	.hc-dot.live::after {
		content: '';
		position: absolute;
		inset: 0;
		border-radius: 50%;
		background: inherit;
		animation: ping 2.4s ease-out infinite;
	}
	@keyframes ping {
		0% {
			transform: scale(1);
			opacity: 0.6;
		}
		80%,
		100% {
			transform: scale(2.6);
			opacity: 0;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.pulse::after,
		.hc-dot.live::after {
			animation: none;
		}
	}

	/* Avatars: a person's initials in their own colour. */
	.avatar {
		flex: none;
		display: inline-grid;
		place-items: center;
		width: 2.6rem;
		height: 2.6rem;
		border-radius: 50%;
		font-weight: 700;
		font-size: 0.95rem;
		color: #11131a;
		background: linear-gradient(140deg, color-mix(in srgb, var(--who) 70%, white), var(--who));
		box-shadow: 0 0 0 3px color-mix(in srgb, var(--who) 22%, transparent);
	}
	.avatar.xs {
		width: 1.5rem;
		height: 1.5rem;
		font-size: 0.62rem;
		box-shadow: none;
	}
	.faces .avatar.xs {
		box-shadow: 0 0 0 2px var(--surface);
	}

	/* Card grids. A card's panel spans the grid under its row; the cards
	   after it fill the row first (dense). */
	.room-grid,
	.people-grid,
	.node-grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(15.5rem, 1fr));
		grid-auto-flow: row dense;
		gap: 0.85rem;
	}
	.room,
	.person,
	.node {
		position: relative;
		display: flex;
		flex-direction: column;
		gap: 0.6rem;
		padding: 1rem;
		border-radius: var(--radius, 14px);
		border: 1px solid var(--card-line, var(--line));
		background: var(--surface);
		transition:
			border-color 0.2s,
			box-shadow 0.2s,
			transform 0.2s;
	}
	.room:hover,
	.person:hover,
	.node:hover {
		border-color: color-mix(in srgb, var(--accent) 35%, var(--line));
	}
	.room.open {
		border-color: var(--accent);
		box-shadow: 0 0 0 1px var(--accent);
	}
	.room.occupied {
		background:
			radial-gradient(130% 110% at 0% 0%, color-mix(in srgb, var(--accent) 13%, transparent), transparent 55%),
			var(--surface);
	}
	.room-top,
	.person-top,
	.node-top {
		display: flex;
		align-items: center;
		gap: 0.6rem;
	}
	.room-top {
		justify-content: space-between;
		align-items: flex-start;
	}
	.room h3 {
		margin: 0;
		font-size: 1.05rem;
	}
	.chip {
		display: inline-flex;
		align-items: center;
		gap: 0.35rem;
		max-width: 60%;
		padding: 0.15rem 0.55rem;
		border-radius: 999px;
		font-size: 0.75rem;
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
		border: 1px solid var(--line);
		color: var(--ink-muted);
	}
	.chip.on {
		color: var(--ink);
		border-color: color-mix(in srgb, var(--accent) 50%, var(--line));
		background: color-mix(in srgb, var(--accent) 14%, transparent);
	}
	.chip.warn {
		color: var(--hc-warn, #b26a00);
	}
	.bulb {
		flex: none;
		width: 0.5rem;
		height: 0.5rem;
		border-radius: 50%;
		background: var(--ink-muted);
		opacity: 0.5;
	}
	.chip.on .bulb {
		background: var(--accent);
		opacity: 1;
		box-shadow: 0 0 8px var(--accent);
	}
	.who {
		display: flex;
		flex-wrap: wrap;
		gap: 0.4rem;
		min-height: 1.9rem;
		align-items: center;
	}
	.person-chip {
		display: inline-flex;
		align-items: center;
		gap: 0.4rem;
		padding: 0.15rem 0.6rem 0.15rem 0.2rem;
		border-radius: 999px;
		font-size: 0.85rem;
		background: color-mix(in srgb, var(--who) 16%, transparent);
	}
	.person-chip .avatar.xs {
		background: var(--who);
	}
	.person-chip.holder {
		font-weight: 600;
		box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--who) 60%, transparent);
	}
	.room-notes {
		display: grid;
		gap: 0.15rem;
	}
	.room-notes:empty {
		display: none;
	}
	.card-action {
		margin-top: auto;
		align-self: stretch;
		padding: 0.45rem 0.75rem;
		border-radius: var(--radius-chip, 11px);
		border: 1px solid var(--line);
		background: transparent;
		color: var(--ink);
		font-weight: 500;
	}
	.card-action:hover,
	.card-action[aria-expanded='true'] {
		border-color: var(--accent);
		color: var(--accent);
	}
	.card-actions {
		margin-top: auto;
		display: flex;
		flex-wrap: wrap;
		gap: 0.35rem;
	}
	.card-actions .hc-pill {
		flex: 1 1 auto;
		padding: 0.3rem 0.55rem;
		font-size: 0.82rem;
		white-space: nowrap;
	}
	.panel {
		grid-column: 1 / -1;
		display: grid;
		gap: 0.75rem;
		border-color: color-mix(in srgb, var(--accent) 45%, var(--line));
		animation: open 0.18s ease-out;
	}
	@keyframes open {
		from {
			opacity: 0;
			transform: translateY(-4px);
		}
	}
	.panel-head {
		margin: 0;
		font-size: 1rem;
	}

	/* People */
	.person.away {
		opacity: 0.7;
	}
	.person-name {
		display: grid;
		min-width: 0;
	}
	.person-name input {
		min-width: 0;
	}
	.where {
		display: grid;
		gap: 0.1rem;
	}
	.where-room {
		font-size: 1.35rem;
		font-weight: 700;
		line-height: 1.15;
		color: color-mix(in srgb, var(--who) 55%, var(--ink));
	}
	.person.away .where-room {
		color: var(--ink-muted);
	}
	.meter {
		display: flex;
		align-items: center;
		gap: 0.6rem;
	}
	.meter-bar {
		flex: 1;
		height: 0.4rem;
		border-radius: 999px;
		background: color-mix(in srgb, var(--ink) 10%, transparent);
		overflow: hidden;
	}
	.meter-bar > span {
		display: block;
		height: 100%;
		border-radius: inherit;
		background: linear-gradient(90deg, color-mix(in srgb, var(--who, var(--accent)) 55%, transparent), var(--who, var(--accent)));
		transition: width 0.6s ease;
	}
	.meter-value {
		font-variant-numeric: tabular-nums;
		font-size: 0.85rem;
		min-width: 3.2rem;
		text-align: right;
	}

	/* Nodes */
	.node.off {
		border-style: dashed;
		opacity: 0.75;
	}
	.node-top .hc-dot {
		width: 0.65rem;
		height: 0.65rem;
	}
	.node-name {
		flex: 1;
		display: grid;
		min-width: 0;
	}
	.node-stats {
		display: grid;
		grid-template-columns: repeat(3, 1fr);
		gap: 0.4rem;
		margin: 0;
	}
	.node-stats div {
		padding: 0.45rem 0.55rem;
		border-radius: 10px;
		background: color-mix(in srgb, var(--ink) 5%, transparent);
	}
	.node-stats dt {
		font-size: 0.68rem;
		letter-spacing: 0.05em;
		text-transform: uppercase;
		color: var(--ink-muted);
	}
	.node-stats dd {
		margin: 0;
		font-weight: 700;
		font-size: 1.05rem;
		font-variant-numeric: tabular-nums;
	}

	/* How-to cards with numbered steps. */
	.howto {
		display: grid;
		gap: 0.75rem;
	}
	.howto p {
		margin: 0;
	}
	ol.steps {
		list-style: none;
		counter-reset: step;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 0.6rem;
	}
	ol.steps li {
		counter-increment: step;
		position: relative;
		padding-left: 2.3rem;
		min-height: 1.6rem;
		line-height: 1.45;
	}
	ol.steps li::before {
		content: counter(step);
		position: absolute;
		left: 0;
		top: 0;
		display: grid;
		place-items: center;
		width: 1.6rem;
		height: 1.6rem;
		border-radius: 50%;
		font-size: 0.8rem;
		font-weight: 700;
		color: var(--accent-ink, #111);
		background: var(--accent);
	}
	ol.steps code,
	.rows code {
		font-size: 0.9em;
	}

	/* Plain lists: logins, Seen nearby. */
	ul.rows {
		list-style: none;
		margin: 0;
		padding: 0;
		border: 1px solid var(--card-line, var(--line));
		border-radius: var(--radius, 14px);
		background: var(--surface);
		overflow: hidden;
	}
	ul.rows li {
		display: grid;
		grid-template-columns: auto 1fr auto auto;
		gap: 0.75rem;
		align-items: center;
		padding: 0.6rem 0.9rem;
	}
	ul.rows li + li {
		border-top: 1px solid var(--line);
	}
	ul.rows li:hover {
		background: color-mix(in srgb, var(--ink) 3%, transparent);
	}
	ul.nearby li {
		grid-template-columns: minmax(0, 1.6fr) minmax(6rem, 1fr) minmax(8rem, 1fr) 5.5rem auto;
	}
	.row-main {
		display: grid;
		min-width: 0;
	}
	.row-main > * {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.row-when {
		text-align: right;
		white-space: nowrap;
	}
	.key-icon svg {
		width: 1.2rem;
		height: 1.2rem;
		fill: none;
		stroke: var(--accent);
		stroke-width: 1.5;
		stroke-linecap: round;
		vertical-align: middle;
	}
	@media (max-width: 600px) {
		ul.rows li,
		ul.nearby li {
			grid-template-columns: 1fr auto;
		}
		ul.rows .key-icon {
			display: none;
		}
		ul.nearby .row-room,
		ul.nearby .meter {
			grid-column: 1;
		}
		ul.nearby .row-when {
			grid-row: 1;
			grid-column: 2;
		}
		ul.nearby button {
			grid-column: 2;
			grid-row: 2 / 4;
		}
	}
</style>
