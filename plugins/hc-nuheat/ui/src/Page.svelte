<svelte:options customElement={{ tag: 'hc-nuheat-page', props: { host: { type: 'Object' } } }} />

<!-- hc-nuheat's Overview: every floor as a dial (what it reads against what
     it is set to, lit while it heats) with its last 24 hours and whether it
     follows its schedule or holds; how many heat, are offline or need a
     look; and the NuHeat account, drawn, with the way to sign in. The whole
     list, to search and sort, is the Devices tab (Devices.svelte). Signing in goes
     to NuHeat's own site; NuHeat sends the browser to homecore.io, which sends
     it back here with a code, and this page hands that to the plugin. Its
     settings are the app's Settings tab. -->
<script>
	import Link from './lib/Link.svelte';
	import Tile from './lib/Tile.svelte';
	import { adopt, doing, noteOf as note, offline, readStatus, scheduleOf, show, targetC, thermostatRows } from './lib/nuheat.js';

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
	// Units: the tiles read them through `showC`, and draw again when the person changes them.
	let unitsTick = $state(0);
	$effect(() => hc?.units?.subscribe?.(() => unitsTick++));
	const showC = (c) => (void unitsTick, show(hc, c));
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
	const plural = (n, one, many = `${one}s`) => (n === 1 ? one : many);
	const list = (names) => names.filter(Boolean).join(', ');

	// One tile per thermostat homeCore holds, as plain values: a tile draws
	// again only where one of its own changed.
	const clock = (t) => {
		const d = new Date(t);
		const today = d.toDateString() === new Date(now).toDateString();
		const hour12 = hc?.units?.clock ? { hour12: hc.units.clock === '12h' } : {};
		return `${today ? '' : `${d.toLocaleDateString(undefined, { weekday: 'long' })} `}${d.toLocaleTimeString(undefined, { hour: 'numeric', minute: '2-digit', ...hour12 })}`;
	};
	const tiles = $derived(
		rows
			.filter((r) => r.d)
			.map((r) => {
				const a = r.d.attributes ?? {};
				const gone = offline(r.t, r.d);
				const [tag, word] = doing(r.t, r.d);
				return {
					id: r.t.device_id,
					name: hc.devices.label(r.d),
					room: r.d.room ?? '',
					tone: gone ? 'away' : a.hvac_mode === 'off' ? 'off' : 'heat',
					active: !gone && a.hvac_action === 'heating',
					tag,
					word,
					dialWord: gone ? 'No answer' : a.hvac_mode === 'off' ? 'Off' : '',
					tempC: a.temperature,
					targetC: targetC(r.d),
					line: scheduleOf(r.d, clock),
					note: noteOf(r.t)
				};
			})
	);
	// Listed by NuHeat, not in homeCore yet.
	const coming = $derived(rows.filter((r) => !r.d));
	const linkState = $derived(status === null ? 'idle' : status.linked ? 'good' : 'bad');
</script>

{#snippet account()}
	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>NuHeat account</h2>
			<span class="hc-state tag {status.linked ? 'good' : 'bad'}">{status.linked ? 'Signed in' : 'Not signed in'}</span>
		</div>
		<div class="hc-panel-body acct">
			<div class="who">
				<Link state={linkState} />
				<div class="said">
					<strong>{status.linked ? status.account || 'Signed in' : 'homeCore is not linked to NuHeat'}</strong>
					<span class="chips">
						{#if status.linked && status.linked_at}<span class="hc-chip">Since {day(status.linked_at)}</span>{/if}
						<span class="hc-chip">{status.own_client ? 'Your own NuHeat client' : "homeCore's NuHeat client"}</span>
					</span>
					{#if status.linked}
						<span class="hc-small">It stays signed in while homeCore runs. If homeCore is off for 15 days, sign in again.</span>
					{:else}
						<span class="hc-small"
							>Sign in with your NuHeat account, the one the NuHeat app uses. You type your password on NuHeat's own
							site, never here.</span
						>
					{/if}
				</div>
			</div>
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
{/snippet}

<div class="page">
	{#if trouble}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text"
				>The plugin didn't answer "status": {trouble}<span class="hc-small"
					>So the account isn't shown, and the thermostats are as homeCore last heard them. Trying again every 30 seconds.</span
				></span
			>
		</div>
	{/if}
	{#if busy}<div class="hc-notice" role="status"><span class="hc-notice-text">{busy}</span></div>{/if}
	{#if failed}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">Couldn't link: {failed}</span></div>{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if said}<div class="hc-notice" role="status"><span class="hc-notice-text">{said}</span></div>{/if}

	{#if status === null && !trouble && !rows.length}
		<div class="hc-empty"><span>Asking the plugin…</span></div>
	{/if}

	{#if status && !status.linked}{@render account()}{/if}

	{#if rows.length || status?.linked}
		<section class="hc-panel hero">
			<div class="lead">
				<span class={['livetag', { off: !status?.linked }]}><i></i>{status === null ? (trouble ? 'No answer from the plugin' : 'Asking') : status.linked ? 'Signed in' : 'Not signed in'}</span>
				{#if !rows.length}
					<h2 class="big">No thermostats yet</h2>
					<p class="hc-small">NuHeat shared none with this account so far.{admin ? ' Refresh now, under Upkeep, asks again.' : ''}</p>
				{:else}
					{#if heating.length}
						<h2 class="big"><b>{heating.length} of {rows.length}</b> {plural(rows.length, 'floor')} heating</h2>
					{:else if reports}
						<h2 class="big">No floor is heating</h2>
					{:else}
						<h2 class="big">{rows.length} {plural(rows.length, 'thermostat')}</h2>
					{/if}
					<p class="hc-small">
						{heating.length ? `${list(heating.map(nameOf))} ${plural(heating.length, 'is', 'are')} calling for heat.` : reports ? 'Nothing is calling for heat.' : ''}
						{away.length ? `${list(away.map(nameOf))} ${plural(away.length, 'is', 'are')} offline.` : 'All answering.'}
					</p>
				{/if}
				<div class="acts">
					<button class="hc-btn" onclick={() => toDevices('')}>All thermostats</button>
				</div>
			</div>
			{#if rows.length}
				<div class="figs" aria-label="NuHeat at a glance">
					<button type="button" class="fig" class:bad={away.length > 0} onclick={() => toDevices(away.length ? 'offline' : '')}>
						<span class="hc-stat-value">{rows.length}</span>
						<span class="hc-eyebrow">{plural(rows.length, 'Thermostat')}</span>
						<span class="hc-small">{away.length ? `${away.length} offline` : 'All answering'}</span>
					</button>
					{#if reports}
						<button type="button" class="fig" class:on={heating.length > 0} disabled={!heating.length} onclick={() => toDevices('heating')}>
							<span class="hc-stat-value">{heating.length}</span>
							<span class="hc-eyebrow">Heating now</span>
							<span class="hc-small">{heating.length ? list(heating.map(nameOf)) : 'None'}</span>
						</button>
					{/if}
					<button type="button" class="fig" class:bad={noted.length > 0} disabled={!noted.length} onclick={() => toDevices('look')}>
						<span class="hc-stat-value">{noted.length}</span>
						<span class="hc-eyebrow">Needs a look</span>
						<span class="hc-small">{noted.length ? list(noted.map(nameOf)) : 'Nothing'}</span>
					</button>
				</div>
			{/if}
		</section>
	{/if}

	{#if told.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{told.length === 1 ? `${nameOf(told[0])} needs a look` : `${told.length} thermostats need a look`}<span class="hc-small"
					>{told.length === 1 ? noteOf(told[0].t) : told.map((r) => `${nameOf(r)}: ${noteOf(r.t)}`).join(' · ')}</span
				></span
			>
			<button class="hc-btn small" onclick={() => toDevices('look')}>Show {told.length === 1 ? 'it' : 'them'}</button>
		</div>
	{/if}

	{#if tiles.length}
		<div class="tiles">
			{#each tiles as t (t.id)}
				<Tile {hc} deviceId={t.id} name={t.name} room={t.room} tone={t.tone} active={t.active} tag={t.tag} word={t.word} dialWord={t.dialWord} caption="floor" tempC={t.tempC} targetC={t.targetC} show={showC} line={t.line} note={t.note} runAttr="hvac_action" runOn="heating" />
			{/each}
		</div>
	{/if}
	{#if coming.length}
		<p class="hc-small foot">NuHeat also lists {list(coming.map(nameOf))}. {plural(coming.length, 'It appears', 'They appear')} here once homeCore has read {plural(coming.length, 'it', 'them')}.</p>
	{/if}

	{#if status?.linked}
		<div class="pair">
			{@render account()}
			{#if admin}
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
		</div>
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
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
		container-type: inline-size;
	}
	.hc-panel {
		overflow: hidden;
	}
	.hc-item-body .hc-small,
	.hc-notice-text .hc-small {
		display: block;
	}
	/* The summary: what is happening in words, and the figures beside it. */
	.hero {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: var(--space-5);
		align-items: center;
		padding: var(--space-6);
		background:
			radial-gradient(110% 150% at 100% 0%, color-mix(in srgb, var(--state-on) 13%, transparent), transparent 60%),
			radial-gradient(90% 120% at 0% 100%, color-mix(in srgb, var(--accent) 9%, transparent), transparent 55%), var(--surface);
	}
	@container (min-width: 760px) {
		.hero {
			grid-template-columns: minmax(0, 1fr) auto;
		}
		.fig {
			max-width: 220px;
		}
	}
	.lead {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
		align-items: flex-start;
		min-width: 0;
	}
	.lead p {
		margin: 0;
	}
	.big {
		margin: 0;
		font-size: var(--text-title);
		line-height: 1.15;
	}
	.big b {
		color: var(--state-on-ink);
	}
	.livetag {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
		font-size: var(--text-label);
		font-weight: 700;
		letter-spacing: 0.08em;
		text-transform: uppercase;
		color: var(--state-good-ink);
	}
	.livetag i {
		width: 8px;
		height: 8px;
		border-radius: 50%;
		background: currentColor;
		animation: beat 1.6s ease-in-out infinite;
	}
	.livetag.off {
		color: var(--ink-muted);
	}
	.livetag.off i {
		animation: none;
	}
	@keyframes beat {
		50% {
			opacity: 0.25;
		}
	}
	.figs {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-3);
	}
	.fig {
		display: flex;
		flex-direction: column;
		gap: 2px;
		flex: 1 1 120px;
		min-width: 120px;
		padding: var(--space-3) var(--space-4);
		border: 1px solid var(--line);
		border-radius: var(--r-m);
		background: color-mix(in srgb, var(--bg) 55%, transparent);
		color: inherit;
		font: inherit;
		text-align: left;
	}
	button.fig:not(:disabled) {
		cursor: pointer;
	}
	button.fig:not(:disabled):hover {
		border-color: var(--line-strong);
	}
	.fig.on .hc-stat-value {
		color: var(--state-on-ink);
	}
	.fig.bad .hc-stat-value,
	.fig.bad .hc-small {
		color: var(--state-bad-ink, var(--state-bad));
	}
	.fig .hc-eyebrow {
		white-space: nowrap;
	}
	.fig .hc-small {
		overflow-wrap: anywhere;
	}
	/* One thermostat fills the row, two share it, more wrap. */
	.tiles {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 300px), 1fr));
		gap: var(--space-4);
	}
	.pair {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	.acct {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.acct p {
		margin: 0;
	}
	.who {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-3) var(--space-5);
	}
	.said {
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		flex: 1 1 220px;
		min-width: 0;
	}
	.said strong {
		font-size: var(--text-row);
		overflow-wrap: anywhere;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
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
	@media (prefers-reduced-motion: reduce) {
		.livetag i {
			animation: none;
		}
	}
</style>
