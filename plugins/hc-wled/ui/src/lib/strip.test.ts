import { describe, expect, it } from "vitest";
import { dotsFor, runningWords, stripOf, sweepSeconds } from "./strip.js";
import type { CoreDevice } from "./devices.js";

const seg = (id: number, start: number, stop: number, more = {}) => ({
  id,
  start,
  stop,
  on: true,
  brightness_pct: 100,
  colors: ["#ff0000", "#000000", "#000000"],
  effect_id: 0,
  effect_speed: 128,
  palette_id: 0,
  freeze: false,
  ...more,
});
const dev = (attributes: Record<string, unknown>, more = {}): CoreDevice => ({
  device_id: "wled.a",
  name: "Roof",
  available: true,
  attributes,
  ...more,
});

describe("stripOf", () => {
  it("lays the segments end to end by their share of the LEDs", () => {
    const parts = stripOf(
      dev({
        on: true,
        brightness_pct: 50,
        segments: [seg(1, 100, 400), seg(0, 0, 100)],
      }),
      undefined,
    );
    expect(parts.map((p) => p.id)).toEqual([0, 1]);
    expect(parts.map((p) => p.share)).toEqual([0.25, 0.75]);
    expect(parts[0]!.css).toBe("#ff0000");
  });
  it("draws at the controller's level times the segment's", () => {
    const [p] = stripOf(
      dev({
        on: true,
        brightness_pct: 50,
        segments: [seg(0, 0, 10, { brightness_pct: 40 })],
      }),
      undefined,
    );
    expect(p!.level).toBeCloseTo(0.2);
    expect(p!.lit).toBe(true);
  });
  it("is dark when the controller is off, the segment is off, or it does not answer", () => {
    const s = [seg(0, 0, 10)];
    expect(stripOf(dev({ on: false, segments: s }), undefined)[0]!.lit).toBe(
      false,
    );
    expect(
      stripOf(
        dev({ on: true, segments: [seg(0, 0, 10, { on: false })] }),
        undefined,
      )[0]!.lit,
    ).toBe(false);
    expect(
      stripOf(
        dev({ on: true, segments: s }, { available: false }),
        undefined,
      )[0]!.lit,
    ).toBe(false);
  });
  it("moves only for an effect that is running", () => {
    const move = (more: object) =>
      stripOf(dev({ on: true, segments: [seg(0, 0, 10, more)] }), undefined)[0]!
        .moving;
    expect(move({ effect_id: 0 })).toBe(false);
    expect(move({ effect_id: 9 })).toBe(true);
    expect(move({ effect_id: 9, freeze: true })).toBe(false);
  });
  it("draws one dark part when no segment is reported, and skips empty ones", () => {
    expect(stripOf(dev({ on: true }), undefined)).toHaveLength(1);
    expect(stripOf(dev({ on: true }), undefined)[0]!.lit).toBe(false);
    expect(
      stripOf(
        dev({ on: true, segments: [seg(0, 0, 10), seg(1, 10, 10)] }),
        undefined,
      ),
    ).toHaveLength(1);
  });
});

describe("sweepSeconds", () => {
  it("is quicker the faster the effect, and takes a middle speed when none is given", () => {
    expect(sweepSeconds(0)).toBe(7);
    expect(sweepSeconds(255)).toBe(1.5);
    expect(sweepSeconds(undefined)).toBe(sweepSeconds(128));
  });
});

describe("runningWords", () => {
  const presets = [
    { id: 3, name: "Sunset", kind: "preset" },
    { id: 7, name: "Evening loop", kind: "playlist" },
  ];
  const effects = [{ id: 9, name: "Rainbow" }];
  it("names the playlist, then the preset, then the effect", () => {
    const base = {
      on: true,
      presets,
      effects,
      segments: [seg(0, 0, 10, { effect_id: 9 })],
      main_segment: 0,
    };
    expect(runningWords(dev({ ...base, playlist_id: 7, preset_id: 3 }))).toBe(
      "Evening loop",
    );
    expect(runningWords(dev({ ...base, preset_id: 3 }))).toBe("Sunset");
    expect(runningWords(dev(base))).toBe("Rainbow");
  });
  it("says off and not answering", () => {
    expect(runningWords(dev({ on: false }))).toBe("Off");
    expect(runningWords(dev({ on: true }, { available: false }))).toBe(
      "Not answering",
    );
  });
});

describe("dotsFor", () => {
  it("keeps the dots readable for any length", () => {
    expect(dotsFor(30)).toBe(12);
    expect(dotsFor(240)).toBe(30);
    expect(dotsFor(2000)).toBe(44);
    expect(dotsFor(undefined)).toBe(12);
  });
});
