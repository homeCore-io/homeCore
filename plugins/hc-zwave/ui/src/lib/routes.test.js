import { describe, expect, it } from 'vitest';
import { hopCounts, hopsOf, layout, pathTo, rssiShare } from './routes.js';

const n = (node_id, repeaters, extra = {}) => ({ node_id, route: repeaters === null ? null : { repeaters }, ...extra });
const net = [n(1, [], { is_controller: true }), n(2, []), n(3, []), n(5, [3]), n(8, [3, 5]), n(9, null)];

describe('the route map', () => {
	it('puts each device on the ring of its hops, under its last repeater', () => {
		const m = layout(net);
		const at = Object.fromEntries(m.nodes.map((p) => [p.id, p]));
		expect([at[2].depth, at[3].depth, at[5].depth, at[8].depth]).toEqual([1, 1, 2, 3]);
		expect([at[5].parent, at[8].parent, at[2].parent]).toEqual([3, 5, 0]);
		expect(m.rings).toHaveLength(3);
	});
	it('draws no line to a device whose route is not known', () => {
		const m = layout(net);
		expect(m.links.map((l) => l.key).sort()).toEqual(['0-2', '0-3', '3-5', '5-8']);
		expect(m.nodes.find((p) => p.id === 9).routed).toBe(false);
	});
	it('keeps every device inside the box and apart', () => {
		const m = layout(net, 640, 380);
		for (const p of m.nodes) {
			expect(p.x).toBeGreaterThan(0);
			expect(p.x).toBeLessThan(640);
			expect(p.y).toBeGreaterThan(0);
			expect(p.y).toBeLessThan(380);
		}
		const spots = new Set(m.nodes.map((p) => `${Math.round(p.x)},${Math.round(p.y)}`));
		expect(spots.size).toBe(m.nodes.length);
	});
	it('survives a repeater that has left the network, and routes that loop', () => {
		expect(layout([n(1, [], { is_controller: true }), n(4, [77])]).nodes[0]).toMatchObject({ depth: 1, parent: 0 });
		const m = layout([n(1, [], { is_controller: true }), n(4, [6]), n(6, [4])]);
		expect(m.nodes.every((p) => Number.isFinite(p.x) && Number.isFinite(p.y))).toBe(true);
	});
	it('draws a device its own route, not the one its repeater takes', () => {
		// 8 goes through 5 alone, though 5 itself goes through 3.
		const m = layout([n(1, [], { is_controller: true }), n(3, []), n(5, [3]), n(8, [5])]);
		// It sits beyond 5, which sits beyond 3, so none share a spot.
		expect(m.nodes.find((p) => p.id === 8).depth).toBe(3);
		expect(m.links.map((l) => l.key).sort()).toEqual(['0-3', '0-5', '3-5', '5-8']);
		expect(pathTo(m, 8)).toHaveLength(3);
	});
	it('gives the path a message travels', () => {
		const m = layout(net);
		expect(pathTo(m, 8)).toHaveLength(4);
		expect(pathTo(m, 2)).toHaveLength(2);
	});
	it('counts hops and reads a route', () => {
		expect(hopCounts(net)).toEqual([2, 1, 1]);
		expect(hopsOf(n(1, null))).toBeNull();
		expect(rssiShare(-75)).toBe(0.5);
		expect(rssiShare(null)).toBeNull();
	});
});
