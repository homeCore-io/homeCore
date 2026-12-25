<!-- Adding a bridge: look on the network (or take an address), choose one,
     press its button, and its lights arrive. The waiting runs in the
     plugin; this asks how it is going once a second. -->
<script>
	let { hc, ondone } = $props();

	let found = $state(null);
	let looking = $state(false);
	let address = $state('');
	let status = $state({ state: 'idle' });
	let error = $state('');
	let lost = $state('');

	async function look() {
		looking = true;
		error = '';
		const r = await hc.action('find_bridges');
		looking = false;
		if (!r.ok) return (error = r.error);
		if (r.data.status === 'error') return (error = String(r.data.error));
		found = r.data.bridges ?? [];
	}
	$effect(() => {
		void look();
	});

	// Each round of asking has its number (`round`); starting, cancelling or
	// closing moves it on, so an answer still on its way from an earlier round
	// neither says anything nor asks again.
	let timer;
	let round = 0;
	const running = (s) => ['looking', 'waiting'].includes(s?.state);
	async function poll(mine = round, opening = false) {
		const r = await hc.query('pair_status');
		if (mine !== round) return;
		// Opened: only a pairing still going is worth showing.
		if (opening && !(r.ok && running(r.data))) return;
		// A failed query says so until one gets through again.
		if (r.ok) {
			status = r.data;
			lost = '';
		} else lost = `Could not ask how pairing is going: ${r.error}`;
		if (running(status)) timer = setTimeout(() => poll(mine), 1000);
	}
	$effect(() => {
		void poll(round, true);
		return () => {
			round++;
			clearTimeout(timer);
		};
	});

	async function start(params) {
		error = '';
		lost = '';
		const mine = ++round;
		clearTimeout(timer);
		const r = await hc.action('pair_start', params);
		if (mine !== round) return;
		if (!r.ok) return (error = r.error);
		if (r.data.status === 'error') return (error = String(r.data.error));
		status = r.data;
		timer = setTimeout(() => poll(mine), 1000);
	}
	// A key already being saved can't be stopped: the plugin answers that it
	// is still going (as it stands after a failed cancel too), so the asking
	// goes on, in a round of its own, until it says Added.
	async function cancel() {
		const mine = ++round;
		clearTimeout(timer);
		const r = await hc.action('pair_cancel');
		if (mine !== round) return;
		if (r.ok) status = r.data;
		else error = `Could not stop pairing: ${r.error}`;
		if (running(status)) timer = setTimeout(() => poll(mine), 1000);
	}

	const step = $derived(
		status.state === 'paired' ? 4 : status.state === 'waiting' ? 3 : status.state === 'looking' ? 2 : 2
	);
	const pressed = $derived(status.state === 'waiting');
</script>

<section class="hc-panel">
	<div class="hc-panel-head"><h2>Add a bridge</h2></div>
	<div class="hc-panel-body pair">
	<div class="flow">
		<ol>
			<li class:done={found !== null}><span>1</span>Look for bridges on the network</li>
			<li class:now={step === 2} class:done={step > 2}><span>2</span>Choose one</li>
			<li class:now={step === 3} class:done={step > 3}><span>3</span>Press its button</li>
			<li class:done={step === 4}><span>4</span>Its lights, rooms and scenes arrive</li>
		</ol>
		{#if error || lost}
			<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error || lost}</span></div>
		{/if}

		{#if status.state === 'waiting' || status.state === 'looking'}
			<p>
				{#if status.state === 'looking'}Reaching the bridge{:else}Press the round button on top of <b>{status.name ?? 'the bridge'}</b>.{/if}
			</p>
			{#if status.state === 'waiting'}
				<div class="bar"><span style:width={`${(status.seconds_left / 90) * 100}%`}></span></div>
				<span class="hc-small hc-num">Waiting for the button · {status.seconds_left} s left</span>
			{/if}
			<span class="hc-toolbar"><button class="hc-btn" onclick={cancel}>Cancel</button></span>
		{:else if status.state === 'paired'}
			<p><span class="hc-state good">Added</span></p>
			<p><b>{status.name}</b> is live, and its lights, rooms and scenes are arriving now.</p>
			<span class="hc-toolbar"><button class="hc-btn go" onclick={() => ondone?.()}>Done</button></span>
		{:else}
			{#if status.state === 'failed'}
				<div class="hc-notice bad"><span class="hc-notice-text">{status.error}</span></div>
			{/if}
			{#if status.state === 'canceled'}<p class="hc-small">Stopped.</p>{/if}
			{#if looking}
				<p class="hc-small" role="status">Looking</p>
			{:else}
				{#if found}
					<span class="hc-small">Found {found.length}{found.some((b) => b.paired) ? ` · ${found.filter((b) => b.paired).length} already added` : ''}</span>
					<ul class="hc-list found">
						{#each found as b (b.bridge_id)}
							<li class="hc-item">
								<span class="hc-item-body">{b.name}<span class="hc-small hc-num">{b.host} · {b.bridge_id}</span></span>
								{#if b.paired}
									<span class="hc-state good">Already added</span>
								{:else}
									<button class="hc-btn small go" onclick={() => start({ bridge_id: b.bridge_id, name: b.name })}>Add</button>
								{/if}
							</li>
						{/each}
					</ul>
				{/if}
				<!-- After a failed look too, when nothing was found. -->
				<span class="hc-toolbar"><button class="hc-btn" onclick={look}>Look again</button></span>
			{/if}
			<details>
				<summary>Not listed? Add one by address</summary>
				<form
					class="hc-toolbar"
					onsubmit={(e) => {
						e.preventDefault();
						if (address.trim()) void start({ host: address.trim() });
					}}
				>
					<input class="hc-input hc-num grow" bind:value={address} placeholder="192.168.1.31" aria-label="The bridge's address" />
					<button class="hc-btn" type="submit">Add</button>
				</form>
			</details>
		{/if}
	</div>

	<svg class="bridge" viewBox="0 0 280 280" role="img" aria-label="A Hue bridge from above, its round button in the middle">
		<rect x="40" y="40" width="200" height="200" rx="44" fill="var(--surface)" stroke="var(--line)" stroke-width="2"></rect>
		<circle cx="140" cy="140" r="46" fill="var(--bg)" stroke="var(--line)" stroke-width="2"></circle>
		{#if pressed}<circle class="ring" cx="140" cy="140" r="58" fill="none" stroke="var(--state-on)" stroke-width="4"></circle>{/if}
		<circle cx="116" cy="210" r="5" fill="var(--state-good)"></circle>
		<circle cx="140" cy="210" r="5" fill={status.state === 'paired' ? 'var(--state-good)' : 'var(--line)'}></circle>
		<circle cx="164" cy="210" r="5" fill="var(--state-good)"></circle>
	</svg>
	</div>
</section>

<style>
	.pair {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-5);
	}
	.flow {
		flex: 1 1 380px;
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		min-width: 0;
	}
	ol {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}
	li:not(.hc-item) {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		font-size: var(--text-body);
	}
	ol li span {
		width: 24px;
		height: 24px;
		border-radius: 50%;
		display: grid;
		place-items: center;
		font-size: var(--text-small);
		font-weight: 700;
		background: var(--surface-2);
		color: var(--ink-muted);
	}
	ol li.now span {
		background: var(--accent);
		color: var(--accent-ink);
	}
	ol li.done span {
		background: var(--state-good-bg);
		color: var(--state-good-ink);
	}
	p {
		margin: 0;
	}
	.bar {
		height: 8px;
		border-radius: var(--r-pill);
		background: var(--surface-2);
		overflow: hidden;
	}
	.bar span {
		display: block;
		height: 100%;
		background: var(--state-on);
		transition: width 1s linear;
	}
	.found {
		border: 1px solid var(--line);
		border-radius: var(--r-m);
	}
	.hc-item-body .hc-small {
		display: block;
	}
	.grow {
		flex: 1;
		min-width: 0;
	}
	summary {
		cursor: pointer;
		font-size: var(--text-body);
	}
	details form {
		margin-top: var(--space-3);
	}
	.bridge {
		width: 220px;
		height: 220px;
		flex: none;
		align-self: center;
		margin: 0 auto;
	}
	.ring {
		animation: pulse 1.6s ease-in-out infinite;
	}
	@keyframes pulse {
		50% {
			opacity: 0.25;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.ring {
			animation: none;
		}
	}
</style>
