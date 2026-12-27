// hc-reolink's own screens: a camera's card and its panel, as plain custom
// elements (see the template plugin for the pattern).
//
//   hc-reolink-card   (device.card)   host, deviceId, form
//   hc-reolink-panel  (device.panel)  host, deviceId
//   hc-reolink-cameras (dashboard.card) host, form, config: several cameras
//   hc-reolink-page   (plugin.page)   host: Overview: figures, notices, live video, what the cameras saw
//   hc-reolink-devices (plugin.devices) host: every device: a tile per camera, live, its spotlight and siren inside it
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
	.view .tag { position: absolute; z-index: 2; padding: 2px 9px; border-radius: 999px; background: rgb(0 0 0 / .6); color: white; font-size: 12px; }
	.view .live { left: 8px; top: 8px; display: flex; gap: 6px; align-items: center; }
	.live::before { content: ''; width: 7px; height: 7px; border-radius: 50%; background: var(--state-off); }
	.live[data-state=live]::before { background: var(--state-bad); }
	.view .seen { left: 8px; bottom: 8px; display: flex; gap: 5px; background: none; padding: 0; }
	.seen span { padding: 2px 9px; border-radius: 999px; background: var(--accent); color: var(--accent-ink); font-weight: 700; font-size: 12px; }
	.seen span.motion { background: rgb(255 255 255 / .85); color: black; }
	.view .off { position: absolute; inset: 0; z-index: 2; display: grid; place-items: center; color: rgb(255 255 255 / .7); font-size: 13px; }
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

// ---- the plugin's page: Overview (plugin.page) and Devices (plugin.devices) ----

const settingsHref = (h) => `/settings/plugins/${encodeURIComponent(h.pluginId)}?tab=settings`;
/** The plugin's Devices tab, narrowed to one of its chips (`quiet`, `seeing`, `live`, …) when given. */
const devicesHref = (h, show) => `/settings/plugins/${encodeURIComponent(h.pluginId)}?tab=devices${show ? `&show=${encodeURIComponent(show)}` : ''}`;

/** What the two tabs share: homeCore's alerts, the cameras, and each one's spotlight and siren. */
class PluginTab extends Screen {
	#stopAlerts;
	alerts;

	set host(h) {
		const fresh = this.host !== h;
		super.host = h;
		if (!fresh) return;
		this.#stopAlerts?.();
		this.#stopAlerts = h.alerts?.subscribe((list) => {
			this.alerts = list;
			this.draw();
		});
		this.started(h);
	}
	get host() {
		return super.host;
	}
	/** The host is known: start what the tab reads by itself. */
	started() {}

	disconnectedCallback() {
		super.disconnectedCallback();
		this.#stopAlerts?.();
		this.#stopAlerts = undefined;
	}

	label(d) {
		return this.host.devices.label(d);
	}
	get mine() {
		return this.devices.filter((d) => d.plugin_id === this.host.pluginId);
	}
	get cams() {
		return this.mine.filter((d) => d.device_type === 'camera').sort((a, b) => this.label(a).localeCompare(this.label(b)));
	}
	/** A camera's spotlight or siren: a device of its own. */
	partOf(cam, suffix) {
		return this.devices.find((d) => d.device_id === `${cam.device_id}_${suffix}`);
	}
	/** homeCore's alerts on this plugin's devices that nobody has seen to. */
	get raised() {
		const ids = new Set(this.mine.map((d) => d.device_id));
		return (this.alerts ?? []).filter((a) => ids.has(a.device_id) && !a.acknowledged);
	}

	/** Sounding: stop it at once. Quiet: ask first. */
	async pressSiren(siren) {
		if (!siren) return;
		if (siren.attributes.on === true) this.send(siren.device_id, { on: false });
		else if (await this.host.ui.confirm({ title: 'Sound the siren?', body: 'Everyone near the camera hears it, until it is stopped here or stops itself.', go: 'Sound it', danger: true }))
			this.send(siren.device_id, { on: true });
	}

	/** A failed command shows with the notices, at the top. */
	showError() {
		if (this.shadowRoot.querySelector('.notices')) this.draw();
	}
}

const PAGE_STYLE = `
	:host { height: auto; }
	.page { display: flex; flex-direction: column; gap: var(--space-4); }
	.notices { display: flex; flex-direction: column; gap: var(--space-2); }
	.notices:empty { display: none; }
	.hc-notice-text > .hc-small, .hc-item-body > .hc-small { display: block; }
	.hc-btn[aria-pressed='true'] { border-color: var(--state-on); color: var(--state-on-ink); background: var(--state-on-bg); }
	.hc-stat.bad .hc-small { color: var(--state-bad-ink); }
	/* A figure that opens the Devices tab is still a figure. */
	button.hc-stat { color: inherit; font: inherit; text-align: left; cursor: pointer; }
	button.hc-stat:hover { border-color: var(--line-strong); }
	.link { all: unset; cursor: pointer; font-weight: 600; overflow-wrap: anywhere; }
	.link:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; border-radius: var(--r-s); }
`;

/** How long Overview waits before asking again for something it could not read. Nothing is read on a timer otherwise. */
const STATUS_AGAIN_MS = 30000;
const SAW_AGAIN_MS = 60000;
/** The detections Overview lists, newest first. */
const SAW_SHOWN = 12;
/** How far back Overview's timeline goes, and the most rows read per camera and kind. */
const SAW_SPAN_MS = 24 * 3600_000;
const SAW_ROWS = 300;
/** Each kind of sighting's color on the timeline: the telling ones stand out, plain motion stays quiet. */
const KIND_TONE = { Person: 'k-person', Vehicle: 'k-vehicle', Animal: 'k-animal', Package: 'k-package', Motion: 'k-motion' };

/**
 * Overview, inside the frame the app draws (title, state, tabs): what needs a
 * look, the figures, live video (go2rtc, and which cameras have it), what the
 * cameras saw lately, and the addresses the plugin signs in to. The cameras
 * themselves are on the Devices tab (CamerasList).
 */
class CamerasPage extends PluginTab {
	#framed = false;
	/** Waiting to ask again for what could not be read: `{ status?, saw? }`. */
	#again = {};
	/** Each address's last word, from the plugin: `{ id: { ok, why?, model?, firmware?, … } }`. */
	hosts;
	hostsError = '';
	/** What the cameras saw, newest first: `[{ id, what, at }]`; undefined until read. */
	saw;
	sawError = '';
	#sawKey = '';
	#reading = false;
	#upKey;

	/**
	 * Nothing here is read on a timer. The addresses are asked for when the
	 * page opens and when a camera starts or stops answering; what the cameras
	 * saw, when the page opens and when what one sees changes (both from
	 * `draw`, which runs on every change to the devices). Only a read that
	 * failed is asked for again, once, after a wait.
	 */
	started() {
		this.#stopAgain();
	}
	disconnectedCallback() {
		super.disconnectedCallback();
		this.#stopAgain();
	}
	#stopAgain() {
		Object.values(this.#again).forEach(clearTimeout);
		this.#again = {};
	}
	/** Ask once more after a wait, while the page is still open. */
	#askAgain(what, ms, read) {
		clearTimeout(this.#again[what]);
		this.#again[what] = setTimeout(() => {
			delete this.#again[what];
			if (this.isConnected) void read();
		}, ms);
	}

	/** The plugin's word on each address; a failure is said, and asked again. */
	async readStatus() {
		const h = this.host;
		if (!h?.query) return;
		clearTimeout(this.#again.status);
		delete this.#again.status;
		let r;
		try {
			r = await h.query('status');
		} catch (e) {
			r = { ok: false, error: String(e?.message ?? e) };
		}
		this.hostsError = r.ok ? (r.data?.status === 'error' ? r.data.error || 'it failed' : '') : r.error || 'no answer';
		if (!this.hostsError) this.hosts = r.data?.hosts ?? {};
		else this.#askAgain('status', STATUS_AGAIN_MS, () => this.readStatus());
		this.draw();
	}

	/** Each camera's detections from its history, newest first. */
	async readSaw() {
		const h = this.host;
		if (!h || this.#reading) return;
		const cams = this.cams;
		if (!cams.length) return;
		clearTimeout(this.#again.saw);
		delete this.#again.saw;
		this.#reading = true;
		const asks = [];
		for (const d of cams)
			for (const [k, what] of DETECTS)
				if (k in d.attributes)
					asks.push(
						h.devices
							.history(d.device_id, k, { from: new Date(Date.now() - SAW_SPAN_MS).toISOString(), limit: SAW_ROWS })
							.catch((e) => ({ ok: false, error: String(e?.message ?? e) }))
							.then((r) => ({ r, id: d.device_id, what }))
					);
		const out = await Promise.all(asks);
		this.#reading = false;
		const bad = out.filter((x) => !x.r.ok);
		// All failed: say why. Some: show what was read, and say what is missing.
		this.sawError = bad.length ? `${bad.length === out.length ? 'Couldn’t read what the cameras saw' : 'Couldn’t read all of what the cameras saw'}: ${bad[0].r.error || 'no answer'}. Trying again in a minute.` : '';
		if (bad.length) this.#askAgain('saw', SAW_AGAIN_MS, () => this.readSaw());
		if (bad.length < out.length || !out.length) {
			this.saw = out
				.filter((x) => x.r.ok)
				.flatMap((x) => x.r.data.filter((p) => p.value === true).map((p) => ({ id: x.id, what: x.what, at: p.at })))
				.sort((a, b) => Date.parse(b.at) - Date.parse(a.at));
			this.sawAt = Date.now();
		}
		this.draw();
	}

	draw() {
		const h = this.host;
		if (!h) return;
		const label = (d) => this.label(d);
		const cams = this.cams;
		const admin = !!(h.me.isAdmin || h.me.can('plugins:write'));
		if (!this.#framed) {
			this.#framed = true;
			this.shadowRoot.innerHTML = `<style>${STYLE}${PAGE_STYLE}
					.when { flex: none; font-size: var(--text-small); color: var(--ink-muted); }
					.pad { padding: var(--space-4); }
					.wall { display: grid; grid-template-columns: repeat(auto-fill, minmax(min(100%, 230px), 1fr)); gap: var(--space-3); padding: var(--space-4); }
					.cam { all: unset; box-sizing: border-box; position: relative; display: block; aspect-ratio: 16 / 9; border-radius: var(--r-l); overflow: hidden; cursor: pointer; background: var(--bg); border: 1px solid var(--line); }
					.cam:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
					.cam:hover { border-color: var(--line-strong); }
					.cam img { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: cover; }
					.cam .none { position: absolute; inset: 0; display: grid; place-items: center; color: var(--ink-muted); }
					.cam.quiet img { filter: grayscale(1) brightness(0.55); }
					.cam.seeing { border-color: var(--accent); box-shadow: 0 0 0 2px var(--accent); }
					/* style-guard: ok text over a photograph needs its own dark wash, whatever the look */
					.cam .foot { position: absolute; left: 0; right: 0; bottom: 0; display: flex; align-items: flex-end; justify-content: space-between; gap: var(--space-2); padding: var(--space-4) var(--space-3) var(--space-2); background: linear-gradient(transparent, rgba(0, 0, 0, 0.78)); color: #fff; }
					.cam .nm { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
					.cam .sub { display: block; font-size: var(--text-small); font-weight: 400; opacity: 0.85; }
					.cam .badge { flex: none; font-size: var(--text-small); font-weight: 600; padding: 2px var(--space-2); border-radius: var(--r-pill); background: var(--accent); color: var(--bg); }
					.cam .badge.off { background: var(--state-bad); color: #fff; }
					.cam .dot { position: absolute; top: var(--space-2); right: var(--space-2); display: inline-flex; align-items: center; gap: var(--space-1); font-size: var(--text-small); padding: 2px var(--space-2); border-radius: var(--r-pill); background: rgba(0, 0, 0, 0.55); color: #fff; }
					.cam .dot i { width: 7px; height: 7px; border-radius: var(--r-pill); background: var(--state-good); }
					.cam .dot.stills i { background: var(--ink-muted); }
					.cam .lamp { position: absolute; top: var(--space-2); left: var(--space-2); font-size: var(--text-small); padding: 2px var(--space-2); border-radius: var(--r-pill); background: var(--state-on, var(--accent)); color: var(--bg); font-weight: 600; }
					.day { padding: var(--space-4); display: flex; flex-direction: column; gap: var(--space-2); border-bottom: 1px solid var(--line); }
					.day .row { display: grid; grid-template-columns: minmax(80px, 150px) 1fr; align-items: center; gap: var(--space-3); }
					.day .who { all: unset; cursor: pointer; font-size: var(--text-small); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
					.day .who:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; border-radius: var(--r-s); }
					.day .track { position: relative; height: 22px; border-radius: var(--r-s); background: var(--surface-2); overflow: hidden; }
					.day .track i { position: absolute; top: 3px; bottom: 3px; width: 3px; margin-left: -1px; border-radius: var(--r-pill); }
					.day .track .tick { top: 0; bottom: 0; width: 1px; margin: 0; background: var(--line); border-radius: 0; }
					.day .hours { display: grid; grid-template-columns: minmax(80px, 150px) 1fr; gap: var(--space-3); font-size: var(--text-small); color: var(--ink-muted); }
					.day .hours span { display: flex; justify-content: space-between; }
					.k-person { background: var(--accent); }
					.k-vehicle { background: var(--state-media); }
					.k-animal { background: var(--state-good); }
					.k-package { background: var(--state-bad); }
					.k-motion { background: var(--ink-muted); opacity: 0.6; }
					.legend { display: flex; flex-wrap: wrap; gap: var(--space-2) var(--space-3); font-size: var(--text-small); color: var(--ink-muted); }
					.legend span { display: inline-flex; align-items: center; gap: var(--space-1); }
					.legend i { width: 10px; height: 10px; border-radius: var(--r-pill); }
					.kind { display: inline-block; width: 8px; height: 8px; border-radius: var(--r-pill); margin-right: var(--space-2); }
				</style>
				<div class="page">
					<section class="hc-stats" aria-label="The cameras at a glance"></section>
					<div class="notices"></div>
					<section class="hc-panel">
						<div class="hc-panel-head"><div><h2>Cameras</h2><p class="hc-small video-sub"></p></div><span class="hc-state video-state"></span></div>
						<div class="video-body"></div>
					</section>
					<section class="hc-panel">
						<div class="hc-panel-head"><h2>What the cameras saw</h2><span class="hc-small">The last 24 hours, from each camera’s history</span></div>
						<div class="day-body"></div>
						<div class="saw-body"></div>
					</section>
					<section class="hc-panel addresses" hidden>
						<div class="hc-panel-head"><h2>Addresses</h2><span class="hc-small">The cameras, recorders and hubs listed in Settings</span></div>
						<div class="hosts-body"></div>
					</section>
				</div>`;
			// One listener for whatever the sections draw.
			// TRANSITION(plugin-devices-tab): an app before 0.1.125 has no Devices tab for
			// a plugin's own screen, so the cameras are drawn here, below Overview.
			if (!customElements.get('hc-list-tools')) {
				const list = document.createElement('hc-reolink-devices');
				list.host = h;
				this.shadowRoot.append(list);
			}
			this.shadowRoot.addEventListener('click', (e) => {
				const b = e.target.closest?.('[data-open],[data-go],[data-stop]');
				if (!b) return;
				if (b.dataset.open) this.host.ui.openDevice(b.dataset.open);
				else if (b.dataset.go === 'settings') this.host.ui.navigate(settingsHref(this.host));
				else if (b.dataset.go !== undefined) this.host.ui.navigate(devicesHref(this.host, b.dataset.go));
				else if (b.dataset.stop) this.send(b.dataset.stop, { on: false });
			});
		}
		const $ = (s) => this.shadowRoot.querySelector(s);
		// A section is written only when what it says has changed: this runs on
		// every change to any device, and writing the same pictures again would
		// fetch and flash them each time.
		const put = (sel, html) => {
			const el = $(sel);
			if (el.__said !== html) {
				el.__said = html;
				el.innerHTML = html;
			}
		};

		// A camera started or stopped answering (or the page just opened):
		// ask the plugin about its addresses.
		const upKey = cams.map((d) => `${d.device_id}:${d.available !== false}`).join('|');
		if (upKey !== this.#upKey) {
			this.#upKey = upKey;
			void this.readStatus();
		}
		// What the cameras see changed (or the page just opened): read what they saw.
		const sawKey = cams.map((d) => `${d.device_id}:${seeing(d.attributes).join('')}`).join('|');
		if (sawKey !== this.#sawKey) {
			this.#sawKey = sawKey;
			void this.readSaw();
		}

		const quiet = cams.filter((d) => d.available === false);
		const quietIds = new Set(quiet.map((d) => d.device_id));
		const seeingNow = cams.filter((d) => d.available !== false && seeing(d.attributes).length);
		const lights = cams.map((d) => this.partOf(d, 'spotlight')).filter(Boolean);
		const lit = lights.filter((l) => l.attributes.on === true);
		const sounding = this.mine.filter((d) => d.device_type === 'siren' && d.attributes.on === true);
		const withVideo = cams.filter((d) => d.attributes.stream);
		// The last of each: the Devices chip the figure opens ('' for the whole
		// tab), or undefined for a figure that is not about the list.
		const stats = [
			['Cameras', String(cams.length), cams.length === 0 ? 'None added yet' : quiet.length ? `${quiet.length} not answering` : 'All answering', quiet.length > 0, quiet.length ? 'quiet' : ''],
			['Seeing now', String(seeingNow.length), seeingNow.length ? seeingNow.map(label).join(', ') : 'All quiet', false, seeingNow.length ? 'seeing' : undefined],
			['Spotlights', `${lit.length} on`, lights.length ? `Of ${lights.length}` : 'No camera has one', false, lit.length ? 'lit' : lights.length ? 'spots' : undefined],
			[
				'Live video',
				cams.length === 0 ? 'No cameras' : withVideo.length === cams.length ? 'Ready' : withVideo.length ? `${withVideo.length} of ${cams.length}` : 'Stills only',
				cams.length === 0 ? 'Shows once one is added' : withVideo.length ? 'Through go2rtc' : 'go2rtc is not set up',
				false
			]
		];
		put('.hc-stats', stats
			.map(([l, v, detail, bad, show]) => {
				const inside = `<span class="hc-eyebrow">${l}</span><span class="hc-stat-value">${this.esc(v)}</span><span class="hc-small">${this.esc(detail)}</span>`;
				return show === undefined ? `<div class="hc-stat ${bad ? 'bad' : ''}">${inside}</div>` : `<button type="button" class="hc-stat ${bad ? 'bad' : ''}" data-go="${show}">${inside}</button>`;
			})
			.join(''));

		const note = (tone, text, small, button) =>
			`<div class="hc-notice ${tone}"${tone === 'bad' ? ' role="alert"' : ''}><span class="hc-notice-text">${this.esc(text)}${small ? `<span class="hc-small">${this.esc(small)}</span>` : ''}</span>${button ?? ''}</div>`;
		put('.notices',
			(this.error ? note('bad', this.error) : '') +
			(this.hostsError ? note('bad', `The plugin didn’t answer “status”: ${this.hostsError}`, 'Trying again every 30 seconds.') : '') +
			sounding.map((x) => note('bad', `${label(x)} is sounding.`, '', `<button class="hc-btn small danger" data-stop="${this.esc(x.device_id)}">Stop the siren</button>`)).join('') +
			(quiet.length
				? note(
						'bad',
						`${quiet.map(label).join(', ')} ${quiet.length === 1 ? 'isn’t' : 'aren’t'} answering`,
						`${quiet.length === 1 ? 'It shows its' : 'They show their'} newest still until ${quiet.length === 1 ? 'it answers' : 'they answer'} again.`,
						`<button class="hc-btn small" data-go="quiet">Show ${quiet.length === 1 ? 'it' : 'them'}</button>`
					)
				: '') +
			this.raised
				// One that isn't answering is said once, above, with its spotlight and siren.
				.filter((a) => !(a.kind === 'offline' && quietIds.has(a.device_id.replace(/_(spotlight|siren)$/, ''))))
				.map((a) => note(a.severity === 'error' || a.severity === 'critical' ? 'bad' : '', a.message, '', `<button class="hc-btn small" data-open="${this.esc(a.device_id)}">Open it</button>`))
				.join('') +
			(cams.length
				? ''
				: note(
						'',
						'No cameras yet',
						admin ? 'Add one with its address and password in Settings.' : 'Someone who can change plugins adds them in Settings.',
						admin ? '<button class="hc-btn small go" data-go="settings">Add a camera</button>' : ''
					)));

		// ---- live video: go2rtc, and which cameras have it ----
		const vs = $('.video-state');
		vs.className = `hc-state video-state ${cams.length === 0 || !withVideo.length ? 'off' : withVideo.length === cams.length ? 'good' : 'on'}`;
		vs.textContent = cams.length === 0 ? 'No cameras' : !withVideo.length ? 'Not set up' : withVideo.length === cams.length ? 'Ready' : `${withVideo.length} of ${cams.length}`;
		$('.video-sub').textContent = !cams.length
			? 'Their pictures show here once one is added'
			: withVideo.length
				? `Each camera’s newest still · ${withVideo.length === cams.length ? 'all have' : `${withVideo.length} of ${cams.length} have`} live video through go2rtc, on their own pages and the Devices tab`
				: 'Each camera’s newest still · go2rtc is not set up, so there is no live video';
		// The wall: each camera's newest still, and what it is doing now. Stills,
		// not video: the page is a glance, and a recorder allows few streams.
		const tile = (d) => {
			const a = d.attributes;
			const off = d.available === false;
			const sees = off ? [] : seeing(a);
			const src = a.snapshot && h.fileUrl ? h.fileUrl(a.snapshot) : '';
			const lamp = this.partOf(d, 'spotlight')?.attributes.on === true;
			const sub = off ? 'Not answering' : sees.length ? `Seeing: ${sees.join(', ').toLowerCase()}` : a.snapshot_at ? `Still from ${when(a.snapshot_at)}` : 'No still yet';
			return `<button class="cam ${off ? 'quiet' : ''} ${sees.length ? 'seeing' : ''}" data-open="${this.esc(d.device_id)}" aria-label="${this.esc(`${label(d)}: ${sub}`)}">
				${src ? `<img src="${this.esc(src)}" alt="" loading="lazy" onerror="this.nextElementSibling.hidden = false; this.remove()" />` : ''}
				<span class="none" ${src ? 'hidden' : ''}><svg width="40" height="40" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 8h11l4-2v12l-4-2H3z"/><circle cx="8.5" cy="12" r="2.2"/></svg></span>
				${lamp ? '<span class="lamp">Spotlight on</span>' : ''}
				<span class="dot ${a.stream ? '' : 'stills'}"><i></i>${a.stream ? 'Live video' : 'Stills'}</span>
				<span class="foot"><span class="nm">${this.esc(label(d))}<span class="sub">${this.esc(sub)}</span></span>${off ? '<span class="badge off">Offline</span>' : sees.length ? `<span class="badge">${this.esc(sees[0])}</span>` : ''}</span>
			</button>`;
		};
		// Trouble and what is seeing something first, then by name.
		const rank = (d) => (d.available === false ? 0 : seeing(d.attributes).length ? 1 : 2);
		const walled = [...cams].sort((x, y) => rank(x) - rank(y) || label(x).localeCompare(label(y)));
		put('.video-body', cams.length
			? `<div class="wall">${walled.map(tile).join('')}</div>${!withVideo.length && admin ? '<div class="hc-toolbar pad"><span class="hc-small grow">Set go2rtc’s address in Settings for live video.</span><button class="hc-btn small" data-go="settings">Open Settings</button></div>' : ''}`
			: `<div class="hc-empty"><span>Once a camera is added, its picture shows here.</span></div>`);

		// ---- what the cameras saw ----
		const byId = new Map(cams.map((d) => [d.device_id, d]));
		const saw = (this.saw ?? []).filter((x) => byId.has(x.id));
		// The day, a row per camera: a mark at each sighting, colored by what it was.
		const end = this.sawAt ?? Date.now();
		const start = end - SAW_SPAN_MS;
		const marks = (id) =>
			saw
				.filter((x) => x.id === id)
				// Plain motion first, so a person or a vehicle is drawn over it.
				.sort((x, y) => (x.what === 'Motion' ? 0 : 1) - (y.what === 'Motion' ? 0 : 1))
				.map((x) => `<i class="${KIND_TONE[x.what] ?? 'k-motion'}" style="left:${(((Date.parse(x.at) - start) / SAW_SPAN_MS) * 100).toFixed(2)}%" title="${this.esc(`${x.what} · ${when(x.at)}`)}"></i>`)
				.join('');
		const ticks = [0.25, 0.5, 0.75].map((f) => `<i class="tick" style="left:${f * 100}%"></i>`).join('');
		const hour = (ms) => new Date(ms).toLocaleTimeString(undefined, { hour: 'numeric' });
		const kinds = [...new Set(saw.map((x) => x.what))];
		put('.day-body', saw.length
			? `<div class="day" role="img" aria-label="${this.esc(`${saw.length} sightings in the last 24 hours`)}">
					${walled.filter((d) => saw.some((x) => x.id === d.device_id)).map((d) => `<div class="row"><button class="who" data-open="${this.esc(d.device_id)}">${this.esc(label(d))}</button><div class="track">${ticks}${marks(d.device_id)}</div></div>`).join('')}
					<div class="hours"><span></span><span><b>${hour(start)}</b><b>${hour(start + SAW_SPAN_MS / 2)}</b><b>now</b></span></div>
					<div class="legend">${DETECTS.filter(([, w]) => kinds.includes(w)).map(([, w]) => `<span><i class="${KIND_TONE[w]}"></i>${w}</span>`).join('')}</div>
				</div>`
			: '');
		put('.saw-body',
			(this.sawError ? `<div class="pad">${note('bad', this.sawError)}</div>` : '') +
			(saw.length
				? `<ul class="hc-list">${saw
						.slice(0, SAW_SHOWN)
						.map((x) => `<li class="hc-item"><span class="hc-item-body"><button class="link" data-open="${this.esc(x.id)}">${this.esc(label(byId.get(x.id)))}</button><span class="hc-small"><i class="kind ${KIND_TONE[x.what] ?? 'k-motion'}"></i>${this.esc(x.what)}</span></span><span class="when">${this.esc(when(x.at))}</span></li>`)
						.join('')}</ul>`
				: this.sawError
					? ''
					: `<div class="hc-empty"><span>${!cams.length ? 'What the cameras see is listed here.' : this.saw === undefined ? 'Reading the cameras’ history' : seeingNow.length ? `Nothing in the history yet. ${seeingNow.map(label).join(', ')} ${seeingNow.length === 1 ? 'sees' : 'see'} something now.` : 'Nothing in the history yet, and every camera is quiet now.'}</span></div>`));

		// ---- the addresses the plugin signs in to ----
		const hosts = Object.entries(this.hosts ?? {}).sort(([a], [b]) => a.localeCompare(b));
		$('.addresses').hidden = !hosts.length;
		put('.hosts-body', `<ul class="hc-list">${hosts
			.map(([id, v]) => {
				const n = Array.isArray(v?.cameras) ? v.cameras.length : typeof v?.watching === 'number' ? v.watching : undefined;
				const line = v?.ok
					? [v.model, v.firmware ? `Firmware ${v.firmware}` : '', v.hub ? 'Recorder or hub' : '', n !== undefined ? `${n} camera${n === 1 ? '' : 's'}` : ''].filter(Boolean).join(' · ')
					: v?.why || 'No reason given';
				return `<li class="hc-item"><span class="hc-item-body">${this.esc(id)}<span class="hc-small">${this.esc(line)}</span></span><span class="hc-state ${v?.ok ? 'good' : 'bad'}">${v?.ok ? 'Answering' : 'Not answering'}</span></li>`;
			})
			.join('')}</ul>`);
	}
}

const CHIPS = [
	{ id: 'cams', label: 'Cameras' },
	{ id: 'spots', label: 'Spotlights' },
	{ id: 'sirens', label: 'Sirens' },
	{ id: 'seeing', label: 'Seeing something' },
	{ id: 'live', label: 'Live video' },
	{ id: 'stills', label: 'Stills only' },
	{ id: 'lit', label: 'Spotlight on' },
	{ id: 'noroom', label: 'No room' },
	{ id: 'quiet', label: 'Not answering', bad: true },
	{ id: 'sounding', label: 'Siren sounding', bad: true }
];
const SORTS = [
	{ id: 'trouble', label: 'Trouble first' },
	{ id: 'name', label: 'Name' },
	{ id: 'room', label: 'Room' },
	{ id: 'heard', label: 'Last heard' },
	{ id: 'still', label: 'Newest still' },
	{ id: 'model', label: 'Model' }
];

/**
 * Devices: every device the plugin has, found, narrowed and sorted with the
 * app's list tools, and drawn a tile per camera with its parts (its spotlight
 * and siren, devices of their own) listed inside it. The tile has the camera's
 * live picture (the first few; the rest their newest still), what it sees, its
 * model and firmware; a part's line has what it says now, its control, and
 * opens the part. A camera shows when it or one of its parts matches: all its
 * parts when the camera itself matches, else only the parts that do. A
 * spotlight or siren whose camera is not here gets a tile of its own.
 */
class CamerasList extends PluginTab {
	#framed = '';
	#drawn = '';
	#tooled = false;
	lives = new Map();

	connectedCallback() {
		// The list tools are ready once this is in the page.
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
		const label = (d) => this.label(d);
		const admin = !!(h.me.isAdmin || h.me.can('plugins:write'));
		if (this.#framed !== String(admin)) {
			this.#framed = String(admin);
			this.#drawn = '';
			this.#tooled = false;
			this.stopAll();
			this.shadowRoot.innerHTML = `<style>${STYLE}${PAGE_STYLE}
					.grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(min(100%, 300px), 1fr)); gap: var(--space-4); align-items: start; }
					.cam { display: flex; flex-direction: column; gap: var(--space-3); min-width: 0; padding: var(--space-3); border: 1px solid var(--line); border-radius: var(--r-l); background: var(--surface); }
					.cam .open { all: unset; cursor: pointer; display: block; border-radius: var(--r-m); }
					.cam .open:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
					.cam .link.open { font-weight: 600; overflow-wrap: anywhere; }
					.cam .words { display: flex; flex-direction: column; gap: 2px; min-width: 0; }
					.parts, .partsbox { display: flex; flex-direction: column; gap: var(--space-2); }
					.parts { list-style: none; margin: 0; padding: 0; }
					.partsbox { padding-top: var(--space-3); border-top: 1px solid var(--line); }
					.part { display: flex; flex-wrap: wrap; align-items: center; justify-content: flex-end; gap: var(--space-2); }
					.part .words { flex: 1 1 9em; }
				</style>
				<div class="page">
					<div class="notices"></div>
					<hc-list-tools placeholder="Find a camera, spotlight or siren">${admin ? '<button class="hc-btn go add">Add a camera</button>' : ''}</hc-list-tools>
					<span class="hc-small hint">Open a camera for its controls and stills</span>
					<div class="body"></div>
				</div>`;
			const add = this.shadowRoot.querySelector('.add');
			if (add) add.onclick = () => h.ui.navigate(settingsHref(h));
			this.shadowRoot.querySelector('hc-list-tools').addEventListener('change', () => this.draw());
		}
		const tools = this.shadowRoot.querySelector('hc-list-tools');
		// An app from before the list tools has no such element: the whole list.
		const hasTools = typeof tools?.view === 'function';
		if (hasTools && !this.#tooled) {
			this.#tooled = true;
			tools.chips = CHIPS;
			tools.sorts = SORTS;
		}

		const mine = this.mine;
		const byId = new Map(mine.map((d) => [d.device_id, d]));
		const isCam = (d) => d.device_type === 'camera';
		const kind = (d) => (isCam(d) ? 'Camera' : d.device_type === 'siren' ? 'Siren' : 'Spotlight');
		// The camera a spotlight or siren is part of: the one it names, or, for
		// one registered before it named any, the one its id starts with.
		// Neither registered: it stands by itself.
		const camOf = (d) => {
			if (isCam(d)) return undefined;
			const named = d.parent_device_id ? byId.get(d.parent_device_id) : undefined;
			if (named && isCam(named)) return named;
			const old = byId.get(d.device_id.replace(/_(spotlight|siren)$/, ''));
			return old && old !== d && isCam(old) ? old : undefined;
		};
		const headOf = (d) => camOf(d) ?? d;
		// A camera's parts, in an order that stays: by kind, then name.
		const partsOf = new Map();
		for (const d of mine) {
			const cam = camOf(d);
			if (cam) partsOf.set(cam.device_id, [...(partsOf.get(cam.device_id) ?? []), d]);
		}
		for (const list of partsOf.values()) list.sort((a, b) => kind(a).localeCompare(kind(b)) || label(a).localeCompare(label(b)) || a.device_id.localeCompare(b.device_id));
		const family = (d) => [d, ...(partsOf.get(d.device_id) ?? [])];
		const all = [...mine].sort((a, b) => label(headOf(a)).localeCompare(label(headOf(b))) || headOf(a).device_id.localeCompare(headOf(b).device_id) || Number(!isCam(a)) - Number(!isCam(b)));

		const model = (d) => d.model || (typeof d.attributes.model === 'string' ? d.attributes.model : '') || '';
		const sees = (d) => (isCam(d) && d.available !== false ? seeing(d.attributes) : []);
		const alerted = new Set(this.raised.map((a) => a.device_id));
		const nowOf = (d) => {
			if (d.available === false) return ['bad', 'Not answering'];
			if (d.device_type === 'siren') return d.attributes.on === true ? ['bad', 'Sounding'] : ['off', 'Quiet'];
			if (!isCam(d)) return d.attributes.on === true ? ['on', 'On'] : ['off', 'Off'];
			const s = sees(d);
			return s.length ? ['on', `${s[0]} now`] : ['good', 'Quiet'];
		};
		const sounding = (d) => d.device_type === 'siren' && d.available !== false && d.attributes.on === true;
		const lit = (d) => d.device_type === 'light' && d.available !== false && d.attributes.on === true;
		const troubleOf = (d) => (d.available === false || sounding(d) ? 0 : alerted.has(d.device_id) ? 1 : sees(d).length ? 2 : 3);
		// A sort orders the cameras; a part goes where its camera goes.
		const byHead = (key) => (d) => key(headOf(d));
		const stamp = (iso) => (iso ? -Date.parse(iso) || undefined : undefined);
		const found = hasTools
			? tools.view(all, {
					text: (d) => [label(d), kind(d), d.room, model(d), d.manufacturer, d.sw_version, nowOf(d)[1], ...sees(d)],
					chips: {
						cams: isCam,
						spots: (d) => d.device_type === 'light',
						sirens: (d) => d.device_type === 'siren',
						seeing: (d) => sees(d).length > 0,
						live: (d) => isCam(d) && !!d.attributes.stream,
						stills: (d) => isCam(d) && !d.attributes.stream,
						lit,
						noroom: (d) => !d.room,
						quiet: (d) => d.available === false,
						sounding
					},
					sorts: {
						trouble: byHead((d) => Math.min(...family(d).map(troubleOf))),
						name: byHead(label),
						room: byHead((d) => d.room),
						heard: byHead((d) => stamp(d.last_seen)),
						still: byHead((d) => stamp(d.attributes.snapshot_at)),
						model: byHead(model)
					},
					name: byHead(label)
				}).rows
			: all;

		// A tile per camera (or part with no camera here), in the order its first match came.
		const matched = new Set(found.map((d) => d.device_id));
		const tiles = [];
		for (const d of found) {
			const head = headOf(d);
			if (tiles.some((t) => t.head.device_id === head.device_id)) continue;
			const parts = partsOf.get(head.device_id) ?? [];
			tiles.push({ head, of: parts.length, parts: matched.has(head.device_id) ? parts : parts.filter((p) => matched.has(p.device_id)) });
		}

		// The first few that can, play live; the rest show their newest still.
		const playing = new Set(
			tiles
				.map((t) => t.head)
				.filter((d) => isCam(d) && d.available !== false && d.attributes.stream)
				.slice(0, LIVE_AT_ONCE)
				.map((d) => d.device_id)
		);
		const about = (d) => [model(d), d.sw_version ? `Firmware ${d.sw_version}` : ''].filter(Boolean).join(' · ');
		// A part's line: its name (which opens it), kind, what it says now and its control.
		const partLine = (p) =>
			`<li class="part" data-id="${this.esc(p.device_id)}">
				<span class="words"><button class="link open">${this.esc(label(p))}</button><span class="hc-small facts"></span></span>
				<span class="hc-state now"></span>
				<button class="hc-btn small act"></button>
			</li>`;
		const factsOf = (p, cam) => {
			const on = p.available !== false && p.attributes.on === true;
			const pct = p.device_type === 'light' && on && typeof p.attributes.brightness_pct === 'number' ? `Brightness ${Math.round(p.attributes.brightness_pct)}%` : '';
			// Its room, where that is not its camera's.
			const room = cam ? (p.room && p.room !== cam.room ? p.room : '') : p.room || 'No room yet';
			return [kind(p), pct, room].filter(Boolean).join(' · ');
		};
		const body = this.shadowRoot.querySelector('.body');
		this.shadowRoot.querySelector('.hint').hidden = !tiles.some((t) => isCam(t.head));
		// Redrawn only when what is shown changes, so the videos keep playing.
		const key = JSON.stringify([all.length, tiles.map((t) => [t.head.device_id, label(t.head), t.head.room, playing.has(t.head.device_id), about(t.head), t.of, t.parts.map((p) => [p.device_id, label(p)])])]);
		if (key !== this.#drawn) {
			this.#drawn = key;
			this.stopAll();
			body.innerHTML = tiles.length
				? `<div class="grid">${tiles
						.map(({ head: d, parts, of }) => {
							if (!isCam(d)) return `<article class="cam" data-id="${this.esc(d.device_id)}"><ul class="parts">${partLine(d)}</ul></article>`;
							const some = parts.length < of ? `${parts.length} of ${of} parts` : 'Parts';
							return `<article class="cam" data-id="${this.esc(d.device_id)}">
								<button class="open" aria-label="Open ${this.esc(label(d))}">
									<div class="view">
										<img class="under" alt="" />
										${playing.has(d.device_id) ? '<video muted autoplay playsinline></video><span class="tag live">Connecting</span>' : '<span class="tag live" data-state="still"></span>'}
										<div class="off" hidden>Not answering</div>
										<div class="tag seen"></div>
									</div>
								</button>
								<div class="row">
									<div class="words grow"><span class="name">${this.esc(label(d))}</span><span class="hc-small">${this.esc(d.room || 'No room yet')}</span>${about(d) ? `<span class="hc-small">${this.esc(about(d))}</span>` : ''}</div>
									<span class="hc-state now"></span>
								</div>
								${of ? `<div class="partsbox"><span class="hc-small">${some}</span>${parts.length ? `<ul class="parts">${parts.map((p) => partLine(p)).join('')}</ul>` : ''}</div>` : ''}
							</article>`;
						})
						.join('')}</div>`
				: all.length
					? ''
					: `<section class="hc-panel"><div class="hc-empty"><strong>No cameras yet</strong><span>${admin ? 'Add one with its address and password in Settings.' : 'Someone who can change plugins adds them in Settings.'}</span>${admin ? '<button class="hc-btn go add2">Add a camera</button>' : ''}</div></section>`;
			const add2 = body.querySelector('.add2');
			if (add2) add2.onclick = () => h.ui.navigate(settingsHref(h));
			const now = (id) => this.devices.find((x) => x.device_id === id);
			for (const { head: d, parts } of tiles) {
				const tile = body.querySelector(`.cam[data-id="${CSS.escape(d.device_id)}"]`);
				for (const p of isCam(d) ? parts : [d]) {
					const line = tile.querySelector(`.part[data-id="${CSS.escape(p.device_id)}"]`);
					line.querySelector('.open').onclick = () => h.ui.openDevice(p.device_id);
					line.querySelector('.act').onclick = () => {
						const part = now(p.device_id);
						if (!part) return;
						if (part.device_type === 'siren') this.pressSiren(part);
						else this.send(part.device_id, { on: part.attributes.on !== true });
					};
				}
				if (!isCam(d)) continue;
				tile.querySelector(':scope > .open').onclick = () => h.ui.openDevice(d.device_id);
				if (!playing.has(d.device_id)) continue;
				const tag = tile.querySelector('.live');
				this.lives.set(
					d.device_id,
					new Live(tile.querySelector('video'), d.attributes.stream, (s) => {
						tag.textContent = liveWords(s);
						tag.dataset.state = s;
					})
				);
			}
		}

		// ---- what changes often, without touching the videos ----
		this.shadowRoot.querySelector('.notices').innerHTML = this.error
			? `<div class="hc-notice bad" role="alert"><span class="hc-notice-text">${this.esc(this.error)}</span></div>`
			: '';
		const state = (el, d) => {
			const [tone, words] = nowOf(d);
			const pill = el.querySelector(':scope > .now, :scope > .row > .now');
			pill.className = `hc-state now ${tone}`;
			pill.textContent = words;
		};
		for (const { head: d, parts } of tiles) {
			const tile = body.querySelector(`.cam[data-id="${CSS.escape(d.device_id)}"]`);
			if (!tile) continue;
			if (isCam(d)) {
				const a = d.attributes;
				const snap = this.snapUrl(a);
				const img = tile.querySelector('img');
				if (snap && img.getAttribute('src') !== snap) img.setAttribute('src', snap);
				img.hidden = !snap;
				const still = tile.querySelector('.live[data-state=still]');
				if (still) still.textContent = snap ? `Still · ${when(a.snapshot_at)}` : 'No still yet';
				tile.querySelector('.off').hidden = d.available !== false;
				tile.querySelector('.seen').innerHTML = sees(d)
					.map((s) => `<span class="${s === 'Motion' ? 'motion' : ''}">${this.esc(s)}</span>`)
					.join('');
				state(tile, d);
			}
			for (const p of isCam(d) ? parts : [d]) {
				const line = tile.querySelector(`.part[data-id="${CSS.escape(p.device_id)}"]`);
				if (!line) continue;
				state(line, p);
				line.querySelector('.facts').textContent = factsOf(p, isCam(d) ? d : undefined);
				const on = p.attributes.on === true;
				const act = line.querySelector('.act');
				const siren = p.device_type === 'siren';
				act.className = `hc-btn small act ${siren && on ? 'danger' : ''}`;
				act.textContent = siren ? (on ? 'Stop the siren' : 'Sound it') : on ? 'Turn off' : 'Turn on';
				act.setAttribute('aria-label', `${act.textContent}: ${label(p)}`);
				// One that is not answering has nothing to press: its state says so.
				act.hidden = p.available === false;
			}
		}
	}
}

customElements.define('hc-reolink-page', CamerasPage);
customElements.define('hc-reolink-devices', CamerasList);
