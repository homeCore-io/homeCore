<svelte:options customElement={{ tag: 'hc-nuheat-page', props: { host: { type: 'Object' } } }} />

<!-- hc-nuheat's page: whether it is signed in to NuHeat, as whom and until
     when, the thermostats it found, and the way to sign in. Signing in goes
     to NuHeat's own site; NuHeat sends the browser to homecore.io, which sends
     it back here with a code, and this page hands that to the plugin. Its
     settings are the app's Settings tab. -->
<script>
	/** @type {{ host: import('../../../../sdk/ui/index.js').Host }} */
	let { host: hc } = $props();
	const me = $host();

	// The app's shared parts (hc-panel, hc-btn, hc-state, …) in this shadow root.
	$effect(() => {
		const root = me?.shadowRoot;
		const sheet = hc?.theme?.sheet;
		if (root && sheet && !root.adoptedStyleSheets.includes(sheet))
			root.adoptedStyleSheets = [sheet, ...root.adoptedStyleSheets];
	});

	let status = $state(null);
	let trouble = $state('');
	async function load() {
		const r = await hc.query('status', {});
		if (r.ok) {
			status = r.data.result ?? r.data;
			trouble = '';
		} else trouble = r.error;
	}
	$effect(() => {
		if (!hc) return;
		void load();
		const t = setInterval(load, 30_000);
		return () => clearInterval(t);
	});

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	let alerts = $state([]);
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list ?? [])));

	const admin = $derived(hc?.me?.isAdmin ?? false);

	// ---- coming back from NuHeat (through homecore.io) ----
	let busy = $state('');
	let said = $state('');
	let failed = $state('');
	let finished = false;
	$effect(() => {
		if (!hc || finished) return;
		const q = new URLSearchParams(location.search);
		if (!q.has('state') || !(q.has('code') || q.has('error'))) return;
		finished = true;
		void finish({
			code: q.get('code') ?? undefined,
			state: q.get('state') ?? undefined,
			error: q.get('error') ?? undefined
		});
		// The code is spent either way; it shouldn't stay in the address.
		const clean = new URL(location.href);
		for (const k of ['code', 'state', 'error', 'error_description', 'scope', 'session_state', 'iss'])
			clean.searchParams.delete(k);
		hc.ui.navigate(`${clean.pathname}${clean.search}`);
	});

	async function finish(params) {
		busy = 'Checking your sign-in with NuHeat…';
		failed = '';
		said = '';
		const r = await hc.action('complete_link', params);
		busy = '';
		if (r.ok && r.data.status !== 'error') {
			said = r.data.account ? `Linked to ${r.data.account}.` : 'Linked.';
			pasting = false;
			pasted = '';
		} else failed = r.ok ? r.data.error : r.error;
		void load();
	}

	// ---- going to NuHeat ----
	async function link() {
		busy = 'Opening NuHeat…';
		failed = '';
		const back = `${location.origin}${location.pathname}`;
		const r = await hc.action('begin_link', { via: 'relay', return_to: back });
		if (!r.ok || r.data.status === 'error' || !r.data.url) {
			busy = '';
			failed = r.ok ? (r.data.error ?? 'The plugin gave no address.') : r.error;
			return;
		}
		location.assign(r.data.url);
	}

	// The fallback: sign in in another tab, paste the address back.
	let pasting = $state(false);
	let pasted = $state('');
	async function linkByPasting() {
		failed = '';
		// Opened now, in the click itself: Safari blocks a tab opened after a wait.
		const tab = window.open('', '_blank');
		const r = await hc.action('begin_link', { via: 'loopback' });
		if (!r.ok || r.data.status === 'error' || !r.data.url) {
			tab?.close();
			failed = r.ok ? (r.data.error ?? 'The plugin gave no address.') : r.error;
			return;
		}
		pasting = true;
		if (tab) {
			tab.opener = null;
			tab.location.href = r.data.url;
		} else window.open(r.data.url, '_blank', 'noopener');
	}

	async function signOut() {
		const go = await hc.ui.confirm({
			title: 'Sign out of NuHeat?',
			body: 'The thermostats stay in homeCore, without readings or control, until you link again.',
			go: 'Sign out',
			danger: true
		});
		if (!go) return;
		await hc.action('sign_out', {});
		said = 'Signed out.';
		void load();
	}

	let refreshing = $state(false);
	async function refresh() {
		refreshing = true;
		await hc.action('refresh', {});
		setTimeout(() => {
			refreshing = false;
			void load();
		}, 3000);
	}

	// ---- saying when ----
	let now = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 60_000);
		return () => clearInterval(t);
	});
	const day = (iso) =>
		new Date(iso).toLocaleDateString(undefined, { month: 'long', day: 'numeric' });

	const deviceOf = (id) => devices.find((d) => d.device_id === id);
	const show = (v) => (hc?.units ? hc.units.show(v, '°C').text : `${Math.round(v * 10) / 10}°C`);
	const tempOf = (d) => (typeof d?.attributes?.temperature === 'number' ? show(d.attributes.temperature) : '');
	const targetOf = (d) => (typeof d?.attributes?.setpoint === 'number' ? show(d.attributes.setpoint) : '');
	const offline = (t, d) => d?.available === false;
	// What it is doing, as a tone and a word: amber heats, blue cools.
	const MODES = { heat: 'Heat', cool: 'Cool', auto: 'Auto', dry: 'Dry', fan_only: 'Fan' };
	const doing = (t, d) => {
		const a = d?.attributes ?? {};
		if (offline(t, d)) return ['bad', 'Offline'];
		if (a.hvac_action === 'heating') return ['on', 'Heating'];
		if (a.hvac_action === 'cooling') return ['info', 'Cooling'];
		if (a.hvac_mode === 'off') return ['off', 'Off'];
		if (a.hvac_action === 'idle') return ['off', 'Idle'];
		return ['off', MODES[a.hvac_mode] ?? 'Idle'];
	};
	const noteOf = (t) => alerts.find((a) => a.device_id === t.device_id)?.reason ?? t.fault ?? '';

	const rows = $derived((status?.thermostats ?? []).map((t) => ({ t, d: deviceOf(t.device_id) })));
	const away = $derived(rows.filter((r) => offline(r.t, r.d)));
	const noted = $derived(rows.filter((r) => !!noteOf(r.t)));
	const reports = $derived(rows.some((r) => typeof r.d?.attributes?.hvac_action === 'string'));
	const heating = $derived(rows.filter((r) => r.d?.attributes?.hvac_action === 'heating'));
	const many = (n, one) => `${n} ${one}${n === 1 ? '' : 's'}`;
	const stats = $derived(
		status === null
			? []
			: [
					{ label: 'Account', value: status.linked ? 'Signed in' : 'Not signed in', detail: !status.linked ? 'Link the account below' : status.account || 'Linked', bad: !status.linked },
					...(status.linked
						? [
								{
									label: 'Thermostats',
									value: rows.length,
									detail: !rows.length ? 'None yet' : away.length ? `${away.length} offline` : 'All answering',
									bad: away.length > 0
								},
								...(reports
									? [{ label: 'Heating now', value: heating.length, detail: heating.length ? heating.map((r) => r.t.name).filter(Boolean).join(', ') : 'Nothing is calling for heat' }]
									: []),
								{
									label: 'Needs a look',
									value: noted.length,
									detail: noted.length ? many(noted.length, 'thermostat') : 'Nothing',
									bad: noted.length > 0
								}
							]
						: [])
				]
	);
</script>

<div class="page">
	{#if stats.length}
		<section class="hc-stats" aria-label="NuHeat at a glance">
			{#each stats as s (s.label)}
				<div class="hc-stat" class:bad={s.bad}>
					<span class="hc-eyebrow">{s.label}</span>
					<span class="hc-stat-value">{s.value}</span>
					{#if s.detail}<span class="hc-small">{s.detail}</span>{/if}
				</div>
			{/each}
		</section>
	{/if}

	{#if trouble}<div class="hc-notice bad" role="status"><span class="hc-notice-text">{trouble}</span></div>{/if}
	{#if busy}<div class="hc-notice" role="status"><span class="hc-notice-text">{busy}</span></div>{/if}
	{#if failed}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">Couldn't link: {failed}</span></div>{/if}
	{#if said}<div class="hc-notice" role="status"><span class="hc-notice-text">{said}</span></div>{/if}

	{#if status === null}
		{#if !trouble}<div class="hc-empty"><span>Asking the plugin…</span></div>{/if}
	{:else}
		{#if status.linked}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Thermostats</h2>
					<span class="hc-small">Open one to change it</span>
				</div>
				{#if rows.length === 0}
					<div class="hc-empty">
						<strong>None yet</strong>
						<span>They appear within a minute or two of signing in.</span>
					</div>
				{:else}
					<table class="hc-data hc-table">
						<thead>
							<tr><th scope="col">Thermostat</th><th scope="col">Now</th><th scope="col">Set to</th><th scope="col">Doing</th><th scope="col">Note</th></tr>
						</thead>
						<tbody>
							{#each rows as { t, d } (t.device_id)}
								{@const [tone, words] = doing(t, d)}
								{@const f = noteOf(t)}
								<!-- The name is the button; a click anywhere on the row reaches it too. -->
								<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
								<tr onclick={() => hc.ui.openDevice(t.device_id)}>
									<td><button class="name">{t.name || t.serial}</button>{#if d?.room}<span class="hc-small">{d.room}</span>{/if}</td>
									<td>{#if tempOf(d)}<span class="temp">{tempOf(d)}</span>{:else}<span class="hc-small">No reading yet</span>{/if}</td>
									<td>{targetOf(d) || 'Not set'}</td>
									<td><span class="hc-state {tone}">{words}</span></td>
									<td class:trouble={!!f}>{f || 'Nothing'}</td>
								</tr>
							{/each}
						</tbody>
					</table>
				{/if}
			</section>
		{/if}

		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>NuHeat account</h2>
				<span class="hc-state tag {status.linked ? 'good' : 'bad'}">{status.linked ? 'Signed in' : 'Not signed in'}</span>
			</div>
			<div class="hc-panel-body acct">
				{#if status.linked}
					{#if status.account || status.linked_at}
						<dl class="hc-kv">
							{#if status.account}<dt>Account</dt><dd>{status.account}</dd>{/if}
							{#if status.linked_at}<dt>Since</dt><dd>{day(status.linked_at)}</dd>{/if}
						</dl>
					{/if}
					<p class="hc-small">It stays signed in while homeCore runs. If homeCore is off for 15 days, sign in again.</p>
				{:else}
					<p class="hc-small">
						Sign in with your NuHeat account, the one the NuHeat app uses. You type your password on NuHeat's own
						site, never here.
					</p>
				{/if}
				{#if admin}
					<div class="acts">
						<button class="hc-btn{status.linked ? '' : ' go'}" disabled={!!busy} onclick={link}>
							{status.linked ? 'Sign in again' : 'Link NuHeat account'}
						</button>
					</div>
					<details bind:open={pasting}>
						<summary class="hc-small">Can't come back to this page from NuHeat?</summary>
						<p class="hc-small">
							Sign in in a new tab instead. NuHeat then sends that tab to an address that won't load; that's expected.
							Copy the whole address from its address bar and paste it here.
						</p>
						<div class="acts">
							<button class="hc-btn small" onclick={linkByPasting}>Open NuHeat in a new tab</button>
						</div>
						<div class="acts">
						<input class="hc-input paste" placeholder="http://127.0.0.1:8127/nuheat/callback?code=…" bind:value={pasted} aria-label="The address you landed on" />
						<button class="hc-btn go" disabled={!pasted.trim() || !!busy} onclick={() => finish({ pasted: pasted.trim() })}>Link</button>
					</div>
					</details>
				{:else}
					<p class="hc-small">An admin links the account.</p>
				{/if}
			</div>
		</section>

		{#if admin && status.linked}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Upkeep</h2>
					<span class="hc-small">Rarely needed</span>
				</div>
				<ul class="hc-list">
					<li class="hc-item">
						<span class="hc-item-body"
							>Read everything again<span class="hc-small">Asks NuHeat for every thermostat now, without waiting for the next check.</span></span
						>
						<button class="hc-btn small" disabled={refreshing} onclick={refresh}>{refreshing ? 'Refreshing' : 'Refresh now'}</button>
					</li>
					<li class="hc-item">
						<span class="hc-item-body"
							>Sign out of NuHeat<span class="hc-small"
								>The thermostats stay in homeCore, without readings or control, until you link again.</span
							></span
						>
						<button class="hc-btn small danger" onclick={signOut}>Sign out</button>
					</li>
				</ul>
			</section>
		{/if}
	{/if}

	<p class="hc-small foot">
		This page comes with the NuHeat plugin. {status?.own_client
			? "It signs in with your own NuHeat client, from its settings."
			: "It signs in as homeCore's NuHeat client."}
	</p>
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-panel {
		overflow: hidden;
	}
	.hc-item-body .hc-small {
		display: block;
	}
	tbody tr {
		cursor: pointer;
	}
	tbody tr:hover {
		background: var(--surface-2);
	}
	.name {
		display: block;
		max-width: 100%;
		padding: 0;
		border: 0;
		background: none;
		color: inherit;
		font: inherit;
		font-weight: 600;
		text-align: left;
		overflow-wrap: anywhere;
		cursor: pointer;
	}
	/* The reading is the row's headline. */
	.temp {
		font-size: var(--text-title, 22px);
		line-height: 28px;
		font-weight: 600;
		white-space: nowrap;
	}
	.trouble {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	.acct {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.acct p {
		margin: 0;
	}
	.acct .hc-kv {
		padding: 0;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
	}
	details {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}
	details[open] > summary {
		margin-bottom: var(--space-2);
	}
	details > :not(summary) {
		margin-top: var(--space-2);
	}
	summary {
		cursor: pointer;
		min-height: 32px;
		display: flex;
		align-items: center;
	}
	.paste {
		flex: 1 1 220px;
		min-width: 0;
	}
	.foot {
		margin: 0;
	}
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
	}
</style>
