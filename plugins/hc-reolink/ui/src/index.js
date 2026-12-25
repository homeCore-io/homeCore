// hc-reolink's own screens: a camera's card and its panel, as plain custom
// elements (see the template plugin for the pattern).
//
//   hc-reolink-card   (device.card)   host, deviceId, form
//   hc-reolink-panel  (device.panel)  host, deviceId
//   hc-reolink-cameras (dashboard.card) host, form, config: several cameras
//   hc-reolink-page   (plugin.page)   host: every camera, live, with its light and siren
//
// Live video is go2rtc's, played from the app's own address (`/video`, which
// only passes it on for someone signed in): MSE over a WebSocket, the sub
// stream on cards and either on the panel. The newest snapshot is a file the
// plugin keeps (`host.fileUrl`). A camera's spotlight and siren are devices of
// their own (`<camera>_spotlight`, `<camera>_siren`), commanded as such.

const DETECTS = [
	['person_detected', 'Person'],
	['vehicle_detected', 'Vehicle'],
	['animal_detected', 'Animal'],
	['package_detected', 'Package'],
	['motion', 'Motion']
];

/** What a camera sees now, most telling first. */
function seeing(a) {
	return DETECTS.filter(([k]) => a[k] === true).map(([, label]) => label);
}

/** "3:42 PM" today, else "Nov 7, 3:42 PM". */
function when(iso) {
	if (!iso) return '';
	const d = new Date(iso);
	const today = new Date().toDateString() === d.toDateString();
	return d.toLocaleString(undefined, today ? { hour: 'numeric', minute: '2-digit' } : { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
}

// ---- live video: go2rtc's MSE over a WebSocket ----

const MS = window.ManagedMediaSource ?? window.MediaSource;
const CODECS = ['avc1.640029', 'avc1.64002A', 'avc1.640033', 'hvc1.1.6.L153.B0', 'mp4a.40.2', 'mp4a.40.5', 'opus'];

/** Plays one go2rtc stream into a <video>; `stop()` ends it. */
class Live {
	constructor(video, stream, onstate) {
		this.video = video;
		this.stream = stream;
		this.onstate = onstate;
		this.queue = [];
		this.start();
	}

	start() {
		if (!MS) return this.onstate('unsupported');
		this.onstate('connecting');
		const ms = new MS();
		this.ms = ms;
		this.video.disableRemotePlayback = true;
		this.video.src = URL.createObjectURL(ms);
		this.video.srcObject = null;
		ms.addEventListener('sourceopen', () => {
			URL.revokeObjectURL(this.video.src);
			const proto = location.protocol === 'https:' ? 'wss' : 'ws';
			const ws = new WebSocket(`${proto}://${location.host}/video/api/ws?src=${encodeURIComponent(this.stream)}`);
			this.ws = ws;
			ws.binaryType = 'arraybuffer';
			ws.onopen = () => {
				const codecs = CODECS.filter((c) => MS.isTypeSupported(`video/mp4; codecs="${c}"`));
				ws.send(JSON.stringify({ type: 'mse', value: codecs.join(',') }));
			};
			ws.onmessage = (e) => {
				if (typeof e.data === 'string') {
					const msg = JSON.parse(e.data);
					if (msg.type === 'mse') {
						this.sb = ms.addSourceBuffer(msg.value);
						this.sb.mode = 'segments';
						this.sb.addEventListener('updateend', () => this.pump());
					} else if (msg.type === 'error') {
						this.onstate('error');
					}
					return;
				}
				this.queue.push(e.data);
				this.pump();
			};
			ws.onclose = () => {
				if (!this.stopped) {
					this.onstate('lost');
					this.retry = setTimeout(() => this.restart(), 3000);
				}
			};
		}, { once: true });
		this.video.play().catch(() => {});
	}

	pump() {
		const sb = this.sb;
		if (!sb || sb.updating || this.queue.length === 0) return;
		try {
			sb.appendBuffer(this.queue.shift());
		} catch {
			this.queue = [];
			return;
		}
		const v = this.video;
		if (v.buffered.length) {
			const end = v.buffered.end(v.buffered.length - 1);
			// Keep to the live edge, and keep the buffer small.
			if (end - v.currentTime > 2) v.currentTime = end - 0.3;
			if (!sb.updating && v.currentTime - v.buffered.start(0) > 20) {
				try {
					sb.remove(v.buffered.start(0), v.currentTime - 5);
				} catch {}
			}
			if (v.readyState >= 2) this.onstate('live');
		}
	}

	restart() {
		this.teardown();
		this.queue = [];
		this.start();
	}

	teardown() {
		clearTimeout(this.retry);
		if (this.ws) {
			this.ws.onclose = null;
			this.ws.close();
		}
		this.ws = undefined;
		this.sb = undefined;
		this.video.removeAttribute('src');
		this.video.load();
	}

	stop() {
		this.stopped = true;
		this.teardown();
	}
}

/** The words on a live picture's tag. */
const liveWords = (s) => (s === 'live' ? 'Live' : s === 'connecting' ? 'Connecting' : s === 'unsupported' ? 'Stills only here' : 'Reconnecting');

// ---- shared ----

class Screen extends HTMLElement {
	#host;
	#stop;
	#deviceId;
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
		this.#stop = h.devices.subscribe((list) => {
			this.devices = list;
			this.draw();
		});
	}
	get host() {
		return this.#host;
	}
	set deviceId(v) {
		this.#deviceId = v;
		this.draw();
	}
	get deviceId() {
		return this.#deviceId;
	}

	get device() {
		return this.devices.find((d) => d.device_id === this.#deviceId);
	}
	part(suffix) {
		return this.devices.find((d) => d.device_id === `${this.#deviceId}_${suffix}`);
	}

	disconnectedCallback() {
		this.#stop?.();
		this.#stop = undefined;
		this.live?.stop();
		this.live = undefined;
	}

	esc(s) {
		return String(s ?? '').replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
	}

	snapUrl(a) {
		return a.snapshot && this.host.fileUrl ? this.host.fileUrl(a.snapshot) : '';
	}

	/** Start (or keep) live video of `stream` in the <video> drawn. */
	play(stream) {
		const video = this.shadowRoot.querySelector('video');
		if (!video || !stream) return;
		if (this.live && this.live.stream === stream && this.live.video === video) return;
		this.live?.stop();
		this.live = new Live(video, stream, (s) => {
			this.liveState = s;
			const tag = this.shadowRoot.querySelector('.live');
			if (tag) tag.textContent = liveWords(s);
			if (tag) tag.dataset.state = s;
		});
	}

	/** What went wrong with the last command or load, shown until one works. */
	error = '';

	/** A command; a refusal or failure is shown rather than dropped. */
	async send(id, body) {
		let r;
		try {
			r = await this.host.command(id, body);
		} catch (e) {
			r = { ok: false, error: String(e?.message ?? e) };
		}
		this.error = r.ok ? '' : `That didn’t work: ${r.error || 'no answer from the camera'}`;
		this.showError();
		return r;
	}

	showError() {
		const el = this.shadowRoot.querySelector('.err');
		if (!el) return;
		el.textContent = this.error;
		el.hidden = !this.error;
	}

	draw() {}
}

const STYLE = `
	:host { display: flex; flex-direction: column; height: 100%; }
	.view { position: relative; border-radius: var(--r-m, 12px); overflow: hidden; background: black; aspect-ratio: 16 / 9; }
	.view video, .view img { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: cover; }
	.view img.under { z-index: 0; } .view video { z-index: 1; }
	/* Over a picture, whatever the theme: white on a dark veil. */
	.tag { position: absolute; z-index: 2; padding: 2px 9px; border-radius: 999px; background: rgb(0 0 0 / .6); color: white; font-size: 12px; }
	.live { left: 8px; top: 8px; display: flex; gap: 6px; align-items: center; }
	.live::before { content: ''; width: 7px; height: 7px; border-radius: 50%; background: var(--state-off); }
	.live[data-state=live]::before { background: var(--state-bad); }
	.seen { left: 8px; bottom: 8px; display: flex; gap: 5px; background: none; padding: 0; }
	.seen span { padding: 2px 9px; border-radius: 999px; background: var(--accent); color: var(--accent-ink); font-weight: 700; font-size: 12px; }
	.seen span.motion { background: rgb(255 255 255 / .85); color: black; }
	.off { position: absolute; inset: 0; z-index: 2; display: grid; place-items: center; color: rgb(255 255 255 / .7); font-size: 13px; }
	.row { display: flex; align-items: center; gap: 8px; }
	.grow { flex: 1; min-width: 0; }
	.name { font-weight: 700; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
	.err { color: var(--state-bad-ink); font-size: 12.5px; }
	.err[hidden] { display: none; }
	[hidden] { display: none !important; }
`;

// ---- the card ----

/** A camera's card: live at large, its newest still otherwise. */
class CameraCard extends Screen {
	#form = 'standard';
	set form(v) {
		this.#form = v;
		this.draw();
	}

	draw() {
		const h = this.host;
		const d = this.device;
		if (!h || !d) return;
		const a = d.attributes;
		const online = d.available !== false;
		const sees = seeing(a);
		const light = this.part('spotlight');
		const big = this.#form === 'large';
		if (this.#form === 'compact') {
			this.live?.stop();
			this.live = undefined;
			this.shadowRoot.innerHTML = `<style>${STYLE}</style>
				<button class="hc-tile compact" style="all: unset; cursor: pointer; display: flex; gap: 10px; align-items: center; width: 100%">
					<span class="grow"><span class="hc-tile-name">${this.esc(h.devices.label(d))}</span>
					<span class="hc-tile-state">${online ? (sees.length ? this.esc(sees.join(' · ')) : 'Quiet') : 'Offline'}</span></span>
				</button>`;
			this.shadowRoot.querySelector('button').onclick = () => h.ui.openDevice(d.device_id);
			return;
		}
		const snap = this.snapUrl(a);
		const showLive = big && online && a.stream;
		const keep = showLive && this.live && this.shadowRoot.querySelector('video');
		if (!keep) {
			this.live?.stop();
			this.live = undefined;
			this.shadowRoot.innerHTML = `<style>${STYLE}
					.card { display: flex; flex-direction: column; gap: 8px; flex: 1; box-sizing: border-box; }
					.card.big .view { flex: 1; min-height: 160px; aspect-ratio: auto; }
					/* Narrow, the buttons go under the name rather than over it. */
					.foot { flex-wrap: wrap; }
					.foot .grow { flex: 1 1 120px; }
					.foot .hc-pill { white-space: nowrap; }
				</style>
				<div class="hc-card card ${big ? 'big' : ''}">
					<div class="view">
						${snap ? `<img class="under" src="${this.esc(snap)}" alt="" />` : ''}
						${showLive ? `<video muted autoplay playsinline></video><span class="tag live">Connecting</span>` : `<span class="tag live" data-state="still">${snap ? `Still · ${this.esc(when(a.snapshot_at))}` : 'No still yet'}</span>`}
						${online ? '' : '<div class="off">Offline</div>'}
						<div class="tag seen"></div>
					</div>
					<div class="row foot">
						<div class="grow"><div class="name">${this.esc(h.devices.label(d))}</div><div class="hc-quiet line"></div><div class="err" role="alert" hidden></div></div>
						${light ? `<button class="hc-pill light">☀ Spotlight</button>` : ''}
						<button class="hc-pill open">Open ›</button>
					</div>
				</div>`;
			this.shadowRoot.querySelector('.open').onclick = () => h.ui.openDevice(d.device_id);
			if (showLive) this.play(a.stream);
		}
		// What changes often, without redrawing the video.
		this.shadowRoot.querySelector('.seen').innerHTML = sees
			.map((s) => `<span class="${s === 'Motion' ? 'motion' : ''}">${this.esc(s)}</span>`)
			.join('');
		this.shadowRoot.querySelector('.line').textContent = !online
			? 'Offline'
			: sees.length
				? `${sees[0]} now`
				: a.snapshot_at
					? `Quiet · newest still ${when(a.snapshot_at)}`
					: 'Quiet';
		const lb = this.shadowRoot.querySelector('.light');
		if (lb && light) {
			const on = light.attributes.on === true;
			lb.setAttribute('aria-pressed', String(on));
			lb.onclick = () => this.send(light.device_id, { on: !on });
		}
		this.showError();
	}
}

// ---- the panel ----

/** A camera opened: live, its controls, its newest stills. */
class CameraPanel extends Screen {
	hd = false;
	stills = [];
	presets = [];
	#loaded = '';

	async load() {
		const h = this.host;
		const id = this.deviceId;
		if (!h || !id || this.#loaded === id) return;
		this.#loaded = id;
		this.stills = [];
		this.presets = [];
		this._ptz = false;
		const problems = [];
		const r = await h.devices.history(id, 'snapshot', { limit: 12 });
		if (r.ok) this.stills = r.data.filter((x) => typeof x.value === 'string').reverse();
		else problems.push(`the stills (${r.error})`);
		try {
			const res = await h.fetch(`/devices/${encodeURIComponent(id)}/schema`);
			if (!res.ok) throw new Error(`HTTP ${res.status}`);
			const s = await res.json();
			const acts = s.actions ?? s.schema?.actions ?? [];
			this._ptz = acts.some((x) => x.id === 'ptz_move');
			const go = acts.find((x) => x.id === 'goto_preset');
			const p = (go?.params ?? []).find((x) => x.name === 'preset');
			this.presets = (p?.options ?? []).map((o) => (typeof o === 'object' ? o : { value: o, label: o }));
		} catch (e) {
			problems.push(`the pan/tilt and presets (${e?.message ?? e})`);
		}
		if (problems.length) {
			this.error = `Couldn’t read ${problems.join(' or ')}. Trying again in 30 seconds.`;
			clearTimeout(this.reload);
			this.reload = setTimeout(() => {
				if (this.#loaded !== id) return;
				this.#loaded = '';
				this.error = '';
				if (this.isConnected) this.draw();
			}, 30000);
		}
		this.drawn = '';
		this.draw();
	}

	draw() {
		const h = this.host;
		const d = this.device;
		if (!h || !d) return;
		void this.load();
		const a = d.attributes;
		const online = d.available !== false;
		const light = this.part('spotlight');
		const siren = this.part('siren');
		const stream = this.hd ? a.stream_hd : a.stream;
		// The frame is drawn once; what changes is set below, so the video plays on.
		// The newest still and the strip are set below, not drawn here: a new
		// still must show without stopping the video.
		const key = `${d.device_id}|${stream}|${online}|${this.hasPtz}|${this.presets.length}|${!!light}|${!!siren}`;
		if (this.drawn !== key) {
			this.drawn = key;
			this.stripDrawn = undefined;
			this.live?.stop();
			this.live = undefined;
			this.shadowRoot.innerHTML = `<style>${STYLE}
					.wrap { display: flex; flex-direction: column; gap: 14px; }
					.pad { position: absolute; z-index: 2; right: 12px; bottom: 12px; width: 108px; height: 108px; border-radius: 50%; background: rgb(0 0 0 / .55); display: grid; grid-template: repeat(3, 1fr) / repeat(3, 1fr); place-items: center; }
					.pad button { all: unset; cursor: pointer; color: white; font-size: 16px; width: 32px; height: 32px; display: grid; place-items: center; border-radius: 50%; }
					.pad button:hover { background: rgb(255 255 255 / .15); }
					.q { position: absolute; z-index: 2; right: 10px; top: 8px; display: flex; gap: 6px; }
					.chips { display: flex; flex-wrap: wrap; gap: 6px; }
					.chips .hc-chip { cursor: default; }
					.strip { display: flex; gap: 8px; overflow-x: auto; }
					.strip figure { margin: 0; flex: none; width: 140px; }
					.strip img { width: 140px; aspect-ratio: 16 / 9; object-fit: cover; border-radius: 8px; display: block; background: var(--surface-2); }
					.strip figcaption { font-size: 11.5px; color: var(--ink-muted); margin-top: 3px; }
					h3 { margin: 0 0 6px; }
					input[type=range] { flex: 1; }
				</style>
				<div class="wrap">
					<div class="view">
						<img class="under" alt="" hidden />
						${online && stream ? `<video muted autoplay playsinline></video><span class="tag live">Connecting</span>` : `<span class="tag live" data-state="still">${online ? (a.stream ? '' : 'No live video: go2rtc isn’t set') : 'Offline'}</span>`}
						${a.stream_hd ? `<div class="q"><button class="hc-btn small sd" aria-pressed="${!this.hd}">SD</button><button class="hc-btn small hd" aria-pressed="${this.hd}">HD</button></div>` : ''}
						${this.hasPtz ? `<div class="pad">
							<span></span><button data-dir="up" aria-label="Up">▲</button><span></span>
							<button data-dir="left" aria-label="Left">◀</button><span style="font-size: var(--text-label);color: white; opacity: 0.8">PTZ</span><button data-dir="right" aria-label="Right">▶</button>
							<span></span><button data-dir="down" aria-label="Down">▼</button><span></span></div>` : ''}
					</div>
					<div class="hc-notice bad err" role="alert" hidden></div>
					<div><h3 class="hc-eyebrow">It sees</h3><div class="chips sees"></div></div>
					${light ? `<div><h3 class="hc-eyebrow">Spotlight</h3><div class="row"><button class="hc-btn small lt"></button><input class="br" type="range" min="1" max="100" /><span class="hc-num brn"></span></div></div>` : ''}
					${siren ? `<div><h3 class="hc-eyebrow">Siren</h3><div class="row"><button class="hc-btn small sr"></button><span class="hc-small srn"></span></div></div>` : ''}
					${this.presets.length ? `<div><h3 class="hc-eyebrow">Go to</h3><div class="row" style="flex-wrap:wrap">${this.presets.map((p) => `<button class="hc-btn small preset" data-id="${this.esc(p.value)}">${this.esc(p.label ?? p.value)}</button>`).join('')}</div></div>` : ''}
					${'ir_mode' in a ? `<div><h3 class="hc-eyebrow">At night</h3><div class="row"><button class="hc-btn small ir" data-v="auto">Infrared when dark</button><button class="hc-btn small ir" data-v="off">No infrared</button></div></div>` : ''}
					<div><h3 class="hc-eyebrow">Newest stills</h3><div class="strip"></div></div>
					<div class="row"><button class="hc-btn small snap">Take a still now</button><span class="hc-small">${this.esc(a.model ?? '')}</span></div>
				</div>`;
			const $ = (s) => this.shadowRoot.querySelector(s);
			$('.sd') && ($('.sd').onclick = () => { this.hd = false; this.draw(); });
			$('.hd') && ($('.hd').onclick = () => { this.hd = true; this.draw(); });
			for (const b of this.shadowRoot.querySelectorAll('.pad button')) b.onclick = () => this.send(d.device_id, { action: 'ptz_move', direction: b.dataset.dir, duration_ms: 400 });
			for (const b of this.shadowRoot.querySelectorAll('.preset')) b.onclick = () => this.send(d.device_id, { action: 'goto_preset', preset: Number(b.dataset.id) });
			for (const b of this.shadowRoot.querySelectorAll('.ir')) b.onclick = () => this.send(d.device_id, { ir_mode: b.dataset.v });
			$('.snap').onclick = () => this.send(d.device_id, { action: 'take_snapshot' });
			if (siren)
				$('.sr').onclick = async () => {
					// Sounding: stop it at once. Quiet: ask first.
					if (this.part('siren')?.attributes.on === true) this.send(siren.device_id, { on: false });
					else if (await h.ui.confirm({ title: 'Sound the siren?', body: 'Everyone near the camera hears it, until it is stopped here or stops itself.', go: 'Sound it', danger: true })) this.send(siren.device_id, { on: true });
				};
			if (light) {
				$('.lt').onclick = () => this.send(light.device_id, { on: light.attributes.on !== true });
				$('.br').onpointerdown = () => (this.dragging = true);
				$('.br').onpointerup = $('.br').onpointercancel = () => (this.dragging = false);
				$('.br').onchange = (e) => {
					this.dragging = false;
					this.send(light.device_id, { brightness_pct: Number(e.target.value) });
				};
			}
			if (online && stream) this.play(stream);
		}
		// What changes often.
		this.showStill(a);
		this.shadowRoot.querySelector('.sees').innerHTML = DETECTS.filter(([k]) => k in a)
			.map(([k, label]) => `<span class="hc-chip ${a[k] ? 'on' : ''}">${label}</span>`)
			.join('');
		if (light) {
			const on = light.attributes.on === true;
			const lt = this.shadowRoot.querySelector('.lt');
			lt.textContent = on ? 'On' : 'Off';
			lt.setAttribute('aria-pressed', String(on));
			const br = this.shadowRoot.querySelector('.br');
			// A dragged slider has no focus in Safari, so the press is what counts.
			if (document.activeElement !== this && !this.dragging && br) br.value = String(light.attributes.brightness_pct || 80);
			this.shadowRoot.querySelector('.brn').textContent = on ? `${light.attributes.brightness_pct}%` : '';
		}
		if (siren) {
			const on = siren.attributes.on === true;
			const sr = this.shadowRoot.querySelector('.sr');
			sr.textContent = on ? 'Stop the siren' : 'Sound the siren';
			sr.setAttribute('aria-pressed', String(on));
			this.shadowRoot.querySelector('.srn').textContent = on ? 'Sounding.' : 'Asks first.';
		}
		for (const b of this.shadowRoot.querySelectorAll('.ir')) b.setAttribute('aria-pressed', String(a.ir_mode === b.dataset.v));
		this.showError();
	}

	/**
	 * The newest still under the video, and the strip of stills: a still
	 * taken since the panel opened joins the strip at the front.
	 */
	showStill(a) {
		const h = this.host;
		if (typeof a.snapshot === 'string' && a.snapshot && this.stills[0]?.value !== a.snapshot) {
			this.stills = [{ at: a.snapshot_at, value: a.snapshot }, ...this.stills.filter((s) => s.value !== a.snapshot)].slice(0, 12);
		}
		const snap = this.snapUrl(a);
		const img = this.shadowRoot.querySelector('.view img.under');
		if (img) {
			if (snap && img.getAttribute('src') !== snap) img.setAttribute('src', snap);
			img.hidden = !snap;
		}
		const strip = this.shadowRoot.querySelector('.strip');
		const key = this.stills.map((s) => s.value).join('|');
		if (!strip || this.stripDrawn === key) return;
		this.stripDrawn = key;
		strip.innerHTML = this.stills.length
			? this.stills.map((s) => `<figure><img src="${this.esc(h.fileUrl?.(s.value) ?? '')}" alt="" loading="lazy" onerror="this.parentElement.remove()" /><figcaption>${this.esc(when(s.at))}</figcaption></figure>`).join('')
			: '<span class="hc-small">None yet: one is taken when it sees something.</span>';
	}

	get hasPtz() {
		return this.presets.length > 0 || this._ptz === true;
	}
}

customElements.define('hc-reolink-card', CameraCard);
customElements.define('hc-reolink-panel', CameraPanel);

// ---- several cameras, a card of its own (dashboard.card) ----

/** The most a card plays at once: past this, the rest show their newest still. */
const LIVE_AT_ONCE = 4;

/** The cameras a card shows: those its settings chose, in that order, else all by name. */
function chosen(devices, config, label) {
	const all = devices.filter((d) => d.device_type === 'camera');
	const ids = Array.isArray(config?.cameras) ? config.cameras : [];
	if (ids.length) return ids.map((id) => all.find((d) => d.device_id === id)).filter(Boolean);
	return all.sort((a, b) => label(a).localeCompare(label(b)));
}

/** "Cameras": several cameras, live at large, their newest stills otherwise; one tap opens one. */
class CameraWall extends Screen {
	#form = 'large';
	#config = {};
	#drawn = '';
	lives = new Map();

	set form(v) {
		this.#form = v;
		this.draw();
	}
	set config(v) {
		this.#config = v ?? {};
		this.draw();
	}

	disconnectedCallback() {
		super.disconnectedCallback();
		this.stopAll();
	}
	stopAll() {
		for (const l of this.lives.values()) l.stop();
		this.lives.clear();
	}

	draw() {
		const h = this.host;
		if (!h) return;
		const label = (d) => h.devices.label(d);
		const cams = chosen(this.devices, this.#config, label);
		const big = this.#form === 'large';
		const live = big && this.#config.live !== false;
		const shown = big ? cams : cams.slice(0, 4);
		const plays = (d, i) => live && i < LIVE_AT_ONCE && d.available !== false && d.attributes.stream;
		// Redrawn only when what is shown changes, so the videos keep playing.
		const key = JSON.stringify([this.#form, live, shown.map((d, i) => [d.device_id, !!plays(d, i)])]);
		if (key !== this.#drawn) {
			this.#drawn = key;
			this.stopAll();
			const title = this.#config.name || 'Cameras';
			this.shadowRoot.innerHTML = `<style>${STYLE}
					.wall { display: flex; flex-direction: column; gap: 10px; flex: 1; box-sizing: border-box; }
					.grid { display: grid; grid-template-columns: repeat(${shown.length > 1 ? 2 : 1}, minmax(0, 1fr)); gap: 8px; }
					.tile { all: unset; cursor: pointer; display: flex; flex-direction: column; gap: 4px; min-width: 0; }
					.tile:focus-visible .view { outline: 2px solid var(--accent); outline-offset: 2px; }
					.tile .name { font-size: 13px; }
					.none { color: var(--ink-muted); font-size: 13px; }
				</style>
				<div class="hc-card wall">
					<span class="hc-tile-name">${this.esc(title)}</span>
					${
						shown.length
							? `<div class="grid">${shown
									.map(
										(d, i) => `<button class="tile" data-id="${this.esc(d.device_id)}">
											<div class="view">
												<img class="under" alt="" />
												${plays(d, i) ? '<video muted autoplay playsinline></video><span class="tag live">Connecting</span>' : '<span class="tag live" data-state="still"></span>'}
												<div class="off" hidden>Offline</div>
												<div class="tag seen"></div>
											</div>
											<div class="name">${this.esc(label(d))}</div>
										</button>`
									)
									.join('')}</div>`
							: '<div class="none">No cameras yet. Add one in the plugin’s settings.</div>'
					}
				</div>`;
			for (const t of this.shadowRoot.querySelectorAll('.tile'))
				t.onclick = () => h.ui.openDevice(t.dataset.id);
			shown.forEach((d, i) => {
				if (!plays(d, i)) return;
				const tile = this.shadowRoot.querySelector(`.tile[data-id="${CSS.escape(d.device_id)}"]`);
				const tag = tile.querySelector('.live');
				this.lives.set(
					d.device_id,
					new Live(tile.querySelector('video'), d.attributes.stream, (s) => {
						tag.textContent = liveWords(s);
						tag.dataset.state = s;
					})
				);
			});
		}
		// What changes often, without touching the videos.
		for (const d of shown) {
			const tile = this.shadowRoot.querySelector(`.tile[data-id="${CSS.escape(d.device_id)}"]`);
			if (!tile) continue;
			const a = d.attributes;
			const snap = this.snapUrl(a);
			const img = tile.querySelector('img');
			if (snap && img.getAttribute('src') !== snap) img.setAttribute('src', snap);
			img.hidden = !snap;
			const still = tile.querySelector('.live[data-state=still]');
			if (still) still.textContent = snap ? `Still · ${when(a.snapshot_at)}` : 'No still yet';
			tile.querySelector('.off').hidden = d.available !== false;
			tile.querySelector('.seen').innerHTML = seeing(a)
				.map((s) => `<span class="${s === 'Motion' ? 'motion' : ''}">${this.esc(s)}</span>`)
				.join('');
		}
	}
}

/** The card's settings: its name, which cameras, and live or stills. */
class CameraWallSettings extends Screen {
	#config = {};
	#draft = null;

	set config(v) {
		this.#config = v ?? {};
		this.draw();
	}
	get cfg() {
		return this.#draft ?? { name: '', cameras: [], live: true, ...this.#config };
	}
	save(next) {
		this.#draft = next;
		this.dispatchEvent(new CustomEvent('change', { detail: { config: next } }));
		this.draw();
	}

	draw() {
		const h = this.host;
		if (!h) return;
		const label = (d) => h.devices.label(d);
		const all = this.devices.filter((d) => d.device_type === 'camera').sort((a, b) => label(a).localeCompare(label(b)));
		const cfg = this.cfg;
		const picked = cfg.cameras ?? [];
		const on = (id) => !picked.length || picked.includes(id);
		// Keep the name field as it is while someone types in it.
		const typing = this.shadowRoot.activeElement?.classList.contains('nm');
		if (!typing || !this.shadowRoot.querySelector('.nm')) {
			this.shadowRoot.innerHTML = `<style>${STYLE}
					.settings { display: flex; flex-direction: column; gap: 10px; }
					.check { display: flex; gap: 8px; align-items: center; }
				</style>
				<div class="settings">
					<label class="hc-field"><span class="hc-label">Name</span><input class="nm" placeholder="Cameras" /></label>
					<span class="hc-label">Cameras: all of them, or the ones you tick</span>
					${all.map((d) => `<label class="check"><input type="checkbox" class="cam" data-id="${this.esc(d.device_id)}" /> ${this.esc(label(d))}</label>`).join('')}
					<label class="check"><input type="checkbox" class="lv" /> Live video when it’s large (the first ${LIVE_AT_ONCE}; the rest show their newest still)</label>
				</div>`;
			const nm = this.shadowRoot.querySelector('.nm');
			nm.value = cfg.name ?? '';
			nm.onchange = () => this.save({ ...this.cfg, name: nm.value });
		}
		for (const c of this.shadowRoot.querySelectorAll('.cam')) {
			c.checked = on(c.dataset.id);
			c.onchange = () => {
				const now = this.cfg.cameras?.length ? this.cfg.cameras : all.map((d) => d.device_id);
				const next = now.includes(c.dataset.id) ? now.filter((x) => x !== c.dataset.id) : [...now, c.dataset.id];
				this.save({ ...this.cfg, cameras: next.length === all.length ? [] : next });
			};
		}
		const lv = this.shadowRoot.querySelector('.lv');
		lv.checked = cfg.live !== false;
		lv.onchange = () => this.save({ ...this.cfg, live: lv.checked });
	}
}

customElements.define('hc-reolink-cameras', CameraWall);
customElements.define('hc-reolink-cameras-settings', CameraWallSettings);

// ---- the plugin's page (plugin.page) ----

/**
 * Every camera at once, inside the frame the app draws (title, state, tabs):
 * what needs a look, the figures, then a tile per camera: its live picture
 * (the first few; the rest their newest still), what it sees, and its
 * spotlight and siren.
 */
class CamerasPage extends Screen {
	#drawn = '';
	#stopAlerts;
	alerts;
	lives = new Map();

	set host(h) {
		const fresh = this.host !== h;
		super.host = h;
		if (!fresh) return;
		this.#stopAlerts?.();
		this.#stopAlerts = h.alerts?.subscribe((list) => {
			this.alerts = list;
			this.draw();
		});
	}
	get host() {
		return super.host;
	}

	disconnectedCallback() {
		super.disconnectedCallback();
		this.#stopAlerts?.();
		this.#stopAlerts = undefined;
		this.stopAll();
	}
	stopAll() {
		for (const l of this.lives.values()) l.stop();
		this.lives.clear();
	}

	/** A camera's spotlight or siren: a device of its own. */
	partOf(cam, suffix) {
		return this.devices.find((d) => d.device_id === `${cam.device_id}_${suffix}`);
	}

	draw() {
		const h = this.host;
		if (!h) return;
		const label = (d) => h.devices.label(d);
		const mine = this.devices.filter((d) => d.plugin_id === h.pluginId);
		const cams = mine.filter((d) => d.device_type === 'camera').sort((a, b) => label(a).localeCompare(label(b)));
		const admin = !!(h.me.isAdmin || h.me.can('plugins:write'));
		const plays = (d, i) => i < LIVE_AT_ONCE && d.available !== false && d.attributes.stream;
		const parts = (d) => [!!this.partOf(d, 'spotlight'), !!this.partOf(d, 'siren')];
		// Redrawn only when what is shown changes, so the videos keep playing.
		const key = JSON.stringify([admin, cams.map((d, i) => [d.device_id, label(d), d.room, !!plays(d, i), parts(d)])]);
		if (key !== this.#drawn) {
			this.#drawn = key;
			this.stopAll();
			this.shadowRoot.innerHTML = `<style>${STYLE}
					:host { height: auto; }
					.page { display: flex; flex-direction: column; gap: var(--space-4); }
					.notices { display: flex; flex-direction: column; gap: var(--space-2); }
					.notices:empty { display: none; }
					.grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(min(100%, 300px), 1fr)); gap: var(--space-4); }
					.cam { display: flex; flex-direction: column; gap: var(--space-3); min-width: 0; padding: var(--space-3); border: 1px solid var(--line); border-radius: var(--r-l); background: var(--surface); }
					.cam .open { all: unset; cursor: pointer; display: block; border-radius: var(--r-m); }
					.cam .open:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
					.cam .words { display: flex; flex-direction: column; gap: 2px; min-width: 0; }
					.cam .acts { display: flex; flex-wrap: wrap; gap: var(--space-2); }
					.hc-btn[aria-pressed='true'] { border-color: var(--state-on); color: var(--state-on-ink); background: var(--state-on-bg); }
					.hc-stat.bad .hc-small { color: var(--state-bad-ink); }
				</style>
				<div class="page">
					<div class="notices"></div>
					<section class="hc-stats" aria-label="The cameras at a glance"></section>
					<section class="hc-panel">
						<div class="hc-panel-head">
							<h2>Cameras</h2>
							${admin ? '<button class="hc-btn go add">Add a camera</button>' : '<span class="hc-small">Open one for its controls and stills</span>'}
						</div>
						<div class="hc-panel-body">
						${
							cams.length
								? `<div class="grid">${cams
										.map((d, i) => {
											const [light, siren] = parts(d);
											return `<article class="cam" data-id="${this.esc(d.device_id)}">
												<button class="open" aria-label="Open ${this.esc(label(d))}">
													<div class="view">
														<img class="under" alt="" />
														${plays(d, i) ? '<video muted autoplay playsinline></video><span class="tag live">Connecting</span>' : '<span class="tag live" data-state="still"></span>'}
														<div class="off" hidden>Offline</div>
														<div class="tag seen"></div>
													</div>
												</button>
												<div class="row">
													<div class="words grow"><span class="name">${this.esc(label(d))}</span><span class="hc-small">${this.esc(d.room || 'No room yet')}</span></div>
													<span class="hc-state now"></span>
												</div>
												${light || siren ? `<div class="acts">${light ? '<button class="hc-btn small light">Spotlight</button>' : ''}${siren ? '<button class="hc-btn small siren">Siren</button>' : ''}</div>` : ''}
											</article>`;
										})
										.join('')}</div>`
								: `<div class="hc-empty"><strong>No cameras yet</strong><span>${admin ? 'Add one with its address and password in Settings.' : 'Someone who can change plugins adds them in Settings.'}</span></div>`
						}
						</div>
					</section>
				</div>`;
			const add = this.shadowRoot.querySelector('.add');
			if (add) add.onclick = () => h.ui.navigate(`/settings/plugins/${encodeURIComponent(h.pluginId)}?tab=settings`);
			cams.forEach((d, i) => {
				const tile = this.shadowRoot.querySelector(`.cam[data-id="${CSS.escape(d.device_id)}"]`);
				tile.querySelector('.open').onclick = () => h.ui.openDevice(d.device_id);
				const lb = tile.querySelector('.light');
				if (lb)
					lb.onclick = () => {
						const light = this.partOf(d, 'spotlight');
						if (light) this.send(light.device_id, { on: light.attributes.on !== true });
					};
				const sb = tile.querySelector('.siren');
				if (sb)
					sb.onclick = async () => {
						const siren = this.partOf(d, 'siren');
						if (!siren) return;
						// Sounding: stop it at once. Quiet: ask first.
						if (siren.attributes.on === true) this.send(siren.device_id, { on: false });
						else if (await h.ui.confirm({ title: 'Sound the siren?', body: 'Everyone near the camera hears it, until it is stopped here or stops itself.', go: 'Sound it', danger: true })) this.send(siren.device_id, { on: true });
					};
				if (!plays(d, i)) return;
				const tag = tile.querySelector('.live');
				this.lives.set(
					d.device_id,
					new Live(tile.querySelector('video'), d.attributes.stream, (s) => {
						tag.textContent = liveWords(s);
						tag.dataset.state = s;
					})
				);
			});
		}

		// ---- what changes often, without touching the videos ----
		const offline = cams.filter((d) => d.available === false);
		const seeingNow = cams.filter((d) => d.available !== false && seeing(d.attributes).length);
		const lights = cams.map((d) => this.partOf(d, 'spotlight')).filter(Boolean);
		const lit = lights.filter((l) => l.attributes.on === true);
		const sounding = cams.map((d) => this.partOf(d, 'siren')).filter((x) => x?.attributes.on === true);
		const withVideo = cams.filter((d) => d.attributes.stream);
		const stats = [
			['Cameras', String(cams.length), cams.length === 0 ? 'None added yet' : offline.length ? `${offline.length} offline` : 'All online', offline.length > 0],
			['Seeing now', String(seeingNow.length), seeingNow.length ? seeingNow.map(label).join(', ') : 'All quiet', false],
			['Spotlights', `${lit.length} on`, lights.length ? `Of ${lights.length}` : 'No camera has one', false],
			[
				'Live video',
				cams.length === 0 ? 'No cameras' : withVideo.length === cams.length ? 'Ready' : withVideo.length ? `${withVideo.length} of ${cams.length}` : 'Stills only',
				cams.length === 0 ? 'Shows once one is added' : withVideo.length ? 'Through go2rtc' : 'go2rtc is not set up',
				false
			]
		];
		this.shadowRoot.querySelector('.hc-stats').innerHTML = stats
			.map(([l, v, detail, bad]) => `<div class="hc-stat ${bad ? 'bad' : ''}"><span class="hc-eyebrow">${l}</span><span class="hc-stat-value">${this.esc(v)}</span><span class="hc-small">${this.esc(detail)}</span></div>`)
			.join('');

		const ids = new Set(mine.map((d) => d.device_id));
		const raised = (this.alerts ?? []).filter((a) => ids.has(a.device_id) && !a.acknowledged);
		const notes = [
			...sounding.map((x) => ['bad', `${label(x)} is sounding.`]),
			...raised.map((a) => [a.severity === 'error' || a.severity === 'critical' ? 'bad' : '', a.message])
		];
		this.shadowRoot.querySelector('.notices').innerHTML =
			(this.error ? `<div class="hc-notice bad" role="alert"><span class="hc-notice-text">${this.esc(this.error)}</span></div>` : '') +
			notes.map(([tone, text]) => `<div class="hc-notice ${tone}"><span class="hc-notice-text">${this.esc(text)}</span></div>`).join('');

		for (const d of cams) {
			const tile = this.shadowRoot.querySelector(`.cam[data-id="${CSS.escape(d.device_id)}"]`);
			if (!tile) continue;
			const a = d.attributes;
			const online = d.available !== false;
			const sees = online ? seeing(a) : [];
			const snap = this.snapUrl(a);
			const img = tile.querySelector('img');
			if (snap && img.getAttribute('src') !== snap) img.setAttribute('src', snap);
			img.hidden = !snap;
			const still = tile.querySelector('.live[data-state=still]');
			if (still) still.textContent = snap ? `Still · ${when(a.snapshot_at)}` : 'No still yet';
			tile.querySelector('.off').hidden = online;
			tile.querySelector('.seen').innerHTML = sees.map((s) => `<span class="${s === 'Motion' ? 'motion' : ''}">${this.esc(s)}</span>`).join('');
			const now = tile.querySelector('.now');
			now.className = `hc-state now ${!online ? 'bad' : sees.length ? 'on' : 'good'}`;
			now.textContent = !online ? 'Offline' : sees.length ? `${sees[0]} now` : 'Quiet';
			const light = this.partOf(d, 'spotlight');
			const lb = tile.querySelector('.light');
			if (lb && light) {
				const on = light.attributes.on === true;
				lb.setAttribute('aria-pressed', String(on));
				lb.textContent = on ? 'Spotlight on' : 'Spotlight';
				lb.disabled = light.available === false;
			}
			const siren = this.partOf(d, 'siren');
			const sb = tile.querySelector('.siren');
			if (sb && siren) {
				const on = siren.attributes.on === true;
				sb.className = `hc-btn small siren ${on ? 'danger' : ''}`;
				sb.textContent = on ? 'Stop the siren' : 'Siren';
				sb.disabled = siren.available === false;
			}
		}
	}

	/** A failed command shows with the notices, at the top. */
	showError() {
		if (this.shadowRoot.querySelector('.notices')) this.draw();
	}
}

customElements.define('hc-reolink-page', CamerasPage);
