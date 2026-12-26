// The looks both tabs and their parts share: only what the app's kit leaves
// open (people's colors, the cards, an editor opened under a card). Each
// part keeps what is its own in its own <style>.
import { adopt } from './espresense.js';

const CSS = `
p {
	margin: 0;
}
.bad {
	color: var(--state-bad-ink);
}
.good {
	color: var(--state-good-ink);
}
.warn {
	color: var(--state-on-ink);
}
.muted {
	color: var(--ink-muted);
}
.hc-panel {
	overflow: hidden;
}
.hc-notice-text {
	font-weight: 500;
}
.hc-notice-text .hc-small {
	display: block;
}
.answer {
	position: sticky;
	top: 0;
	z-index: 2;
	display: flex;
	flex-direction: column;
	gap: var(--space-2);
	background: var(--bg);
	padding: var(--space-1) 0;
}
.count {
	margin-left: var(--space-2);
	font-family: var(--font-num);
	font-size: var(--text-small);
	font-weight: 500;
	color: var(--ink-muted);
}
.acts {
	display: flex;
	flex-wrap: wrap;
	align-items: center;
	gap: var(--space-2);
}
.acts.end {
	justify-content: flex-end;
}
.form-row {
	display: flex;
	flex-wrap: wrap;
	align-items: end;
	gap: var(--space-3);
}
.foot,
.lead {
	padding: var(--space-3) var(--space-4);
}
.foot {
	border-top: 1px solid var(--card-line);
}
.link {
	border: none;
	background: none;
	padding: 0;
	color: var(--accent);
	font: inherit;
	cursor: pointer;
	text-decoration: underline;
}
code {
	font-family: var(--font-num);
	font-size: 0.92em;
}

/* Avatars: a person's initials on their own color. */
.avatar {
	flex: none;
	display: inline-grid;
	place-items: center;
	width: 40px;
	height: 40px;
	border-radius: 50%;
	font-weight: 700;
	font-size: var(--text-body);
	color: var(--ink);
	background: color-mix(in srgb, var(--who) 30%, var(--surface));
	box-shadow: inset 0 0 0 2px var(--who);
}
.avatar.xs {
	width: 24px;
	height: 24px;
	font-size: var(--text-label);
	box-shadow: inset 0 0 0 1.5px var(--who);
}

/* Card grids. A card's editor spans the grid under its row; the cards
   after it fill the row first (dense). */
.card-grid {
	display: grid;
	grid-template-columns: repeat(auto-fill, minmax(min(100%, 15.5rem), 1fr));
	grid-auto-flow: row dense;
	gap: var(--space-3);
}
.card {
	display: flex;
	flex-direction: column;
	gap: var(--space-3);
	min-width: 0;
	padding: var(--space-4);
	border-radius: var(--r-m);
	border: 1px solid var(--line);
	background: var(--surface-2);
}
.card-top {
	display: flex;
	align-items: center;
	gap: var(--space-3);
}
.card-notes {
	display: grid;
	gap: 2px;
}
.card-notes:empty {
	display: none;
}
.card-actions {
	margin-top: auto;
	display: flex;
	flex-wrap: wrap;
	gap: var(--space-2);
}
.card-actions:empty {
	display: none;
}
.card-actions .hc-btn {
	flex: 1 1 auto;
	justify-content: center;
}

/* An editor opened under a card: the room's people and scenes, a person's
   calibration, a node's settings. */
.edit {
	grid-column: 1 / -1;
	border-color: var(--line-strong);
}
.edit-body {
	display: grid;
	gap: var(--space-3);
}

/* A time of day's own color (data), as a dot. */
.swatch {
	flex: none;
	width: 10px;
	height: 10px;
	border-radius: 50%;
	background: var(--tod);
}
.swatch.inline {
	display: inline-block;
	margin-right: var(--space-2);
}

/* How near: a bar and the distance. */
.meter {
	display: flex;
	align-items: center;
	gap: var(--space-3);
	min-width: 0;
}
.meter-bar {
	flex: 1;
	min-width: 3rem;
	height: 6px;
	border-radius: var(--r-pill);
	background: var(--track-off);
	overflow: hidden;
}
.meter-bar > span {
	display: block;
	height: 100%;
	border-radius: inherit;
	background: var(--who, var(--ink-muted));
	transition: width 0.6s ease;
}
.meter-value {
	font-variant-numeric: tabular-nums;
	font-size: 13px;
	min-width: 3.2rem;
	text-align: right;
}

/* How-to: numbered steps, then the form. */
.howto {
	display: grid;
	gap: var(--space-3);
}
ol.steps {
	list-style: none;
	counter-reset: step;
	margin: 0;
	padding: 0;
	display: grid;
	gap: var(--space-2);
}
ol.steps li {
	counter-increment: step;
	position: relative;
	padding-left: 36px;
	min-height: 24px;
	line-height: 22px;
}
ol.steps li::before {
	content: counter(step);
	position: absolute;
	left: 0;
	top: 0;
	display: grid;
	place-items: center;
	width: 24px;
	height: 24px;
	border-radius: 50%;
	font-size: var(--text-small);
	font-weight: 700;
	color: var(--ink);
	background: var(--surface-2);
	border: 1px solid var(--line-strong);
}
`;

let sheet;

/** The app's look, then this plugin's shared looks, in a screen's shadow root. */
export function adoptShared(el, host) {
	adopt(el, host);
	const root = el?.shadowRoot;
	if (!root || !host || typeof CSSStyleSheet === 'undefined') return;
	if (!sheet) {
		sheet = new CSSStyleSheet();
		sheet.replaceSync(CSS);
	}
	if (!root.adoptedStyleSheets.includes(sheet)) root.adoptedStyleSheets = [...root.adoptedStyleSheets, sheet];
}
