// A controller's lights as Overview draws them: its segments end to end, each
// as wide as its share of the LEDs, in the look it has now.
import type { CoreDevice } from "./devices.js";
import {
  effectNames,
  mainSegment,
  nameOf,
  presetsOf,
  segmentCss,
  segmentsOf,
  type Catalog,
} from "./wled.js";

export interface StripPart {
  id: number;
  /** Its share of the strip's LEDs, 0 to 1. */
  share: number;
  /** Its look as a CSS background. */
  css: string;
  /** Lit: the controller and the segment are both on. */
  lit: boolean;
  /** How bright it is drawn, 0 to 1: the controller's level times its own. */
  level: number;
  /** An effect is running across it (not Solid, not frozen). */
  moving: boolean;
  /** Seconds a sweep of the effect takes, quicker the faster the effect. */
  seconds: number;
}

const pct = (v: unknown, otherwise: number): number =>
  typeof v === "number" && Number.isFinite(v)
    ? Math.max(0, Math.min(100, v))
    : otherwise;

/** WLED's speed (0 to 255) as seconds a sweep: 7 at rest, 1.5 at full. */
export const sweepSeconds = (speed: unknown): number => {
  const s =
    typeof speed === "number" && Number.isFinite(speed)
      ? Math.max(0, Math.min(255, speed))
      : 128;
  return Math.round((7 - (s / 255) * 5.5) * 10) / 10;
};

/** The strip's parts in the order they sit on it. A controller that reports no segments draws as one dark part. */
export function stripOf(
  d: CoreDevice,
  catalog: Catalog | undefined,
): StripPart[] {
  const on = d.available !== false && d.attributes.on === true;
  const master = pct(d.attributes.brightness_pct, 100) / 100;
  const segs = segmentsOf(d)
    .filter((s) => s.stop > s.start)
    .sort((a, b) => a.start - b.start || a.id - b.id);
  if (segs.length === 0)
    return [
      {
        id: 0,
        share: 1,
        css: "#000000",
        lit: false,
        level: 0,
        moving: false,
        seconds: 0,
      },
    ];
  const total = segs.reduce((n, s) => n + (s.stop - s.start), 0);
  return segs.map((s) => {
    const lit = on && s.on === true;
    const moving = lit && s.effect_id !== 0 && s.freeze !== true;
    return {
      id: s.id,
      share: (s.stop - s.start) / total,
      css: segmentCss(s, catalog),
      lit,
      level: lit ? master * (pct(s.brightness_pct, 100) / 100) : 0,
      moving,
      seconds: moving ? sweepSeconds(s.effect_speed) : 0,
    };
  });
}

/** What it runs, as a person says it: its playlist, its preset, its effect, or "Off". */
export function runningWords(d: CoreDevice): string {
  if (d.available === false) return "Not answering";
  if (d.attributes.on !== true) return "Off";
  const all = presetsOf(d);
  const playlist = all.find((p) => p.id === d.attributes.playlist_id);
  const preset = all.find((p) => p.id === d.attributes.preset_id);
  const fx = nameOf(effectNames(d), mainSegment(d)?.effect_id);
  return playlist?.name ?? preset?.name ?? fx ?? "On";
}

/** How many dots a strip of `leds` LEDs is drawn with: enough to read as LEDs, few enough to see each. */
export const dotsFor = (leds: unknown): number => {
  const n = typeof leds === "number" && leds > 0 ? leds : 60;
  return Math.max(12, Math.min(44, Math.round(n / 8)));
};
