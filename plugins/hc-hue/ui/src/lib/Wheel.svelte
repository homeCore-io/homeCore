<!-- A colour wheel: the hue around, the saturation outwards. Drag to look,
     let go to send. By keyboard the arrows move it (←/→ the hue, ↑/↓ how
     strong), and letting go of the key sends. -->
<script>
	import { colourName, hexToHs, hsToHex, wheelKey } from './hue.js';

	let { value, onpick, size = 220 } = $props();
	let dragging = $state(null);
	// Where the keys have it: kept as hue and saturation, since a white
	// (no saturation) has no hue to keep in its hex.
	let keyed = $state(null);
	// Given no colour (a room's lights differ), it shows what it last sent:
	// otherwise each key step started again from orange.
	let sent = $state(null);
	// Where a keyboard change started: letting go sends only a change.
	let keyFrom = null;
	const shown = $derived(dragging ?? value ?? sent ?? '#ff8a3d');
	const at = $derived.by(() => {
		const { h, s } = hexToHs(shown);
		const r = (s * size) / 2;
		const t = ((h - 90) * Math.PI) / 180;
		return { x: size / 2 + r * Math.cos(t), y: size / 2 + r * Math.sin(t) };
	});

	function pick(e) {
		const box = e.currentTarget.getBoundingClientRect();
		const dx = e.clientX - box.left - box.width / 2;
		const dy = e.clientY - box.top - box.height / 2;
		const s = Math.min(1, Math.hypot(dx, dy) / (box.width / 2));
		const h = ((Math.atan2(dy, dx) * 180) / Math.PI + 90 + 360) % 360;
		return hsToHex(h, s);
	}
	// What was chosen goes, once: on letting go of the pointer or the key.
	function send() {
		if (dragging && !(keyed && dragging === keyFrom)) {
			onpick?.(dragging);
			sent = dragging;
		}
		dragging = null;
		keyed = null;
		keyFrom = null;
	}
	// A drag the browser took over (a scroll, the pointer lost) sends nothing.
	function drop() {
		dragging = null;
		keyed = null;
		keyFrom = null;
	}
	function key(e) {
		if (e.ctrlKey || e.altKey || e.metaKey) return;
		if (e.key === 'Escape' && keyed) {
			e.preventDefault();
			drop();
			return;
		}
		const next = wheelKey(keyed ?? hexToHs(shown), e.key, e.shiftKey);
		if (!next) return;
		e.preventDefault();
		if (!keyed) keyFrom = shown;
		keyed = next;
		dragging = hsToHex(next.h, next.s);
	}
</script>

<div
	class="wheel"
	style:width={`${size}px`}
	style:height={`${size}px`}
	role="slider"
	tabindex="0"
	aria-label="Color"
	aria-valuemin="0"
	aria-valuemax="360"
	aria-valuenow={Math.round(keyed?.h ?? hexToHs(shown).h)}
	aria-valuetext={`${colourName(shown)}, ${shown}`}
	onpointerdown={(e) => {
		e.currentTarget.setPointerCapture(e.pointerId);
		keyed = null;
		dragging = pick(e);
	}}
	onpointermove={(e) => {
		// Only while pressed: a pointer passing over picks nothing.
		if (dragging && e.currentTarget.hasPointerCapture(e.pointerId)) dragging = pick(e);
	}}
	onpointerup={send}
	onpointercancel={drop}
	onlostpointercapture={() => {
		// After a pointerup there is nothing left; otherwise the drag
		// ended without a release.
		if (!keyed) drop();
	}}
	onkeydown={key}
	onkeyup={(e) => {
		if (keyed && wheelKey(keyed, e.key) !== null) send();
	}}
	onblur={() => {
		if (keyed) send();
	}}
>
	<span class="mark" style:left={`${at.x}px`} style:top={`${at.y}px`} style:background={shown}></span>
</div>

<style>
	.wheel {
		position: relative;
		flex: none;
		border-radius: 50%;
		touch-action: none;
		cursor: crosshair;
		/* style-guard: data */
		background:
			radial-gradient(circle, #fff 0%, rgba(255, 255, 255, 0) 70%),
			conic-gradient(#ff0000, #ffff00, #00ff00, #00ffff, #0000ff, #ff00ff, #ff0000);
	}
	.mark {
		position: absolute;
		width: 26px;
		height: 26px;
		margin: -13px 0 0 -13px;
		border-radius: 50%;
		/* style-guard: data */
		border: 3px solid #fff;
		/* style-guard: data */
		box-shadow: 0 1px 4px rgba(0, 0, 0, 0.45);
		pointer-events: none;
	}
</style>
