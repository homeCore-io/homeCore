<svelte:options customElement={{ tag: 'hc-mysa-page', props: { host: { type: 'Object' } } }} />

<!-- hc-mysa's Overview: whether it is signed in to Mysa and until when, how
     its thermostats are doing in figures, and the way to sign in. The
     thermostats themselves are on the Devices tab (Devices.svelte). Signing in goes to Mysa's
     own site; Mysa sends the browser to homecore.io, which sends it back here
     with a code, and this page hands that to the plugin. Its settings are the
     app's Settings tab. -->
<script>
	import { adopt, noteOf as note, offline, readStatus, thermostatRows } from './lib/mysa.js';

	/** @type {{ host: import('../../../../sdk/ui/index.js').Host }} */
	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let status = $state(null);
	let trouble = $state('');
	async function load() {
		const r = await readStatus(hc);
		if (r.ok) {
			status = r.status;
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
	// A sign-out or a refresh that didn't work.
	let error = $state('');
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
		error = '';
		const r = await hc.action('sign_out', {});
		if (r.ok) said = 'Signed out.';
		else error = `Couldn't sign out: ${r.error || 'the plugin gave no reason'}`;
		void load();
	}

	let refreshing = $state(false);
	async function refresh() {
		refreshing = true;
		error = '';
		const r = await hc.action('refresh', {});
		if (!r.ok) error = `Couldn't refresh: ${r.error || 'the plugin gave no reason'}`;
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

	const noteOf = (t) => note(alerts, t);
	const toDevices = (chip) =>
		hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices${chip ? `&show=${chip}` : ''}`);

	const rows = $derived(thermostatRows(status, devices, (d) => hc.devices.label(d)));
	const away = $derived(rows.filter((r) => offline(r.t, r.d)));
	const noted = $derived(rows.filter((r) => !!noteOf(r.t)));
	// The Thermostats figure already says which are offline; the notice is for the other reasons.
	const told = $derived(noted.filter((r) => !offline(r.t, r.d)));
	const nameOf = (r) => r.t.name || (r.d ? hc.devices.label(r.d) : '') || r.t.mysa_id || 'A thermostat';
	const reports = $derived(rows.some((r) => typeof r.d?.attributes?.hvac_action === 'string'));
	const heating = $derived(rows.filter((r) => r.d?.attributes?.hvac_action === 'heating'));
	// One with `show` opens the Devices tab: '' for all of it, or narrowed to that chip.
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
									detail: !rows.length ? 'None yet' : away.length ? `${away.map(nameOf).join(', ')} offline` : 'All answering',
									bad: away.length > 0,
									show: away.length ? 'offline' : ''
								},
								...(reports
									? [{ label: 'Heating now', value: heating.length, detail: heating.length ? heating.map((r) => r.t.name).filter(Boolean).join(', ') : 'Nothing is calling for heat', show: heating.length ? 'heating' : undefined }]
									: []),
								{
									label: 'Needs a look',
									value: noted.length,
									detail: noted.length ? noted.map(nameOf).join(', ') : 'Nothing',
									bad: noted.length > 0,
									show: noted.length ? 'look' : undefined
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
				{#snippet figure()}
					<span class="hc-eyebrow">{s.label}</span>
					<span class="hc-stat-value">{s.value}</span>
					{#if s.detail}<span class="hc-small">{s.detail}</span>{/if}
				{/snippet}
				{#if s.show !== undefined}
					<button type="button" class="hc-stat" class:bad={s.bad} onclick={() => toDevices(s.show)}>{@render figure()}</button>
				{:else}
					<div class="hc-stat" class:bad={s.bad}>{@render figure()}</div>
				{/if}
			{/each}
		</section>
	{/if}

	{#if trouble}<div class="hc-notice bad" role="status"><span class="hc-notice-text">{trouble}</span></div>{/if}
	{#if busy}<div class="hc-notice" role="status"><span class="hc-notice-text">{busy}</span></div>{/if}
	{#if failed}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">Couldn't link: {failed}</span></div>{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if said}<div class="hc-notice" role="status"><span class="hc-notice-text">{said}</span></div>{/if}

	{#if status === null}
		{#if !trouble}<div class="hc-empty"><span>Asking the plugin…</span></div>{/if}
	{:else}
		{#if status.linked && told.length}
			<div class="hc-notice bad">
				<span class="hc-notice-text"
					>{told.length === 1 ? `${nameOf(told[0])} needs a look` : `${told.length} thermostats need a look`}<span class="hc-small"
						>{told.length === 1 ? noteOf(told[0].t) : told.map((r) => `${nameOf(r)}: ${noteOf(r.t)}`).join(' · ')}</span
					></span
				>
				<button class="hc-btn small" onclick={() => toDevices('look')}>Show {told.length === 1 ? 'it' : 'them'}</button>
			</div>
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

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-mysa-devices host={hc}></hc-mysa-devices>{/if}

<style>
	/* A figure that opens the Devices tab is still a figure. */
	button.hc-stat {
		color: inherit;
		font: inherit;
		text-align: left;
		cursor: pointer;
	}
	button.hc-stat:hover {
		border-color: var(--line-strong);
	}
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
	.hc-item-body .hc-small,
	.hc-notice-text .hc-small {
		display: block;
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
</style>
