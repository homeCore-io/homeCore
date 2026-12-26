<svelte:options customElement={{ tag: 'hc-nuheat-page', props: { host: { type: 'Object' } } }} />

<!-- hc-nuheat's Overview: whether it is signed in to NuHeat, as whom and
     until when, how its thermostats are doing in figures, and the way to
     sign in. The thermostats themselves are on the Devices tab
     (Devices.svelte). Signing in goes
     to NuHeat's own site; NuHeat sends the browser to homecore.io, which sends
     it back here with a code, and this page hands that to the plugin. Its
     settings are the app's Settings tab. -->
<script>
	import { adopt, noteOf as note, offline, readStatus, thermostatRows } from './lib/nuheat.js';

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

	// ---- coming back from NuHeat (through homecore.io) ----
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

	const noteOf = (t) => note(alerts, t);
	const toDevices = (chip) =>
		hc.ui.navigate(`/settings/plugins/${encodeURIComponent(hc.pluginId)}?tab=devices${chip ? `&show=${chip}` : ''}`);

	const rows = $derived(thermostatRows(status, devices, (d) => hc.devices.label(d)));
	const away = $derived(rows.filter((r) => offline(r.t, r.d)));
	const noted = $derived(rows.filter((r) => !!noteOf(r.t)));
	// The Thermostats figure already says which are offline; the notice is for the other reasons.
	const told = $derived(noted.filter((r) => !offline(r.t, r.d)));
	const nameOf = (r) => r.t.name || (r.d ? hc.devices.label(r.d) : '') || r.t.serial || 'A thermostat';
	const reports = $derived(rows.some((r) => typeof r.d?.attributes?.hvac_action === 'string'));
	const heating = $derived(rows.filter((r) => r.d?.attributes?.hvac_action === 'heating'));
	// One with `show` opens the Devices tab: '' for all of it, or narrowed to that chip.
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
		<section class="hc-stats" aria-label="NuHeat at a glance">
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

<!-- TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
     a plugin's own screen, so the devices are drawn here, below Overview. -->
{#if !customElements.get('hc-list-tools')}<hc-nuheat-devices host={hc}></hc-nuheat-devices>{/if}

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
