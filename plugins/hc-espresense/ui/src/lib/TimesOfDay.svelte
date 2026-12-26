<!-- The times of day (morning, evening, night): today's timeline, each time
     with its starts, and their editor. Rooms choose scenes by them. -->
<script>
	// The app's own time picker, in an app that has one (v0.1.113 on); else the browser's.
	const appPicker = typeof customElements !== 'undefined' && !!customElements.get('hc-time-input');
	import { DAYS, STARTER_PERIODS, atWords, dayPlan, dayWords, minuteTime, periodColor, periodId, periodsProblem } from './espresense.js';

	let { p: plugin, hc } = $props();
	const status = $derived(plugin.status);
	const periods = $derived(plugin.periods);
	const canAct = $derived(plugin.canAct);
	const now = $derived(plugin.now);
	const busy = $derived(plugin.busy);
	const act = (...a) => plugin.act(...a);
	const timeText = (t) => plugin.timeText(t);

	// The "Time of day" device homeCore has for it, for its own page.
	let devices = $state([]);
	$effect(() => hc?.devices.subscribe((list) => (devices = list)));
	const todDevice = $derived(devices.find((d) => d.device_id.endsWith('.time_of_day')));

	// homeCore's modes, for a time of day that follows one.
	let modes = $state([]);
	let modesError = $state('');
	async function readModes() {
		try {
			const r = await hc.fetch('/devices');
			if (!r.ok) throw new Error(`HTTP ${r.status}`);
			const d = await r.json();
			modes = (Array.isArray(d) ? d : (d.devices ?? []))
				.filter((x) => x.device_id?.startsWith('core.mode_'))
				.map((x) => ({ id: x.device_id, name: x.name || x.device_id }))
				.sort((a, b) => a.name.localeCompare(b.name));
			modesError = '';
		} catch (e) {
			modesError = `homeCore’s modes couldn’t be read (${e?.message || 'it failed'}), so none can be chosen.`;
		}
	}
	$effect(() => {
		if (hc) void readModes();
	});
	const modeName = (id) => modes.find((m) => m.id === id)?.name ?? id;

	// Today, Monday 0, and the minute of the day, for the timeline.
	const weekday = $derived((new Date(now).getDay() + 6) % 7);
	const nowMinute = $derived(new Date(now).getHours() * 60 + new Date(now).getMinutes());
	const hourText = (h) => timeText(minuteTime(h * 60)).replace(':00', '');
	// The times of day being edited, or null.
	let periodsDraft = $state(null);
	const periodsIssue = $derived(periodsDraft ? periodsProblem(periodsDraft) : '');
	function editPeriods(start) {
		periodsDraft = $state.snapshot(start ?? periods).map((p) => ({
			...p,
			mode: p.mode ?? '',
			starts: p.starts.map((st) => (st.at === 'sun' ? { ...st, before: Number(st.offset_min) < 0 } : st))
		}));
	}
	function addPeriod() {
		const taken = periodsDraft.map((p) => p.id);
		periodsDraft = [...periodsDraft, { id: periodId('New time', taken), name: '', starts: [{ days: [0, 1, 2, 3, 4, 5, 6], at: 'clock', time: '12:00' }], mode: '', fresh: true }];
	}
	function movePeriod(i, by) {
		const j = i + by;
		if (j < 0 || j >= periodsDraft.length) return;
		const out = [...periodsDraft];
		[out[i], out[j]] = [out[j], out[i]];
		periodsDraft = out;
	}
	function toggleDay(start, d) {
		start.days = start.days.includes(d) ? start.days.filter((x) => x !== d) : [...start.days, d].sort((a, b) => a - b);
	}
	function startKind(start, kind) {
		if (kind === 'clock') {
			start.at = 'clock';
			start.time = start.time ?? '12:00';
		} else {
			start.at = 'sun';
			start.event = start.event ?? 'sunset';
			start.offset_min = start.offset_min ?? 0;
			start.before = Number(start.offset_min) < 0;
		}
	}
	async function savePeriods() {
		const taken = [];
		const out = periodsDraft.map((p) => {
			// A new time's id comes from its name.
			const id = p.fresh ? periodId(p.name, [...taken, ...periodsDraft.filter((q) => !q.fresh).map((q) => q.id)]) : p.id;
			taken.push(id);
			return {
				id,
				name: p.name.trim(),
				starts: p.starts.map((st) =>
					st.at === 'clock' ? { days: st.days, at: 'clock', time: st.time } : { days: st.days, at: 'sun', event: st.event, offset_min: Math.round(Number(st.offset_min)) || 0 }
				),
				...(p.mode ? { mode: p.mode } : {})
			};
		});
		if (await act('periods', 'set_periods', { periods: out }, 'Times of day saved.')) {
			periodsDraft = null;
			void readModes();
		}
	}
</script>

{#snippet sunIcon()}
	<svg class="sun" viewBox="0 0 16 16" aria-hidden="true"
		><circle cx="8" cy="8" r="3" /><path d="M8 1.5v1.8M8 12.7v1.8M1.5 8h1.8M12.7 8h1.8M3.4 3.4l1.3 1.3M11.3 11.3l1.3 1.3M3.4 12.6l1.3-1.3M11.3 4.7l1.3-1.3" /></svg
	>
{/snippet}
{#snippet timeline(list, live)}
	{@const plan = dayPlan(list, weekday, status?.sun)}
	{#if plan.length}
		<div
			class="tl"
			role="img"
			aria-label={`Today: ${plan.map((g) => `${list.find((p) => p.id === g.id)?.name || 'none'} from ${timeText(minuteTime(g.from))}`).join(', ')}`}
		>
			<div class="tl-bar">
				{#each plan as g (g.from)}
					{@const i = list.findIndex((p) => p.id === g.id)}
					{@const name = list[i]?.name || ''}
					<span
						class="tl-seg"
						class:none={i < 0}
						class:now={live && nowMinute >= g.from && nowMinute < g.to}
						style:left={`${(g.from / 1440) * 100}%`}
						style:width={`${((g.to - g.from) / 1440) * 100}%`}
						style:--tod={i < 0 ? 'transparent' : periodColor(name, i)}
						title={`${name || 'None'}: ${timeText(minuteTime(g.from))} to ${timeText(minuteTime(g.to))}`}
					>
						{#if g.to - g.from >= 100}<span class="tl-label">{name}</span>{/if}
					</span>
				{/each}
				{#if live}<span class="tl-now" style:left={`${(nowMinute / 1440) * 100}%`}></span>{/if}
			</div>
			<div class="tl-ticks" aria-hidden="true">
				{#each [0, 6, 12, 18, 24] as h (h)}<span style:left={`${(h / 24) * 100}%`}>{hourText(h)}</span>{/each}
			</div>
		</div>
	{/if}
{/snippet}

<!-- Times of day -->
<section class="hc-panel">
	<div class="hc-panel-head">
		<h2>Times of day</h2>
		<span class="acts">
			{#if todDevice}<button class="hc-btn small quiet" title="The Time of day device’s own page" onclick={() => hc.ui.openDevice(todDevice.device_id)}>Details</button>{/if}
			{#if canAct && !periodsDraft}
				<button class="hc-btn small" onclick={() => editPeriods()}>{periods.length ? 'Change' : 'Set up'}</button>
			{/if}
		</span>
	</div>
	{#if !periodsDraft}
		{#if !periods.length}
			<div class="hc-empty"><span>Rooms use the same scenes at any hour. Set up times of day (morning, evening, night) to give each its own scenes.</span></div>
		{:else}
			<div class="hc-panel-body tl-body">{@render timeline(periods, true)}</div>
			<ul class="hc-list periods">
				{#each periods as p, i (p.id)}
					<li class="hc-item" class:now={status.period === p.id} style:--tod={periodColor(p.name, i)}>
						<span class="swatch" aria-hidden="true"></span>
						<span class="tod-name">
							<strong>{p.name}</strong>
							{#if status.period === p.id}<span class="hc-state tag on">Now</span>{/if}
						</span>
						<span class="tod-starts">
							{#each p.starts as st, k (k)}
								<span class="tod-start">
									<span class="muted">{dayWords(st.days)}</span>
									<span class="tod-at">{#if st.at === 'sun'}{@render sunIcon()}{/if}{atWords(st, timeText)}</span>
								</span>
							{/each}
							{#if p.mode}<span class="tod-start mode"><span class="muted">While</span> <span class="tod-at">{modeName(p.mode)}</span> <span class="muted">is on</span></span>{/if}
						</span>
					</li>
				{/each}
			</ul>
			{#if periods.some((p) => p.starts.some((st) => st.at === 'sun')) && !status.sun}
				<p class="hc-small warn foot">Sunrise and sunset aren’t known yet (homeCore’s Day Mode tells them), so times that start by the sun wait.</p>
			{:else if status.sun}
				<p class="hc-small foot">Today: sunrise {timeText(status.sun.rise)}, sunset {timeText(status.sun.set)}.</p>
			{/if}
		{/if}
	{:else}
		<div class="hc-panel-body periods-edit">
			{#if !periodsDraft.length}
				<div class="hc-empty">
					<span>No times of day yet.</span>
					<button class="hc-btn" onclick={() => editPeriods(STARTER_PERIODS)}>Start with Morning, Day, Evening and Night</button>
				</div>
			{/if}
			{#if periodsDraft.length}
				{@render timeline(periodsDraft, false)}
				<p class="hc-small">
					Each time of day lasts until the next one starts, across midnight and the week. Starts can differ by day: a later morning at
					weekends, say. A time that follows a mode takes over while the mode is on, whatever the clock says; the first in the list wins if
					several are on.
				</p>
			{/if}
			{#each periodsDraft as p, i (i)}
				{@const label = p.name || 'this time of day'}
				<div class="period" style:--tod={periodColor(p.name, i)}>
					<div class="period-head">
						<input class="hc-input period-name" type="text" maxlength="40" bind:value={p.name} placeholder="Name, like Morning" aria-label="Name" />
						<span class="period-tools">
							<button class="hc-btn icon small quiet" disabled={i === 0} onclick={() => movePeriod(i, -1)} aria-label={`Move ${label} up`} title="Move up">↑</button>
							<button class="hc-btn icon small quiet" disabled={i === periodsDraft.length - 1} onclick={() => movePeriod(i, 1)} aria-label={`Move ${label} down`} title="Move down">↓</button>
							<button class="hc-btn icon small quiet danger" aria-label={`Remove ${label}`} title="Remove" onclick={() => (periodsDraft = periodsDraft.filter((_, j) => j !== i))}>✕</button>
						</span>
					</div>
					<div class="starts">
						<span class="hc-eyebrow">Starts</span>
						{#each p.starts as st, k (k)}
							<div class="start">
								<span class="hc-seg days" role="group" aria-label={`Days: ${dayWords(st.days) || 'none'}`}>
									{#each DAYS as d, n (d)}
										<button aria-pressed={st.days.includes(n)} aria-label={d} onclick={() => toggleDay(st, n)}>{d.slice(0, 2)}</button>
									{/each}
								</span>
								<span class="hc-seg" role="group" aria-label="Starts by">
									<button aria-pressed={st.at === 'clock'} onclick={() => startKind(st, 'clock')}>At a time</button>
									<button aria-pressed={st.at === 'sun'} onclick={() => startKind(st, 'sun')}>{@render sunIcon()}By the sun</button>
								</span>
								<span class="when">
									{#if st.at === 'clock'}
										{#if appPicker}
											<hc-time-input value={st.time} label="Time" step="5" onchange={(e) => (st.time = e.currentTarget.value)}></hc-time-input>
										{:else}
											<input class="hc-input" type="time" aria-label="Time" bind:value={st.time} />
										{/if}
									{:else}
										<input
											class="hc-input mins"
											type="number"
											min="0"
											max="240"
											step="5"
											aria-label="Minutes"
											value={Math.abs(Number(st.offset_min) || 0)}
											oninput={(e) => (st.offset_min = (st.before ? -1 : 1) * Math.abs(Number(e.currentTarget.value) || 0))}
										/>
										<select
											class="hc-select"
											aria-label="Before or after"
											value={st.before ? 'before' : 'after'}
											onchange={(e) => {
												st.before = e.currentTarget.value === 'before';
												st.offset_min = (st.before ? -1 : 1) * Math.abs(Number(st.offset_min) || 0);
											}}
										>
											<option value="before">min before</option>
											<option value="after">min after</option>
										</select>
										<select class="hc-select" aria-label="Sun" bind:value={st.event}>
											<option value="sunrise">sunrise</option>
											<option value="sunset">sunset</option>
										</select>
									{/if}
								</span>
								<button class="hc-btn icon small quiet danger last" aria-label={`Remove this start of ${label}`} title="Remove this start" onclick={() => (p.starts = p.starts.filter((_, j) => j !== k))}>✕</button>
							</div>
						{/each}
					</div>
					<div class="period-mode">
						<button class="hc-btn small quiet" onclick={() => (p.starts = [...p.starts, { days: [5, 6], at: 'clock', time: '08:00' }])}>Add a start</button>
						<label class="mode-pick">
							<span class="hc-small">Or while a mode is on</span>
							<select class="hc-select" bind:value={p.mode}>
								<option value="">No mode</option>
								{#if p.mode && !modes.some((m) => m.id === p.mode)}<option value={p.mode}>{p.mode}</option>{/if}
								{#each modes as m (m.id)}<option value={m.id}>{m.name}</option>{/each}
							</select>
						</label>
						{#if modesError}<span class="hc-small bad">{modesError}</span>{/if}
					</div>
				</div>
			{/each}
			<button class="hc-btn add-big" onclick={addPeriod}>Add a time of day</button>
			{#if periodsIssue}<p class="hc-small warn">{periodsIssue}</p>{/if}
			<div class="acts end">
				<button class="hc-btn" onclick={() => (periodsDraft = null)}>Cancel</button>
				<button class="hc-btn go" disabled={busy === 'periods' || !!periodsIssue} onclick={savePeriods}>Save</button>
			</div>
		</div>
	{/if}
</section>

<style>
	/* Times of day: a timeline of today, then each with its starts. A time's
	   color is its own (data): a tint behind its name, the full color under it. */
	.tl-body {
		padding-bottom: var(--space-2);
	}
	.tl-bar {
		position: relative;
		height: 34px;
		border-radius: var(--r-s);
		overflow: hidden;
		background: var(--surface-2);
		border: 1px solid var(--line);
	}
	.tl-seg {
		position: absolute;
		top: 0;
		bottom: 0;
		display: flex;
		align-items: center;
		padding: 0 var(--space-2);
		overflow: hidden;
		background: color-mix(in srgb, var(--tod) 30%, var(--surface));
		border-bottom: 4px solid var(--tod);
		border-right: 1px solid var(--surface);
	}
	.tl-seg.none {
		background: transparent;
		border-bottom-color: transparent;
	}
	.tl-seg.now {
		background: color-mix(in srgb, var(--tod) 45%, var(--surface));
	}
	.tl-label {
		font-size: var(--text-small);
		font-weight: 600;
		color: var(--ink);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.tl-now {
		position: absolute;
		top: 0;
		bottom: 0;
		width: 2px;
		margin-left: -1px;
		background: var(--ink);
	}
	.tl-ticks {
		position: relative;
		height: 18px;
		margin-top: var(--space-1);
		font-size: var(--text-label);
		color: var(--ink-muted);
	}
	.tl-ticks span {
		position: absolute;
		transform: translateX(-50%);
		white-space: nowrap;
	}
	.tl-ticks span:first-child {
		transform: none;
	}
	.tl-ticks span:last-child {
		transform: translateX(-100%);
	}
	.periods .hc-item {
		display: grid;
		grid-template-columns: auto minmax(8rem, 12rem) 1fr;
		gap: var(--space-3);
		align-items: center;
	}
	.periods .hc-item.now {
		background: color-mix(in srgb, var(--tod) 10%, transparent);
	}
	.tod-name {
		display: flex;
		gap: var(--space-2);
		align-items: center;
		min-width: 0;
	}
	.tod-starts {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.tod-start {
		display: inline-flex;
		gap: var(--space-2);
		align-items: center;
		padding: 3px var(--space-3);
		border-radius: var(--r-pill);
		border: 1px solid var(--line);
		font-size: 13px;
		white-space: nowrap;
	}
	.tod-start.mode {
		border-style: dashed;
		gap: var(--space-1);
	}
	.tod-at {
		display: inline-flex;
		gap: var(--space-1);
		align-items: center;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
	}
	svg.sun {
		width: 15px;
		height: 15px;
		fill: none;
		stroke: currentColor;
		stroke-width: 1.4;
		stroke-linecap: round;
	}
	/* Their editor. */
	.periods-edit {
		display: grid;
		gap: var(--space-3);
	}
	.periods-edit .hc-empty {
		padding: var(--space-4);
	}
	.period {
		display: grid;
		gap: var(--space-3);
		padding: var(--space-4);
		border-radius: var(--r-m);
		border: 1px solid var(--line);
		border-left: 4px solid var(--tod);
		background: var(--surface-2);
	}
	.period-head {
		display: flex;
		gap: var(--space-3);
		align-items: center;
	}
	.period-name {
		flex: 1;
		min-width: 0;
		max-width: 22rem;
		font-weight: 600;
	}
	.period-tools {
		margin-left: auto;
		display: inline-flex;
		gap: 2px;
	}
	.starts {
		display: grid;
		gap: var(--space-2);
	}
	.start {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2) var(--space-3);
		align-items: center;
		padding: var(--space-2) var(--space-3);
		border-radius: var(--r-m);
		background: var(--surface);
		border: 1px solid var(--card-line);
	}
	.start > .last {
		margin-left: auto;
	}
	.days > button {
		min-width: 38px;
		justify-content: center;
	}
	.hc-seg > button {
		display: inline-flex;
		align-items: center;
		gap: var(--space-1);
	}
	.when {
		display: inline-flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
	}
	.mins {
		width: 4.5rem;
	}
	.when hc-time-input {
		min-width: 8.5rem;
	}
	.add-big {
		justify-content: center;
		border-style: dashed;
	}
	.period-mode {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2) var(--space-4);
		align-items: center;
		justify-content: space-between;
	}
	.mode-pick {
		display: inline-flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		align-items: center;
	}
	@media (max-width: 640px) {
		.periods .hc-item {
			grid-template-columns: auto 1fr;
		}
		.tod-starts {
			grid-column: 2;
		}
		.tod-start {
			white-space: normal;
		}
	}
</style>
