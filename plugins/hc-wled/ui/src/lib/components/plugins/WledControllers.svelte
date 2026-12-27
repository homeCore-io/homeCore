<!--
	The WLED plugin's Overview (hc-wled): figures at a glance, homeCore's
	alerts on its controllers, what spans controllers (copying presets,
	backing them all up, updating firmware one at a time) and the plugin's own
	few settings. The controllers themselves, with finding, adding and
	removing them, are on the Devices tab (WledDevices.svelte).
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import { host } from '#lib/host.js';
	import type { Alert } from '../../../../../../../sdk/ui/index.js';
	import { displayName } from '#lib/devices.js';
	import { devices } from '#lib/devices.svelte.js';
	import { commands } from '#lib/commands.svelte.js';
	import { session } from '#lib/me.svelte.js';
	import { ask } from '#lib/confirm.svelte.js';
	import { lifecycle, loadConfig, runAction, saveConfig } from '#lib/pluginAdmin.js';
	import { isWled, segmentsOf, wledId } from '#lib/wled.js';
	import WledAutoUpdate from '#lib/components/wled/WledAutoUpdate.svelte';
	import WledStrip from '#lib/components/wled/WledStrip.svelte';
	import { wledCatalogs } from '#lib/wledCatalog.svelte.js';
	import { dotsFor, runningWords, stripOf } from '#lib/strip.js';
	import type { CoreDevice } from '#lib/devices.js';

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

	// ---- at a glance ----
	const quiet = $derived(list.filter((d) => !d.available));
	const lit = $derived(list.filter((d) => d.available && d.attributes.on === true));
	const polled = $derived(list.filter((d) => d.available && d.attributes.connection !== 'push'));
	// One with `show` opens the Devices tab: '' for all of it, or narrowed to that chip.
	type Stat = { label: string; value: string; detail: string; bad: boolean; show?: string };
	const stats = $derived<Stat[]>([
		{
			label: 'Controllers',
			value: String(list.length),
			detail: !list.length
				? 'None added yet'
				: quiet.length
					? `${quiet.length} not answering`
					: 'All answering',
			bad: quiet.length > 0,
			show: quiet.length ? 'quiet' : ''
		},
		{
			label: 'On now',
			value: `${lit.length} of ${list.length}`,
			detail: lit.length ? lit.map((d) => displayName(d)).join(', ') : 'All dark',
			bad: false,
			show: lit.length ? 'on' : undefined
		},
		{
			label: 'Updates arrive',
			value: !list.length ? 'Not yet' : polled.length ? `${polled.length} polled` : 'Live',
			detail: polled.length
				? 'A polled controller is read every few seconds'
				: 'Changes show the moment they happen',
			bad: false,
			show: polled.length ? 'polled' : undefined
		},
		{
			label: 'Firmware',
			value: waiting.length ? `${waiting.length} can update` : 'Up to date',
			detail: waiting.length ? waiting.map((d) => displayName(d)).join(', ') : 'Nothing waiting',
			bad: false,
			show: waiting.length ? 'update' : undefined
		}
	]);

	/** The Devices tab, narrowed to one of its chips when given. */
	const devicesHref = (chip?: string) =>
		`/settings/plugins/${encodeURIComponent(wledId())}?tab=devices${chip ? `&show=${chip}` : ''}`;

	// ---- the lights themselves ----
	// The effect and palette catalog, once per controller: keyed on who answers,
	// not on the list, which is made again whenever any device changes.
	const answering = $derived(
		list
			.filter((d) => d.available)
			.map((d) => d.device_id)
			.join(' ')
	);
	$effect(() => {
		for (const id of answering.split(' ').filter(Boolean)) {
			const d = devices.byId[id];
			if (d) wledCatalogs.ensure(d);
		}
	});
	// A catalog that could not be read leaves a strip in its plain colors: say so, and ask again each minute.
	const unread = $derived(
		list.filter((d) => d.available && wledCatalogs.of(d).error !== undefined)
	);
	const unreadIds = $derived(unread.map((d) => d.device_id).join(' '));
	$effect(() => {
		const ids = unreadIds.split(' ').filter(Boolean);
		if (!ids.length) return;
		const t = setInterval(() => {
			for (const id of ids) {
				const d = devices.byId[id];
				if (d?.available) void wledCatalogs.load(d, String(d.sw_version ?? ''));
			}
		}, 60_000);
		return () => clearInterval(t);
	});
	const level = (d: CoreDevice) =>
		typeof d.attributes.brightness_pct === 'number' ? Math.round(d.attributes.brightness_pct) : null;
	const ledCount = (d: CoreDevice) =>
		typeof d.attributes.led_count === 'number' ? d.attributes.led_count : null;
	const canUpdate = (d: CoreDevice) => d.attributes.firmware_update_available === true;
	const isOn = (d: CoreDevice) => d.available && d.attributes.on === true;
	const lightsWords = $derived(
		!list.length
			? ''
			: lit.length
				? `${lit.length} of ${list.length} on`
				: quiet.length === list.length
					? 'None answering'
					: 'All dark'
	);

	// ---- homeCore's alerts on its controllers ----
	let alerts = $state<Alert[]>([]);
	onMount(() => host().alerts?.subscribe((l) => (alerts = l ?? [])));
	const raised = $derived(alerts.filter((a) => !a.acknowledged));
	// Not answering, and no alert above already says so.
	const silent = $derived(quiet.filter((d) => !raised.some((a) => a.device_id === d.device_id)));
</script>

<div class="page">
	{#if list.length}
		<section class="hc-panel">
			<div class="hc-panel-head">
				<h2>The lights now</h2>
				<span class="hc-small">{lightsWords}. Each strip is drawn in the colors it shows.</span>
			</div>
			<div class="hc-panel-body wall">
				{#each list as d (d.device_id)}
					{@const words = runningWords(d)}
					<button
						class="ctl"
						class:on={isOn(d)}
						class:gone={!d.available}
						onclick={() => host().ui.openDevice(d.device_id)}
						aria-label={`${displayName(d)}: ${words}`}
					>
						<WledStrip
							parts={stripOf(d, wledCatalogs.of(d).catalog)}
							dots={dotsFor(d.attributes.led_count)}
							gone={!d.available}
						/>
						<span class="ctl-head">
							<b>{displayName(d)}</b>
							<span class="hc-state" class:on={isOn(d)} class:bad={!d.available} class:off={d.available && !isOn(d)}
								>{words}</span
							>
						</span>
						<span class="chips">
							{#if isOn(d) && level(d) !== null}<span class="hc-chip">{level(d)}% bright</span>{/if}
							{#if ledCount(d) !== null}<span class="hc-chip">{ledCount(d)} LEDs</span>{/if}
							{#if segmentsOf(d).length > 1}<span class="hc-chip">{segmentsOf(d).length} segments</span>{/if}
							{#if d.room}<span class="hc-chip">{d.room}</span>{/if}
							{#if d.sw_version}<span class="hc-chip">WLED {d.sw_version}</span>{/if}
							{#if canUpdate(d)}<span class="hc-chip new">{String(d.attributes.firmware_latest ?? 'An update')} is out</span>{/if}
							{#if d.available && d.attributes.connection !== 'push'}<span class="hc-chip">Polled</span>{/if}
						</span>
					</button>
				{/each}
			</div>
			{#if unread.length}
				<p class="hc-small unread" role="status">
					Couldn't read the palettes of {unread.map((d) => displayName(d)).join(', ')} ({wledCatalogs.of(
						unread[0]!
					).error}), so {unread.length === 1 ? 'it is' : 'they are'} drawn in plain colors. Trying
					again each minute.
				</p>
			{/if}
		</section>
	{/if}

	<section class="hc-stats" aria-label="WLED at a glance">
		{#each stats as t (t.label)}
			{#snippet figure()}
				<span class="hc-eyebrow">{t.label}</span>
				<span class="hc-stat-value">{t.value}</span>
				<span class="hc-small">{t.detail}</span>
			{/snippet}
			{#if t.show !== undefined}
				<button
					type="button"
					class="hc-stat"
					class:bad={t.bad}
					onclick={() => host().ui.navigate(devicesHref(t.show))}>{@render figure()}</button
				>
			{:else}
				<div class="hc-stat" class:bad={t.bad}>{@render figure()}</div>
			{/if}
		{/each}
	</section>

	{#if note}<div class="hc-notice" role="status"><span class="hc-notice-text">{note}</span></div>{/if}
	{#if silent.length}
		<div class="hc-notice bad">
			<span class="hc-notice-text"
				>{silent.map((d) => displayName(d)).join(', ')}
				{silent.length === 1 ? 'isn’t' : 'aren’t'} answering<span class="hc-small"
					>Check {silent.length === 1 ? 'its' : 'their'} power and Wi-Fi. If an address changed,
					set the new one on its row in Devices.</span
				></span
			>
			<button class="hc-btn small" onclick={() => host().ui.navigate(devicesHref('quiet'))}
				>Show {silent.length === 1 ? 'it' : 'them'}</button
			>
		</div>
	{/if}
	{#each raised as a (a.id)}
		<div class="hc-notice" class:bad={a.severity === 'error' || a.severity === 'critical'}>
			<span class="hc-notice-text">{a.message}</span>
			<button class="hc-btn small" onclick={() => host().ui.openDevice(a.device_id)}>Open it</button>
		</div>
	{/each}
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

	{/if}
</div>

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
	.wall {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(100%, 340px), 1fr));
		gap: var(--space-3);
	}
	.unread {
		margin: 0;
		padding: 0 var(--space-4) var(--space-3);
	}
	.ctl {
		all: unset;
		box-sizing: border-box;
		cursor: pointer;
		display: flex;
		flex-direction: column;
		gap: var(--space-2);
		min-width: 0;
		padding: var(--space-3) var(--space-4) var(--space-4);
		border: 1px solid var(--line);
		border-radius: var(--r-l);
		background: var(--bg);
	}
	.ctl:hover {
		border-color: var(--line-strong);
	}
	.ctl:focus-visible {
		outline: 2px solid var(--accent);
		outline-offset: 2px;
	}
	.ctl.gone {
		border-color: var(--state-bad);
	}
	.ctl-head {
		display: flex;
		align-items: baseline;
		justify-content: space-between;
		gap: var(--space-2);
		flex-wrap: wrap;
	}
	.ctl-head b {
		font-weight: 600;
		overflow-wrap: anywhere;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-1) var(--space-2);
	}
	.hc-chip.new {
		color: var(--accent);
		border-color: var(--accent);
	}
	.hc-notice-text .hc-small,
	.hc-item-body .hc-small {
		display: block;
	}
	.hc-panel {
		overflow: hidden;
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
</style>
