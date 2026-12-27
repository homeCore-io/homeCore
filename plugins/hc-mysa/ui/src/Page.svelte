<svelte:options customElement={{ tag: 'hc-mysa-page', props: { host: { type: 'Object' } } }} />

<!-- hc-mysa's Overview: every thermostat as a dial (what it reads against
     what it is set to, lit while it heats or cools) with its last 24 hours;
     how many run, are offline or need a look; and the Mysa account, drawn,
     with how long its sign-in has left and the way to sign in. The whole
     list, to search and sort, is the Devices tab (Devices.svelte). Signing in goes to Mysa's
     own site; Mysa sends the browser to homecore.io, which sends it back here
     with a code, and this page hands that to the plugin. Its settings are the
     app's Settings tab. -->
<script>
	import Link from './lib/Link.svelte';
	import Tile from './lib/Tile.svelte';
	import { adopt, doing, noteOf as note, offline, readStatus, show, signInLife, targetC, targetOf, thermostatRows } from './lib/mysa.js';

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
	const plural = (n, one, many = `${one}s`) => (n === 1 ? one : many);
	const list = (names) => names.filter(Boolean).join(', ');

	// One tile per thermostat homeCore holds, as plain values: a tile draws
	// again only where one of its own changed.
	const tiles = $derived(
		rows
			.filter((r) => r.d)
			.map((r) => {
				const a = r.d.attributes ?? {};
				const gone = offline(r.t, r.d);
				const [tag, word] = doing(r.t, r.d);
				const cools = a.hvac_action === 'cooling' || (a.hvac_mode === 'cool' && a.hvac_action !== 'heating');
				return {
					id: r.t.device_id,
					name: hc.devices.label(r.d),
					room: r.d.room ?? '',
					tone: gone ? 'away' : a.hvac_mode === 'off' ? 'off' : cools ? 'cool' : 'heat',
					active: !gone && (a.hvac_action === 'heating' || a.hvac_action === 'cooling'),
					tag,
					word,
					dialWord: gone ? 'No answer' : a.hvac_mode === 'off' ? 'Off' : '',
					tempC: a.temperature,
					targetC: targetC(r.d),
					// Heat and cool both set: the dial marks the heat side, this says both.
					line: !gone && a.hvac_mode === 'auto' ? (void unitsTick, targetOf(hc, r.d)) : '',
					chips: [typeof a.humidity === 'number' ? `Humidity ${Math.round(a.humidity)}%` : '', a.keypad_lockout && a.keypad_lockout !== '0' ? 'Buttons locked' : ''].filter(Boolean),
					note: noteOf(r.t),
					runs: typeof a.hvac_action === 'string' ? a.hvac_action : ''
				};
			})
	);
	// Listed by Mysa, not in homeCore yet.
	const coming = $derived(rows.filter((r) => !r.d));
	const linkState = $derived(status === null || !status.configured ? 'idle' : !status.linked ? 'bad' : soon ? 'soon' : 'good');
	const running = $derived(rows.filter((r) => ['heating', 'cooling'].includes(r.d?.attributes?.hvac_action)));
	// How much of the 30 days a sign-in lasts is left.
	const life = $derived(signInLife(status?.linked_at, status?.relink_due, now));
</script>

{#snippet account()}
	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Mysa account</h2>
			<span class="hc-state tag {!status.configured ? 'off' : !status.linked ? 'bad' : soon ? 'on' : 'good'}">{!status.configured ? 'Waiting for a client id' : status.linked ? 'Signed in' : 'Not signed in'}</span>
		</div>
		<div class="hc-panel-body acct">
			<div class="who">
				<Link state={linkState} />
				<div class="said">
					<strong>{!status.configured ? 'Nothing to sign in with yet' : status.linked ? 'homeCore is signed in to Mysa' : 'homeCore is not linked to Mysa'}</strong>
					<span class="chips">
						{#if status.linked && status.linked_at}<span class="hc-chip">Since {day(status.linked_at)}</span>{/if}
						<span class="hc-chip">{status.own_client ? 'Your own Mysa client' : "homeCore's Mysa client"}</span>
					</span>
					{#if !status.configured}
						<span class="hc-small"
							>This build of the plugin has no Mysa client id. If Mysa issued you a client of your own, enter its id in
							Settings.</span
						>
					{:else if !status.linked}
						<span class="hc-small"
							>Sign in with your Mysa account, the one the Mysa app uses, and choose Allow. You type your password on
							Mysa's own site, never here.</span
						>
					{/if}
				</div>
			</div>
			{#if status.configured && status.linked}
				{#if status.relink_due}
					<div class={['life', { soon }]}>
						<span class="life-head">
							<span class="hc-eyebrow">Sign in again by</span>
							<strong>{day(status.relink_due)}{#if soon}{' '}({daysLeft(status.relink_due) <= 0 ? 'now' : `${daysLeft(status.relink_due)} ${plural(daysLeft(status.relink_due), 'day')}`}){/if}</strong>
						</span>
						{#if life !== null}
							<span class="meter" role="img" aria-label="{Math.max(0, daysLeft(status.relink_due))} of 30 days left"><i style:width="{Math.round(life * 100)}%"></i></span>
							<span class="hc-small">{Math.max(0, daysLeft(status.relink_due))} {plural(Math.max(0, daysLeft(status.relink_due)), 'day')} left of 30</span>
						{/if}
					</div>
				{/if}
				<p class="hc-small">Mysa ends a sign-in 30 days after it's made. Signing in again takes a minute and starts another 30.</p>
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
				<span class={['livetag', { off: !status?.linked }]}><i></i>{status === null ? (trouble ? 'No answer from the plugin' : 'Asking') : !status.configured ? 'Waiting for a client id' : status.linked ? 'Signed in' : 'Not signed in'}</span>
				{#if !rows.length}
					<h2 class="big">No thermostats yet</h2>
					<p class="hc-small">Mysa shared none with this account so far.{admin ? ' Refresh now, under Upkeep, asks again.' : ''}</p>
				{:else}
					{#if running.length}
						<h2 class="big"><b>{running.length} of {rows.length}</b> {plural(rows.length, 'room')} {heating.length === running.length ? 'heating' : heating.length ? 'heating or cooling' : 'cooling'}</h2>
					{:else if reports}
						<h2 class="big">Nothing is heating</h2>
					{:else}
						<h2 class="big">{rows.length} {plural(rows.length, 'thermostat')}</h2>
					{/if}
					<p class="hc-small">
						{running.length ? `${list(running.map(nameOf))} ${plural(running.length, 'is', 'are')} ${heating.length === running.length ? 'heating' : 'running'}.` : reports ? 'Nothing is calling for heat.' : ''}
						{away.length ? `${list(away.map(nameOf))} ${plural(away.length, 'is', 'are')} offline.` : 'All answering.'}
					</p>
				{/if}
				<div class="acts">
					<button class="hc-btn" onclick={() => toDevices('')}>All thermostats</button>
				</div>
			</div>
			{#if rows.length}
				<div class="figs" aria-label="Mysa at a glance">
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
				<Tile {hc} deviceId={t.id} name={t.name} room={t.room} tone={t.tone} active={t.active} tag={t.tag} word={t.word} dialWord={t.dialWord} caption="room" tempC={t.tempC} targetC={t.targetC} show={showC} line={t.line} chips={t.chips} note={t.note} runAttr={t.runs ? 'hvac_action' : ''} runOn={t.runs === 'cooling' ? 'cooling' : 'heating'} />
			{/each}
		</div>
	{/if}
	{#if coming.length}
		<p class="hc-small foot">Mysa also lists {list(coming.map(nameOf))}. {plural(coming.length, 'It appears', 'They appear')} here once homeCore has read {plural(coming.length, 'it', 'them')}.</p>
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
		</div>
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
	/* How much of a sign-in's 30 days is left. */
	.life {
		--c: var(--state-good);
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
	}
	.life.soon {
		--c: var(--state-on);
	}
	.life-head {
		display: flex;
		flex-wrap: wrap;
		justify-content: space-between;
		align-items: baseline;
		gap: var(--space-1) var(--space-3);
	}
	.life.soon strong {
		color: var(--state-on-ink);
	}
	.meter {
		display: block;
		height: 8px;
		border-radius: var(--r-pill);
		background: var(--track-off);
		overflow: hidden;
	}
	.meter i {
		display: block;
		height: 100%;
		border-radius: var(--r-pill);
		background: var(--c);
	}
	@media (prefers-reduced-motion: reduce) {
		.livetag i {
			animation: none;
		}
	}
</style>
