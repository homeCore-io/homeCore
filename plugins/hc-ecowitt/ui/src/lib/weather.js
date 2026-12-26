// What hc-ecowitt's devices report, put the way a person reads it.
// The plugin converts every reading to homeCore's units — °C, m/s, hPa, mm,
// km, W/m² — whichever way it hears the gateway; the screens show them in the
// person's own (`units.svelte.js`).
import { fmt, n, num, u } from './units.svelte.js';

export { fmt, n, num, u };

/** @typedef {import('../../../../../sdk/ui/index.js').Device} Device */
/** @typedef {import('../../../../../sdk/ui/index.js').Host} Host */

// ---- the unit each reading is in ----

const DEGREES = { F: '°F', '°F': '°F', '℉': '°F', C: '°C', '°C': '°C', '℃': '°C' };
const TEMPERATURES = new Set(['temperature', 'feels_like', 'dewpoint']);
/** homeCore's own unit for each reading the screens show. */
const BASE = { wind_speed: 'm/s', wind_gust: 'm/s', wind_gust_daily_max: 'm/s', pressure: 'hPa' };
/**
 * Where a station kept a reading before hc-ecowitt 0.1.20, which published a
 * gateway's upload as it came: miles an hour, inches of mercury, other names.
 */
const OLD = {
	wind_speed: ['wind_speed', 'mph'],
	wind_gust: ['gust_speed', 'mph'],
	wind_gust_daily_max: ['daily_max_wind', 'mph'],
	pressure: ['barometric_rel', 'inHg']
};

/**
 * The unit a device wrote its temperatures in: °C, as homeCore keeps them,
 * unless its state says otherwise (`temperature_unit` °F, kept from an older
 * plugin). Never assumed: a °F number is not shown as °C.
 */
export const tempUnit = (a = {}) => DEGREES[String(a.temperature_unit ?? '').trim()] ?? '°C';

/** Whether a station's state is from before 0.1.20: the old names, and none of today's. */
const isOld = (a) =>
	a.pressure === undefined &&
	a.wind_gust === undefined &&
	(a.barometric_rel !== undefined || a.gust_speed !== undefined || a.daily_max_wind !== undefined);

/**
 * A reading by its name today, as `[number, the unit it is in]`, from the
 * state as it is: today's names in homeCore's units, or an older plugin's.
 */
export function own(a = {}, name) {
	if (TEMPERATURES.has(name)) return [a[name], tempUnit(a)];
	if (OLD[name] && isOld(a)) {
		const [key, unit] = OLD[name];
		return [a[key], unit];
	}
	return [a[name], BASE[name]];
}

/** A reading's number as the person reads it: "70.7", or a dash. */
export const value = (a, name, digits = 1) => {
	const [v, unit] = own(a, name);
	return n(v, unit, digits);
};
/** The unit a reading is shown in, for the person: "°F", "mph", "hPa". */
export const unitFor = (a, name) => u(own(a, name)[1]);

/** Use the app's look in a component's shadow root. */
export function adopt(el, host) {
	const root = el?.shadowRoot;
	if (!root || !host) return;
	const sheet = host.theme.sheet;
	if (!root.adoptedStyleSheets.includes(sheet))
		root.adoptedStyleSheets = [sheet, ...root.adoptedStyleSheets];
}

const POINTS = ['N', 'NNE', 'NE', 'ENE', 'E', 'ESE', 'SE', 'SSE', 'S', 'SSW', 'SW', 'WSW', 'W', 'WNW', 'NW', 'NNW'];
/** 213° → "SSW". */
export const compass = (deg) =>
	num(deg) === undefined ? '' : POINTS[Math.round((((deg % 360) + 360) % 360) / 22.5) % 16];

/** How long ago, briefly: "8 s", "4 min", "2 h". */
export function ago(iso, now = Date.now()) {
	const t = Date.parse(iso ?? '');
	if (!Number.isFinite(t)) return 'never';
	const s = Math.max(0, Math.round((now - t) / 1000));
	if (s < 60) return `${s} s ago`;
	if (s < 3600) return `${Math.round(s / 60)} min ago`;
	if (s < 86400) return `${Math.round(s / 3600)} h ago`;
	return `${Math.round(s / 86400)} d ago`;
}

/** Stale after three missed uploads at the usual minute. */
export const stale = (iso, now = Date.now()) => now - Date.parse(iso ?? '') > 3.5 * 60_000;

/** Whether a sensor's battery is low: what homeCore's alerts say
 *  (`host.alerts`), else — on an app without them — the plugin's flag. */
export function batteryLow(d, alerts) {
	if (!d) return false;
	if (alerts) return alerts.some((x) => x.device_id === d.device_id && x.kind === 'low_battery');
	return d.attributes?.battery_low === true;
}

/** A sensor's battery: `battery_pct` where it is a level, `voltage` where it
 *  is a cell voltage, and only `battery_low` where it is a 0/1 flag. `low` is
 *  whether to call it low — `batteryLow`. */
export function battery(a, low = a.battery_low === true) {
	if (a.battery_kind === undefined && a.battery_low === undefined) return { text: 'Not reported', tone: '' };
	let text = low ? 'Low' : 'OK';
	if (num(a.battery_pct) !== undefined) text = `${fmt(a.battery_pct, 0)}%${low ? ' · low' : ''}`;
	else if (num(a.voltage) !== undefined) text = `${fmt(a.voltage, 2)} V${low ? ' · low' : ''}`;
	return { text, tone: low ? 'bad' : 'good' };
}

/** The rain gauge to show: the piezo one where there is one, else the bucket. */
export const rainGauge = (devices) =>
	devices.find((d) => d.device_type === 'rain_sensor' && /[._]piezo_rain$/.test(d.device_id)) ??
	devices.find((d) => d.device_type === 'rain_sensor');

/** Raining now: the piezo sensor says so, or the rate is above nothing. */
export const isRaining = (r) => r.raining === true || Number(r.rain_rate_mm_hr ?? 0) > 0;

const KIND = {
	weather_station: 'Weather station',
	temperature_sensor: 'Temperature',
	rain_sensor: 'Rain',
	lightning_sensor: 'Lightning',
	air_quality_sensor: 'Air quality',
	soil_sensor: 'Soil',
	leak_sensor: 'Leak',
	leaf_sensor: 'Leaf wetness',
	ec_sensor: 'Soil EC',
	level_sensor: 'Water level',
	gateway: 'Gateway'
};
export const kindOf = (t) => KIND[t] ?? (t ? t.replace(/_/g, ' ') : 'Sensor');

/** The one reading that says most about a sensor. */
export function reading(d) {
	const a = d.attributes;
	switch (d.device_type) {
		case 'weather_station':
			return `${value(a, 'temperature')}${unitFor(a, 'temperature')} · ${fmt(a.humidity, 0)}% · wind ${value(a, 'wind_speed')} ${unitFor(a, 'wind_speed')}`;
		case 'temperature_sensor':
			return `${value(a, 'temperature')}${unitFor(a, 'temperature')}${num(a.humidity) !== undefined ? ` · ${fmt(a.humidity, 0)}%` : ''}`;
		case 'rain_sensor': {
			const rate = a.rain_rate_mm_hr;
			return `${n(a.rain_daily_mm, 'mm')} ${u('mm')} today${num(rate) ? ` · ${n(rate, 'mm/h')} ${u('mm/h')} now` : ''}`;
		}
		case 'lightning_sensor':
			return `${fmt(a.strike_count, 0)} strikes · nearest ${n(a.distance_km, 'km', 0)} ${u('km')}`;
		case 'air_quality_sensor':
			return a.co2 !== undefined ? `CO₂ ${fmt(a.co2, 0)} ppm` : `PM2.5 ${fmt(a.pm25, 0)}`;
		case 'soil_sensor':
			return `${fmt(a.soil_moisture_pct, 0)}% moisture`;
		case 'leaf_sensor':
			return `${fmt(a.leaf_wetness_pct, 0)}% wet`;
		case 'leak_sensor':
			return a.water_detected === true ? 'Water detected' : a.water_detected === false ? 'Dry' : 'Not reported';
		default:
			return '';
	}
}

/** Which way the pressure is going, from its last few hours. */
export function trend(points) {
	const xs = points.map((p) => Number(p.value)).filter(Number.isFinite);
	if (xs.length < 2) return '';
	const d = xs[xs.length - 1] - xs[0];
	// hPa: under 0.7 over the window is noise, not weather.
	return Math.abs(d) < 0.7 ? 'steady' : d > 0 ? 'rising' : 'falling';
}

/** The UV index, in words. */
export function uvWords(uv) {
	const n = num(uv);
	if (n === undefined) return '';
	return n < 3 ? 'low' : n < 6 ? 'moderate' : n < 8 ? 'high' : n < 11 ? 'very high' : 'extreme';
}

/**
 * The gateway's sensor slots (`type` in its sensor list) that can feed a
 * device, by its local id. Only what the plugin's own `retire.rs` knows
 * (`feeding_slots`, and the slot list in its tests): a device not here shows
 * no signal instead of a guessed one. Soil sensors and the indoor readings
 * are not mapped there, so they are not mapped here.
 */
export function slotsFor(deviceId) {
	const local = String(deviceId ?? '').split('.').slice(1).join('.');
	const channel = (slug, first, count) => {
		const m = local.match(new RegExp(`^${slug}_(\\d+)$`));
		const n = m ? Number(m[1]) : 0;
		return n >= 1 && n <= count ? [first + n - 1] : null;
	};
	// The outdoor array: a WS90 (48), a WS85 (49) or a WS65/WS69 (0).
	if (local === 'weather') return [48, 49, 0];
	// The tipping bucket: a WH40, a WN20, or the bucket in a WS65/WS69.
	if (local === 'rain') return [3, 70, 0];
	// The piezo gauge in a WS90 or a WS85.
	if (local === 'piezo_rain') return [48, 49];
	if (local === 'lightning') return [26];
	return (
		channel('temp', 6, 8) ?? // WH31
		channel('pm25', 22, 4) ?? // WH41
		channel('leak', 27, 4) ?? // WH55
		channel('tf', 31, 8) ?? // WN34
		channel('leaf', 40, 8) ?? // WN35
		channel('lds', 66, 4) ?? // WH54
		[]
	);
}

/** The sensors the gateway has paired, from the `sensors` or `refresh_sensors` answer: no empty or turned-off slots. */
export function pairedSensors(data) {
	const pages = Object.values(data?.sensors ?? {}).flatMap((p) => (Array.isArray(p) ? p : []));
	return pages.filter((s) => s.idst === '1' && !/^F{7}[EF]$/i.test(s.id ?? ''));
}

/** A page of the sensor list that did not arrive, in words, or ''. */
export function pagesMissing(data) {
	const bad = Object.values(data?.sensors ?? {}).filter((p) => !Array.isArray(p));
	return bad.length ? String(bad[0]?.error ?? 'part of the list did not arrive') : '';
}

/** The paired sensor behind a device, or undefined: what the gateway hears it at. */
export function sensorFor(deviceId, paired) {
	for (const t of slotsFor(deviceId)) {
		const s = paired.find((x) => Number(x.type) === t);
		if (s) return s;
	}
	return undefined;
}

/** A signal's bars, 0 to 4. */
export const bars = (s) => Math.max(0, Math.min(4, Number(s) || 0));
