<!-- Enroll a phone or watch: three steps, the node and a name, and the two
     minutes a node offers to pair. Opened from the Devices toolbar; it stays
     in view while pairing is open. -->
<script>
	/** `open`: asked for; `onclose`: its Close button. */
	let { p: plugin, open, onclose } = $props();
	const status = $derived(plugin.status);
	const now = $derived(plugin.now);
	const busy = $derived(plugin.busy);
	const nodes = $derived(plugin.nodes);
	const canAct = $derived(plugin.canAct);
	const act = (...a) => plugin.act(...a);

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
</script>

{#if canAct && nodes.length && (open || enrollLeft > 0)}
	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Enroll a phone or watch</h2>
			<span class="hc-small">An iPhone or Apple Watch hides its address; enrolling lets the nodes know it</span>
		{#if !enrollLeft}<button class="hc-btn small" onclick={onclose}>Close</button>{/if}
		</div>
		<div class="hc-panel-body howto">
			<ol class="steps">
				<li><strong>Choose the node</strong> nearest the phone or watch, and name it.</li>
				<li><strong>Start enrolling.</strong> For two minutes the node offers to pair as a heart rate monitor.</li>
				<li><strong>Pair on the phone:</strong> open Bluetooth near that node and pair with it.</li>
			</ol>
			<div class="form-row">
				<label class="hc-field">
					<span class="hc-label">Node</span>
					<select bind:value={enrollRoom} disabled={enrollLeft > 0}>
						<option value="">Choose…</option>
						{#each nodes.filter((n) => n.online) as n (n.room)}<option value={n.room}>{n.name}</option>{/each}
					</select>
				</label>
				<label class="hc-field"><span class="hc-label">Name it</span><input bind:value={enrollName} placeholder="Alex’s phone" /></label>
				{#if enrollLeft > 0}
					<span class="hc-state tag on">Pairing open, {enrollLeft} s left</span>
					<button class="hc-btn" onclick={cancelEnroll}>Stop</button>
				{:else}
					{#if enrolled && enrolled.known}
						<span class="hc-state tag info">Same key as before for {enrolled.name || enrolled.id}</span>
					{:else if enrolled}<span class="hc-state tag good">Enrolled {enrolled.name || enrolled.id}</span>{/if}
					<button class="hc-btn go" disabled={!enrollRoom || busy === 'enroll'} onclick={enroll}>Start enrolling</button>
				{/if}
			</div>
			{#if enrolled?.known && !enrollLeft}
				<p class="hc-small">
					The device that paired gave the key the nodes already had. If it was this phone or watch, nothing changed and
					it is still enrolled. If it didn’t show the node as connected, another Apple device paired instead: forget the
					node in its Bluetooth settings and enroll again.
				</p>
			{/if}
			<p class="hc-small">Android phones are tracked by the beacon the homeCore or Home Assistant companion app sends: find it in Seen nearby.</p>
		</div>
	</section>
{/if}
