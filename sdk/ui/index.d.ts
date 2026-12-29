/**
 * A homeCore plugin's own screens — the `host` interface, version 1.
 *
 * A plugin carries web components (custom elements) beside its program — a
 * built `ui/` folder with a `manifest.json` — and serves them itself
 * (`ManagementHandle::with_ui_dir` in the Rust SDK); homeCore passes the
 * files through. The web app loads the module and creates each element where
 * the manifest says it goes, then sets:
 *
 * - `host` — this object, on every element (all a `plugin.page`, a
 *   `plugin.devices`, a `plugin.tab` and a `plugin.settings` element are
 *   given);
 * - `deviceId` — on a `device.panel` or `device.section` element: the device being shown;
 * - `deviceIds` and `value` — on a `rule.step` element: the devices the step
 *   sets (one, or several at once) and what it sets the first to (its
 *   `state`). It answers with a `change` event whose `detail` is
 *   `{ action }`: the step as homeCore keeps it — a `SetDeviceState`, or a
 *   `Parallel` of them for several devices (each may be set differently) —
 *   on the plugin's own devices only.
 *
 * - `form` — on a `device.card` or `dashboard.card` element: the size it is
 *   drawn at, `compact` | `standard` | `large` (two columns), one of the
 *   sizes its slot declares (the first is its size when first added); it may
 *   change while shown;
 * - `deviceId` — on a `device.card` element, too: the device it is the card of;
 * - `config` — on a `dashboard.card` element: this card's settings, as its
 *   settings element last made them (`{}` until then). The same card can be
 *   on several pages, each with its own settings.
 *
 * A `dashboard.card` slot may name a `settings` element (in the same
 * module): it is given `host` and `config`, and answers with a `change`
 * event whose `detail` is `{ config }` — saved with the page, by the app.
 *
 * The looks' slots draw any device in the house, once a look chooses them
 * (Settings › Look); they need a `label`, the name the look editor shows:
 *
 * - `look.drawing` — how a family of things is drawn (its slot's `draws`:
 *   lights, switches, scenes, doors, readings, watching). Given `thing`, the
 *   thing's values (below), `deviceId` and `form`. It draws from `thing`,
 *   which is set afresh as the thing changes, and asks for what a tap does
 *   with an `act` event, `detail: { do: 'switch' | 'run' | 'open' }`: the
 *   app does it, asking first where the house says to. It never commands a
 *   device itself — `host` is still scoped to the plugin's own.
 * - `look.piece` — a piece of a page's frame (its slot's `draws`): a
 *   room's `header`, given `room` (`{ id, name, things }`); or a display's
 *   `rest` view, given `things` (the house's), which asks to `wake` with a
 *   `wake` event.
 * - `look.symbol` — symbols a person can give a device (its slot's
 *   `symbols`, by name). Its element draws the one named by its `name`
 *   property, at the size of its text (`1em`), in `currentColor`.
 *
 * If one of these fails to load, or throws, the app draws the thing as
 * Classic does.
 *
 * `app.assistant`: a helper anyone signed in can open from any page
 * (`{ "slot": "app.assistant", "element": "…", "label": "Ask" }`). The app
 * puts a button with the slot's `label` in its top bar; it opens the
 * element in a panel at the right, beside the page on a wide screen (440
 * px), and as a page of its own (`/ask`) on a phone. The element draws all
 * of the inside, its header and its way to close included; the app gives it
 * `host` and `mode` (`panel` | `page`) and closes it when it sends a
 * `close` event (on a page, that goes back), or when Escape is pressed
 * inside it and the element did not `preventDefault` the key. The app
 * remembers in each browser whether the panel was open. One plugin's at a
 * time: the first running plugin that offers the slot.
 *
 * A `device.card` element's class may have a static `accepts(device)` —
 * whether it draws this one of the slot's devices; when it says no, the app's
 * own card is shown instead (a plugin's card for its temperature probes, say,
 * leaving its room sensors the app's). Checked once its module has loaded.
 *
 * A `rule.step` element's class may also have, as statics:
 * - `accepts(value)` — whether it can edit that step; when it says no, the
 *   editor's generic form is shown instead;
 * - `describe(host, deviceIds, value)` — the step in words, for the
 *   automation's sentence, with `{devices}` where the devices' names go
 *   ("apply “Halloween 1” on {devices}"); the app fills them in.
 *
 * Added after the first release of version 1 (app 0.1.18): `fetch`,
 * `upload`, `store`, `Device.sw_version` and the `rule.step` slot. Check for
 * them (`typeof host.upload === 'function'`) to run on an older app. Later
 * (app 0.1.21): `units` — without it, show the schema's own units. Later
 * still (the app after 0.1.25): a `device.card` class's `accepts` — an older app shows
 * the plugin's card for every device of the slot's types.
 * Later (the app after 0.1.27): `fileUrl` — without it, draw no picture the
 * plugin keeps.
 * Later (the app after 0.1.33): `alerts` — without it, decide for yourself
 * (a low battery from `battery_low` and the level).
 * Later (the app after 0.1.45): the looks' slots and `Thing` — an older app
 * offers none of them.
 * Later (the app after 0.1.73): `stream`, `respond`, `user` and the
 * `app.assistant` slot; check for `typeof host.stream === 'function'`.
 * Later (the app after 0.1.108): `config.replaceTables`; check for
 * `typeof host.config.replaceTables === 'function'`.
 * Later (app 0.1.113): `units.clock` and `units.time`, and the app's own
 * time and date pickers as elements, `<hc-time-input>`, `<hc-date-input>`
 * and `<hc-datetime-input>`; check for
 * `customElements.get('hc-time-input')`.
 * Later (app 0.1.125): the `plugin.devices` slot, the plugin's device screen
 * on its page's Devices tab (given `host`, as `plugin.page` is; an older app
 * shows its own table there), and `<hc-list-tools>`, the search, sort and
 * chips every device screen uses (`ListToolsElement` below); check for
 * `customElements.get('hc-list-tools')`.
 * Later (app 0.1.126): tabs of a plugin's own on its page, and its own
 * settings screen. `{ "slot": "plugin.tab", "element": "…", "id": "network",
 * "label": "Network" }` adds a tab after Devices, in the order declared;
 * `id` (`[a-z][a-z0-9_-]*`, not `overview`, `devices`, `settings`, `logs` or
 * `about`) is its name in the page's address. `{ "slot": "plugin.settings",
 * "element": "…" }` is drawn on the Settings tab in place of the form made
 * from the plugin's settings description; it reads and saves with
 * `host.config`. The form still shows while the plugin is stopped or the
 * element fails, so keep the description complete. An older app shows
 * neither: nothing on a `plugin.tab` may be reachable only there.
 * Later (app 0.1.134): a page of the plugin's own in the app, and the app's
 * map as an element. `{ "slot": "app.page", "element": "…", "section":
 * "everywhere", "id": "weather", "label": "Weather", "icon": "weather" }`
 * adds a page to the app's navigation under Everywhere, at
 * `/everywhere/{id}` (`id` as a tab's; the house's own five views keep
 * theirs, and the first plugin to name an id has it). The element is given
 * `host` and draws the whole page, its title included; on a phone it is
 * under the Everywhere switcher. An older app lists no such page: nothing
 * may be reachable only there. `<hc-map>` (`MapElement` below) is a street
 * map a person pans and zooms, with pictures, outlines and markers of the
 * plugin's laid over it; check for `customElements.get('hc-map')`.
 *
 * A component runs inside the app, as the person using it: what it can do is
 * what they can. Everything here is scoped to the plugin's own devices and
 * actions all the same, and is the stable way in — the app's own internals
 * are not, and change between releases.
 */

export type Result<T> = { ok: true; data: T } | { ok: false; error: string };

/**
 * One of homeCore's alerts on one of the plugin's devices, as the app's
 * Alerts page shows it: homeCore decided it (its low-battery line, its
 * alert rules, what someone ignored), so a screen that shows it agrees.
 */
export interface Alert {
	/** Stable while it lasts: `low_battery:{device}`, `rule:{rule}:{device}`. */
	id: string;
	/** `offline`, `wet`, `smoke`, `jammed`, `low_battery`, `rule`, `plugin`, … */
	kind: string;
	device_id: string;
	/** In words, with the device's name: "Hallway Sensor: battery low (14%)". */
	message: string;
	/** The same without the name, for the device's own screen: "Battery low (14%)". */
	reason: string;
	severity: 'info' | 'warning' | 'error' | 'critical';
	raised_at: string;
	/** Someone has seen it; it stays until it clears. */
	acknowledged: boolean;
}

/** One of the plugin's devices, as homeCore reports it. */
export interface Device {
	device_id: string;
	/** The plugin's name for it. */
	name: string;
	/** What the house calls it, when someone renamed it. */
	name_override?: string | null;
	device_type?: string | null;
	plugin_id: string;
	available: boolean;
	/** Its room's name, if it is in one. */
	room: string | null;
	attributes: Record<string, unknown>;
	last_seen?: string | null;
	/** Its firmware or software version, as the plugin reports it. */
	sw_version?: string | null;
	/** Who makes it and which one it is, as the plugin reports them (app 0.1.125). */
	manufacturer?: string | null;
	model?: string | null;
	/** The device it sits behind (a bulb's bridge, a board's sensor), when known (app 0.1.125). */
	parent_device_id?: string | null;
}

export interface Question {
	title: string;
	body?: string;
	/** What is lost, one line each. */
	lost?: string[];
	/** The button that goes ahead — a verb. */
	go: string;
	stay?: string;
	danger?: boolean;
}

export interface Host {
	/** The interface version: 1. */
	readonly api: 1;
	readonly pluginId: string;
	/** The app's version, for a component that wants to say so. */
	readonly appVersion: string;

	/**
	 * Who is using it, as homeCore names them: `username` and `role`
	 * (`admin`, `user`, …). The same person as `me`. Absent before the
	 * app after 0.1.73.
	 */
	readonly user?: {
		readonly username: string;
		readonly role: string;
	};

	/** Who is using it. Decide what to offer with `can`, never the role. */
	readonly me: {
		readonly name: string;
		readonly role: string;
		readonly isAdmin: boolean;
		can(scope: string): boolean;
	};

	/** The plugin's devices, live. */
	readonly devices: {
		list(): Device[];
		get(id: string): Device | undefined;
		/** Called now, and again on every change; returns the way to stop. */
		subscribe(f: (devices: Device[]) => void): () => void;
		/** Shown as the house shows it: the name someone gave it, else the plugin's. */
		label(d: Device): string;
		/** One attribute's past values, oldest first. */
		history(
			id: string,
			attribute: string,
			opts?: { from?: string; limit?: number }
		): Promise<Result<{ at: string; value: unknown }[]>>;
	};

	/**
	 * homeCore's alerts on the plugin's devices, live — what the Alerts page
	 * lists. Show these instead of deciding again ("is this battery low?").
	 * Absent on an app before 0.1.34: decide for yourself there.
	 */
	readonly alerts?: {
		/** `undefined` until homeCore has said (or on one too old to have alerts). */
		list(): Alert[] | undefined;
		/** Called now, and again on every change; returns the way to stop. */
		subscribe(f: (alerts: Alert[] | undefined) => void): () => void;
	};

	/** A command to one of its devices, in the device's own words. */
	command(deviceId: string, body: Record<string, unknown>): Promise<Result<void>>;
	/** One of the plugin's manifest actions; its declared role applies. */
	action(id: string, params?: Record<string, unknown>): Promise<Result<Record<string, unknown>>>;
	/** A read-only manifest action — for anyone who can see devices. */
	query(id: string, params?: Record<string, unknown>): Promise<Result<Record<string, unknown>>>;

	/**
	 * One of the plugin's streaming actions (its declared role applies),
	 * followed as it runs. `onEvent` is called for every event: first
	 * `started` with the run's `request_id`, then the plugin's own
	 * (`progress`, `item`, `warning`, `awaiting_user`, …, each as the
	 * plugin sent it, with `request_id` added), and last the one that ends
	 * it, which `done` resolves with: `complete` (`data`), `error`
	 * (`message`), `canceled`, `timeout`, or `busy` when the action is
	 * already running and allows one run at a time (`request_id`: that run).
	 * An action that answers at once ends with `complete` and the answer as
	 * `data`. `done` never rejects; a dropped connection is opened again a
	 * few times, then ends with `error`. `cancel` asks the plugin to stop;
	 * the run ends when it says it has (`canceled`), or after 10 seconds.
	 * Absent before the app after 0.1.73.
	 */
	stream?(
		action: string,
		params: Record<string, unknown>,
		onEvent: (e: StreamEvent) => void
	): StreamHandle;
	/**
	 * Answers a streaming run's `awaiting_user` question: `requestId` from
	 * its events, `response` in the shape its `response_schema` asks for.
	 * Absent before the app after 0.1.73.
	 */
	respond?(requestId: string, response: Record<string, unknown>): Promise<Result<void>>;

	/**
	 * homeCore's API as the person using it: `path` is under `/api/v1`
	 * (`/automations`). For what the rest of `host` doesn't cover.
	 */
	fetch(path: string, init?: RequestInit): Promise<Response>;

	/**
	 * Where a picture the plugin keeps while it runs is — a channel's icon,
	 * say: `path` in its files folder (`icons/837-2.23.png`). For an `<img
	 * src>`; the browser keeps it for good, as the plugin names a file by what
	 * is in it. Absent before the app after 0.1.27.
	 */
	fileUrl?(path: string): string;

	/**
	 * One of the plugin's manifest actions, sent a file (up to 32 MiB) — the
	 * plugin gets a local `file_path`. `params` arrive as strings.
	 */
	upload(
		action: string,
		file: Blob,
		params?: Record<string, string>,
		name?: string
	): Promise<Result<Record<string, unknown>>>;

	/**
	 * Documents the app's server keeps for the plugin's screens — a copy of a
	 * catalogue, a remembered choice; up to 2 MiB each. Shared by everyone in
	 * the house who can see devices. Keys: letters, digits, `-` and `_`.
	 */
	readonly store: {
		get<T = unknown>(key: string): Promise<Result<T | undefined>>;
		put(key: string, value: unknown): Promise<Result<void>>;
		remove(key: string): Promise<Result<void>>;
	};

	/** The plugin's own settings file (admins). */
	readonly config: {
		get(): Promise<Result<Record<string, unknown>>>;
		/** Write some fields of one section, in place; restart the plugin to take them. */
		patch(section: string, values: Record<string, unknown>): Promise<Result<void>>;
		/**
		 * Replace a whole array of tables (`[[bridges]]`, say) with `items`; restart
		 * the plugin to take them. Give whole rows as `get()` returned them, with
		 * masked secrets left as they are (each is restored from the row it
		 * belongs to); a key missing from a row is removed. Absent on older apps.
		 */
		replaceTables?(section: string, items: Record<string, unknown>[]): Promise<Result<void>>;
		restartPlugin(): Promise<Result<void>>;
	};

	/**
	 * The units the person reads in, as they chose them in the app: °F or °C,
	 * and US (inHg, mph, in, in/h) or metric (hPa, m/s, mm, mm/h) for the
	 * rest. homeCore's readings are °C and metric (the schema's `unit`); show
	 * them with `show`, and turn a number the person typed back with `toCore`.
	 * Absent on an app before 0.1.21 — show the schema's unit there.
	 */
	readonly units?: Units;

	/** The app's own ways of asking and going. */
	readonly ui: {
		confirm(q: Question): Promise<boolean>;
		openDevice(id: string): void;
		navigate(href: string): void;
	};

	/**
	 * The app's look. Its colours and type are CSS custom properties, which
	 * reach into a shadow root; `sheet` adds the app's parts as classes —
	 * adopt it: `root.adoptedStyleSheets = [host.theme.sheet, ...]`.
	 *
	 * Classes: `hc-card`, `hc-head`, `hc-label`, `hc-num`, `hc-quiet`,
	 * `hc-pill` (+ `go`, `danger`), `hc-field`, `hc-row`, `hc-grid`,
	 * `hc-table`, `hc-tag` (+ `good`, `warn`, `bad`), `hc-dot` (+ the same);
	 * for a card, `hc-tile` (+ `compact`, `lit`) with `hc-tile-name` and
	 * `hc-tile-state` — the app's own card frame.
	 *
	 * The shared parts (the app after 0.1.117), which the app's own settings
	 * pages are built from: `hc-btn` (+ `go`, `quiet`, `danger`, `small`,
	 * `large`, `icon`), `hc-state` (+ `good`, `on`, `off`, `bad`, `info`,
	 * `media`; with `tag` beside a title), `hc-panel` with `hc-panel-head`
	 * and `hc-panel-body`, `hc-stats` of `hc-stat` (`hc-stat-value`),
	 * `hc-notice` (`hc-notice-text`; + `bad`), `hc-list` of `hc-item`
	 * (`hc-item-icon`, `hc-item-body`), `hc-toolbar`, `hc-chip` (+ `on`; a
	 * count in `.n`), `hc-data` beside `hc-table` for the table's look,
	 * `hc-kv` on a `<dl>`, `hc-empty`, `hc-switch` on a checkbox, `hc-tabs`
	 * of `hc-tab`, and for words `hc-title`, `hc-section-title`,
	 * `hc-eyebrow`, `hc-small`. Sizes, corners and state colors are the
	 * custom properties `--text-*`, `--r-*` and `--state-*`.
	 */
	readonly theme: {
		readonly sheet: CSSStyleSheet;
		dark(): boolean;
	};

	/**
	 * Rive's runtime, lent by the app (13 §12.4): plays a `.riv` file on a
	 * canvas, fills its view model by property name and runs it as the look's
	 * motion allows (still settles at once, gentle plays a change and stops,
	 * lively keeps its loops running; nothing is drawn off screen). Loaded only
	 * when first used. A file in your UI's folder:
	 * `new URL('./dial.riv', import.meta.url).href`. A file with scripts must be
	 * signed (Rive's `--publish`); one made of markup alone needs nothing.
	 * Absent on an app before 0.1.47.
	 */
	readonly rive?: {
		play(canvas: HTMLCanvasElement, options: RivePlayOptions): Promise<RivePlayer>;
		/** The look's motion now; `still` too when the device asks for less motion. */
		motion(): Motion;
	};
}

/**
 * The `host` a UI extension's code is given (13 §12.6): who is looking, the
 * person's units, the app's look, Rive's runtime, and where its own files
 * are. Nothing in it reaches a device: a drawing asks for what a tap does with
 * an `act` event (`detail: { do: 'switch' | 'run' | 'open' }`), as a
 * plugin's `look.drawing` does, and the app does it.
 */
export type ExtensionHost = Pick<Host, 'api' | 'appVersion' | 'me' | 'units' | 'theme' | 'rive'> & {
	readonly extensionId: string;
	/** One of the extension's files (`art/face.svg`), for an `<img src>` or `host.rive.play`. */
	fileUrl(path: string): string;
};

/**
 * One event of a streaming run (`host.stream`). The fields named here are
 * the ones homeCore's runs use; a plugin may send others of its own.
 */
export interface StreamEvent {
	stage:
		| 'started'
		| 'progress'
		| 'item'
		| 'warning'
		| 'awaiting_user'
		| 'complete'
		| 'error'
		| 'canceled'
		| 'timeout'
		| 'busy'
		| (string & {});
	/** The run's id; on `busy`, the run already going, if homeCore said. */
	request_id?: string;
	/** When the plugin sent it. */
	ts?: string;
	/** `progress`, `warning`, `error`, `busy`: in words. */
	message?: string;
	/** `progress`: how far, 0 to 100. */
	percent?: number;
	label?: string;
	/** `item`: what changed; `complete`: the result; anything the plugin attaches. */
	data?: unknown;
	/** `item`. */
	op?: 'add' | 'update' | 'remove';
	/** `awaiting_user`: the question, and the answer's shape (`host.respond`). */
	prompt?: string;
	response_schema?: Record<string, unknown>;
	[field: string]: unknown;
}

/** The event that ends a streaming run. */
export type StreamEnd = StreamEvent & {
	stage: 'complete' | 'error' | 'canceled' | 'timeout' | 'busy';
};

/** A streaming run (`host.stream`). */
export interface StreamHandle {
	/** Its id, once homeCore has started it. */
	readonly requestId: string | undefined;
	/** Asks the plugin to stop; nothing once it has ended. */
	cancel(): void;
	/** The event that ended it. Never rejects. */
	readonly done: Promise<StreamEnd>;
}

/** How a look moves: `still`, `gentle` or `lively`. */
export type Motion = 'still' | 'gentle' | 'lively';

/** What `host.rive.play` plays. */
export interface RivePlayOptions {
	/** The `.riv` file's address. */
	src: string;
	artboard?: string;
	/** The state machine to run; the artboard's first when left out. */
	stateMachine?: string;
	/** Its view model's values by property name; others are ignored. */
	values?: Record<string, number | boolean | string>;
	/** The look's own when left out (`host.rive.motion()`). */
	motion?: Motion;
	/** The size to draw at, in CSS pixels; the canvas's own when left out. */
	width?: number;
	height?: number;
}

/** A Rive file playing (`host.rive.play`). */
export interface RivePlayer {
	/** New values for its view model; the change plays as the motion allows. */
	set(values: Record<string, number | boolean | string>): void;
	motion(m: Motion): void;
	/** The names and types of its view model's properties. */
	readonly properties: { name: string; type: string }[];
	/** Stops it and frees what it holds; call it when your element is removed. */
	destroy(): void;
}

/** The person's units (`host.units`). */
export interface Units {
	readonly temperature: 'F' | 'C';
	readonly measures: 'us' | 'metric';
	/**
	 * A reading in `unit` — the schema's: `°C`, `hPa`, `m/s`, `mm`, `mm/h`,
	 * `km` — as the person reads it: `{ value: 70.7, unit: '°F', text:
	 * '70.7°F' }` (degrees and % against the number, other units after a
	 * space), rounded as that unit reads. Any other unit (`%`, `lux`)
	 * comes back as it was, the value untouched.
	 */
	show(
		value: number,
		unit: string | undefined
	): { value: number; unit: string | undefined; text: string };
	/** A number the person gave in their unit, back in `unit`: 70 (°F) → 21.111 for `°C`. */
	toCore(value: number, unit: string | undefined): number;
	/** Called now, and again whenever the person changes them; returns the way to stop. */
	subscribe(f: (units: { temperature: 'F' | 'C'; measures: 'us' | 'metric' }) => void): () => void;
}

/** The properties the app sets on a plugin's element. */
/**
 * A thing as a look's drawing reads it (`look.drawing`, and a piece's
 * `things`): its values in plain names, the same as a drawing made in the
 * look editor reads.
 */
export interface Thing {
	name: string;
	/** Whether it's on; for a scene, whether it's the one on now. */
	on: boolean;
	/** How bright, 0 to 100; null if it doesn't dim. */
	level: number | null;
	/** The color it gives off, `#rrggbb`. */
	color: string;
	/** A scene's colors, `#rrggbb` with commas between; '' otherwise. */
	colors: string;
	room: string;
	/** Its state in words, in the person's units: "On · 80%", "Closed · 4 d ago". */
	state: string;
	/** Readings, in °C and percent; null when it has none. */
	temperature: number | null;
	humidity: number | null;
	/** Whether it's responding. */
	available: boolean;
	/** What's wrong, if anything: "Wet", "Battery low". */
	alarm: string | null;
	/** What kind of thing it is: light, switch, door, scene, … */
	kind: string;
}

export interface PluginElement extends HTMLElement {
	host: Host;
	/** On a `device.panel` or `device.section` element. */
	deviceId?: string;
	/** On a `rule.step` element. */
	deviceIds?: string[];
	value?: Record<string, unknown>;
	/** On a card element. */
	form?: 'compact' | 'standard' | 'large';
	/** On a `dashboard.card` element, and its settings element. */
	config?: Record<string, unknown>;
	/** On a `look.drawing` element. */
	thing?: Thing;
	/** On a `look.piece` header. */
	room?: { id: string; name: string; things: Thing[] };
	/** On a `look.piece` rest view. */
	things?: Thing[];
	/** On a `look.symbol` element: the symbol to draw. */
	name?: string;
	/** On an `app.assistant` element: a panel beside the page, or a page of its own. */
	mode?: 'panel' | 'page';
}

/** What a `device.card` element's class may say about a device. */
export interface CardElementClass {
	accepts?(device: Device): boolean;
}

/** What a `rule.step` element's class may offer the editor. */
export interface StepElementClass {
	accepts?(value: Record<string, unknown>): boolean;
	describe?(host: Host, deviceIds: string[], value: Record<string, unknown>): string | undefined;
}

/**
 * `<hc-list-tools>`: the search, sort and chips over a list of devices. The
 * app defines it; every device screen (`plugin.devices`) uses it, so lists
 * are found, narrowed and ordered the same way everywhere.
 *
 *   <hc-list-tools placeholder="Find a device">
 *     <button class="hc-btn">Add a device</button>   <!-- the list's actions -->
 *   </hc-list-tools>
 *
 * Give it `chips` and `sorts`, then ask it for the rows to draw with
 * `view(rows, spec)` each time the rows or its `change` event say so. It
 * keeps the search and chip in the address (`q`, `show`, `sort`) and
 * remembers the sort on this browser. A `<th data-sort="battery">` in the
 * same screen sorts by that key when pressed. It says "Nothing matches",
 * with Clear, itself.
 */
export interface ListToolsElement extends HTMLElement {
	/** What the person chose. Setting it is as if they chose it. */
	value: ListState;
	/** The chips after `All`; one with no rows is left out. */
	chips: ListChip[];
	/** The sorts, the list's own first. Fewer than two shows no sort. */
	sorts: { id: string; label: string }[];
	/** The rows that match, in order, and each chip's count. */
	view<T>(rows: readonly T[], spec: ListSpec<T>): { rows: T[]; counts: Record<string, number> };
}
export interface ListChip {
	id: string;
	label: string;
	/** A chip for trouble (not answering, low battery): red, after the others. */
	bad?: boolean;
}
export interface ListState {
	q: string;
	/** A chip's id, or `all`. */
	chip: string;
	sort: string;
	dir: 'asc' | 'desc';
}
export interface ListSpec<T> {
	/** What search looks at: the name, room, kind, model, and anything else worth finding it by. */
	text: (row: T) => (string | number | undefined | null)[];
	/** The rows `All` shows, when not every one. */
	all?: (row: T) => boolean;
	/** A chip's rows, by the chip's id. */
	chips?: Record<string, (row: T) => boolean>;
	/** A sort's key, by the sort's id: a number (smaller first) or words. Rows with none go last. */
	sorts?: Record<string, (row: T) => string | number | undefined | null>;
	/** The row's name: what equal rows are ordered by. */
	name?: (row: T) => string;
}

/** An area on a map, in degrees: west, south, east, north. */
export type MapBounds = [west: number, south: number, east: number, north: number];

/**
 * `<hc-map>`: the app's street map (OpenFreeMap, drawn by MapLibre, in the
 * app's light or dark), for a plugin's screen to lay its own things over.
 * Give it a size (it fills its box). The map's code is fetched when the
 * first one is put on a page. Check `customElements.get('hc-map')`.
 *
 * It fires `ready` once drawn, and `fail` with `detail: { why, drawn }`:
 * `drawn: true` when only the streets could not be had (the rest is drawn on
 * a plain ground), `drawn: false` when the browser can't draw maps at all
 * (no WebGL) and the element stays empty.
 */
export interface MapElement extends HTMLElement {
	/** Where it looks: a center and zoom, or an area to fit. Set when it should move. */
	view: { center?: [lon: number, lat: number]; zoom?: number; bounds?: MapBounds };
	/**
	 * Pictures laid over the map, under its place names: each loaded once and
	 * kept, so switching `shown` between them plays without a flicker. `url`
	 * is same-origin (`host.fileUrl(...)`); `id` is the picture's identity.
	 */
	images: { id: string; url: string; bounds: MapBounds }[];
	/** The one picture that shows, by id; `null` for none. */
	shown: string | null;
	/** How solid the shown picture is, 0 to 1 (0.7 unless set). */
	opacity: number;
	/** Outlines: a GeoJSON geometry or feature each, in the tone's color. */
	shapes: { id: string; geojson: unknown; tone?: 'warning' | 'danger' | 'info' }[];
	/** Places marked with a dot and, with `label`, a name. */
	markers: { lon: number; lat: number; label?: string }[];
}
