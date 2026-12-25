<!--
	The WLED plugin's controllers (hc-wled): each with its room, the address
	the plugin reaches it at (changed here), whether changes arrive pushed or
	polled, its hardware and firmware; finding more on the network, adding one
	by address, removing one; and what spans controllers — copying presets,
	backing them all up, updating firmware one at a time; and the plugin's
	own few settings.

	The plugin reads its controllers when it starts, so a change to the list
	restarts it.
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import { host } from '#lib/host.js';
	import type { Alert } from '../../../../../../../sdk/ui/index.js';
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
	import { lifecycle, loadConfig, runAction, saveConfig } from '#lib/pluginAdmin.js';
	import { effectNames, isWled, mainSegment, nameOf, presetsOf, segmentCss, wledId } from '#lib/wled.js';
	import { wledCatalogs } from '#lib/wledCatalog.svelte.js';
	import WledAutoUpdate from '#lib/components/wled/WledAutoUpdate.svelte';

	const list = $derived(
		Object.values(devices.byId)
			.filter((d) => isWled(d))
			.sort((a, b) => displayName(a).localeCompare(displayName(b)))
	);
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
				go: 'Remove',
				stay: 'Keep it'
			}))
		)
			return;
		if (await reply('remove_device', { device_id: d.device_id }))
			await restartPlugin(`${displayName(d)} is removed.`);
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
	let newHost = $state('');
	async function add(host: string, name?: string) {
		busy = true;
		const r = await reply('add_device', { host, ...(name ? { name } : {}) });
		busy = false;
		if (r) {
			newHost = '';
			await restartPlugin(`${String(r.name ?? host)} is added.`);
		}
	}

	// ---- across controllers ----
	let copyFrom = $state('');
	let copyTo = $state('');
	async function copy() {
		const from = list.find((d) => d.device_id === copyFrom);
		const to = list.find((d) => d.device_id === copyTo);
		if (!from || !to || from === to) return;
		if (
			!(await ask({
				title: `Replace ${displayName(to)}'s presets with ${displayName(from)}'s?`,
				go: 'Copy',
				stay: 'Not now'
			}))
		)
			return;
		const r = await reply('copy_presets', {
			from_device_id: from.device_id,
			to_device_id: to.device_id
		});
		if (r) note = `Copied ${String(r.copied ?? '')} presets to ${displayName(to)}.`;
	}
	async function backupAll() {
		busy = true;
		const out: Record<string, unknown> = {};
		const failed: string[] = [];
		const notKept: string[] = [];
		for (const d of list) {
			note = `Backing up ${displayName(d)}.`;
			const r = await runAction(wledId(), 'backup', { device_id: d.device_id });
			if (!r.ok) {
				failed.push(`${displayName(d)} (${r.error})`);
				continue;
			}
			const got = r.data.kind === 'reply' ? r.data.reply : {};
			out[d.device_id] = got.backup;
			if (typeof got.not_kept === 'string') notKept.push(displayName(d));
		}
		busy = false;
		const a = document.createElement('a');
		a.href = URL.createObjectURL(
			new Blob([JSON.stringify(out, null, 2)], { type: 'application/json' })
		);
		a.download = `wled-backups-${new Date().toISOString().slice(0, 10)}.json`;
		document.body.append(a);
		a.click();
		a.remove();
		// Safari starts a download a moment after the click: a link revoked now saves nothing.
		setTimeout(() => URL.revokeObjectURL(a.href), 10_000);
		const n = Object.keys(out).length;
		note =
			`Backed up ${n} controller${n === 1 ? '' : 's'}` +
			(notKept.length
				? `; the plugin couldn't keep a copy of ${notKept.join(', ')}.`
				: ', and kept with the plugin too.') +
			(failed.length ? ` Couldn't back up ${failed.join(', ')}.` : '');
	}
	const waiting = $derived(list.filter((d) => d.attributes.firmware_update_available === true));
	/** One at a time, and stop at the first that doesn't come back. */
	async function updateAll() {
		if (
			!(await ask({
				title: `Update ${waiting.length} controller${waiting.length === 1 ? '' : 's'}, one at a time? Each goes dark for about a minute; each is backed up first.`,
				go: 'Update',
				stay: 'Not now'
			}))
		)
			return;
		busy = true;
		for (const d of [...waiting]) {
			const v = String(d.attributes.firmware_latest ?? '');
			note = `Updating ${displayName(d)} to ${v}.`;
			await commands.act(d.device_id, 'install_firmware', { version: v });
			const started = Date.now();
			// The install's own status says when it's done.
			let status = 'installing';
			while (Date.now() - started < 300_000) {
				await new Promise((r) => setTimeout(r, 3000));
				status = String(devices.byId[d.device_id]?.attributes.firmware_status ?? '');
				if (Date.now() - started > 8000 && status !== 'installing') break;
			}
			if (status !== 'up_to_date' && status !== 'available') {
				note = `${displayName(d)} didn't come back on ${v}. Stopped there.`;
				busy = false;
				return;
			}
		}
		busy = false;
		note = 'Every controller is updated.';
	}
	// ---- the backups the plugin keeps ----
	type Kept = { device_id: string; file: string; bytes: number };
	let kept = $state<Kept[] | null>(null);
	async function listKept() {
		const r = await reply('list_backups', {});
		if (r) kept = Array.isArray(r.backups) ? (r.backups as Kept[]) : [];
	}
	/** "20261018T235224Z-before-16.0.1.json" → "18 Oct 23:52 · before 16.0.1". */
	function keptLabel(file: string): string {
		const m = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z-?(.*)\.json$/.exec(file);
		if (!m) return file;
		const at = new Date(Date.UTC(+m[1]!, +m[2]! - 1, +m[3]!, +m[4]!, +m[5]!, +m[6]!));
		const when = at.toLocaleString([], {
			day: 'numeric',
			month: 'short',
			hour: '2-digit',
			minute: '2-digit',
			hour12: false
		});
		const why = (m[7] ?? '').replace(/-/g, ' ').replace(/^before (\d)/, 'before $1');
		return why ? `${when} · ${why}` : when;
	}
	const whose = (k: Kept) => {
		const d = devices.byId[k.device_id];
		return d ? displayName(d) : k.device_id;
	};
	async function restoreKept(k: Kept, what: 'presets' | 'settings') {
		if (
			!(await ask({
				title:
					what === 'presets'
						? `Put ${k.file}'s presets back on ${whose(k)}? Its presets now are replaced, and kept as a backup first.`
						: `Put ${k.file}'s settings back on ${whose(k)}? Its Wi-Fi and other secrets stay as they are; some settings take effect after a restart.`,
				go: 'Restore',
				stay: 'Not now'
			}))
		)
			return;
		busy = true;
		const r = await reply('restore', {
			device_id: k.device_id,
			file: k.file,
			presets: what === 'presets',
			settings: what === 'settings'
		});
		busy = false;
		if (r) {
			note = `${whose(k)}'s ${what} are restored from ${k.file}.`;
			await listKept();
		}
	}
	async function downloadKept(k: Kept) {
		const r = await reply('get_backup', { device_id: k.device_id, file: k.file });
		if (!r) return;
		const a = document.createElement('a');
		a.href = URL.createObjectURL(
			new Blob([JSON.stringify(r.backup, null, 2)], { type: 'application/json' })
		);
		a.download = `${k.device_id}-${k.file}`;
		document.body.append(a);
		a.click();
		a.remove();
		// Safari starts a download a moment after the click: a link revoked now saves nothing.
		setTimeout(() => URL.revokeObjectURL(a.href), 10_000);
	}

	// ---- its settings ----
	let catalog = $state('controller');
	let poll = $state(30);
	let channel = $state('stable');
	let others = $state('');
	let loaded = $state('');
	const current = $derived(JSON.stringify([catalog, poll, channel, others.trim()]));
	onMount(async () => {
		if (!admin) return;
		const r = await loadConfig(wledId());
		const w = (r.ok ? r.data.config?.wled : undefined) as Record<string, unknown> | undefined;
		if (!w) return;
		catalog = w.catalog === 'app' ? 'app' : 'controller';
		poll = typeof w.poll_interval_secs === 'number' ? w.poll_interval_secs : 30;
		channel = typeof w.firmware_channel === 'string' ? w.firmware_channel : 'stable';
		others = Array.isArray(w.discovery_hosts) ? w.discovery_hosts.join('\n') : '';
		loaded = current;
	});
	async function saveSettings() {
		busy = true;
		const r = await saveConfig(wledId(), {
			patch: {
				wled: {
					catalog,
					poll_interval_secs: Math.max(5, Math.round(poll)),
					firmware_channel: channel,
					discovery_hosts: others
						.split(/[\s,]+/)
						.map((h) => h.trim())
						.filter(Boolean)
				}
			}
		});
		busy = false;
		if (!r.ok) return void (note = r.error);
		loaded = current;
		await restartPlugin('Settings saved.');
	}

	const signal = (d: CoreDevice) =>
		typeof d.attributes.wifi_signal_pct === 'number'
			? `${d.attributes.wifi_signal_pct}%`
			: 'Not measured';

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
		d.attributes.firmware_update_available === true
			? `${d.sw_version ?? 'Not known'}, ${d.attributes.firmware_latest} is out`
			: (d.sw_version ?? 'Not known');

	// ---- at a glance ----
	const quiet = $derived(list.filter((d) => !d.available));
	const lit = $derived(list.filter((d) => d.available && d.attributes.on === true));
	const polled = $derived(list.filter((d) => d.available && d.attributes.connection !== 'push'));
	const stats = $derived([
		{
			label: 'Controllers',
			value: String(list.length),
			detail: !list.length
				? 'None added yet'
				: quiet.length
					? `${quiet.length} not answering`
					: 'All answering',
			bad: quiet.length > 0
		},
		{
			label: 'On now',
			value: `${lit.length} of ${list.length}`,
			detail: lit.length ? lit.map((d) => displayName(d)).join(', ') : 'All dark',
			bad: false
		},
		{
			label: 'Updates arrive',
			value: !list.length ? 'Not yet' : polled.length ? `${polled.length} polled` : 'Live',
			detail: polled.length
				? 'A polled controller is read every few seconds'
				: 'Changes show the moment they happen',
			bad: false
		},
		{
			label: 'Firmware',
			value: waiting.length ? `${waiting.length} can update` : 'Up to date',
			detail: waiting.length ? waiting.map((d) => displayName(d)).join(', ') : 'Nothing waiting',
			bad: false
		}
	]);

	// ---- homeCore's alerts on its controllers ----
	let alerts = $state<Alert[]>([]);
	onMount(() => host().alerts?.subscribe((l) => (alerts = l ?? [])));
	const raised = $derived(alerts.filter((a) => !a.acknowledged));
</script>

<div class="page">
	<section class="hc-stats" aria-label="WLED at a glance">
		{#each stats as t (t.label)}
			<div class="hc-stat" class:bad={t.bad}>
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				<span class="hc-small">{t.detail}</span>
			</div>
		{/each}
	</section>

	{#if note}<div class="hc-notice" role="status"><span class="hc-notice-text">{note}</span></div>{/if}
	{#each raised as a (a.id)}
		<div class="hc-notice" class:bad={a.severity === 'error' || a.severity === 'critical'}>
			<span class="hc-notice-text">{a.message}</span>
			<button class="hc-btn small" onclick={() => host().ui.openDevice(a.device_id)}>Open it</button>
		</div>
	{/each}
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

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Controllers</h2>
			{#if admin}
				<button class="hc-btn go" disabled={busy} onclick={discover}>Look for controllers</button>
			{:else}
				<span class="hc-small">Open one for its look, presets and playlists</span>
			{/if}
		</div>
		{#if list.length}
			<table class="hc-data hc-table">
				<thead>
					<tr
						><th scope="col">Controller</th><th scope="col">Now</th><th scope="col">Address</th><th
							scope="col">Updates</th
						><th scope="col">LEDs</th><th scope="col">Signal</th><th scope="col">Firmware</th><th
							scope="col"
							class="end"><span class="sr">Actions</span></th
						></tr
					>
				</thead>
				<tbody>
					{#each list as d (d.device_id)}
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
										<span class="hc-small">{roomOf(d, rooms.list)?.name ?? 'Not in a room'}</span>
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
									<span class="hc-num">{a.address ?? a.ip ?? 'Not known'}</span>
									{#if admin}<button
											class="hc-btn small quiet"
											onclick={() => (
												(editing = d.device_id),
												(address = String(a.address ?? a.ip ?? ''))
											)}>Change</button
										>{/if}
								{/if}
							</td>
							<td>
								{#if d.available}<span class="hc-state {a.connection === 'push' ? 'good' : 'info'}"
										>{a.connection === 'push' ? 'Live' : 'Polled'}</span
									>{:else}<span class="hc-state off">None</span>{/if}
							</td>
							<td class="hc-num">{a.led_count ?? 'Not known'}</td>
							<td class="hc-num">{signal(d)}</td>
							<td class:waiting={a.firmware_update_available === true}>{firmwareOf(d)}</td>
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
								{/if}
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
		{:else}
			<div class="hc-empty">
				<strong>No controllers yet</strong>
				<span
					>{admin
						? 'Look for controllers on the network, or add one by its address.'
						: 'An admin can add one here.'}</span
				>
			</div>
		{/if}
		{#if admin}
			<form class="foot inline" onsubmit={(e) => (e.preventDefault(), add(newHost.trim()))}>
				<input
					class="hc-input"
					bind:value={newHost}
					placeholder="192.168.1.80 or wled-garage.local"
					aria-label="A controller's address"
				/>
				<button class="hc-btn" disabled={busy || !newHost.trim()}>Add one by address</button>
			</form>
		{/if}
	</section>

	{#if admin}
		<div class="pair">
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Across controllers</h2>
					<span class="hc-small">Presets, backups and firmware</span>
				</div>
				<ul class="hc-list">
					{#if list.length > 1}
						<li class="hc-item">
							<span class="hc-item-body"
								>Copy presets<span class="hc-small"
									>Replaces the presets of the one you copy to.</span
								></span
							>
							<span class="copy">
								<select class="hc-select" bind:value={copyFrom} aria-label="From">
									<option value="">From</option>
									{#each list as d (d.device_id)}<option value={d.device_id}
											>{displayName(d)}</option
										>{/each}
								</select>
								<select class="hc-select" bind:value={copyTo} aria-label="To">
									<option value="">To</option>
									{#each list.filter((d) => d.device_id !== copyFrom) as d (d.device_id)}<option
											value={d.device_id}>{displayName(d)}</option
										>{/each}
								</select>
								<button class="hc-btn small" disabled={!copyFrom || !copyTo || busy} onclick={copy}
									>Copy</button
								>
							</span>
						</li>
					{/if}
					<li class="hc-item">
						<span class="hc-item-body"
							>Back up {list.length === 1 ? 'the controller’s' : 'every controller’s'} presets and settings<span
								class="hc-small">Downloads one file, and the plugin keeps a copy too.</span
							></span
						>
						<button class="hc-btn small" disabled={busy || !list.length} onclick={backupAll}
							>Back up</button
						>
					</li>
					<li class="hc-item">
						<span class="hc-item-body"
							>Firmware<span class="hc-small"
								>{waiting.length
									? `${waiting.length} can be updated. Update all goes one controller at a time and stops at the first that doesn’t come back.`
									: list.length
										? 'All up to date.'
										: 'No controllers yet.'}</span
							></span
						>
						{#if waiting.length}<button class="hc-btn small go" disabled={busy} onclick={updateAll}
								>Update all</button
							>{/if}
					</li>
					<li class="hc-item auto"><WledAutoUpdate /></li>
					<li class="hc-item">
						<span class="hc-item-body"
							>Backups kept with the plugin<span class="hc-small"
								>Put presets or settings back from any of them.</span
							></span
						>
						<button class="hc-btn small" disabled={busy} onclick={listKept}
							>{kept ? 'Look again' : 'Show them'}</button
						>
						{#if kept}
							{#if kept.length === 0}
								<span class="hc-small more">None yet.</span>
							{:else}
								<ul class="kept more">
									{#each kept as k (k.device_id + k.file)}
										<li>
											<span class="which" title={k.file}
												>{#if list.length > 1}<b>{whose(k)}</b>{/if}<span class="hc-small"
													>{keptLabel(k.file)}</span
												></span
											>
											<button
												class="hc-btn small"
												disabled={busy}
												onclick={() => restoreKept(k, 'presets')}>Presets back</button
											>
											<button
												class="hc-btn small"
												disabled={busy}
												onclick={() => restoreKept(k, 'settings')}>Settings back</button
											>
											<button class="hc-btn small quiet" onclick={() => downloadKept(k)}
												>Download</button
											>
										</li>
									{/each}
								</ul>
							{/if}
						{/if}
					</li>
				</ul>
			</section>

			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>How WLED is looked after</h2>
					<span class="hc-small">Saving restarts the plugin</span>
				</div>
				<div class="hc-panel-body form">
					<label class="hc-field">
						<span class="hc-label">Effect and palette catalog, for new controllers</span>
						<select class="hc-select" bind:value={catalog}>
							<option value="controller">Read from the controller</option>
							<option value="app">Keep a copy in the app</option>
						</select>
					</label>
					<label class="hc-field">
						<span class="hc-label">When a controller can’t push, read it every (seconds)</span>
						<input class="hc-input" type="number" min="5" bind:value={poll} />
					</label>
					<label class="hc-field">
						<span class="hc-label">Firmware to offer</span>
						<select class="hc-select" bind:value={channel}>
							<option value="stable">Stable releases</option>
							<option value="beta">Stable and betas</option>
							<option value="nightly">Nightly builds too</option>
						</select>
					</label>
					<label class="hc-field">
						<span class="hc-label">Controllers on other networks</span>
						<textarea
							class="hc-input"
							bind:value={others}
							rows="2"
							placeholder="Addresses, one per line. Only for WLEDs on another VLAN"></textarea>
					</label>
					<div class="save">
						<button
							class="hc-btn go"
							disabled={busy || !loaded || current === loaded}
							onclick={saveSettings}>Save</button
						>
					</div>
				</div>
			</section>
		</div>

		{#if list.length}
			<section class="hc-panel">
				<div class="hc-panel-head">
					<h2>Upkeep</h2>
					<span class="hc-small">Rarely needed</span>
				</div>
				<ul class="hc-list">
					{#each list as d (d.device_id)}
						<li class="hc-item">
							<span class="hc-item-body"
								>Remove {displayName(d)}<span class="hc-small"
									>It leaves homeCore, and automations that use it stop working. You can add it again
									later.</span
								></span
							>
							<button class="hc-btn small danger" disabled={busy} onclick={() => remove(d)}
								>Remove</button
							>
						</li>
					{/each}
				</ul>
			</section>
		{/if}
	{/if}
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
	.hc-item-body .hc-small {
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
	.acts-cell {
		white-space: nowrap;
	}
	.acts-cell .hc-btn + .hc-btn {
		margin-left: var(--space-1);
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
	.foot {
		padding: var(--space-3) var(--space-4);
		border-top: 1px solid var(--line);
	}
	.pair {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 380px), 1fr));
		gap: var(--space-4);
		align-items: start;
	}
	.hc-item {
		flex-wrap: wrap;
	}
	.copy {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
	}
	.copy .hc-select {
		flex: 1 1 120px;
		min-width: 0;
	}
	.more {
		flex: 1 1 100%;
	}
	.kept {
		list-style: none;
		margin: 0;
		padding: 0;
		max-height: 260px;
		overflow: auto;
	}
	.kept li {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
		padding: var(--space-2) 0;
		border-top: 1px solid var(--line);
	}
	.which {
		flex: 1 1 200px;
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.which b {
		display: block;
	}
	.form {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	textarea.hc-input {
		height: auto;
		padding-block: var(--space-2);
		resize: vertical;
	}
	.save {
		display: flex;
		justify-content: flex-end;
	}
	/* A phone: the kit stacks the table as a card per controller; give the
	   cards the panel's inset. */
	@media (max-width: 640px) {
		.hc-table tbody tr {
			padding: var(--space-3) var(--space-4);
		}
		.acts-cell {
			white-space: normal;
		}
	}
</style>
