// What both of the plugin's tabs (Overview and Devices) share: who may do
// what, the plugin's "status" read every few seconds, and an action with its
// answer. Called once by each screen while it is set up.
import { failed } from './espresense.js';

/**
 * @param {() => any} host the screen's `host`, once it has one
 */
export function usePlugin(host) {
	const admin = $derived(!!host()?.me.isAdmin);
	const canAct = $derived(!!(host()?.me.isAdmin || host()?.me.can('plugins:write')));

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
		const r = await host()
			.query('status')
			.finally(() => {
				if (n === statusAsked) reading = false;
			});
		if (n !== statusAsked) return;
		statusError = failed(r);
		if (!statusError) status = r.data;
	}
	$effect(() => {
		if (!host()) return;
		void readStatus();
		const t = setInterval(() => {
			now = Date.now();
			if (!reading) void readStatus();
		}, 3000);
		return () => clearInterval(t);
	});

	const nodes = $derived(status?.nodes ?? []);
	const people = $derived(status?.people ?? []);
	const rooms = $derived(status?.rooms ?? []);
	const nearby = $derived(status?.nearby ?? []);
	const periods = $derived(status?.periods ?? []);

	let busy = $state('');
	let said = $state('');
	let problem = $state('');
	/** Say `words` for a while, unless something else is said meanwhile. */
	function say(words, ms = 5000) {
		said = words;
		setTimeout(() => {
			if (said === words) said = '';
		}, ms);
	}
	/** Run one of the plugin's actions; true when it went through. */
	async function act(what, id, params, done) {
		busy = what;
		problem = '';
		said = '';
		const r = await host().action(id, params);
		busy = '';
		const e = failed(r);
		if (e) problem = e;
		else {
			if (done) say(done);
			await readStatus();
		}
		return !e;
	}

	return {
		get admin() {
			return admin;
		},
		get canAct() {
			return canAct;
		},
		get status() {
			return status;
		},
		get statusError() {
			return statusError;
		},
		get now() {
			return now;
		},
		get nodes() {
			return nodes;
		},
		get people() {
			return people;
		},
		get rooms() {
			return rooms;
		},
		get nearby() {
			return nearby;
		},
		get periods() {
			return periods;
		},
		get busy() {
			return busy;
		},
		get said() {
			return said;
		},
		get problem() {
			return problem;
		},
		set problem(words) {
			problem = words;
		},
		say,
		act,
		readStatus,
		nameOf: (id) => people.find((p) => p.id === id)?.name ?? id,
		roomName: (r) => rooms.find((x) => x.room === r)?.name ?? nodes.find((n) => n.room === r)?.name ?? r,
		periodName: (id) => periods.find((p) => p.id === id)?.name ?? id,
		/** A time of day in the person's clock (6:30 PM or 18:30), in an app that says which. */
		timeText: (t) => (typeof host()?.units?.time === 'function' ? host().units.time(t) : t),
		/** The plugin's page, at a tab and what that tab's list is narrowed to. */
		href: (query = '') => `/settings/plugins/${encodeURIComponent(host().pluginId)}${query}`
	};
}
