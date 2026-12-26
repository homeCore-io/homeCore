<svelte:options customElement={{ tag: 'hc-roku-page', props: { host: { type: 'Object' } } }} />

<!-- Roku's Overview, inside the app's frame: a stats row (how many, what is
     on, whether they take commands, discovery) and notices for one that isn't
     answering or refuses control. The Rokus themselves are on the Devices tab
     (Devices.svelte). -->
<script>
	import {
		adopt,
		ago,
		devicesHref,
		every,
		listWords,
		nowOf,
		rokusOf,
		settingsHref
	} from './lib/roku.js';

	let { host: hc } = $props();
	const me = $host();
	$effect(() => adopt(me, hc));

	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const label = (d) => hc.devices.label(d);
	const rokus = $derived(rokusOf(devices, label));
	const admin = $derived(!!(hc?.me.isAdmin || hc?.me.can('plugins:write')));

	// What the plugin knows of each from memory: model, address, Roku OS…
	let status = $state(null);
	let statusError = $state('');
	let tick = $state(Date.now());
	// A failed read is said, with its reason.
	async function readStatus() {
		const r = await hc.query('status');
		statusError = r.ok ? (r.data?.status === 'error' ? r.data.error || 'it failed' : '') : r.error || 'no answer';
		if (!statusError) status = r.data;
	}
	$effect(() => {
		if (!hc) return;
		void readStatus();
		const t = setInterval(() => {
			tick = Date.now();
			void readStatus();
		}, 15000);
		return () => clearInterval(t);
	});
	const about = (d) => status?.rokus?.find((x) => x.hc_id === d.device_id) ?? null;
	const quiet = $derived(rokus.filter((d) => d.available === false));
	const refusing = $derived(
		rokus.filter((d) => about(d)?.phone_control === 'disabled' && d.available !== false)
	);

	const toDevices = (show) => hc.ui.navigate(devicesHref(hc, show));

	// homeCore's alerts on the Rokus, live; older apps have none to give.
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));
	const mine = $derived(new Set(rokus.map((d) => d.device_id)));
	const others = $derived(
		(alerts ?? []).filter((x) => mine.has(x.device_id) && x.kind !== 'offline' && !x.acknowledged)
	);

	const playing = $derived(rokus.filter((d) => nowOf(d).kind === 'app' && nowOf(d).playing));
	const on = $derived(rokus.filter((d) => !['off', 'offline'].includes(nowOf(d).kind)));
	const looks = $derived(
		status
			? status.discovery
				? `Looks ${every(status.discovery_interval_secs)}${status.last_sweep ? ` · last ${ago(status.last_sweep, tick)}` : ''}`
				: 'Discovery is off · the Rokus in Settings are asked directly'
			: 'Found on the network'
	);
	const stats = $derived([
		{
			label: 'Rokus',
			value: `${rokus.length}`,
			note: !rokus.length ? 'None yet' : quiet.length ? `${quiet.length} not answering` : 'All answering',
			bad: quiet.length > 0
		},
		{
			label: 'On now',
			value: `${on.length}`,
			note: playing.length ? `${listWords(playing.map(label))} playing` : on.length ? 'Nothing playing' : 'All off'
		},
		{
			label: 'Control',
			value: refusing.length ? `${refusing.length} refusing` : 'Allowed',
			note: refusing.length ? listWords(refusing.map(label)) : 'Every Roku takes commands',
			bad: refusing.length > 0
		},
		{ label: 'Discovery', value: status ? (status.discovery ? 'On' : 'Off') : statusError ? 'No answer' : 'Reading', note: looks }
	]);
</script>

<div class="page">

	<section class="hc-stats" aria-label="Roku at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				<span class="hc-small" class:warn={t.bad}>{t.note}</span>
			</div>
		{/each}
	</section>

	{#if statusError}
		<div class="hc-notice bad" role="alert">
			<span class="hc-notice-text">The plugin didn’t answer “status”: {statusError}<span class="hc-small">Trying again every 15 seconds.</span></span>
		</div>
	{/if}
	{#if quiet.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{listWords(quiet.map(label))} {quiet.length === 1 ? "isn't" : "aren't"} answering<span class="hc-small"
					>{quiet.length === 1 ? 'It stays' : 'They stay'} here, shown offline, and {quiet.length === 1 ? 'comes' : 'come'} back when {quiet.length === 1 ? 'it answers' : 'they answer'}. A Roku that changes address is found again by its serial number and keeps its name, room and automations.{quiet.some((d) => about(d)?.configured) ? ' One listed in Settings is removed there.' : ''}{admin && quiet.some((d) => about(d) && !about(d).configured) ? ' Gone for good? Forget it on the Devices tab.' : ''}</span
				></span
			>
			<button class="hc-btn small" onclick={() => toDevices('quiet')}>Show {quiet.length === 1 ? 'it' : 'them'}</button>
		</div>
	{/if}
	{#if refusing.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{listWords(refusing.map(label))} {refusing.length === 1 ? 'says' : 'say'} “Control by mobile apps: disabled”<span class="hc-small"
					>On the Roku: Settings › System › Advanced system settings › Control by mobile apps › Network access: Default (or Permissive).</span
				></span
			>
			<button class="hc-btn small" onclick={() => toDevices('refusing')}>Show {refusing.length === 1 ? 'it' : 'them'}</button>
		</div>
	{/if}
	{#each others as x (x.id)}
		<div class="hc-notice" class:bad={x.severity === 'error' || x.severity === 'critical'}>
			<span class="hc-notice-text">{x.message}</span>
			<button class="hc-btn small" onclick={() => hc.ui.openDevice(x.device_id)}>Open it</button>
		</div>
	{/each}

	{#if rokus.length}
		<div class="hc-toolbar">
			<span class="hc-small grow sum">{rokus.length} Roku{rokus.length === 1 ? '' : 's'} · each one's remote and channels are on the Devices tab</span>
			<button class="hc-btn" onclick={() => toDevices()}>See the Rokus</button>
		</div>
	{:else}
		<div class="hc-notice">
			<span class="hc-notice-text"
				>No Rokus yet<span class="hc-small">Rokus on this network are found by themselves. One on another network is added by its address in Settings.</span></span
			>
			<button class="hc-btn small" onclick={() => toDevices()}>Look for Rokus</button>
			{#if admin}<button class="hc-btn small" onclick={() => hc.ui.navigate(settingsHref(hc))}>Open Settings</button>{/if}
		</div>
	{/if}

	{#if rokus.length && !refusing.length}
		<p class="hc-small tip">
			If a Roku says “Control by mobile apps: disabled”, it shows here and as an alert. The fix is on the Roku: Settings › System › Advanced
			system settings › Control by mobile apps › Network access: Default (or Permissive).
		</p>
	{/if}
</div>

<style>
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4, 16px);
		container-type: inline-size;
	}
	.hc-stat.bad {
		border-color: color-mix(in srgb, var(--state-bad) 45%, var(--line));
	}
	.warn {
		color: var(--state-bad-ink);
	}
	/* The summary keeps a readable width; the button wraps under it on a phone. */
	.sum {
		flex-basis: 220px;
	}
	.tip {
		margin: 0;
	}
	.hc-notice-text .hc-small {
		display: block;
		font-weight: 400;
	}
</style>
