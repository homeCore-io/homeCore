/**
 * A copy of hc-web-svelte/scripts/phone-guard.js, for plugin screens: keep
 * them the same.
 *
 * Nothing in the source may make a phone scroll sideways. A static check,
 * run with `npm run lint` (so in CI), over every .svelte and .css file
 * under src/ and, when given, a plugin's screens (`node scripts/phone-guard.js
 * path/to/ui/src`):
 *
 * - A width of 400 px or more (`width`, `min-width`, a grid's fixed columns
 *   adding up to that) only inside `@media (min-width: …)`: a phone is about
 *   360 to 430 px wide, less the page's margins.
 * - A <table> stacks on a phone (`class="stacks"` in the app, `hc-table` in
 *   a plugin) or says it is shown only on wide screens (`data-wide-only`).
 *
 * Something that already gives way on a phone another way (a container
 * query, say) says so: `/* phone-ok: why *\/` after the declaration, or
 * `data-phone-ok` on the table.
 *
 * A row meant to scroll sideways (a carousel) is checked in a browser
 * instead (hc-web-svelte scripts/phone-check.mjs), marked `data-scroll-x`.
 */
import { readdirSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';

const LIMIT = 400;
const roots = process.argv.slice(2).length ? process.argv.slice(2) : ['src'];

/** @param {string} dir @returns {string[]} */
function files(dir) {
	const out = [];
	for (const name of readdirSync(dir)) {
		if (name === 'node_modules' || name.startsWith('.')) continue;
		const p = path.join(dir, name);
		if (statSync(p).isDirectory()) out.push(...files(p));
		else if (/\.(svelte|css)$/.test(name)) out.push(p);
	}
	return out;
}

/** The CSS of a file: a .css file whole, a .svelte file's <style> blocks (line numbers kept). */
function cssOf(/** @type {string} */ file, /** @type {string} */ text) {
	if (file.endsWith('.css')) return text;
	// Blank everything outside <style>…</style>, keeping newlines.
	return text.replace(/([\s\S]*?)(<style[^>]*>[\s\S]*?<\/style>|$)/g, (_, outside, style) =>
		outside.replace(/[^\n]/g, ' ') + (style ?? '')
	);
}

/** @type {string[]} */
const bad = [];
for (const root of roots)
	for (const file of files(root)) {
		const text = readFileSync(file, 'utf8');
		const css = cssOf(file, text);
		// Walk the braces, knowing which blocks are inside @media (min-width…).
		/** @type {boolean[]} */
		const wideOnly = [];
		let line = 1;
		let start = 0;
		for (let i = 0; i < css.length; i++) {
			const c = css[i];
			if (c === '\n') line++;
			if (c === '{') {
				const head = css.slice(start, i);
				wideOnly.push(wideOnly.at(-1) === true || /@media[^{]*min-width/.test(head));
				start = i + 1;
			} else if (c === '}') {
				wideOnly.pop();
				start = i + 1;
			} else if (c === ';') {
				const decl = css.slice(start, i).trim().replace(/^\/\*[\s\S]*?\*\/\s*/, '');
				start = i + 1;
				const rest = css.slice(i + 1, css.indexOf('\n', i + 1) >>> 0);
				if (wideOnly.at(-1) || /phone-ok/.test(rest)) continue;
				const w = decl.match(/^(min-)?width\s*:\s*(\d+)px\s*(!important)?$/);
				if (w && Number(w[2]) >= LIMIT) bad.push(`${file}:${line}: ${decl} (wider than a phone)`);
				const g = decl.match(/^grid-template-columns\s*:(.*)$/);
				if (g) {
					// A width inside min(…) gives way to the screen: not fixed.
					const cols = (g[1] ?? '').replace(/min\([^()]*\)/g, '');
					const fixed = [...cols.matchAll(/(?<![\w(,-])(\d+)px/g)].reduce((n, m) => n + Number(m[1]), 0);
					if (fixed >= LIMIT) bad.push(`${file}:${line}: ${decl} (fixed columns wider than a phone)`);
				}
			}
		}
		if (file.endsWith('.svelte'))
			for (const m of text.matchAll(/<table\b[^>]*>/g)) {
				const tag = m[0];
				if (/class="[^"]*\b(stacks|hc-table)\b/.test(tag) || /data-(wide-only|phone-ok)/.test(tag)) continue;
				const at = text.slice(0, m.index).split('\n').length;
				bad.push(`${file}:${at}: a <table> that doesn't stack on a phone (class "stacks" or "hc-table", or data-wide-only)`);
			}
	}

if (bad.length) {
	console.error('These would make a phone scroll sideways:');
	for (const b of bad) console.error(`  ${b}`);
	process.exit(1);
}
console.log(`Phone guard: nothing wider than a phone in ${roots.join(', ')}.`);
