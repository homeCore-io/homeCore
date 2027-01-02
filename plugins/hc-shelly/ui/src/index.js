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
class ShellyPage extends Screen {
	draw() {
		const h = this.host;
		const lit = this.devices.filter((d) => d.available !== false && d.attributes.on === true);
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
				<section class="hc-stats" aria-label="Shelly at a glance">
					<button type="button" class="hc-stat ${quiet.length ? 'bad' : ''}" data-go="${quiet.length ? 'quiet' : ''}">
						<span class="hc-eyebrow">Dimmers</span>
						<span class="hc-stat-value">${this.devices.length}</span>
						<span class="hc-small">${!this.devices.length ? 'None yet' : quiet.length ? `${quiet.length} not answering` : 'All answering'}</span>
					</button>
					<${lit.length ? 'button type="button" data-go="on"' : 'div'} class="hc-stat">
						<span class="hc-eyebrow">On now</span>
						<span class="hc-stat-value">${lit.length}</span>
						<span class="hc-small">${lit.length ? names(lit) : 'No active dimmers'}</span>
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
				<p class="hc-small">Add dimmers in Settings. Each verified Dimmer Gen3 appears under Devices.</p>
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
class ShellyDevices extends Screen {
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
					<div class="hc-panel-head"><h2>Dimmers</h2><span class="hc-small">Open one for its history and settings</span></div>
					<table class="hc-data hc-table">
						<thead><tr>
							<th scope="col" data-sort="name">Light</th>
							<th scope="col" data-sort="room">Room</th>
							<th scope="col" data-sort="level">Now</th>
							<th scope="col" data-sort="mac">MAC</th>
							<th scope="col" data-sort="heard">Last heard</th>
							<th scope="col" aria-label="Switch"></th>
						</tr></thead>
						<tbody></tbody>
					</table>
					<div class="hc-empty" hidden>
						<strong>No lights yet</strong>
						<span>Check the configured addresses and device credentials in Settings.</span>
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
			{ id: 'mac', label: 'MAC' }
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
			// What search looks at: always the name, room, kind and mac, then
			// anything else a person would look for it by.
			text: (d) => [label(d), d.room, 'Light', d.device_id.split('.').at(-1), d.manufacturer],
			// A chip's rows, by the chip's id.
			chips: {
				on: (d) => d.available !== false && d.attributes.on === true,
				off: (d) => d.available !== false && d.attributes.on !== true,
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
				mac: (d) => d.device_id.split('.').at(-1)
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
					<td>${d.device_id.split('.').at(-1) ? esc(d.device_id.split('.').at(-1)) : quiet('Not known')}</td>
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

customElements.define('hc-shelly-page', ShellyPage);
customElements.define('hc-shelly-devices', ShellyDevices);
