// What hc-espresense's screens work out, apart from drawing it.

/** The app's look in a shadow root. */
export function adopt(el, host) {
	const root = el?.shadowRoot;
	if (!root || !host) return;
	const sheet = host.theme.sheet;
	if (!root.adoptedStyleSheets.includes(sheet)) root.adoptedStyleSheets = [sheet, ...root.adoptedStyleSheets];
}

/** What went wrong with an answer, or ''. */
export function failed(r) {
	if (!r) return 'No answer';
	if (!r.ok) return r.error || 'It failed';
	if (r.data?.status === 'error') return r.data.error ?? 'It failed';
	return '';
}

/** "a", "a and b", "a, b and c". */
export function listWords(xs) {
	if (xs.length <= 1) return xs.join('');
	return `${xs.slice(0, -1).join(', ')} and ${xs[xs.length - 1]}`;
}

/** "just now", "40 s ago", "5 min ago", "3 h ago", "2 days ago". */
export function ago(iso, now = Date.now()) {
	if (!iso) return 'never';
	const s = Math.max(0, Math.round((now - Date.parse(iso)) / 1000));
	if (s < 5) return 'just now';
	if (s < 60) return `${s} s ago`;
	if (s < 3600) return `${Math.round(s / 60)} min ago`;
	if (s < 86400) return `${Math.round(s / 3600)} h ago`;
	const d = Math.round(s / 86400);
	return `${d} day${d === 1 ? '' : 's'} ago`;
}

/** "3 h 20 min", "2 days 4 h". */
export function uptime(s) {
	if (typeof s !== 'number' || !Number.isFinite(s)) return '';
	const d = Math.floor(s / 86400);
	const h = Math.floor((s % 86400) / 3600);
	const m = Math.floor((s % 3600) / 60);
	if (d) return `${d} day${d === 1 ? '' : 's'} ${h} h`;
	if (h) return `${h} h ${m} min`;
	if (!m) return `${Math.max(0, Math.floor(s))} s`;
	return `${m} min`;
}

/** A distance in the person's measures. */
export function distance(m) {
	// Always metres, whatever the home's units: the nodes' reach and
	// calibration are set in metres, so the page reads the same way.
	if (typeof m !== 'number') return '';
	return `${m.toFixed(1)} m`;
}

/** A room's setup as the plugin keeps it, filled in. */
export function setupOf(room) {
	const s = room?.setup ?? {};
	return {
		ranks: [...(s.ranks ?? [])],
		overrides: [...(s.overrides ?? [])],
		scenes: { ...(s.scenes ?? {}) },
		empty_scene: s.empty_scene ?? null,
		follow: !!s.follow
	};
}

/** `ranks` with `id` moved by `by` (−1 up, +1 down). */
export function move(ranks, id, by) {
	const i = ranks.indexOf(id);
	const j = i + by;
	if (i < 0 || j < 0 || j >= ranks.length) return ranks;
	const out = [...ranks];
	[out[i], out[j]] = [out[j], out[i]];
	return out;
}

/** The setup with `id` taken out of the ranking (and its override and scene). */
export function unrank(setup, id) {
	const scenes = { ...setup.scenes };
	delete scenes[id];
	return {
		...setup,
		ranks: setup.ranks.filter((r) => r !== id),
		overrides: setup.overrides.filter((r) => r !== id),
		scenes
	};
}

/** The setup to send: scenes that are blank are left out. */
export function toSend(setup) {
	const scenes = Object.fromEntries(Object.entries(setup.scenes).filter(([, v]) => v));
	return {
		ranks: setup.ranks,
		overrides: setup.overrides.filter((o) => setup.ranks.includes(o)),
		scenes,
		empty_scene: setup.empty_scene || null,
		follow: setup.follow
	};
}

/**
 * The rules a room follows, in words, for under its editor: who gets the
 * room when two are in it.
 */
export function rulesWords(setup, nameOf) {
	if (!setup.ranks.length) return 'Whoever comes in first has the room, and the next to come in when they leave.';
	const first = nameOf(setup.ranks[0]);
	const over = setup.overrides.filter((o) => setup.ranks.includes(o)).map(nameOf);
	let s = `${first} has the room when they are in it first, and takes it back when the others leave.`;
	if (over.length) s += ` ${listWords(over)} take${over.length === 1 ? 's' : ''} it from anyone ranked lower on coming in.`;
	else s += ' Coming in later, they wait their turn.';
	return s;
}

/** Scenes by id, and in name order for a menu. */
export function sceneList(scenes) {
	return [...(scenes ?? [])]
		.filter((s) => s && s.id)
		.map((s) => ({ id: String(s.id), name: s.name || String(s.id) }))
		.sort((a, b) => a.name.localeCompare(b.name));
}

/** Who is where, one line: "Alex in Office · Sam away". */
export function whereLine(people, roomName) {
	return people
		.map((p) => `${p.name} ${p.room ? `in ${roomName(p.room)}` : p.home ? 'home' : 'away'}`)
		.join(' · ');
}

/** A login's user from a room name: `espresense-office`. */
export function loginUser(room) {
	const slug = String(room ?? '')
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, '-')
		.replace(/^-|-$/g, '');
	return slug ? `espresense-${slug}` : '';
}

/** A node's signal to save as a device's 1 m signal: the newest heard, rounded. */
/**
 * Every node, with what it hears of a person now, strongest first; nodes
 * that don't hear them last. `{ room, name, online, rssi, distance, at }`.
 */
export function signalsFor(person, nodes) {
	const sig = person?.signal ?? {};
	const dist = person?.distances ?? {};
	return (nodes ?? [])
		.map((n) => {
			const s = sig[n.room];
			const heard = s && typeof s.rssi === 'number';
			return {
				room: n.room,
				name: n.name ?? n.room,
				online: n.online,
				rssi: heard ? Math.round(s.rssi) : null,
				distance: dist[n.room] ?? null,
				at: heard ? s.at : null
			};
		})
		.sort((a, b) => (b.rssi ?? -999) - (a.rssi ?? -999));
}

export function calibrationFrom(person, room) {
	if (room) {
		const s = person?.signal?.[room];
		return s && typeof s.rssi === 'number' ? { room, rssi: Math.round(s.rssi) } : null;
	}
	// The node it is held beside: the strongest signal among those heard in
	// the last 15 s. The newest alone may be a far node's, much weaker.
	const heard = Object.entries(person?.signal ?? {}).filter(([, s]) => typeof s.rssi === 'number');
	if (!heard.length) return null;
	const newest = Math.max(...heard.map(([, s]) => Date.parse(s.at) || 0));
	const recent = heard.filter(([, s]) => newest - (Date.parse(s.at) || 0) <= 15_000);
	const [near, s] = recent.sort((a, b) => b[1].rssi - a[1].rssi)[0];
	return { room: near, rssi: Math.round(s.rssi) };
}

/**
 * A node asked to restart or update, as the page saw it go: `pending` is
 * `{ kind, at, uptime, offline }` from when the button was pressed. Returns
 * `{ text, tone, done }`: done once the node is back (it went offline, or
 * its uptime started again), or after two minutes without that.
 */
export function nodeAfter(pending, node, now = Date.now()) {
	const doing = pending.kind === 'update' ? 'Updating' : 'Restarting';
	if (node?.online === false) return { text: `Offline, ${doing.toLowerCase()}`, tone: 'warn', done: false };
	const restarted = node?.online === true && (pending.offline || (node.uptime_s != null && pending.uptime != null && node.uptime_s < pending.uptime));
	if (restarted) return { text: pending.kind === 'update' ? 'Back up after the update' : 'Back up after the restart', tone: 'good', done: true };
	if (now - pending.at > 120_000)
		return { text: `No sign it ${pending.kind === 'update' ? 'updated' : 'restarted'} in 2 minutes`, tone: 'bad', done: true };
	return { text: `${doing}…`, tone: 'warn', done: false };
}

/** A node's settings as the form shows them: each key's text, empty for the default. */
export function settingsDraft(fields, settings) {
	const values = settings?.values ?? {};
	return Object.fromEntries(fields.map((f) => [f.key, values[f.key] == null ? '' : String(values[f.key])]));
}

/**
 * What changed in a node's settings form, by how it is sent: `live` (MQTT,
 * by attribute, at once) and `board` (the node's own page). `restarts` when
 * a setting only the page holds changed: then the board is saved, live ones
 * included so its page agrees, and the node restarts. An emptied live field
 * goes back to its default, as a number, since MQTT has no "default".
 * `errors` names fields that can't be sent; nothing is, while there are any.
 */
export function settingsChanges(fields, settings, draft) {
	const before = settingsDraft(fields, settings);
	const defaults = settings?.defaults ?? {};
	const live = {};
	const board = {};
	const errors = [];
	for (const f of fields) {
		const was = before[f.key].trim();
		// A number field gives a number, or null when emptied.
		const is = draft[f.key] == null ? '' : String(draft[f.key]).trim();
		if (f.kind === 'words' ? was.split(/\s+/).join(' ') === is.split(/\s+/).join(' ') : was === is) continue;
		let value = null;
		if (is !== '') {
			value = f.kind === 'words' ? is : Number(is);
			if (typeof value === 'number' && !Number.isFinite(value)) {
				errors.push(`${f.label} takes a number`);
				continue;
			}
		}
		board[f.key] = value;
		if (f.live) {
			const back = value ?? Number(defaults[f.key]);
			if (value == null && (defaults[f.key] == null || !Number.isFinite(back))) {
				errors.push(`${f.label} has no default to go back to; give it a value`);
				continue;
			}
			live[f.live] = back;
		}
	}
	return { live, board, errors, restarts: Object.keys(board).some((k) => !fields.find((f) => f.key === k)?.live) };
}

/** Fields grouped by section, in their order: `[[section, fields]]`. */
export function bySection(fields) {
	const out = [];
	for (const f of fields) {
		const last = out[out.length - 1];
		if (last && last[0] === f.section) last[1].push(f);
		else out.push([f.section, [f]]);
	}
	return out;
}

/** The rooms matching a filter on the room's name or the people in it. */
export function roomsMatching(rooms, filter, nameOf) {
	const q = filter.trim().toLowerCase();
	if (!q) return rooms;
	return rooms.filter(
		(r) => r.name.toLowerCase().includes(q) || r.room.includes(q) || r.present.some((p) => nameOf(p.id).toLowerCase().includes(q))
	);
}
