<!--
	The WLED plugin's controllers, on its page's Devices tab (hc-wled): every
	controller in one table, found, narrowed and sorted with the app's list
	tools, each with what it shows now, its room, the address the plugin
	reaches it at (changed here), whether changes arrive pushed or polled, its
	LEDs, signal, firmware and model, and when it was last heard; Identify, Restart and
	Remove on its row; and finding more on the network or adding one by
	address.

	The plugin reads its controllers when it starts, so a change to the list
	restarts it.
-->
<script lang="ts">
	import { onMount, untrack } from 'svelte';
	import { host } from '#lib/host.js';
	import type { Alert, ListToolsElement } from '../../../../../../../sdk/ui/index.js';
	import { page } from '$app/state';
	import type { CoreDevice } from '#lib/devices.js';
	import { displayName } from '#lib/devices.js';
	import { devices } from '#lib/devices.svelte.js';
	import { rooms } from '#lib/rooms.svelte.js';
	import { roomOf } from '#lib/summary.js';
	import { commands } from '#lib/commands.svelte.js';
	import { session } from '#lib/me.svelte.js';
	import { ask } from '#lib/confirm.svelte.js';
	import { deviceHref } from '#lib/popup.js';
	import { lifecycle, runAction } from '#lib/pluginAdmin.js';
	import { effectNames, isWled, mainSegment, nameOf, presetsOf, segmentCss, wledId } from '#lib/wled.js';
	import { wledCatalogs } from '#lib/wledCatalog.svelte.js';

	const list = $derived(Object.values(devices.byId).filter((d) => isWled(d)));
	const admin = $derived(session.isAdmin);
	let note = $state('');
	let busy = $state(false);

	async function restartPlugin(said: string) {
		note = `${said} Restarting the WLED plugin to take it.`;
		const r = await lifecycle(wledId(), 'restart');
		note = r.ok ? `${said} The plugin has restarted.` : r.error;
	}
	async function reply(
		action: string,
		params: Record<string, unknown>
	): Promise<Record<string, unknown> | null> {
		const r = await runAction(wledId(), action, params);
		if (!r.ok) {
			note = r.error;
			return null;
		}
		return r.data.kind === 'reply' ? r.data.reply : {};
	}

	// ---- one controller ----
	let editing = $state<string | null>(null);
	let address = $state('');
	async function saveAddress(d: CoreDevice) {
		if (!address.trim()) return;
		if (await reply('update_device', { device_id: d.device_id, host: address.trim() })) {
			editing = null;
			await restartPlugin(`${displayName(d)} is at ${address.trim()} now.`);
		}
	}
	async function remove(d: CoreDevice) {
		if (
			!(await ask({
				title: `Stop looking after ${displayName(d)}? It leaves homeCore, and automations that use it stop working.`,
				body: 'You can add it again later.',
				go: 'Remove',
				stay: 'Keep it',
				danger: true
			}))
		)
			return;
		busy = true;
		const r = await reply('remove_device', { device_id: d.device_id });
		busy = false;
		if (r) await restartPlugin(`${displayName(d)} is removed.`);
	}
	async function restart(d: CoreDevice) {
		if (
			!(await ask({
				title: `Restart ${displayName(d)}? Its lights go out for a few seconds.`,
				go: 'Restart',
				stay: 'Not now'
			}))
		)
			return;
		void commands.act(d.device_id, 'restart');
	}

	// ---- finding more ----
	type Found = { name?: string; ip?: string; vid?: number; source?: string };
	let found = $state<Found[] | null>(null);
	let dismissed = $state<Set<string>>(new Set());
	const known = (ip?: string) =>
		!!ip && list.some((d) => d.attributes.address === ip || d.attributes.ip === ip);
	async function discover() {
		busy = true;
		note = 'Looking on the network.';
		const r = await reply('discover_devices', {});
		busy = false;
		if (!r) return;
		found = Array.isArray(r.discovered) ? (r.discovered as Found[]) : [];
		const fresh = found.filter((f) => !known(f.ip)).length;
		note = fresh ? '' : 'Nothing new on the network.';
	}
	let adding = $state(false);
	let newHost = $state('');
	async function add(host: string, name?: string) {
		busy = true;
		const r = await reply('add_device', { host, ...(name ? { name } : {}) });
		busy = false;
		if (r) {
			newHost = '';
			adding = false;
			await restartPlugin(`${String(r.name ?? host)} is added.`);
		}
	}

	const room = (d: CoreDevice) => roomOf(d, rooms.list)?.name;
	const addressOf = (d: CoreDevice) => {
		const a = d.attributes.address ?? d.attributes.ip;
		return a === undefined || a === null ? '' : String(a);
	};
	const signalPct = (d: CoreDevice) =>
		typeof d.attributes.wifi_signal_pct === 'number' ? d.attributes.wifi_signal_pct : undefined;
	const signal = (d: CoreDevice) =>
		signalPct(d) !== undefined ? `${signalPct(d)}%` : 'Not measured';
	const leds = (d: CoreDevice) =>
		typeof d.attributes.led_count === 'number' ? d.attributes.led_count : undefined;
	const canUpdate = (d: CoreDevice) => d.attributes.firmware_update_available === true;
	const pushed = (d: CoreDevice) => d.attributes.connection === 'push';
	/** Which controller it is: its model where the plugin says, else the firmware build it runs ("ESP32_Ethernet"). */
	const model = (d: CoreDevice) => {
		const m = [d.manufacturer, d.model].filter(Boolean).join(' ');
		const build = d.attributes.firmware_build ?? d.attributes.arch;
		return m || (typeof build === 'string' ? build.replace(/_/g, ' ') : '');
	};

	// ---- what each is showing, live ----
	$effect(() => {
		for (const d of list) if (d.available) wledCatalogs.ensure(d);
	});
	const preview = (d: CoreDevice) => segmentCss(mainSegment(d), wledCatalogs.of(d).catalog);
	/** [tone, words]: not answering, off, or the preset or effect it runs. */
	function nowOf(d: CoreDevice): [string, string] {
		if (!d.available) return ['bad', 'Not answering'];
		if (d.attributes.on !== true) return ['off', 'Off'];
		const all = presetsOf(d);
		const playlist = all.find((p) => p.id === d.attributes.playlist_id);
		const running = all.find((p) => p.id === d.attributes.preset_id);
		const fx = nameOf(effectNames(d), mainSegment(d)?.effect_id);
		return ['on', playlist?.name ?? running?.name ?? fx ?? 'On'];
	}
	const firmwareOf = (d: CoreDevice) =>
		canUpdate(d)
			? `${d.sw_version ?? 'Not known'}, ${d.attributes.firmware_latest} is out`
			: (d.sw_version ?? 'Not known');

	// "5 min ago", from when homeCore last heard it.
	let now = $state(Date.now());
	onMount(() => {
		const t = setInterval(() => (now = Date.now()), 15_000);
		return () => clearInterval(t);
	});
	function heard(d: CoreDevice): string {
		const at = d.last_seen ? Date.parse(d.last_seen) : NaN;
		if (!Number.isFinite(at)) return 'nothing yet';
		const s = Math.max(0, Math.round((now - at) / 1000));
		if (s < 60) return 'just now';
		if (s < 3600) return `${Math.round(s / 60)} min ago`;
		if (s < 86400) return `${Math.round(s / 3600)} h ago`;
		return `${Math.round(s / 86400)} d ago`;
	}

	// ---- homeCore's alerts on its controllers: trouble, after not answering ----
	let alerts = $state<Alert[]>([]);
	onMount(() => host().alerts?.subscribe((l) => (alerts = l ?? [])));
	const alerted = (d: CoreDevice) =>
		alerts.some((a) => a.device_id === d.device_id && !a.acknowledged);
	const order = (d: CoreDevice) => (!d.available ? 0 : alerted(d) ? 1 : canUpdate(d) ? 2 : 3);

	// ---- the app's list tools: search, chips and sorts, the same on every device screen ----
	let tools = $state<ListToolsElement>();
	let chose = $state(0);
	const CHIPS = [
		{ id: 'on', label: 'On now' },
		{ id: 'off', label: 'Off' },
		{ id: 'polled', label: 'Polled' },
		{ id: 'update', label: 'Can update' },
		{ id: 'quiet', label: 'Not answering', bad: true }
	];
	const SORTS = [
		{ id: 'trouble', label: 'Trouble first' },
		{ id: 'name', label: 'Name' },
		{ id: 'room', label: 'Room' },
		{ id: 'heard', label: 'Last heard' },
		{ id: 'address', label: 'Address' },
		{ id: 'leds', label: 'LEDs' },
		{ id: 'signal', label: 'Signal' },
		{ id: 'firmware', label: 'Firmware' }
	];
	$effect(() => {
		if (!tools) return;
		tools.chips = CHIPS;
		tools.sorts = SORTS;
		// The list's own sort is known now: draw in it. (Not read here, or this would run again.)
		untrack(() => chose++);
	});
	const rows = $derived.by(() => {
		void chose;
		// An app from before the list tools: the whole list, trouble first.
		if (typeof tools?.view !== 'function')
			return [...list].sort(
				(a, b) => order(a) - order(b) || displayName(a).localeCompare(displayName(b))
			);
		return tools.view(list, {
			text: (d) => [
				displayName(d),
				room(d),
				'WLED controller light',
				model(d),
				addressOf(d),
				d.sw_version,
				typeof d.attributes.mac === 'string' ? d.attributes.mac : '',
				nowOf(d)[1]
			],
			chips: {
				on: (d) => d.available && d.attributes.on === true,
				off: (d) => d.available && d.attributes.on !== true,
				polled: (d) => d.available && !pushed(d),
				update: canUpdate,
				quiet: (d) => !d.available
			},
			sorts: {
				trouble: order,
				name: displayName,
				room,
				heard: (d) => (d.last_seen ? -Date.parse(d.last_seen) || undefined : undefined),
				address: addressOf,
				leds,
				signal: signalPct,
				firmware: (d) => d.sw_version
			},
			name: displayName
		}).rows;
	});
</script>

<div class="page">
	{#if note}<div class="hc-notice" role="status"><span class="hc-notice-text">{note}</span></div>{/if}
	{#if found}
		{#each found.filter((f) => !known(f.ip) && !dismissed.has(f.ip ?? '')) as f (f.ip)}
			<div class="hc-notice">
				<span class="hc-notice-text"
					>Found on the network, not added: {f.name ?? 'a WLED'}<span class="hc-small hc-num"
						>{f.ip}</span
					></span
				>
				<span class="acts">
					<button class="hc-btn small go" disabled={busy} onclick={() => f.ip && add(f.ip, f.name)}
						>Add it</button
					>
					<button
						class="hc-btn small"
						onclick={() => (dismissed = new Set([...dismissed, f.ip ?? '']))}>Not this one</button
					>
				</span>
			</div>
		{/each}
	{/if}

	<hc-list-tools bind:this={tools} placeholder="Find a controller" onchange={() => chose++}>
		{#if admin}
			<button class="hc-btn" disabled={busy} aria-expanded={adding} onclick={() => (adding = !adding)}
				>Add one by address</button
			>
			<button class="hc-btn go" disabled={busy} onclick={discover}>Look for controllers</button>
		{/if}
	</hc-list-tools>
	{#if admin && adding}
		<form class="hc-panel add inline" onsubmit={(e) => (e.preventDefault(), add(newHost.trim()))}>
			<!-- svelte-ignore a11y_autofocus -->
			<input
				class="hc-input"
				bind:value={newHost}
				placeholder="192.168.1.80 or wled-garage.local"
				aria-label="A controller's address"
				autofocus
			/>
			<button class="hc-btn go" disabled={busy || !newHost.trim()}>Add it</button>
			<button type="button" class="hc-btn quiet" onclick={() => (adding = false)}>Cancel</button>
		</form>
	{/if}

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Controllers</h2>
			<span class="hc-small">Open one for its look, presets and playlists</span>
		</div>
		{#if rows.length}
			<!-- A narrow window: the table slides sideways inside its panel, never out of it. -->
			<div class="wide">
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col" data-sort="name">Controller</th><th scope="col">Now</th><th
							scope="col"
							data-sort="address">Address</th
						><th scope="col">Updates</th><th scope="col" data-sort="leds">LEDs</th><th
							scope="col"
							data-sort="signal">Signal</th
						><th scope="col" data-sort="firmware">Firmware</th><th scope="col" class="end"><span class="sr">Actions</span></th></tr
					>
				</thead>
				<tbody>
					{#each rows as d (d.device_id)}
						{@const a = d.attributes}
						{@const [tone, words] = nowOf(d)}
						<tr>
							<td>
								<div class="dev">
									<span
										class="strip"
										class:dim={!d.available || a.on !== true}
										style:background={d.available ? preview(d) : undefined}
										aria-hidden="true"
									></span>
									<span class="who">
										<a class="name" href={deviceHref(d.device_id, page.url)} title={displayName(d)}
											>{displayName(d)}</a
										>
										<span class="hc-small">{room(d) ?? 'Not in a room'}</span>
									</span>
								</div>
							</td>
							<td><span class="hc-state {tone}">{words}</span></td>
							<td>
								{#if editing === d.device_id}
									<form class="inline" onsubmit={(e) => (e.preventDefault(), saveAddress(d))}>
										<input
											class="hc-input"
											bind:value={address}
											aria-label={`Address of ${displayName(d)}`}
										/>
										<button class="hc-btn small">Save</button>
										<button type="button" class="hc-btn small quiet" onclick={() => (editing = null)}
											>Cancel</button
										>
									</form>
								{:else}
									<span class="hc-num">{addressOf(d) || 'Not known'}</span>
									{#if admin}<button
											class="hc-btn small quiet"
											onclick={() => ((editing = d.device_id), (address = addressOf(d)))}
											>Change</button
										>{/if}
								{/if}
							</td>
							<td>
								{#if d.available}<span class="hc-state {pushed(d) ? 'good' : 'info'}"
										>{pushed(d) ? 'Live' : 'Polled'}</span
									>{:else}<span class="hc-state off">None</span>{/if}
								<span class="hc-small under heard" class:late={!d.available}>Heard {heard(d)}</span>
							</td>
							<td class="hc-num">{leds(d) ?? a.led_count ?? 'Not known'}</td>
							<td class="hc-num">{signal(d)}</td>
							<td
								><span class:waiting={canUpdate(d)}>{firmwareOf(d)}</span
								>{#if model(d)}<span class="hc-small under">{model(d)}</span>{/if}</td
							>
							<td class="end acts-cell">
								<button
									class="hc-btn small"
									disabled={!d.available}
									onclick={() => commands.act(d.device_id, 'identify')}>Identify</button
								>
								{#if admin}
									<button class="hc-btn small" disabled={!d.available} onclick={() => restart(d)}
										>Restart</button
									>
									<button
										class="hc-btn small danger"
										disabled={busy}
										aria-label={`Remove ${displayName(d)}`}
										onclick={() => remove(d)}>Remove</button
									>
								{/if}
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
			</div>
		{:else if !list.length}
			<div class="hc-empty">
				<strong>No controllers yet</strong>
				<span
					>{admin
						? 'Look for controllers on the network, or add one by its address.'
						: 'An admin can add one here.'}</span
				>
			</div>
		{/if}
	</section>
</div>

<style>
	/* Only what the shared parts leave open: the page's rhythm, and the few
	   things that are this page's own. */
	.page {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hc-notice-text .hc-small,
	.under {
		display: block;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.hc-panel {
		overflow: hidden;
	}
	.wide {
		overflow-x: auto;
	}
	.sr {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip-path: inset(50%);
	}
	/* What the controller shows now: its colors are the data. */
	.dev {
		display: flex;
		align-items: center;
		gap: var(--space-3);
		min-width: 0;
	}
	.strip {
		flex: none;
		width: 44px;
		height: 28px;
		border-radius: var(--r-s);
		border: 1px solid var(--line);
		background: var(--surface-2);
	}
	.strip.dim {
		opacity: 0.35;
	}
	.who {
		display: flex;
		flex-direction: column;
		min-width: 0;
	}
	.name {
		display: block;
		max-width: 22ch;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		color: inherit;
		font-weight: 600;
		text-decoration: none;
	}
	.name:hover {
		text-decoration: underline;
	}
	.hc-state {
		white-space: normal;
	}
	.waiting {
		color: var(--state-on-ink);
		font-weight: 600;
	}
	.heard {
		white-space: nowrap;
	}
	.late {
		color: var(--state-bad-ink);
		font-weight: 600;
	}
	/* The buttons sit in a row, and fold under each other when the table is squeezed. */
	.acts-cell .hc-btn {
		margin: 2px 0 2px var(--space-1);
	}
	.inline {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-2);
	}
	.inline .hc-input {
		flex: 1 1 160px;
		min-width: 0;
	}
	.add {
		padding: var(--space-3) var(--space-4);
	}
	/* A phone: the kit stacks the table as a card per controller; give the
	   cards the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
		.acts-cell .hc-btn {
			margin-left: 0;
			margin-right: var(--space-1);
		}
	}
</style>
