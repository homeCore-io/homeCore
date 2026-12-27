<!-- The network as it routes now: the controller in the middle, each device on
     the ring of its hops, joined along its last working route. Color is the
     signal; a battery device is a ring, a mains one a disc; one not answering
     is crossed. A dot travels a route when that device has just been heard. -->
<script>
	import { layout, pathTo } from './routes.js';

	let { nodes = [], nameOf = (n) => n.name ?? `Node ${n.node_id}`, pulses = [], onopen = () => {}, labels = true } = $props();
	// Drawn to the room it has: wide beside the figures, upright on a phone,
	// so the names stay readable.
	let room = $state(0);
	const W = $derived(room && room < 460 ? 360 : 560);
	const H = $derived(room && room < 460 ? 400 : 360);
	const map = $derived(layout(nodes, W, H));
	let hot = $state(null);
	// The route under the pointer, lit all the way to the controller.
	const lit = $derived.by(() => {
		const out = { nodes: new Set(), links: new Set() };
		const p = hot === null ? null : map.nodes.find((x) => x.id === hot);
		if (!p) return out;
		let from = 0;
		for (const id of p.route) {
			out.nodes.add(id);
			out.links.add(`${from}-${id}`);
			from = id;
		}
		return out;
	});
	const toneOf = (id) => {
		const p = map.nodes.find((x) => x.id === id);
		return p ? tone(p.node) : 'none';
	};
	const tone = (n) => (n.status === 'dead' ? 'bad' : n.signal === 'poor' ? 'bad' : n.signal === 'fair' ? 'warn' : n.signal === 'good' ? 'good' : 'none');
	const d = (points) => points.map((p, i) => `${i ? 'L' : 'M'}${p.x.toFixed(1)} ${p.y.toFixed(1)}`).join(' ');
	const short = (s) => (s.length > 16 ? `${s.slice(0, 15)}…` : s);
</script>

<svg class="map" bind:clientWidth={room} viewBox="0 0 {W} {H}" role="group" aria-label="Z-Wave routes: {map.nodes.length} devices around the controller">
	{#each map.rings as r, i (i)}
		<ellipse class="ring" cx={map.center.x} cy={map.center.y} rx={r.rx} ry={r.ry} />
	{/each}
	{#each map.links as l (l.key)}
		<line class={['link', toneOf(l.into), { lit: lit.links.has(l.key), dim: hot !== null && !lit.links.has(l.key) }]} x1={l.from.x} y1={l.from.y} x2={l.to.x} y2={l.to.y} />
	{/each}
	{#each pulses as p (p.key)}
		<circle class="pulse" r="3.500">
			<animateMotion dur="1.200s" fill="freeze" path={d(p.back ? pathTo(map, p.id).reverse() : pathTo(map, p.id))} />
			<animate attributeName="opacity" values="0;1;1;0" dur="1.200s" fill="freeze" />
		</circle>
	{/each}
	<g class="hub" transform="translate({map.center.x} {map.center.y})">
		<circle class="halo" r="22" />
		<circle r="13" />
		<path d="M-5 0h10M0-5v10" />
	</g>
	{#each map.nodes as p (p.id)}
		<g
			class={['node', tone(p.node), { battery: p.node.power !== 'mains', asleep: p.node.status === 'asleep', dim: hot !== null && !lit.nodes.has(p.id) }]}
			transform="translate({p.x.toFixed(1)} {p.y.toFixed(1)})"
			role="button"
			tabindex="0"
			aria-label="{nameOf(p.node)}: {p.node.status === 'dead' ? 'not answering' : `${p.node.signal} signal`}{p.routed ? (p.depth === 1 ? ', direct' : `, through ${p.depth - 1} ${p.depth === 2 ? 'repeater' : 'repeaters'}`) : ', route not known'}"
			onpointerenter={() => (hot = p.id)}
			onpointerleave={() => (hot = null)}
			onfocus={() => (hot = p.id)}
			onblur={() => (hot = null)}
			onclick={() => onopen(p.node)}
			onkeydown={(e) => (e.key === 'Enter' || e.key === ' ') && (e.preventDefault(), onopen(p.node))}
		>
			<circle class="hit" r="18" />
			<circle class="dot" r="8" />
			{#if p.node.status === 'dead'}<path class="x" d="M-4-4l8 8M4-4l-8 8" />{/if}
			{#if labels}<text y={p.y > map.center.y ? 24 : -15} text-anchor="middle">{short(nameOf(p.node))}</text>{/if}
		</g>
	{/each}
</svg>

<style>
	.map {
		display: block;
		width: 100%;
		height: auto;
		overflow: visible;
	}
	.ring {
		fill: none;
		stroke: var(--line);
		stroke-dasharray: 2 6;
	}
	.link {
		stroke: var(--line-strong);
		stroke-width: 1.500;
		transition: opacity var(--quick, 150ms);
	}
	.link.good {
		stroke: var(--state-good);
		opacity: 0.55;
	}
	.link.warn {
		stroke: var(--accent);
		opacity: 0.7;
	}
	.link.bad {
		stroke: var(--state-bad);
		stroke-dasharray: 4 4;
		opacity: 0.8;
	}
	.link.lit {
		opacity: 1;
		stroke-width: 2.500;
	}
	.dim {
		opacity: 0.25;
	}
	.hub circle {
		fill: var(--accent);
	}
	.hub .halo {
		fill: var(--accent);
		opacity: 0.18;
		animation: breathe 3s ease-in-out infinite;
	}
	.hub path {
		stroke: var(--bg);
		stroke-width: 2.500;
		stroke-linecap: round;
	}
	.node {
		cursor: pointer;
		outline: none;
		transition: opacity var(--quick, 150ms);
	}
	.hit {
		fill: transparent;
	}
	.dot {
		fill: var(--ink-muted);
		stroke: var(--surface);
		stroke-width: 2;
	}
	.good .dot {
		fill: var(--state-good);
	}
	.warn .dot {
		fill: var(--accent);
	}
	.bad .dot {
		fill: var(--state-bad);
	}
	/* A battery device is a ring: it is not there to repeat for others. */
	.battery .dot {
		fill: var(--surface);
		stroke: var(--ink-muted);
		stroke-width: 3;
		r: 6.500px;
	}
	.battery.good .dot {
		stroke: var(--state-good);
	}
	.battery.warn .dot {
		stroke: var(--accent);
	}
	.battery.bad .dot {
		stroke: var(--state-bad);
	}
	.asleep .dot {
		stroke-dasharray: 3 2.500;
	}
	.x {
		stroke: var(--surface);
		stroke-width: 2;
		stroke-linecap: round;
	}
	.node:hover .dot,
	.node:focus-visible .dot {
		stroke: var(--ink);
	}
	text {
		fill: var(--ink-2);
		font-size: 12px;
		paint-order: stroke;
		stroke: var(--surface);
		stroke-width: 3;
		stroke-linejoin: round;
		pointer-events: none;
	}
	.pulse {
		fill: var(--ink);
	}
	@keyframes breathe {
		50% {
			opacity: 0.05;
			r: 28px;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.hub .halo {
			animation: none;
		}
		.pulse {
			display: none;
		}
	}
</style>
