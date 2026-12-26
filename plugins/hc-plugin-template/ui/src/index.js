// The template plugin's own screens, as plain custom elements — the smallest
// complete example of a plugin's UI. The web app imports this module, creates
// the elements its manifest names, and sets their properties:
//
//   hc-template-page     (plugin.page)     host
//   hc-template-devices  (plugin.devices)  host
//   hc-template-card     (device.card)   host, deviceId, form
//   hc-template-bulb     (look.drawing)  host, thing, deviceId
//   hc-template-header   (look.piece)    host, room
//   hc-template-symbols  (look.symbol)   host, name
//
// The first two are the plugin's page in Settings › Plugins: its Overview
// tab and its Devices tab. Overview says whether it is working and what
// needs someone, and never lists devices. Devices lists every device, each
// once, under the app's own toolbar (`<hc-list-tools>`) for search, sort and
// filter chips. See "The plugin's page: Overview and Devices" in
// core/docs/plugin-development.md.
//
// The last three are for the looks (Settings › Look): once a look chooses
// them, they draw any device in the house, not only the plugin's. They draw
// from what they're given and never command a device: a drawing asks for a
// tap with an `act` event and the app does it.
//
// `host` is everything a screen may use (see core/sdk/ui/index.d.ts): the
// plugin's devices live, commands, its actions, the app's confirm and look.
// Each element draws into its own shadow root and adopts the app's parts
// stylesheet, so it looks like the app in light and dark.
//
// Screens read and write homeCore's names — `brightness_pct`, 0–100 — never
// the device's own scale: the plugin converted at the edge already.

/** Shared by the page, the device list and the card: a shadow root with the app's look, and re-drawing
 *  whenever a property or one of the plugin's devices changes. */
class Screen extends HTMLElement {
	#host;
	#stop;
	devices = [];

	constructor() {
		super();
		this.attachShadow({ mode: 'open' });
	}

	set host(h) {
		if (this.#host === h) return;
		this.#host = h;
		this.shadowRoot.adoptedStyleSheets = [h.theme.sheet];
		this.#stop?.();
		// Called now, and again on every change to the plugin's devices.
		this.#stop = h.devices.subscribe((list) => {
			this.devices = list;
			this.draw();
		});
	}
	get host() {
		return this.#host;
	}

	disconnectedCallback() {
		this.#stop?.();
		this.#stop = undefined;
	}

	/** Text made safe to put in markup. */
	esc(s) {
		return String(s ?? '').replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
	}

	draw() {}
}

/** Where the plugin's own page is, and its Devices tab narrowed to one chip. */
const pageHref = (h) => `/settings/plugins/${encodeURIComponent(h.pluginId)}`;
const devicesHref = (h, chip) => `${pageHref(h)}?tab=devices${chip ? `&show=${chip}` : ''}`;

/**
 * Overview (plugin.page): is it working, and what needs me? Figures at a
 * glance, then what needs a look with a button that goes to it. Never a list
 * of devices: a figure that counts them is the link to the Devices tab (a
 * button drawn as the tile), narrowed to a chip when it counts trouble. A
 * notice is only for what the figures don't already say, with a next step.
 */
class TemplatePage extends Screen {
	draw() {
		const h = this.host;
		const lit = this.devices.filter((d) => d.attributes.on === true);
		const quiet = this.devices.filter((d) => d.available === false);
		const names = (list) => list.map((d) => this.esc(h.devices.label(d))).join(', ');
		this.shadowRoot.innerHTML = `
			<style>
				.page { display: flex; flex-direction: column; gap: var(--space-4); }
				.hc-notice-text .hc-small { display: block; }
				/* A figure that opens the Devices tab is still a figure. */
				button.hc-stat { color: inherit; font: inherit; text-align: left; cursor: pointer; }
				button.hc-stat:hover { border-color: var(--line-strong); }
			</style>
			<div class="page">
				<section class="hc-stats" aria-label="The template plugin at a glance">
					<button type="button" class="hc-stat ${quiet.length ? 'bad' : ''}" data-go="${quiet.length ? 'quiet' : ''}">
						<span class="hc-eyebrow">Lights</span>
						<span class="hc-stat-value">${this.devices.length}</span>
						<span class="hc-small">${!this.devices.length ? 'None yet' : quiet.length ? `${quiet.length} not answering` : 'All answering'}</span>
					</button>
					<${lit.length ? 'button type="button" data-go="on"' : 'div'} class="hc-stat">
						<span class="hc-eyebrow">On now</span>
						<span class="hc-stat-value">${lit.length}</span>
						<span class="hc-small">${lit.length ? names(lit) : 'Every light is off'}</span>
					</${lit.length ? 'button' : 'div'}>
				</section>
				${
					quiet.length
						? `<div class="hc-notice bad">
							<span class="hc-notice-text">${quiet.length === 1 ? '1 light is' : `${quiet.length} lights are`} not answering
								<span class="hc-small">${names(quiet)}</span></span>
							<button class="hc-btn small" data-go="quiet">Show ${quiet.length === 1 ? 'it' : 'them'}</button>
						</div>`
						: ''
				}
				<p class="hc-small">This page comes with the plugin: see ui/src/index.js.</p>
			</div>`;
		// A figure or a notice's button goes to the Devices tab, narrowed to the chip
		// it is about: the toolbar there reads `show`, `sort` and `q` from the address.
		for (const b of this.shadowRoot.querySelectorAll('button[data-go]'))
			b.onclick = () => h.ui.navigate(devicesHref(h, b.dataset.go));
	}
}

/**
 * Devices (plugin.devices): every device the plugin registers, each once.
 *
 * The toolbar is the app's `<hc-list-tools>`, so search, sort and chips look
 * and answer the same on every plugin's device screen. You give it the chips
 * and the sorts, then ask it for the rows to draw with `view(rows, spec)`.
 * Buttons for the whole list (Add, Pair, Check all) go inside it as children.
 *
 * It is built once and kept: redrawing it with the table on every change
 * would take the cursor out of the search box. Only the rows are redrawn.
 */
class TemplateDevices extends Screen {
	#tools;
	#said = '';

	/** The parts that stay: the toolbar, the panel and its table's headings. */
	#build() {
		const root = this.shadowRoot;
		// `data-sort` on a heading: pressing it sorts by that key.
		root.innerHTML = `
			<style>
				.page { display: flex; flex-direction: column; gap: var(--space-4); }
				.hc-panel { overflow: hidden; }
				[hidden] { display: none !important; }
				tbody tr { cursor: pointer; }
				tbody tr:hover { background: var(--surface-2); }
				.name { all: unset; cursor: pointer; font-weight: 600; overflow-wrap: anywhere; }
				.name:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
				/* A phone: the app stacks an hc-table as a card per row, each value
				   under its heading. Give the cards the panel's inset. */
				@media (max-width: 640px) { .hc-table tbody tr { padding: var(--space-3) var(--space-4); } }
			</style>
			<div class="page">
				<div class="hc-notice bad" role="alert" hidden><span class="hc-notice-text"></span></div>
				<section class="hc-panel">
					<div class="hc-panel-head"><h2>Lights</h2><span class="hc-small">Open one for its history and settings</span></div>
					<table class="hc-data hc-table">
						<thead><tr>
							<th scope="col" data-sort="name">Light</th>
							<th scope="col" data-sort="room">Room</th>
							<th scope="col" data-sort="level">Now</th>
							<th scope="col" data-sort="model">Model</th>
							<th scope="col" data-sort="heard">Last heard</th>
							<th scope="col" aria-label="Switch"></th>
						</tr></thead>
						<tbody></tbody>
					</table>
					<div class="hc-empty" hidden>
						<strong>No lights yet</strong>
						<span>Each [[template.devices]] entry in the plugin's settings becomes a light.</span>
					</div>
				</section>
			</div>`;

		// createElement, not markup: the element is then ready at once, so its
		// properties can be set on the next line.
		const tools = document.createElement('hc-list-tools');
		tools.setAttribute('placeholder', 'Find a light');
		// The plugin's kinds first, then trouble chips (`bad: true`, drawn red).
		// The element counts each and leaves out a chip with no rows.
		tools.chips = [
			{ id: 'on', label: 'On' },
			{ id: 'off', label: 'Off' },
			{ id: 'quiet', label: 'Not answering', bad: true }
		];
		// Every list offers these four, Trouble first as the default; its own
		// sorts come after them.
		tools.sorts = [
			{ id: 'trouble', label: 'Trouble first' },
			{ id: 'name', label: 'Name' },
			{ id: 'room', label: 'Room' },
			{ id: 'heard', label: 'Last heard' },
			{ id: 'level', label: 'Brightness' },
			{ id: 'model', label: 'Model' }
		];
		// The person typed, chose a chip or a sort: draw the rows again.
		tools.addEventListener('change', () => this.draw());
		root.querySelector('.page').prepend(tools);
		this.#tools = tools;

		// One listener for every row, since the rows come and go.
		root.querySelector('tbody').onclick = (e) => {
			const id = e.target.closest('tr')?.dataset.id;
			if (!id) return;
			if (e.target.closest('[data-act=toggle]')) void this.#toggle(id);
			// Every row opens the device's own page, whatever else it offers.
			else this.host.ui.openDevice(id);
		};
	}

	/** A command can fail (the plugin is stopped, the device is away): say so. */
	async #toggle(id) {
		// A declared action: `{ action: 'toggle' }`. The card's switch below
		// writes the attribute instead; both shapes reach the plugin.
		const r = await this.host.command(id, { action: 'toggle' });
		this.#said = r.ok ? '' : `Couldn't switch it: ${r.error || 'the plugin gave no reason'}`;
		this.draw();
	}

	/** The rows to show, in order: the toolbar decides from what it is told here. */
	#rows() {
		const h = this.host;
		const label = (d) => h.devices.label(d);
		// An app from before the toolbar (0.1.124 and earlier): the whole list.
		if (typeof this.#tools.view !== 'function') return this.devices;
		return this.#tools.view(this.devices, {
			// What search looks at: always the name, room, kind and model, then
			// anything else a person would look for it by.
			text: (d) => [label(d), d.room, 'Light', d.model, d.manufacturer],
			// A chip's rows, by the chip's id.
			chips: {
				on: (d) => d.attributes.on === true,
				off: (d) => d.attributes.on !== true,
				quiet: (d) => d.available === false
			},
			// A sort's key, by the sort's id: a number (smaller first) or words.
			// A row with no key goes last.
			sorts: {
				trouble: (d) => (d.available === false ? 0 : 1),
				name: label,
				room: (d) => d.room,
				// Negative, so the one heard most recently is first.
				heard: (d) => (d.last_seen ? -Date.parse(d.last_seen) || undefined : undefined),
				level: (d) => (d.attributes.on === true ? (d.attributes.brightness_pct ?? 100) : 0),
				model: (d) => d.model
			},
			// What rows with the same key are ordered by.
			name: label
		}).rows;
	}

	draw() {
		const h = this.host;
		if (!h) return;
		if (!this.#tools) this.#build();
		const root = this.shadowRoot;
		const esc = (s) => this.esc(s);
		const quiet = (text) => `<span class="hc-small">${text}</span>`;
		const heard = (d) => (d.last_seen ? new Date(d.last_seen).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' }) : 'Not yet');
		// The same words for the same state on every device screen: "Not answering".
		const now = (d) =>
			d.available === false
				? '<span class="hc-state bad">Not answering</span>'
				: d.attributes.on === true
					? `<span class="hc-state on">On${typeof d.attributes.brightness_pct === 'number' ? ` · ${d.attributes.brightness_pct}%` : ''}</span>`
					: '<span class="hc-state off">Off</span>';

		const rows = this.#rows();
		root.querySelector('tbody').innerHTML = rows
			.map(
				(d) => `<tr data-id="${esc(d.device_id)}">
					<td><button class="name">${esc(h.devices.label(d))}</button></td>
					<td>${d.room ? esc(d.room) : quiet('No room')}</td>
					<td>${now(d)}</td>
					<td>${d.model ? esc(d.model) : quiet('Not known')}</td>
					<td>${quiet(esc(heard(d)))}</td>
					<td><button class="hc-btn small" data-act="toggle" ${d.available === false ? 'disabled' : ''}>${d.attributes.on === true ? 'Turn off' : 'Turn on'}</button></td>
				</tr>`
			)
			.join('');
		// The toolbar says "Nothing matches" itself: draw nothing for an empty
		// result, and your own empty state only when there are no devices at all.
		root.querySelector('.hc-panel').hidden = this.devices.length > 0 && !rows.length;
		root.querySelector('table').hidden = !this.devices.length;
		root.querySelector('.hc-empty').hidden = !!this.devices.length;
		const notice = root.querySelector('.hc-notice');
		notice.hidden = !this.#said;
		notice.querySelector('.hc-notice-text').textContent = this.#said;
	}
}

/** A light's card on Home and the rooms, at any of the three sizes. */
class TemplateCard extends Screen {
	#deviceId;
	#form = 'standard';
	set deviceId(v) {
		this.#deviceId = v;
		this.draw();
	}
	set form(v) {
		this.#form = v;
		this.draw();
	}

	draw() {
		const h = this.host;
		const d = this.devices.find((x) => x.device_id === this.#deviceId);
		if (!h || !d) return;
		const on = d.attributes.on === true;
		const small = this.#form === 'compact';
		this.shadowRoot.innerHTML = `
			<style>
				.top { display: flex; align-items: center; justify-content: space-between; gap: 10px; }
				.name { all: unset; cursor: pointer; display: flex; flex-direction: column; min-width: 0; }
				input[type=range] { width: 100%; }
			</style>
			<div class="hc-tile ${small ? 'compact' : ''} ${on ? 'lit' : ''}">
				<div class="top">
					<button class="name"><span class="hc-tile-name">${this.esc(h.devices.label(d))}</span>
						<span class="hc-tile-state">${on ? `On · ${d.attributes.brightness_pct ?? ''}%` : 'Off'}</span></button>
					<button class="hc-pill ${on ? 'go' : ''}" data-act="toggle">${on ? 'On' : 'Off'}</button>
				</div>
				${small ? '' : `<input type="range" min="0" max="100" value="${d.attributes.brightness_pct ?? 0}" aria-label="Brightness">`}
			</div>`;
		const root = this.shadowRoot;
		root.querySelector('.name').onclick = () => h.ui.openDevice(d.device_id);
		root.querySelector('[data-act=toggle]').onclick = () => h.command(d.device_id, { on: !on });
		const range = root.querySelector('input[type=range]');
		if (range) range.onchange = () => h.command(d.device_id, { brightness_pct: Number(range.value) });
	}
}

/**
 * A look's drawing for lights (look.drawing): a bulb that fills to its level
 * in the light's own color. Given `thing` (its values: name, on, level,
 * color, state, …), set afresh as the light changes. A tap on the bulb asks
 * the app to switch it, a tap on the name to open it.
 */
class TemplateBulb extends HTMLElement {
	#thing;
	constructor() {
		super();
		this.attachShadow({ mode: 'open' });
	}
	set host(h) {
		this.shadowRoot.adoptedStyleSheets = [h.theme.sheet];
	}
	set thing(t) {
		this.#thing = t;
		this.draw();
	}
	act(what) {
		this.dispatchEvent(new CustomEvent('act', { detail: { do: what } }));
	}
	draw() {
		const t = this.#thing;
		if (!t) return;
		const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
		const level = t.on ? (t.level ?? 100) : 0;
		this.shadowRoot.innerHTML = `
			<style>
				.bulb-card { display: flex; align-items: center; gap: 14px; }
				.bulb { all: unset; cursor: pointer; position: relative; flex: none;
					width: 44px; height: 44px; border-radius: 50%; overflow: hidden;
					background: var(--surface-2); box-shadow: 0 0 ${level / 4}px ${esc(t.color)}; }
				.bulb span { position: absolute; inset: auto 0 0 0; height: ${level}%;
					background: ${esc(t.color)}; transition: height .4s; }
				.name { all: unset; cursor: pointer; display: flex; flex-direction: column; min-width: 0; }
			</style>
			<div class="hc-tile ${t.on ? 'lit' : ''} bulb-card">
				<button class="bulb" aria-label="${t.on ? 'Turn off' : 'Turn on'}"><span></span></button>
				<button class="name"><span class="hc-tile-name">${esc(t.name)}</span>
					<span class="hc-tile-state">${esc(t.state)}</span></button>
			</div>`;
		this.shadowRoot.querySelector('.bulb').onclick = () => this.act('switch');
		this.shadowRoot.querySelector('.name').onclick = () => this.act('open');
	}
}

/**
 * A look's piece (look.piece, `header`): a room's header as one line — its
 * name, and how many of its lights are on. Given `room`: `{ id, name, things }`.
 */
class TemplateHeader extends HTMLElement {
	constructor() {
		super();
		this.attachShadow({ mode: 'open' });
	}
	set host(h) {
		this.shadowRoot.adoptedStyleSheets = [h.theme.sheet];
	}
	set room(r) {
		const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
		const lit = r.things.filter((t) => t.kind === 'light' && t.on).length;
		this.shadowRoot.innerHTML = `
			<div class="hc-head"><h1 style="margin: 0">${esc(r.name)}</h1>
				<span class="hc-tag">${lit ? `${lit} on` : 'All off'}</span></div>`;
	}
}

/**
 * A look's symbols (look.symbol): each named in the manifest, drawn when the
 * app sets `name`, at the size of its text, in its color.
 */
const SYMBOLS = {
	bulb: '<path d="M9 18h6M10 21h4M12 3a6 6 0 0 0-4 10.5c.7.7 1 1.5 1 2.5h6c0-1 .3-1.8 1-2.5A6 6 0 0 0 12 3z"/>',
	plug: '<path d="M9 2v6M15 2v6M7 8h10v4a5 5 0 0 1-10 0zM12 17v5"/>'
};
class TemplateSymbols extends HTMLElement {
	set host(_h) {}
	set name(n) {
		this.innerHTML = `<svg viewBox="0 0 24 24" width="1em" height="1em" fill="none" stroke="currentColor"
			stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${SYMBOLS[n] ?? ''}</svg>`;
	}
}

customElements.define('hc-template-page', TemplatePage);
customElements.define('hc-template-devices', TemplateDevices);
customElements.define('hc-template-card', TemplateCard);
customElements.define('hc-template-bulb', TemplateBulb);
customElements.define('hc-template-header', TemplateHeader);
customElements.define('hc-template-symbols', TemplateSymbols);
