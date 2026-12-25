<!-- A device's own settings — its configuration parameters, named as its
     device file describes them. A change goes to the device straight away. -->
<script>
	import { failed } from './zwave.js';

	let { hc, deviceId, dev = null, admin = false, onloaded } = $props();
	const childLock = $derived(dev?.attributes?.child_lock);

	let params = $state(null);
	let error = $state('');
	let busy = $state('');
	let saved = $state('');

	async function load(refresh = false) {
		busy = refresh ? 'refresh' : busy;
		const r = await hc.query('get_config_params', { device_id: deviceId, refresh });
		busy = '';
		const err = failed(r);
		if (err) {
			error = err;
			params = params ?? [];
		} else {
			error = '';
			params = r.data.params ?? [];
		}
		onloaded?.(params.length);
	}
	$effect(() => {
		if (hc && deviceId) void load();
	});

	async function set(p, raw) {
		const value = Number(raw);
		if (!Number.isFinite(value)) return;
		busy = String(p.param);
		error = '';
		saved = '';
		const r = await hc.action('set_config_param', { device_id: deviceId, param: p.param, property_key: p.property_key ?? undefined, value });
		busy = '';
		const err = failed(r);
		if (err) error = `${p.label}: ${err}`;
		else saved = `${p.label} changed.`;
		await load();
	}

	async function defaults() {
		const ok = await hc.ui.confirm({
			title: 'Put every setting back to its default?',
			body: 'Each one the device has a default for goes back to it, on the device.',
			go: 'Back to defaults'
		});
		if (!ok) return;
		busy = 'defaults';
		const r = await hc.action('reset_config_params', { device_id: deviceId });
		busy = '';
		error = failed(r);
		if (!error) saved = 'Back to its defaults.';
		await load();
	}

	const help = (p) => p.description || (p.min !== null && p.max !== null && p.min !== undefined ? `${Number(p.min).toLocaleString()} to ${Number(p.max).toLocaleString()}` : '');
	const isDefault = (p) => p.default === null || p.default === undefined || p.value === p.default;
</script>
<div class="settings">
	<span class="hc-small">The device’s own settings, named as it describes them. Changes go to the device straight away.</span>
	{#if childLock !== undefined}
		<div class="hc-panel">
			<ul class="hc-list">
				<li class="hc-item">
					<span class="hc-item-body">Its own buttons<span class="hc-small">Child lock: the buttons on the device do nothing; homeCore still works it</span></span>
					<select
						class="hc-select"
						aria-label="Its own buttons"
						value={childLock ? 'locked' : 'work'}
						disabled={!admin || busy === 'child'}
						onchange={async (e) => {
							busy = 'child';
							error = '';
							const r = await hc.command(deviceId, { child_lock: e.currentTarget.value === 'locked' });
							busy = '';
							if (!r.ok) error = r.error;
						}}
					>
						<option value="work">Work</option>
						<option value="locked">Do nothing</option>
					</select>
				</li>
			</ul>
		</div>
	{/if}
	{#if params === null}
		<p class="hc-small">Reading its settings…</p>
	{:else if !params.length}
		<div class="hc-panel"><div class="hc-empty"><span>It has no settings of its own.</span></div></div>
	{:else}
		<div class="hc-panel">
			<ul class="hc-list">
				{#each params as p (`${p.param}/${p.property_key ?? ''}`)}
					<li class="hc-item">
						<span class="hc-item-body">{p.label}{#if help(p)}<span class="hc-small">{help(p)}</span>{/if}</span>
						{#if !isDefault(p)}<span class="hc-state tag info">Not the default</span>{/if}
						{#if p.states?.length && !p.allow_manual_entry}
							<select
								class="hc-select"
								aria-label={p.label}
								value={String(p.value)}
								disabled={!admin || !p.writeable || busy === String(p.param)}
								onchange={(e) => set(p, e.currentTarget.value)}
							>
								{#each p.states as s (s.value)}<option value={String(s.value)}>{s.label}</option>{/each}
							</select>
						{:else}
							<span class="numin"
								><input
									class="hc-input hc-num"
									type="number"
									aria-label={p.label}
									value={p.value}
									min={p.min ?? undefined}
									max={p.max ?? undefined}
									disabled={!admin || !p.writeable || busy === String(p.param)}
									onchange={(e) => set(p, e.currentTarget.value)}
								/>{#if p.unit}<span class="hc-small">{p.unit}</span>{/if}</span
							>
						{/if}
					</li>
				{/each}
			</ul>
		</div>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if saved}<span class="hc-state good">{saved}</span>{/if}
	<div class="btns">
		<button class="hc-btn small" disabled={!!busy} onclick={() => load(true)}>{busy === 'refresh' ? 'Reading' : 'Read them from the device'}</button>
		{#if admin && params?.length}<button class="hc-btn small" disabled={!!busy} onclick={defaults}>Back to defaults</button>{/if}
	</div>
	{#if !admin}<span class="hc-small">Only admins can change them.</span>{/if}
</div>

<style>
	.settings {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.hc-item-body .hc-small {
		display: block;
	}
	.hc-select {
		max-width: 100%;
	}
	.numin {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
	}
	.numin .hc-input {
		width: 96px;
	}
	.btns {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
</style>
