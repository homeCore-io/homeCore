<svelte:options customElement={{ tag: 'hc-mysa-page', props: { host: { type: 'Object' } } }} />

<!-- hc-mysa's page: whether it is signed in to Mysa and until when, the
     thermostats it found, and the way to sign in. Signing in goes to Mysa's
     own site; Mysa sends the browser to homecore.io, which sends it back here
     with a code, and this page hands that to the plugin. Its settings are the
     app's Settings tab. -->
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

	// ---- coming back from Mysa (through homecore.io) ----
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
		busy = 'Checking your sign-in with Mysa…';
		failed = '';
		said = '';
		const r = await hc.action('complete_link', params);
		busy = '';
		if (r.ok && r.data.status !== 'error') {
			said =
				typeof r.data.thermostats === 'number'
					? `Linked. Mysa shared ${r.data.thermostats} thermostat${r.data.thermostats === 1 ? '' : 's'}.`
					: 'Linked.';
			pasting = false;
			pasted = '';
		} else failed = r.ok ? r.data.error : r.error;
		void load();
	}

	// ---- going to Mysa ----
	async function link() {
		busy = 'Opening Mysa…';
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

	// homecore.io sends Mysa's answer back only to a home network (the same
	// rule as the plugin's at_home), and only once Mysa has registered it.
	function atHome(loc) {
		const host = loc.hostname.replace(/^\[|\]$/g, '').toLowerCase();
		if (host === 'localhost' || host === '::1') return true;
		if (/^f[cd][0-9a-f]{0,2}:/.test(host)) return true;
		const m = host.match(/^(\d+)\.(\d+)\.(\d+)\.(\d+)$/);
		if (m) {
			const a = +m[1], b = +m[2];
			return a === 10 || a === 127 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168);
		}
		return /^[a-z0-9-]+(\.[a-z0-9-]+)*\.(local|home\.arpa|internal)$/.test(host);
	}
	const viaRelay = $derived(!!status?.relay_ready && atHome(location));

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
			title: 'Sign out of Mysa?',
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
	const daysLeft = (iso) => Math.ceil((Date.parse(iso) - now) / 86_400_000);
	const soon = $derived(status?.relink_due ? daysLeft(status.relink_due) <= 5 : false);

	const deviceOf = (id) => devices.find((d) => d.device_id === id);
	// Whole degrees in °F, as the Mysa app and the thermostat card show them;
	// half degrees in °C, Mysa's own steps.
	const show = (v) => {
		const r = hc?.units ? hc.units.show(v, '°C') : { value: v, unit: '°C' };
		const n = r.unit === '°F' ? Math.round(r.value) : Math.round(r.value * 2) / 2;
		return `${n}${r.unit}`;
	};
	const tempOf = (d) => (typeof d?.attributes?.temperature === 'number' ? show(d.attributes.temperature) : '');
	const targetOf = (d) => {
		const a = d?.attributes ?? {};
		if (a.hvac_mode === 'off') return 'Off';
		if (a.hvac_mode === 'auto' && typeof a.heat_setpoint === 'number' && typeof a.cool_setpoint === 'number')
			return `Heat ${show(a.heat_setpoint)}, cool ${show(a.cool_setpoint)}`;
		const target = a.hvac_mode === 'cool' ? a.cool_setpoint : a.heat_setpoint;
		return typeof target === 'number' ? show(target) : '';
	};
	const offline = (t, d) => t.connected === false || d?.available === false;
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
	const noteOf = (t) =>
		alerts.find((a) => a.device_id === t.device_id)?.reason ??
		(t.connected === false ? 'Offline' : t.described === false ? 'Read-only for now' : '');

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
					{ label: 'Account', value: !status.configured ? 'Waiting for a client id' : status.linked ? 'Signed in' : 'Not signed in', detail: !status.configured ? 'See Settings' : !status.linked ? 'Link the account below' : status.relink_due ? `Sign in again by ${day(status.relink_due)}` : 'Linked', bad: !status.linked },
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
		<section class="hc-stats" aria-label="Mysa at a glance">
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
									<td><button class="name">{t.name || t.mysa_id}</button>{#if d?.room}<span class="hc-small">{d.room}</span>{/if}</td>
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
				<h2>Mysa account</h2>
				<span class="hc-state tag {!status.configured ? 'off' : !status.linked ? 'bad' : soon ? 'on' : 'good'}">{!status.configured ? 'Waiting for a client id' : status.linked ? 'Signed in' : 'Not signed in'}</span>
			</div>
			<div class="hc-panel-body acct">
				{#if !status.configured}
					<p class="hc-small">
						This build of the plugin has no Mysa client id. If Mysa issued you a client of your own, enter its id in
						Settings.
					</p>
				{:else if status.linked}
					{#if status.relink_due}
						<dl class="hc-kv">
							<dt>Sign in again by</dt>
							<dd class:soon>
								{day(status.relink_due)}{#if soon}{' '}({daysLeft(status.relink_due) <= 0 ? 'now' : `${daysLeft(status.relink_due)} days`}){/if}
							</dd>
						</dl>
					{/if}
					<p class="hc-small">
						Mysa ends a sign-in 30 days after it's made. Signing in again takes a minute and starts another 30.
					</p>
				{:else}
					<p class="hc-small">
						Sign in with your Mysa account, the one the Mysa app uses, and choose Allow. You type your password on
						Mysa's own site, never here.
					</p>
				{/if}
				{#if admin && status.configured}
					<div class="acts">
						<button class="hc-btn{status.linked && !soon ? '' : ' go'}" disabled={!!busy} onclick={viaRelay ? link : linkByPasting}>
							{status.linked ? 'Sign in again' : 'Link Mysa account'}
						</button>
					</div>
					{#if viaRelay}
						<details bind:open={pasting}>
							<summary class="hc-small">Can't come back to this page from Mysa?</summary>
							<p class="hc-small">
								Sign in in a new tab instead. Mysa then sends that tab to an address that won't load; that's expected.
								Copy the whole address from its address bar and paste it here within a minute: Mysa's code doesn't
								last longer.
							</p>
							<div class="acts">
								<button class="hc-btn small" onclick={linkByPasting}>Open Mysa in a new tab</button>
							</div>
							<div class="acts">
						<input class="hc-input paste" placeholder="http://127.0.0.1:8127/mysa/callback?code=…" bind:value={pasted} aria-label="The address you landed on" />
						<button class="hc-btn go" disabled={!pasted.trim() || !!busy} onclick={() => finish({ pasted: pasted.trim() })}>Link</button>
					</div>
						</details>
					{:else if !status.linked || pasting}
						<p class="hc-small">
							Mysa opens in a new tab. After you sign in and choose Allow, it sends that tab to an address that won't
							load; that's expected. Copy the whole address from its address bar and paste it here within a minute:
							Mysa's code doesn't last longer.
						</p>
						{#if pasting}
							<div class="acts">
						<input class="hc-input paste" placeholder="http://127.0.0.1:8127/mysa/callback?code=…" bind:value={pasted} aria-label="The address you landed on" />
						<button class="hc-btn go" disabled={!pasted.trim() || !!busy} onclick={() => finish({ pasted: pasted.trim() })}>Link</button>
					</div>
						{/if}
					{/if}
				{:else if status.configured}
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
							>Read everything again<span class="hc-small">Asks Mysa for every thermostat now, without waiting for the next check.</span></span
						>
						<button class="hc-btn small" disabled={refreshing} onclick={refresh}>{refreshing ? 'Refreshing' : 'Refresh now'}</button>
					</li>
					<li class="hc-item">
						<span class="hc-item-body"
							>Sign out of Mysa<span class="hc-small"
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
		This page comes with the Mysa plugin. {status?.own_client
			? "It signs in with your own Mysa client, from its settings."
			: "It signs in as homeCore's Mysa client."}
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
	.soon {
		color: var(--state-on-ink);
		font-weight: 600;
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
