// Where each node sits on the route map: the controller in the middle, every
// device on the ring of how many hops its last working route took, under the
// repeater it went through. Pure, so it is tested without a page.

/** A node's route back to the controller as node ids, nearest the controller first; null when none is known. */
export function hopsOf(node) {
	const r = node?.route?.repeaters;
	return Array.isArray(r) ? r.filter((x) => typeof x === 'number') : null;
}

/**
 * Lay the network out in a `w` by `h` box.
 * Returns `{ center, rings, nodes: [{ id, x, y, depth, parent, route, node, routed }], links: [{ key, from, to, into }] }`.
 * A device sits on the ring of its own hops, near its last repeater; its
 * line is its own route, hop by hop, so two devices sharing a stretch share
 * the line. One whose route is not known yet sits on the first ring with none.
 */
export function layout(nodes, w = 640, h = 380) {
	const devices = nodes.filter((n) => !n.is_controller);
	const ids = new Set(devices.map((n) => n.node_id));
	// Its parent is the last repeater on its route that is still in the network.
	const parentOf = new Map();
	const depthOf = new Map();
	const routeOf = new Map();
	for (const n of devices) {
		const hops = (hopsOf(n) ?? []).filter((id) => ids.has(id) && id !== n.node_id);
		parentOf.set(n.node_id, hops.length ? hops[hops.length - 1] : 0);
		depthOf.set(n.node_id, hops.length + 1);
		routeOf.set(n.node_id, hops);
	}
	// A route that names a repeater whose own route is longer would loop: hang it off the controller.
	for (const n of devices) {
		const seen = new Set([n.node_id]);
		let p = parentOf.get(n.node_id);
		while (p) {
			if (seen.has(p)) {
				parentOf.set(n.node_id, 0);
				break;
			}
			seen.add(p);
			p = parentOf.get(p);
		}
	}
	const kids = new Map();
	for (const n of devices) {
		const p = parentOf.get(n.node_id);
		if (!kids.has(p)) kids.set(p, []);
		kids.get(p).push(n.node_id);
	}
	for (const list of kids.values()) list.sort((a, b) => a - b);
	const leaves = (id) => {
		const k = kids.get(id) ?? [];
		return k.length ? k.reduce((a, c) => a + leaves(c), 0) : 1;
	};
	// A device sits at least one ring beyond the repeater it hangs under, so
	// the two never share a spot, and no nearer than its own hops.
	const depth = (id) => {
		let d = 0;
		for (let p = id; p; p = parentOf.get(p)) d++;
		return Math.max(d, depthOf.get(id) ?? 1);
	};
	const deepest = Math.max(1, ...devices.map((n) => depth(n.node_id)));
	const cx = w / 2;
	const cy = h / 2;
	const pad = 34;
	const rx = (w / 2 - pad * 1.6) / deepest;
	const ry = (h / 2 - pad) / deepest;
	const angle = new Map();
	const place = (id, from, to) => {
		const k = kids.get(id) ?? [];
		const total = k.reduce((a, c) => a + leaves(c), 0);
		let at = from;
		for (const c of k) {
			const span = ((to - from) * leaves(c)) / total;
			angle.set(c, at + span / 2);
			place(c, at, at + span);
			at += span;
		}
	};
	// Start at the top, so a lone device sits above the controller.
	place(0, -Math.PI / 2, (3 * Math.PI) / 2);
	const byId = new Map(devices.map((n) => [n.node_id, n]));
	const placed = devices.map((n) => {
		const d = depth(n.node_id);
		const a = angle.get(n.node_id) ?? 0;
		return { id: n.node_id, x: cx + Math.cos(a) * rx * d, y: cy + Math.sin(a) * ry * d, depth: d, parent: parentOf.get(n.node_id), route: [...routeOf.get(n.node_id), n.node_id], node: n, routed: hopsOf(n) !== null };
	});
	const at = new Map(placed.map((p) => [p.id, p]));
	const seen = new Map();
	for (const p of placed) {
		if (!p.routed) continue;
		let from = 0;
		for (const id of p.route) {
			const key = `${from}-${id}`;
			if (!seen.has(key)) seen.set(key, { key, from: from ? at.get(from) : { x: cx, y: cy }, to: at.get(id), into: id });
			from = id;
		}
	}
	const links = [...seen.values()];
	return { center: { x: cx, y: cy }, rings: Array.from({ length: deepest }, (_, i) => ({ rx: rx * (i + 1), ry: ry * (i + 1) })), nodes: placed, links, byId };
}

/** The whole path from the controller to a node, as points, for drawing a message traveling it. */
export function pathTo(map, id) {
	const at = new Map(map.nodes.map((p) => [p.id, p]));
	return [map.center, ...(at.get(id)?.route ?? []).map((x) => at.get(x)).filter(Boolean)];
}

/** How many devices sit at each number of hops: `[direct, one repeater, two or more]`. */
export function hopCounts(nodes) {
	const out = [0, 0, 0];
	for (const n of nodes) {
		if (n.is_controller) continue;
		const h = hopsOf(n);
		if (h) out[Math.min(2, h.length)]++;
	}
	return out;
}

/** A signal strength (dBm) as a share of the way from unusable (-100) to excellent (-50). */
export const rssiShare = (rssi) => (typeof rssi === 'number' ? Math.max(0, Math.min(1, (rssi + 100) / 50)) : null);
