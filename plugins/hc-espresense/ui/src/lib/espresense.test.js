import { describe, expect, it } from "vitest";
import {
  appliesNow,
  calibrationOk,
  KEEP,
  anyScene,
  atWords,
  cellOf,
  dayWords,
  dayPlan,
  initials,
  nearness,
  personColor,
  periodColor,
  startMinute,
  periodId,
  periodWords,
  periodsProblem,
  withCell,
  ago,
  bySection,
  calibrationFrom,
  calibrationNote,
  distance,
  loginUser,
  move,
  nodeAfter,
  roomsMatching,
  rulesWords,
  settingsChanges,
  settingsDraft,
  settingsDrift,
  setupOf,
  signalsFor,
  toSend,
  unrank,
  uptime,
} from "./espresense.js";

const names = { a: "Alex", s: "Sam", k: "Kim" };
const nameOf = (id) => names[id] ?? id;

describe("a room setup", () => {
  it("fills in what the plugin left out", () => {
    expect(setupOf({})).toEqual({
      ranks: [],
      overrides: [],
      scenes: {},
      empty_scene: null,
      rotations: {},
      empty_rotation: null,
      follow: false,
      by_period: {},
      on_change: "unless_changed",
    });
  });

  it("moves a person up and down, and not past the ends", () => {
    expect(move(["a", "s", "k"], "k", -1)).toEqual(["a", "k", "s"]);
    expect(move(["a", "s"], "a", -1)).toEqual(["a", "s"]);
    expect(move(["a", "s"], "s", 1)).toEqual(["a", "s"]);
  });

  it("drops a person with their override and scene", () => {
    const s = {
      ranks: ["a", "s"],
      overrides: ["a"],
      scenes: { a: "x", s: "y" },
      empty_scene: null,
      follow: true,
    };
    expect(unrank(s, "a")).toEqual({
      ranks: ["s"],
      overrides: [],
      scenes: { s: "y" },
      empty_scene: null,
      follow: true,
      by_period: {},
    });
  });

  it("sends no blank scenes and no override for someone unranked", () => {
    const s = {
      ranks: ["a"],
      overrides: ["a", "s"],
      scenes: { a: "x", s: "" },
      empty_scene: "",
      follow: true,
    };
    expect(toSend(s)).toEqual({
      ranks: ["a"],
      overrides: ["a"],
      scenes: { a: "x" },
      empty_scene: null,
      follow: true,
      by_period: {},
      on_change: "unless_changed",
    });
  });

  it("says its rules in words", () => {
    expect(rulesWords({ ranks: [], overrides: [] }, nameOf)).toMatch(
      /first has the room/,
    );
    expect(rulesWords({ ranks: ["a", "s"], overrides: [] }, nameOf)).toMatch(
      /^Alex has the room.*wait their turn/,
    );
    expect(rulesWords({ ranks: ["a", "s"], overrides: ["a"] }, nameOf)).toMatch(
      /Alex takes it from anyone ranked lower/,
    );
  });
});

describe("words", () => {
  it("says how long ago", () => {
    const now = Date.parse("2026-12-15T12:00:00Z");
    expect(ago("2026-12-15T11:59:58Z", now)).toBe("just now");
    expect(ago("2026-12-15T11:55:00Z", now)).toBe("5 min ago");
    expect(ago(null, now)).toBe("never");
  });

  it("says uptime and distance", () => {
    expect(uptime(3 * 3600 + 20 * 60)).toBe("3 h 20 min");
    expect(uptime(86400 * 2 + 3600 * 4)).toBe("2 days 4 h");
    expect(uptime(42)).toBe("42 s");
    expect(distance(1.24)).toBe("1.2 m");
    expect(distance(1)).toBe("1.0 m");
  });

  it("makes a login user from a room", () => {
    expect(loginUser("Living Room")).toBe("espresense-living-room");
    expect(loginUser("")).toBe("");
  });
});

describe("calibrating", () => {
  it("says when a 1 m signal is louder or quieter than a phone at 1 m", () => {
    expect(calibrationNote(-46)).toMatch(/^-46 dBm is louder/);
    expect(calibrationNote(-85)).toMatch(/quieter/);
    expect(calibrationNote(-60)).toBe(null);
    expect(calibrationNote(undefined)).toBe(null);
  });

  it("takes the node it is held beside, not the one heard last", () => {
    const p = {
      signal: {
        office: { rssi: -61.6, at: "2026-12-15T12:00:01Z" },
        kitchen: { rssi: -80, at: "2026-12-15T12:00:05Z" },
      },
    };
    expect(calibrationFrom(p)).toEqual({ room: "office", rssi: -62 });
    expect(calibrationFrom({ signal: {} })).toBe(null);
  });

  it("takes the node chosen, when one is", () => {
    const p = {
      signal: {
        office: { rssi: -50.4, at: "x" },
        bathroom: { rssi: -71, at: "x" },
      },
    };
    expect(calibrationFrom(p, "bathroom")).toEqual({
      room: "bathroom",
      rssi: -71,
    });
    expect(calibrationFrom(p, "kitchen")).toBe(null);
  });

  it("lists every node, strongest first, the deaf ones last", () => {
    const p = {
      signal: {
        office: { rssi: -70.2, at: "a" },
        bathroom: { rssi: -55.6, at: "b" },
      },
      distances: { bathroom: 0.6, office: 2.8 },
    };
    const nodes = [
      { room: "kitchen", name: "Kitchen", online: true },
      { room: "office", name: "Office", online: true },
      { room: "bathroom", name: "Bathroom", online: true },
    ];
    expect(
      signalsFor(p, nodes).map((r) => [r.room, r.rssi, r.distance]),
    ).toEqual([
      ["bathroom", -56, 0.6],
      ["office", -70, 2.8],
      ["kitchen", null, null],
    ]);
  });

  it("leaves out a strong signal that is old", () => {
    const p = {
      signal: {
        office: { rssi: -50, at: "2026-12-15T12:00:00Z" },
        kitchen: { rssi: -64, at: "2026-12-15T12:01:00Z" },
      },
    };
    expect(calibrationFrom(p)).toEqual({ room: "kitchen", rssi: -64 });
  });
});

describe("a node restarting", () => {
  const pending = { kind: "restart", at: 0, uptime: 600, offline: false };
  it("waits, sees it go, and sees it back", () => {
    expect(nodeAfter(pending, { online: true, uptime_s: 610 }, 5_000)).toEqual({
      text: "Restarting…",
      tone: "warn",
      done: false,
    });
    expect(nodeAfter(pending, { online: false }, 8_000).text).toBe(
      "Offline, restarting",
    );
    expect(
      nodeAfter(
        { ...pending, offline: true },
        { online: true, uptime_s: 700 },
        20_000,
      ).done,
    ).toBe(true);
  });
  it("takes a fresh uptime as back, even if offline was missed", () => {
    expect(nodeAfter(pending, { online: true, uptime_s: 4 }, 15_000)).toEqual({
      text: "Back up after the restart",
      tone: "good",
      done: true,
    });
  });
  it("says so when nothing happened", () => {
    expect(
      nodeAfter(pending, { online: true, uptime_s: 730 }, 130_000),
    ).toEqual({
      text: "No sign it restarted in 2 minutes",
      tone: "bad",
      done: true,
    });
    expect(
      nodeAfter(
        { ...pending, kind: "update" },
        { online: true, uptime_s: 730 },
        130_000,
      ).text,
    ).toBe("No sign it updated in 2 minutes");
  });
});

describe("a node's own settings", () => {
  const fields = [
    { key: "exclude", section: "Filtering", kind: "words" },
    {
      key: "max_dist",
      section: "Filtering",
      kind: "number",
      live: "max_distance_m",
    },
    { key: "skip_ms", section: "Filtering", kind: "int" },
    {
      key: "absorption",
      section: "Calibration",
      kind: "number",
      live: "absorption",
    },
  ];
  const settings = {
    values: { max_dist: 5, skip_ms: 2000 },
    defaults: { max_dist: 16, skip_ms: 5000, absorption: 2.7 },
  };

  it("shows stored values, and defaults as empty", () => {
    expect(settingsDraft(fields, settings)).toEqual({
      exclude: "",
      max_dist: "5",
      skip_ms: "2000",
      absorption: "",
    });
  });

  it("sends only what changed, live ones over MQTT too", () => {
    const draft = {
      ...settingsDraft(fields, settings),
      max_dist: "4",
      skip_ms: "2000",
    };
    expect(settingsChanges(fields, settings, draft)).toEqual({
      live: { max_distance_m: 4 },
      board: { max_dist: 4 },
      errors: [],
      restarts: false,
    });
  });

  it("restarts the node for a setting only its page holds", () => {
    const draft = {
      ...settingsDraft(fields, settings),
      skip_ms: "",
      exclude: " sonos:  x ",
    };
    expect(settingsChanges(fields, settings, draft)).toEqual({
      live: {},
      board: { skip_ms: null, exclude: "sonos:  x" },
      errors: [],
      restarts: true,
    });
  });

  it("takes numbers and nulls as a number field gives them", () => {
    const draft = {
      ...settingsDraft(fields, settings),
      max_dist: 5.5,
      skip_ms: null,
    };
    expect(settingsChanges(fields, settings, draft)).toEqual({
      live: { max_distance_m: 5.5 },
      board: { max_dist: 5.5, skip_ms: null },
      errors: [],
      restarts: true,
    });
    expect(
      settingsChanges(fields, settings, {
        ...settingsDraft(fields, settings),
        max_dist: 5,
      }).board,
    ).toEqual({});
  });

  it("puts an emptied live setting back to its default number", () => {
    const draft = { ...settingsDraft(fields, settings), max_dist: "" };
    expect(settingsChanges(fields, settings, draft).live).toEqual({
      max_distance_m: 16,
    });
  });

  it("refuses what it can't send", () => {
    const named = fields.map((f) => ({ ...f, label: f.key }));
    const draft = {
      ...settingsDraft(named, settings),
      absorption: "x",
      max_dist: "",
    };
    const noDefault = { ...settings, defaults: { skip_ms: 5000 } };
    expect(settingsChanges(named, noDefault, draft).errors).toEqual([
      "max_dist has no default to go back to; give it a value",
      "absorption takes a number",
    ]);
  });

  describe("with a live value the node has not saved", () => {
    // Reach set to 3 over MQTT; the page still has 5 saved.
    const drifted = {
      ...settings,
      live: { max_distance_m: 3, absorption: 2.7 },
    };

    it("shows the value in use, and says what is saved", () => {
      expect(settingsDraft(fields, drifted)).toEqual({
        exclude: "",
        max_dist: "3",
        skip_ms: "2000",
        absorption: "",
      });
      expect(settingsDrift(fields, drifted)).toEqual({
        max_dist: { inUse: 3, saved: 5 },
      });
    });

    it("saving keeps it, though the field was not touched", () => {
      const ch = settingsChanges(
        fields,
        drifted,
        settingsDraft(fields, drifted),
      );
      expect(ch).toEqual({
        live: {},
        board: { max_dist: 3 },
        errors: [],
        restarts: false,
      });
    });

    it("sends nothing live for it, and an edit wins over it", () => {
      const draft = { ...settingsDraft(fields, drifted), max_dist: "4" };
      expect(settingsChanges(fields, drifted, draft)).toEqual({
        live: { max_distance_m: 4 },
        board: { max_dist: 4 },
        errors: [],
        restarts: false,
      });
    });

    it("a value in use equal to the saved one, or to the default when none is saved, is no drift", () => {
      expect(
        settingsDrift(fields, {
          ...settings,
          live: { max_distance_m: 5, absorption: 2.7 },
        }),
      ).toEqual({});
      expect(
        settingsChanges(
          fields,
          { ...settings, live: { max_distance_m: 5 } },
          settingsDraft(fields, settings),
        ).board,
      ).toEqual({});
    });
  });

  it("groups fields by section in order", () => {
    expect(bySection(fields).map(([s, fs]) => [s, fs.length])).toEqual([
      ["Filtering", 3],
      ["Calibration", 1],
    ]);
  });
});

describe("finding a room", () => {
  const rooms = [
    { room: "office", name: "Office", present: [{ id: "a" }] },
    { room: "family_room", name: "Family Room", present: [] },
  ];
  it("matches the name or who is in it", () => {
    expect(roomsMatching(rooms, "", nameOf)).toHaveLength(2);
    expect(roomsMatching(rooms, "fam", nameOf).map((r) => r.room)).toEqual([
      "family_room",
    ]);
    expect(roomsMatching(rooms, "alex", nameOf).map((r) => r.room)).toEqual([
      "office",
    ]);
  });
});

describe("times of day", () => {
  it("says days and starts in words", () => {
    expect(dayWords([0, 1, 2, 3, 4])).toBe("Weekdays");
    expect(dayWords([6, 5])).toBe("Weekends");
    expect(dayWords([0, 1, 2, 3, 4, 5, 6])).toBe("Every day");
    expect(dayWords([2, 0])).toBe("Mon, Wed");
    expect(atWords({ at: "clock", time: "06:30" })).toBe("06:30");
    expect(atWords({ at: "sun", event: "sunset", offset_min: -30 })).toBe(
      "30 min before sunset",
    );
    expect(atWords({ at: "sun", event: "sunrise" })).toBe("Sunrise");
    const p = {
      starts: [{ days: [5, 6], at: "clock", time: "08:00" }],
      mode: "core.mode_night",
    };
    expect(periodWords(p, () => "Night Mode")).toBe(
      "Weekends 08:00 · while Night Mode is on",
    );
  });

  it("makes ids from names", () => {
    expect(periodId("Late night!", [])).toBe("late_night");
    expect(periodId("Morning", ["morning"])).toBe("morning_2");
  });

  it("finds what is wrong before sending", () => {
    const ok = [
      { name: "Morning", starts: [{ days: [0], at: "clock", time: "06:30" }] },
    ];
    expect(periodsProblem(ok)).toBe("");
    expect(periodsProblem([{ name: " ", starts: [] }])).toMatch(/name/);
    expect(periodsProblem([{ name: "A", starts: [] }])).toMatch(
      /start, or a mode/,
    );
    expect(
      periodsProblem([
        { name: "A", starts: [{ days: [], at: "clock", time: "06:30" }] },
      ]),
    ).toMatch(/no day/);
    expect(
      periodsProblem([
        { name: "A", starts: [{ days: [1], at: "clock", time: "6:3" }] },
      ]),
    ).toMatch(/time/);
    expect(
      periodsProblem([{ name: "A", mode: "core.mode_night", starts: [] }]),
    ).toBe("");
  });

  it("keeps a room's scenes by period, and sends only what is chosen", () => {
    let s = setupOf({
      setup: { ranks: ["a"], scenes: { a: "bright" }, follow: true },
    });
    expect(cellOf(s, "evening", "a")).toBe("");
    s = withCell(s, "evening", "a", "warm");
    s = withCell(s, "night", null, KEEP);
    s = withCell(s, "day", "a", "");
    expect(cellOf(s, "evening", "a")).toBe("warm");
    expect(cellOf(s, null, "a")).toBe("bright");
    expect(toSend(s).by_period).toEqual({
      evening: { scenes: { a: "warm" } },
      night: { scenes: {}, empty: KEEP },
    });
    expect(toSend(unrank(s, "a")).by_period).toEqual({
      night: { scenes: {}, empty: KEEP },
    });
    expect(anyScene(withCell(setupOf({}), "night", null, KEEP))).toBe(false);
    expect(anyScene(withCell(setupOf({}), "night", null, "x"))).toBe(true);
  });

  it("keeps a rotation beside each scene, and sends it only when chosen", () => {
    let s = setupOf({
      setup: { ranks: ["a"], scenes: { a: "bright" }, follow: true },
    });
    // A setup saved before rotations sends none.
    expect(toSend(s).rotations).toBeUndefined();
    expect(toSend(s).empty_rotation).toBeUndefined();
    s = withCell(s, null, "a", "jazz", "rotation");
    s = withCell(s, null, null, "radio", "rotation");
    s = withCell(s, "evening", "a", "news", "rotation");
    expect(cellOf(s, null, "a", "rotation")).toBe("jazz");
    expect(cellOf(s, null, "a")).toBe("bright", "the scene is its own");
    expect(cellOf(s, "evening", "a", "rotation")).toBe("news");
    expect(cellOf(s, "evening", "a")).toBe("");
    const sent = toSend(s);
    expect(sent.rotations).toEqual({ a: "jazz" });
    expect(sent.empty_rotation).toBe("radio");
    expect(sent.by_period).toEqual({
      evening: { scenes: {}, rotations: { a: "news" } },
    });
    // A rotation alone counts as something chosen.
    expect(
      anyScene(withCell(setupOf({}), null, null, "radio", "rotation")),
    ).toBe(true);
    // Unranked, their rotations go with their scenes.
    const gone = toSend(unrank(s, "a"));
    expect(gone.rotations).toBeUndefined();
    expect(gone.by_period).toEqual({});
    // Read back from the plugin as it was sent.
    expect(toSend(setupOf({ setup: sent }))).toEqual(sent);
  });
});

describe("bug hunt 0.1.14", () => {
  it("refuses an empty or impossible 1 m signal", () => {
    expect(calibrationOk(null)).toBe(false);
    expect(calibrationOk(0)).toBe(false);
    expect(calibrationOk(-101)).toBe(false);
    expect(calibrationOk(-59)).toBe(true);
  });

  it("runs a room's choice on save only when it newly follows or its choices changed", () => {
    const was = setupOf({ setup: { ranks: ["a", "b"], follow: true, scenes: { a: "s1" } } });
    const reranked = { ...setupOf({ setup: { ranks: ["b", "a"], follow: true, scenes: { a: "s1" } } }) };
    expect(appliesNow(was, reranked)).toBe(false);
    const rescened = setupOf({ setup: { ranks: ["a", "b"], follow: true, scenes: { a: "s2" } } });
    expect(appliesNow(was, rescened)).toBe(true);
    const off = setupOf({ setup: { ranks: ["a"], follow: false } });
    expect(appliesNow(off, { ...off, follow: true })).toBe(true);
    expect(appliesNow(was, { ...was, follow: false })).toBe(false);
  });

  it("checks node settings against their range and whole numbers", () => {
    const fields = [
      { key: "skip_ms", label: "Report every", kind: "int", min: 0, max: 60000, unit: "ms" },
    ];
    const settings = { values: { skip_ms: 2000 }, defaults: { skip_ms: 5000 } };
    expect(settingsChanges(fields, settings, { skip_ms: 90000 }).errors).toEqual([
      "Report every takes 0 to 60000 ms",
    ]);
    expect(settingsChanges(fields, settings, { skip_ms: 1.5 }).errors).toEqual([
      "Report every takes a whole number",
    ]);
  });

  it("says when two times of day start at the same time", () => {
    const at = (time) => ({ days: ["mon"], at: "clock", time });
    expect(
      periodsProblem([
        { name: "Morning", starts: [at("07:00")] },
        { name: "Early", starts: [at("07:00")] },
      ]),
    ).toMatch(/both start at 07:00/);
    expect(
      periodsProblem([{ name: "Dusk", starts: [{ days: ["mon"], at: "sun", event: "sunset", offset_min: 2.5 }] }]),
    ).toMatch(/whole minutes/);
  });
});

describe("the day's plan", () => {
  const sun = { rise: "07:27", set: "16:52" };
  const ALL = [0, 1, 2, 3, 4, 5, 6];
  const P = [
    {
      id: "morning",
      name: "Morning",
      starts: [
        { days: [0, 1, 2, 3, 4], at: "clock", time: "06:30" },
        { days: [5, 6], at: "clock", time: "08:00" },
      ],
    },
    { id: "day", name: "Day", starts: [{ days: ALL, at: "clock", time: "09:00" }] },
    {
      id: "evening",
      name: "Evening",
      starts: [{ days: ALL, at: "sun", event: "sunset", offset_min: -30 }],
    },
    { id: "night", name: "Night", starts: [{ days: ALL, at: "clock", time: "21:00" }] },
    { id: "away", name: "Away", starts: [], mode: "away" },
  ];
  it("a start by the sun", () => {
    expect(startMinute(P[2].starts[0], sun)).toBe(16 * 60 + 22);
    expect(startMinute(P[2].starts[0], null)).toBe(null);
  });
  it("a weekday carries the night over from midnight", () => {
    expect(dayPlan(P, 0, sun)).toEqual([
      { id: "night", from: 0, to: 390 },
      { id: "morning", from: 390, to: 540 },
      { id: "day", from: 540, to: 982 },
      { id: "evening", from: 982, to: 1260 },
      { id: "night", from: 1260, to: 1440 },
    ]);
  });
  it("a weekend morning starts later", () => {
    expect(dayPlan(P, 5, sun)[1]).toEqual({ id: "morning", from: 480, to: 540 });
  });
  it("a start on one day only lasts across the week", () => {
    const once = [
      { id: "a", name: "A", starts: [{ days: [2], at: "clock", time: "10:00" }] },
      { id: "b", name: "B", starts: [{ days: [4], at: "clock", time: "10:00" }] },
    ];
    expect(dayPlan(once, 3, sun)).toEqual([{ id: "a", from: 0, to: 1440 }]);
    expect(dayPlan(once, 4, sun)).toEqual([
      { id: "a", from: 0, to: 600 },
      { id: "b", from: 600, to: 1440 },
    ]);
  });
  it("sun starts wait for the sun", () => {
    expect(dayPlan(P, 0, null).map((s) => s.id)).toEqual(["night", "morning", "day", "night"]);
  });
  it("nothing on the clock is nothing", () => {
    expect(dayPlan([P[4]], 0, sun)).toEqual([]);
  });
  it("colours by name, then by place", () => {
    expect(periodColor("Morning")).toBe("#f2b25c");
    expect(periodColor("Bedtime")).toBe("#9a94e8");
    expect(periodColor("Weekday nights")).toBe("#86a2ec");
    expect(periodColor("Movie", 0)).not.toBe(periodColor("Movie", 1));
  });
});

describe("avatars and bars", () => {
  it("initials", () => {
    expect(initials("John iPhone")).toBe("J");
    expect(initials("Mary Jane")).toBe("MJ");
    expect(initials("erin")).toBe("E");
    expect(initials("iPhone")).toBe("I");
    expect(initials("Alex’s phone")).toBe("A");
    expect(initials("")).toBe("?");
  });
  it("a person's colour stays theirs", () => {
    expect(personColor("irk:abc")).toBe(personColor("irk:abc"));
    expect(personColor("irk:abc")).toMatch(/^#/);
  });
  it("nearness", () => {
    expect(nearness(0)).toBe(1);
    expect(nearness(3)).toBe(0.5);
    expect(nearness(9)).toBe(0);
    expect(nearness(null)).toBe(0);
  });
});

describe("a node's unconfirmed settings", () => {
  it("names them by key, as the plugin gives them", async () => {
    const { unconfirmedKeys } = await import("./espresense.js");
    expect(unconfirmedKeys({ unconfirmed: [{ key: "max_distance_m", sent: 2.5, secs_ago: 95 }] })).toEqual(["max_distance_m"]);
    expect(unconfirmedKeys({ unconfirmed: [] })).toEqual([]);
    expect(unconfirmedKeys({})).toEqual([]);
  });
});
