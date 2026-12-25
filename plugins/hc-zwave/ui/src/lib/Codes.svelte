<!-- A lock's codes: each slot, who it is for and when it was last used. Codes
     go to the lock and are never shown or kept by homeCore; only admins can
     change them. -->
<script>
	import { failed, slotLine } from './zwave.js';

	let { hc, deviceId, slots = [], names = {}, lastUsed = {}, admin = false, onchanged } = $props();

	let all = $state(false);
	let editing = $state(null); // { slot, person, code, isNew }
	let busy = $state(0);
	let error = $state('');
	let said = $state('');

	const used = $derived(slots.filter((s) => s.status !== 'available'));
	const empty = $derived(slots.filter((s) => s.status === 'available'));
	const shown = $derived(all ? slots : [...used, ...empty.slice(0, 2)].sort((x, y) => x.slot - y.slot));

	async function act(id, params, done) {
		error = '';
		said = '';
		busy = params.slot;
		const r = await hc.action(id, { device_id: deviceId, ...params });
		busy = 0;
		const err = failed(r);
		if (err) error = err;
		else {
			said = done;
			onchanged?.();
		}
		return !err;
	}

	const toggle = (s) => act('set_code_enabled', { slot: s.slot, enabled: s.status === 'disabled' }, s.status === 'disabled' ? `Code ${s.slot} is on.` : `Code ${s.slot} is off, still on the lock.`);

	async function clear(s) {
		const ok = await hc.ui.confirm({
			title: `Clear code ${s.slot}${names[s.slot] ? ` · ${names[s.slot]}` : ''}?`,
			body: 'The code stops opening the lock, and is gone from it.',
			go: 'Clear',
			danger: true
		});
		if (ok) await act('clear_user_code', { slot: s.slot }, `Code ${s.slot} is cleared.`);
	}

	const open = (s) => (editing = { slot: s.slot, person: names[s.slot] ?? '', code: '', isNew: s.status === 'available' });
	const codeOk = $derived(!editing || (editing.isNew ? /^[0-9]{4,8}$/.test(editing.code) : editing.code === '' || /^[0-9]{4,8}$/.test(editing.code)));

	async function sendCode(ev) {
		ev.preventDefault();
		if (!editing || !codeOk) return;
		const params = { slot: editing.slot, person: editing.person.trim() };
		if (editing.code) params.code = editing.code;
		// The code leaves this screen as it goes: not kept here either.
		editing.code = '';
		const ok = await act('set_user_code', params, params.code ? `Code ${params.slot} is on the lock.` : `Code ${params.slot} renamed.`);
		if (ok) editing = null;
	}
</script>

<div class="codes">
	<span class="hc-small">Codes go to the lock and are never shown or kept by homeCore. Only admins can change them.</span>
	<div class="hc-panel">
		<ul class="hc-list">
			{#each shown as s (s.slot)}
				<li class="hc-item">
					<span class="hc-item-icon hc-num" aria-hidden="true">{s.slot}</span>
					<span class="hc-item-body"
						><span class:unused={s.status === 'available'}>{s.status === 'available' ? 'Empty' : names[s.slot] ?? `Code ${s.slot}`}</span>{#if slotLine(s, lastUsed[s.slot])}<span class="hc-small">{slotLine(s, lastUsed[s.slot])}</span>{/if}</span
					>
					{#if admin}
						{#if s.status === 'available'}
							<button class="hc-btn small" disabled={!!busy} aria-label={`Add a code in slot ${s.slot}`} onclick={() => open(s)}>Add a code</button>
						{:else}
							<span class="btns">
								<button class="hc-btn small" disabled={!!busy} onclick={() => toggle(s)}>{s.status === 'disabled' ? 'Turn on' : 'Turn off'}</button>
								<button class="hc-btn small" disabled={!!busy} onclick={() => open(s)}>Change</button>
								<button class="hc-btn small danger" disabled={!!busy} onclick={() => clear(s)}>Clear</button>
							</span>
						{/if}
					{/if}
				</li>
			{/each}
		</ul>
	</div>
	{#if slots.length > shown.length || all}
		<button class="hc-btn small quiet more" onclick={() => (all = !all)}>{all ? 'Show fewer' : `Show all ${slots.length} slots`}</button>
	{/if}
	{#if editing}
		<form class="hc-panel" onsubmit={sendCode}>
			<div class="hc-panel-head"><h3>Code {editing.slot}</h3></div>
			<div class="hc-panel-body edit">
			<div class="two">
				<label class="hc-field"><span class="hc-label">Who it’s for</span><input type="text" placeholder="e.g. Dog walker" bind:value={editing.person} /></label>
				<label class="hc-field"
					><span class="hc-label">{editing.isNew ? 'Code (4 to 8 digits)' : 'New code (blank keeps it)'}</span><input
						type="password"
						inputmode="numeric"
						autocomplete="off"
						maxlength="8"
						bind:value={editing.code}
					/></label
				>
			</div>
			<div class="end">
				<button type="button" class="hc-btn" onclick={() => (editing = null)}>Cancel</button>
				<button class="hc-btn go" disabled={!codeOk || !!busy}>{editing.code ? 'Send to the lock' : 'Save'}</button>
			</div>
			</div>
		</form>
	{/if}
	{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
	{#if said}<span class="hc-state good">{said}</span>{/if}
</div>

<style>
	.codes {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.hc-item-body .hc-small {
		display: block;
	}
	.hc-item-icon {
		font-size: var(--text-small);
	}
	.unused {
		font-weight: 500;
		color: var(--ink-muted);
	}
	.btns {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.more {
		align-self: flex-start;
	}
	.hc-state {
		white-space: normal;
	}
	.edit {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.two {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(100%, 170px), 1fr));
		gap: var(--space-3);
	}
	.end {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		justify-content: flex-end;
	}
</style>
