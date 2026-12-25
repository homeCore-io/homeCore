<!-- A temperature sensor: its reading, "Tell me when" — kept as homeCore's
     own alert rules, so they ring the bell, show on the Alerts page, clear by
     themselves and can start automations — and how it reports. The sensor's
     own limits (set in the YoLink app) are shown, not changed. -->
<script>
	import { ago, ALERT_RULES_HREF, batteryLow, BATTERY_WORDS, limitOf, num, quarters, quietAfter, SIGNAL_WORDS, temp, tempNumber, tempUnit, toCelsius } from './yolink.js';
	import { build, channels, FOR_CHOICES, readRules, rulesFor, ruleName, saveRule } from './tell.js';

	let { hc, dev, row = null, status = null } = $props();
	let alerts = $state();
	$effect(() => hc?.alerts?.subscribe((list) => (alerts = list)));

	const a = $derived(dev?.attributes ?? {});
	const label = $derived(dev ? hc.devices.label(dev) : '');
	let unitsTick = $state(0);
	$effect(() => hc?.units?.subscribe?.(() => unitsTick++));
	const unit = $derived((void unitsTick, tempUnit(hc)));
	const q = $derived(quarters(dev));
	const canEdit = $derived(!!hc?.me.can('automations:write'));
	const off = $derived(dev?.available === false);

	let rules = $state([]);
	let readError = $state('');
	let chans = $state([]);
	async function read() {
		const r = await readRules(hc);
		rules = r.rules;
		readError = r.error;
	}
	const id = $derived(dev?.device_id);
	$effect(() => {
		if (!hc || !id) return;
		void read();
		void channels(hc).then((c) => (chans = c));
	});
	const mine = $derived(rulesFor(rules, dev?.device_id));
	const on = (r) => !!r && r.enabled !== false;

	// The form: in the person's units, saved in °C.
	let warm = $state({ on: false, value: '', for: 15 });
	let cold = $state({ on: false, value: '' });
	let notify = $state('');
	let loadedFor = $state('');
	$effect(() => {
		// Fill the form from the rules once they are read (and again for
		// another device), not while someone is typing.
		const key = `${dev?.device_id}|${mine.above?.id ?? ''}|${mine.below?.id ?? ''}|${unit}`;
		if (key === loadedFor) return;
		loadedFor = key;
		warm = { on: on(mine.above), value: mine.above ? String(tempNumber(hc, mine.above.value)) : '', for: mine.above?.for_minutes ?? 15 };
		cold = { on: on(mine.below), value: mine.below ? String(tempNumber(hc, mine.below.value)) : '' };
		notify = (mine.above ?? mine.below)?.notify ?? '';
	});

	let saving = $state(false);
	let error = $state('');
	let saved = $state('');
	async function save(op) {
		error = '';
		const f = op === 'above' ? warm : cold;
		const was = op === 'above' ? mine.above : mine.below;
		const value = toCelsius(hc, f.value);
		if (f.on && value === undefined) {
			error = `Give a temperature in ${unit}.`;
			return;
		}
		if (!f.on && !was) return;
		saving = true;
		const rule = build({
			was,
			deviceId: dev.device_id,
			deviceName: label.replace(/ (temperature|temp sensor|temperature sensor)$/i, ''),
			op,
			value: value ?? was?.value,
			forMinutes: op === 'above' ? Number(warm.for) : (was?.for_minutes ?? 0),
			notify,
			enabled: f.on,
			label: `${op === 'above' ? 'Warmer' : 'Colder'} than ${f.value}${unit}`
		});
		const r = await saveRule(hc, rule);
		saving = false;
		if (r.error) error = r.error;
		else {
			saved = `Saved as the alert rule “${r.rule.name}”.`;
			setTimeout(() => (saved = ''), 6000);
			await read();
		}
	}
	const saveBoth = async () => {
		if (mine.above || warm.on) await save('above');
		if (mine.below || cold.on) await save('below');
	};
	const ruleNameShown = $derived(mine.above?.name ?? mine.below?.name ?? ruleName(label.replace(/ (temperature|temp sensor|temperature sensor)$/i, ''), 'above'));
	// Only the sides that are set: YoLink's "no limit" (±1000) is none.
	const lo = $derived(limitOf(a.temp_limit_low));
	const hi = $derived(limitOf(a.temp_limit_high));
	const limits = $derived(
		(void unitsTick,
		lo !== undefined && hi !== undefined
			? `${temp(hc, lo)} to ${temp(hc, hi)}`
			: lo !== undefined
				? `below ${temp(hc, lo)}`
				: hi !== undefined
					? `above ${temp(hc, hi)}`
					: '')
	);
	const humidity = $derived(num(a.humidity));
	// "Checked in 8 min ago" moves on while the panel is open.
	let now = $state(Date.now());
	$effect(() => {
		const t = setInterval(() => (now = Date.now()), 30000);
		return () => clearInterval(t);
	});
</script>

<div class="view">
	<section class="hc-panel">
		<div class="hc-panel-body hero">
			<span class="big hc-num" class:off>{off ? 'Not reporting' : (void unitsTick, temp(hc, a.temperature))}</span>
			<span class="hc-small"
				>{humidity !== undefined ? `${Math.round(humidity)}% humidity` : 'A probe, temperature only'}{a.too_warm === true
					? ' · above its own limit'
					: a.too_cold === true
						? ' · below its own limit'
						: ''}</span
			>
		</div>
	</section>

	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Tell me when</h2>
			{#if readError !== 'forbidden'}<button class="hc-btn small quiet" onclick={() => hc.ui.navigate(ALERT_RULES_HREF)}>Do something</button>{/if}
		</div>
		<div class="hc-panel-body rules">
			{#if readError === 'forbidden'}
				<span class="hc-small">You can’t see the house’s alert rules. Someone who can change automations can set these.</span>
			{:else}
				<label class="line"
					><input type="checkbox" role="switch" class="hc-switch" bind:checked={warm.on} disabled={!canEdit || saving} onchange={() => save('above')} /><span>It’s warmer than</span><input
						class="hc-input n"
						type="number"
						step="0.5"
						bind:value={warm.value}
						disabled={!canEdit || saving}
						onchange={() => warm.on && save('above')}
					/><span>{unit} for</span><select class="hc-select" bind:value={warm.for} disabled={!canEdit || saving} onchange={() => warm.on && save('above')}>
						{#each FOR_CHOICES as [m, words] (m)}<option value={m}>{words}</option>{/each}
					</select></label
				>
				<label class="line"
					><input type="checkbox" role="switch" class="hc-switch" bind:checked={cold.on} disabled={!canEdit || saving} onchange={() => save('below')} /><span>It’s colder than</span><input
						class="hc-input n"
						type="number"
						step="0.5"
						placeholder={unit.includes('F') ? 'e.g. 32' : 'e.g. 0'}
						bind:value={cold.value}
						disabled={!canEdit || saving}
						onchange={() => cold.on && save('below')}
					/><span>{unit}</span></label
				>
				<label class="line"
					><span>Tell</span><select class="hc-select" bind:value={notify} disabled={!canEdit || saving} onchange={saveBoth}>
						<option value="">No one, just show it</option>
						<option value="all">Every channel</option>
						{#each chans as c (c)}<option value={c}>{c}</option>{/each}
						{#if notify && notify !== 'all' && !chans.includes(notify)}<option value={notify}>{notify}</option>{/if}
					</select></label
				>
				{#if error}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{error}</span></div>{/if}
				{#if saved}<span class="hc-state good" role="status">{saved}</span>{/if}
				<span class="hc-small"
					>Saved as the alert rule “{ruleNameShown}” (Settings › Alert rules): on the bell and the Alerts page, clearing by itself when it’s back in range.{limits
						? ` The sensor’s own limits in the YoLink app (${limits}) are shown, not changed.`
						: ''}{canEdit ? '' : ' Only someone who can change automations can change these.'}</span
				>
			{/if}
		</div>
	</section>

	<div class="tiles">
		<div class="hc-stat" class:bad={off}>
			<span class="hc-eyebrow">Checked in</span>
			<span class="hc-stat-value">{a.last_seen ? ago(a.last_seen, now) : 'Not yet'}</span>
			{#if quietAfter(status)}<span class="hc-small">offline after {quietAfter(status)} quiet</span>{/if}
		</div>
		<div class="hc-stat" class:bad={row?.signal === 'poor'}>
			<span class="hc-eyebrow">Signal</span>
			<span class="hc-stat-value">{SIGNAL_WORDS[row?.signal ?? 'unknown']}</span>
			{#if row?.rssi}<span class="hc-small">{row.rssi} dBm</span>{/if}
		</div>
		<div class="hc-stat" class:bad={batteryLow(dev, alerts)}>
			<span class="hc-eyebrow">Battery</span>
			<span class="hc-stat-value">{q === undefined ? 'Not reported' : `${batteryLow(dev, alerts) ? 'Low' : BATTERY_WORDS[q]} · ${q} of 4`}</span>
		</div>
	</div>
</div>

<style>
	.view {
		display: flex;
		flex-direction: column;
		gap: var(--space-4);
	}
	.hero {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: var(--space-1) var(--space-4);
	}
	.big {
		flex: 1;
		font-size: var(--text-title);
		font-weight: 600;
		line-height: 1.15;
	}
	.big.off {
		color: var(--state-bad-ink);
		font-family: inherit;
		font-size: var(--text-section);
	}
	.rules {
		display: flex;
		flex-direction: column;
		gap: var(--space-3);
	}
	.line {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--space-2);
	}
	.n {
		width: 84px;
	}
	.line .hc-select {
		width: auto;
		max-width: 100%;
	}
	.tiles {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: var(--space-3);
	}
	.tiles .hc-stat {
		padding: var(--space-3);
	}
	/* A device's panel is narrow: the figures are words, not headline numbers. */
	.tiles .hc-stat-value {
		font-size: var(--text-row);
		line-height: 1.3;
	}
	@media (max-width: 480px) {
		.tiles {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
	}
</style>
