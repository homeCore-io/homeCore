/**
 * Colors, fonts and sizes come from the named values (src/app.css), never
 * typed where they are used. A static check, run with `npm run lint` (so in
 * CI), over every .svelte, .css, .ts and .js file under src/ and, when
 * given, a plugin's screens (`node style-guard.js path/to/ui/src`):
 *
 * - color: no hex color, `rgb()` or `hsl()` in a style block, an inline
 *   style or CSS written in a string. A color comes from a token
 *   (`var(--accent)`), or is mixed from tokens (`color-mix`).
 * - font: `font-family` is a token (`var(--font)`, `var(--font-num)`).
 * - size: `font-size` and `border-radius` in px are on the scale: the
 *   `--text-*` and `--r-*` / `--radius*` values of src/app.css.
 *
 * A color that is data (a light's color, a palette, a drawing) says so in a
 * comment on its line or the line above: `style-guard: data`. Anything else
 * with a reason to stay: `style-guard: ok <reason>`.
 *
 * What was already there when the guard came is counted in a baseline
 * (`style-guard.baseline.json`: per file, how many of each rule). The guard
 * fails when a file has more than its baseline, or a file outside it has
 * any; it says how many baseline findings remain, and that number only goes
 * down. `--update-baseline` writes it again after a clean-up.
 *
 * Options: `--baseline <file>` (default scripts/style-guard.baseline.json),
 * `--tokens <app.css>` (default src/app.css, else style-guard.scale.json
 * beside this script), `--write-scale <file>` (the scale as JSON, for the
 * copy of this script that plugins run), `--list` (print every finding).
 *
 * core/sdk/ui/style-guard.js is a copy of this file, for plugin screens:
 * keep them the same.
 */
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
/** @param {string} name */
const flag = (name) => args.includes(name);
/** @param {string} name */
function option(name) {
	const i = args.indexOf(name);
	return i >= 0 ? args[i + 1] : undefined;
}
const VALUED = ['--baseline', '--tokens', '--write-scale'];
const given = args.filter((a, i) => !a.startsWith('--') && !VALUED.includes(args[i - 1] ?? ''));
const roots = given.length ? given : ['src'];

// ---- the scale, read from the named values so the guard never drifts ----
/** @returns {{ text: number[], radius: number[] }} */
function scale() {
	const tokens = option('--tokens') ?? (existsSync('src/app.css') ? 'src/app.css' : undefined);
	if (tokens) {
		const css = readFileSync(tokens, 'utf8');
		/** @param {RegExp} re */
		const px = (re) =>
			[...new Set([...css.matchAll(re)].map((m) => Number(m[1])))].sort((a, b) => a - b);
		return {
			text: px(/--text-[\w-]+\s*:\s*([\d.]+)px/g),
			radius: px(/--(?:r|radius)(?:-[\w-]+)?\s*:\s*([\d.]+)px/g)
		};
	}
	const kept = path.join(here, 'style-guard.scale.json');
	if (existsSync(kept)) return JSON.parse(readFileSync(kept, 'utf8'));
	console.error(
		'Style guard: no scale. Give --tokens <app.css>, or keep style-guard.scale.json beside the script.'
	);
	process.exit(2);
}
const SCALE = scale();
if (option('--write-scale')) {
	writeFileSync(
		/** @type {string} */ (option('--write-scale')),
		JSON.stringify(SCALE, null, '\t') + '\n'
	);
	console.log(`Style guard: wrote the scale to ${option('--write-scale')}.`);
	process.exit(0);
}

/** @param {string} dir @returns {string[]} */
function files(dir) {
	const out = [];
	for (const name of readdirSync(dir).sort()) {
		if (name === 'node_modules' || name === 'dist' || name.startsWith('.')) continue;
		const p = path.join(dir, name);
		if (statSync(p).isDirectory()) out.push(...files(p));
		else if (
			/\.(svelte|css|ts|js)$/.test(name) &&
			!/\.(test|spec)\.[jt]s$/.test(name) &&
			!/\.d\.ts$/.test(name)
		)
			out.push(p);
	}
	return out;
}

/** Where the named values are defined: typed colors belong there. */
const defines = (/** @type {string} */ file) => path.basename(file) === 'app.css';

const HEX = /#(?:[0-9a-fA-F]{3,4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})(?![\w-])/;
const FUNC = /\b(?:rgba?|hsla?)\(\s*(?!from\b|var\()[\d.]/;
const blank = (/** @type {string} */ s) => s.replace(/[^\n]/g, ' ');

/**
 * What one declaration breaks, by rule.
 * @param {string} prop @param {string} value @returns {{ rule: 'color' | 'font' | 'size', why: string }[]}
 */
function broken(prop, value) {
	const out = [];
	const v = value.trim().replace(/\s*!important$/, '');
	if (HEX.test(v) || FUNC.test(v))
		out.push({ rule: /** @type {const} */ ('color'), why: 'a typed color' });
	if (prop === 'font-family' && !/^(var\(--[\w-]+\)|inherit|initial|unset)$/.test(v))
		out.push({ rule: /** @type {const} */ ('font'), why: 'a font that is not a token' });
	if (prop === 'font-size') {
		const m = v.match(/^([\d.]+)px$/);
		if (m && !SCALE.text.includes(Number(m[1])))
			out.push({
				rule: /** @type {const} */ ('size'),
				why: `not on the text scale (${SCALE.text.join(', ')} px)`
			});
	}
	if (
		/^border(-(top|bottom|start|end)-(left|right|start|end))?-radius$/.test(prop) &&
		!v.includes('(')
	) {
		const off = [...v.matchAll(/([\d.]+)px/g)]
			.map((m) => Number(m[1]))
			.filter((n) => n !== 0 && !SCALE.radius.includes(n));
		if (off.length)
			out.push({
				rule: /** @type {const} */ ('size'),
				why: `not on the corner scale (${SCALE.radius.join(', ')} px)`
			});
	}
	return out;
}

/** @typedef {{ file: string, line: number, rule: 'color' | 'font' | 'size', text: string }} Finding */
/** @type {Finding[]} */
const found = [];

for (const root of roots)
	for (const file of files(root)) {
		if (defines(file)) continue;
		const text = readFileSync(file, 'utf8');
		const lines = text.split('\n');
		/** A line, or the one above it, says the guard may pass it. */
		const excused = (/** @type {number} */ n) =>
			/style-guard:\s*(data|ok)\b/.test(lines[n - 1] ?? '') ||
			/style-guard:\s*(data|ok)\b/.test(lines[n - 2] ?? '');
		/** @param {number} line @param {string} prop @param {string} value */
		const check = (line, prop, value) => {
			if (excused(line)) return;
			for (const b of broken(prop, value))
				found.push({ file, line, rule: b.rule, text: `${prop}: ${value.trim()} (${b.why})` });
		};
		/** Every `prop: value` of a run of CSS, with its line. @param {string} css @param {number} from */
		const declarations = (css, from) => {
			const clean = css.replace(/\/\*[\s\S]*?\*\//g, blank);
			for (const m of clean.matchAll(/(^|[;{}\s])(--[\w-]+|[a-z-]+)\s*:\s*([^;{}]+)(?=[;}]|$)/g)) {
				const at =
					from + clean.slice(0, (m.index ?? 0) + (m[1] ?? '').length).split('\n').length - 1;
				check(at, m[2] ?? '', m[3] ?? '');
			}
		};

		if (file.endsWith('.css')) declarations(text, 1);
		else if (file.endsWith('.svelte')) {
			for (const m of text.matchAll(/<style[^>]*>([\s\S]*?)<\/style>/g)) {
				const open = (m.index ?? 0) + m[0].indexOf('>') + 1;
				declarations(m[1] ?? '', text.slice(0, open).split('\n').length);
			}
			const markup = text.replace(/<(style|script)[^>]*>[\s\S]*?<\/\1>/g, blank);
			for (const m of markup.matchAll(/\bstyle\s*=\s*"([^"]*)"/g))
				declarations(m[1] ?? '', markup.slice(0, m.index).split('\n').length);
			for (const m of markup.matchAll(/\bstyle:([\w-]+)\s*=\s*"([^"{]*)"/g))
				check(markup.slice(0, m.index).split('\n').length, m[1] ?? '', m[2] ?? '');
		} else {
			// CSS written in a string: a known property, then a value up to the string's end.
			lines.forEach((l, i) => {
				if (!/['"`]/.test(l)) return;
				for (const m of l.matchAll(
					/(?<![\w-])(color|background(?:-color)?|border(?:-[a-z]+)*|outline(?:-color)?|fill|stroke|box-shadow|font-family|font-size)\s*:\s*([^;'"`{}]+)/g
				))
					check(i + 1, m[1] ?? '', m[2] ?? '');
			});
		}
	}

// ---- the baseline: what was there already, counted per file and rule ----
const RULES = /** @type {const} */ (['color', 'font', 'size']);
const baselinePath = option('--baseline') ?? 'scripts/style-guard.baseline.json';
const baseDir = path.dirname(path.resolve(baselinePath));
const rel = (/** @type {string} */ file) =>
	path.relative(baseDir, path.resolve(file)).split(path.sep).join('/');

/** @type {Record<string, Partial<Record<'color' | 'font' | 'size', number>>>} */
const counts = {};
for (const f of found) {
	const c = (counts[rel(f.file)] ??= {});
	c[f.rule] = (c[f.rule] ?? 0) + 1;
}
const total = (/** @type {typeof counts} */ c) =>
	Object.values(c).reduce((n, r) => n + RULES.reduce((m, k) => m + (r[k] ?? 0), 0), 0);
const perRule = RULES.map((k) => `${k} ${found.filter((f) => f.rule === k).length}`).join(', ');

if (flag('--list'))
	for (const f of found) console.log(`${f.file}:${f.line}: [${f.rule}] ${f.text}`);

if (flag('--update-baseline')) {
	const sorted = Object.fromEntries(
		Object.keys(counts)
			.sort()
			.map((k) => [k, counts[k]])
	);
	writeFileSync(baselinePath, JSON.stringify(sorted, null, '\t') + '\n');
	console.log(
		`Style guard: baseline written to ${baselinePath}: ${found.length} findings (${perRule}).`
	);
	process.exit(0);
}

/** @type {typeof counts} */
const baseline = existsSync(baselinePath) ? JSON.parse(readFileSync(baselinePath, 'utf8')) : {};
/** @type {string[]} */
const bad = [];
for (const [file, c] of Object.entries(counts))
	for (const rule of RULES) {
		const now = c[rule] ?? 0;
		const allowed = baseline[file]?.[rule] ?? 0;
		if (now <= allowed) continue;
		bad.push(`${file}: ${now} ${rule} findings, ${allowed} allowed`);
		for (const f of found)
			if (rel(f.file) === file && f.rule === rule) bad.push(`    ${f.file}:${f.line}: ${f.text}`);
	}

if (bad.length) {
	console.error('These use a typed color, font or size where a named value belongs:');
	for (const b of bad) console.error(`  ${b}`);
	console.error(
		'Use a token from app.css (parts.css has the shared classes), or say why not: /* style-guard: data */ or /* style-guard: ok <reason> */.'
	);
	process.exit(1);
}
const left = total(counts);
const was = total(baseline);
console.log(
	`Style guard: nothing new off the named values in ${roots.join(', ')}` +
		(left ? ` (${left} from before remain: ${perRule}).` : '.') +
		(left < was ? ` The baseline allows ${was}: run with --update-baseline to lower it.` : '')
);
