// What hc-espresense's screens work out, apart from drawing it.

/** The app's look in a shadow root. */
export function adopt(el, host) {
  const root = el?.shadowRoot;
  if (!root || !host) return;
  const sheet = host.theme.sheet;
  if (!root.adoptedStyleSheets.includes(sheet))
    root.adoptedStyleSheets = [sheet, ...root.adoptedStyleSheets];
}

/** What went wrong with an answer, or ''. */
export function failed(r) {
  if (!r) return "No answer";
  if (!r.ok) return r.error || "It failed";
  if (r.data?.status === "error") return r.data.error ?? "It failed";
  return "";
}

/** "a", "a and b", "a, b and c". */
export function listWords(xs) {
  if (xs.length <= 1) return xs.join("");
  return `${xs.slice(0, -1).join(", ")} and ${xs[xs.length - 1]}`;
}

/** "just now", "40 s ago", "5 min ago", "3 h ago", "2 days ago". */
export function ago(iso, now = Date.now()) {
  if (!iso) return "never";
  const s = Math.max(0, Math.round((now - Date.parse(iso)) / 1000));
  if (s < 5) return "just now";
  if (s < 60) return `${s} s ago`;
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  const d = Math.round(s / 86400);
  return `${d} day${d === 1 ? "" : "s"} ago`;
}

/** "3 h 20 min", "2 days 4 h". */
export function uptime(s) {
  if (typeof s !== "number" || !Number.isFinite(s)) return "";
  const d = Math.floor(s / 86400);
  const h = Math.floor((s % 86400) / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (d) return `${d} day${d === 1 ? "" : "s"} ${h} h`;
  if (h) return `${h} h ${m} min`;
  if (!m) return `${Math.max(0, Math.floor(s))} s`;
  return `${m} min`;
}

/** A distance in the person's measures. */
export function distance(m) {
  // Always metres, whatever the home's units: the nodes' reach and
  // calibration are set in metres, so the page reads the same way.
  if (typeof m !== "number") return "";
  return `${m.toFixed(1)} m`;
}

/** A room's setup as the plugin keeps it, filled in. */
export function setupOf(room) {
  const s = room?.setup ?? {};
  return {
    ranks: [...(s.ranks ?? [])],
    overrides: [...(s.overrides ?? [])],
    scenes: { ...(s.scenes ?? {}) },
    empty_scene: s.empty_scene ?? null,
    rotations: { ...(s.rotations ?? {}) },
    empty_rotation: s.empty_rotation ?? null,
    follow: !!s.follow,
    by_period: Object.fromEntries(
      Object.entries(s.by_period ?? {}).map(([p, v]) => [
        p,
        {
          scenes: { ...(v.scenes ?? {}) },
          empty: v.empty ?? null,
          rotations: { ...(v.rotations ?? {}) },
          empty_rotation: v.empty_rotation ?? null,
        },
      ]),
    ),
    on_change: s.on_change ?? "unless_changed",
  };
}

/** `ranks` with `id` moved by `by` (−1 up, +1 down). */
export function move(ranks, id, by) {
  const i = ranks.indexOf(id);
  const j = i + by;
  if (i < 0 || j < 0 || j >= ranks.length) return ranks;
  const out = [...ranks];
  [out[i], out[j]] = [out[j], out[i]];
  return out;
}

/** The setup with `id` taken out of the ranking (and its override and scene). */
export function unrank(setup, id) {
  const without = (m) => {
    const out = { ...(m ?? {}) };
    delete out[id];
    return out;
  };
  const by_period = Object.fromEntries(
    Object.entries(setup.by_period ?? {}).map(([p, v]) => {
      const next = { ...v, scenes: without(v.scenes) };
      if (v.rotations) next.rotations = without(v.rotations);
      return [p, next];
    }),
  );
  const out = {
    ...setup,
    ranks: setup.ranks.filter((r) => r !== id),
    overrides: setup.overrides.filter((r) => r !== id),
    scenes: without(setup.scenes),
    by_period,
  };
  if (setup.rotations) out.rotations = without(setup.rotations);
  return out;
}

/** The setup to send: scenes that are blank are left out. */
export function toSend(setup) {
  const chosen = (m) =>
    Object.fromEntries(
      Object.entries(m ?? {}).filter(
        ([id, v]) => v && setup.ranks.includes(id),
      ),
    );
  const scenes = chosen(setup.scenes);
  const out = {
    ranks: setup.ranks,
    overrides: setup.overrides.filter((o) => setup.ranks.includes(o)),
    scenes,
    empty_scene: setup.empty_scene || null,
    follow: setup.follow,
    by_period: Object.fromEntries(
      Object.entries(setup.by_period ?? {})
        .map(([p, v]) => {
          const out = { scenes: chosen(v.scenes) };
          if (v.empty) out.empty = v.empty;
          const rotations = chosen(v.rotations);
          if (Object.keys(rotations).length) out.rotations = rotations;
          if (v.empty_rotation) out.empty_rotation = v.empty_rotation;
          return [p, out];
        })
        .filter(
          ([, v]) =>
            Object.keys(v.scenes).length ||
            v.empty ||
            v.rotations ||
            v.empty_rotation,
        ),
    ),
    on_change: setup.on_change ?? "unless_changed",
  };
  const rotations = chosen(setup.rotations);
  if (Object.keys(rotations).length) out.rotations = rotations;
  if (setup.empty_rotation) out.empty_rotation = setup.empty_rotation;
  return out;
}

/** A room scene that leaves things as they are. */
export const KEEP = "keep";

/** Where each kind of choice lives: by person, and for empty. */
const KINDS = {
  scene: {
    any: "scenes",
    anyEmpty: "empty_scene",
    by: "scenes",
    byEmpty: "empty",
  },
  rotation: {
    any: "rotations",
    anyEmpty: "empty_rotation",
    by: "rotations",
    byEmpty: "empty_rotation",
  },
};

/**
 * A room's choice for `who` (a person's id, or `null` for empty) in
 * `period` (`null`: any time): its scene, or with `kind` "rotation" its
 * rotation. In a period, `''` means as at any time.
 */
export function cellOf(setup, period, who, kind = "scene") {
  const k = KINDS[kind];
  if (!period) return (who ? setup[k.any]?.[who] : setup[k.anyEmpty]) ?? "";
  const p = setup.by_period?.[period];
  return (who ? p?.[k.by]?.[who] : p?.[k.byEmpty]) ?? "";
}

/** The setup with that choice made. */
export function withCell(setup, period, who, value, kind = "scene") {
  const k = KINDS[kind];
  if (!period) {
    if (who)
      return { ...setup, [k.any]: { ...(setup[k.any] ?? {}), [who]: value } };
    return { ...setup, [k.anyEmpty]: value || null };
  }
  const p = setup.by_period?.[period] ?? {
    scenes: {},
    empty: null,
    rotations: {},
    empty_rotation: null,
  };
  const next = who
    ? { ...p, [k.by]: { ...(p[k.by] ?? {}), [who]: value } }
    : { ...p, [k.byEmpty]: value || null };
  return {
    ...setup,
    by_period: { ...(setup.by_period ?? {}), [period]: next },
  };
}

/**
 * Whether any scene (or any rotation) is chosen in the room, at any time or
 * in a period.
 */
export function anyScene(setup) {
  const real = (v) => !!v && v !== KEEP;
  if (
    real(setup.empty_scene) ||
    real(setup.empty_rotation) ||
    Object.values(setup.scenes ?? {}).some(real) ||
    Object.values(setup.rotations ?? {}).some(real)
  )
    return true;
  return Object.values(setup.by_period ?? {}).some(
    (p) =>
      real(p.empty) ||
      real(p.empty_rotation) ||
      Object.values(p.scenes ?? {}).some(real) ||
      Object.values(p.rotations ?? {}).some(real),
  );
}

export const DAYS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/** Days of the week (0 Monday … 6 Sunday) in words. */
export function dayWords(days) {
  const d = [...new Set(days)].sort((a, b) => a - b);
  const key = d.join();
  if (key === "0,1,2,3,4,5,6") return "Every day";
  if (key === "0,1,2,3,4") return "Weekdays";
  if (key === "5,6") return "Weekends";
  return d.map((i) => DAYS[i]).join(", ");
}

/** A start's time in words: `06:30`, `Sunset`, `30 min before sunset`. */
export function atWords(start, timeText = (t) => t) {
  if (start.at === "clock") return timeText(start.time);
  const event = start.event === "sunrise" ? "sunrise" : "sunset";
  const m = start.offset_min ?? 0;
  if (!m) return event[0].toUpperCase() + event.slice(1);
  return `${Math.abs(m)} min ${m < 0 ? "before" : "after"} ${event}`;
}

/** When a period is, in words; `timeText` shows a time in the person's clock. */
export function periodWords(
  period,
  modeName = (id) => id,
  timeText = (t) => t,
) {
  const parts = (period.starts ?? []).map(
    (s) => `${dayWords(s.days)} ${atWords(s, timeText)}`,
  );
  if (period.mode) parts.push(`while ${modeName(period.mode)} is on`);
  return parts.join(" · ");
}

/** Minutes after midnight a start falls at, given today's `sun` ({rise, set}
 *  as `HH:MM`); null for a sun start while the sun isn't known. */
export function startMinute(start, sun) {
  const hm = (t) => {
    const m = /^(\d{1,2}):(\d{2})$/.exec(t ?? "");
    return m ? Number(m[1]) * 60 + Number(m[2]) : null;
  };
  if (start.at === "clock") return hm(start.time);
  const base = hm(start.event === "sunrise" ? sun?.rise : sun?.set);
  if (base == null) return null;
  const m = base + Math.round(Number(start.offset_min) || 0);
  return Math.min(1439, Math.max(0, m));
}

/** One day's times of day by the clock, as segments of minutes
 *  `[{ id, from, to }]` covering 0 to 1440. Each lasts until the next start,
 *  across midnight and the week; at the same minute the first listed wins.
 *  `weekday` is 0 Monday to 6 Sunday. Times that only follow a mode aren't on
 *  the clock, so they aren't shown. Other days' sun starts use today's sun. */
export function dayPlan(periods, weekday, sun) {
  const events = [];
  periods.forEach((p, order) => {
    for (const st of p.starts ?? []) {
      const m = startMinute(st, sun);
      if (m == null) continue;
      for (let back = 7; back >= 0; back--) {
        const day = (weekday - back + 7) % 7;
        if ((st.days ?? []).includes(day))
          events.push({ id: p.id, at: m - back * 1440, order });
      }
    }
  });
  events.sort((a, b) => a.at - b.at || a.order - b.order);
  const starts = events.filter((e, i) => i === 0 || events[i - 1].at !== e.at);
  const before = starts.filter((e) => e.at <= 0).at(-1);
  const today = starts.filter((e) => e.at > 0);
  const out = [];
  const push = (id, from) => {
    if (out.length && out.at(-1).id === id) return;
    if (out.length) out.at(-1).to = from;
    out.push({ id, from, to: 1440 });
  };
  if (before) push(before.id, 0);
  else if (today.length) push(null, 0);
  for (const e of today) push(e.id, e.at);
  return out;
}

const HUES = [
  [/morn|dawn|wake|sunrise/i, "#f2b25c"],
  [/after/i, "#d9a24a"],
  [/even|dusk|sunset|dinner/i, "#e07a5f"],
  [/bed|sleep|late/i, "#9a94e8"],
  [/night|dark/i, "#86a2ec"],
  [/day|noon|work/i, "#e6cf62"],
];
const MORE = ["#5fb3a1", "#c77dba", "#8fbf5a", "#5aa9d6", "#d68a5a"];

/** A colour for a time of day: by its name when it says (morning, evening,
 *  night), else by its place in the list. */
export function periodColor(name, i = 0) {
  for (const [re, c] of HUES) if (re.test(name ?? "")) return c;
  return MORE[i % MORE.length];
}

/** Minutes after midnight as `HH:MM`. */
export function minuteTime(m) {
  const h = Math.floor(m / 60) % 24;
  return `${String(h).padStart(2, "0")}:${String(m % 60).padStart(2, "0")}`;
}

/** A period id from its name, not one of `taken`. */
export function periodId(name, taken) {
  const base = (
    name
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "_")
      .replace(/^_+|_+$/g, "") || "period"
  ).slice(0, 24);
  let id = base;
  for (let n = 2; taken.includes(id); n++) id = `${base}_${n}`;
  return id;
}

const EVERY = [0, 1, 2, 3, 4, 5, 6];

/** A week to start from: morning (later at weekends), day, evening, night. */
export const STARTER_PERIODS = [
  {
    id: "morning",
    name: "Morning",
    starts: [
      { days: [0, 1, 2, 3, 4], at: "clock", time: "06:30" },
      { days: [5, 6], at: "clock", time: "08:00" },
    ],
  },
  {
    id: "day",
    name: "Day",
    starts: [{ days: EVERY, at: "clock", time: "09:00" }],
  },
  {
    id: "evening",
    name: "Evening",
    starts: [{ days: EVERY, at: "sun", event: "sunset", offset_min: -30 }],
  },
  {
    id: "night",
    name: "Night",
    starts: [{ days: EVERY, at: "clock", time: "22:30" }],
  },
];

/** What's wrong with periods being edited, if anything, before sending. */
export function periodsProblem(periods) {
  for (const p of periods) {
    const name = p.name.trim();
    if (!name) return "Every time of day needs a name.";
    if (!p.starts.length && !p.mode)
      return `${name} needs a start, or a mode it follows.`;
    for (const s of p.starts) {
      if (!s.days.length) return `${name} has a start on no day.`;
      if (s.at === "clock" && !/^([01]\d|2[0-3]):[0-5]\d$/.test(s.time ?? ""))
        return `${name} needs a time for each start.`;
      if (s.at === "sun" && !(Math.abs(Number(s.offset_min ?? 0)) <= 240))
        return `${name}’s start is more than 4 hours from the sun.`;
      if (s.at === "sun" && !Number.isInteger(Number(s.offset_min ?? 0)))
        return `${name}’s start takes whole minutes from the sun.`;
    }
  }
  // Two starting at the same clock time on a day: the first listed always
  // wins, so the other never applies.
  const seen = new Map();
  for (const p of periods)
    for (const s of p.starts)
      if (s.at === "clock")
        for (const d of s.days) {
          const k = `${d} ${s.time}`;
          const other = seen.get(k);
          if (other && other !== p.name.trim())
            return `${other} and ${p.name.trim()} both start at ${s.time} on the same day; move one.`;
          seen.set(k, p.name.trim());
        }
  return "";
}

/** A 1 m signal that can be saved: a whole or decimal dBm from -100 to -10. */
export function calibrationOk(v) {
  return typeof v === "number" && Number.isFinite(v) && v >= -100 && v <= -10;
}

/**
 * Whether saving a room should run its choice now: it was just set to
 * follow its people, or what it chooses changed while it follows. Changing
 * only who ranks first doesn't (a change of holder runs it anyway).
 */
export function appliesNow(before, after) {
  if (!after.follow) return false;
  if (!before?.follow) return true;
  const choices = (s) => {
    const t = toSend(s);
    return JSON.stringify([
      t.scenes,
      t.empty_scene,
      t.rotations ?? {},
      t.empty_rotation ?? null,
      t.by_period,
    ]);
  };
  return choices(before) !== choices(after);
}

/**
 * The rules a room follows, in words, for under its editor: who gets the
 * room when two are in it.
 */
export function rulesWords(setup, nameOf) {
  if (!setup.ranks.length)
    return "Whoever comes in first has the room, and the next to come in when they leave.";
  const first = nameOf(setup.ranks[0]);
  const over = setup.overrides
    .filter((o) => setup.ranks.includes(o))
    .map(nameOf);
  let s = `${first} has the room when they are in it first, and takes it back when the others leave.`;
  if (over.length)
    s += ` ${listWords(over)} take${over.length === 1 ? "s" : ""} it from anyone ranked lower on coming in.`;
  else s += " Coming in later, they wait their turn.";
  return s;
}

/** Scenes by id, and in name order for a menu. */
export function sceneList(scenes) {
  return [...(scenes ?? [])]
    .filter((s) => s && s.id)
    .map((s) => ({ id: String(s.id), name: s.name || String(s.id) }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

/** Who is where, one line: "Alex in Office · Sam away". */
export function whereLine(people, roomName) {
  return people
    .map(
      (p) =>
        `${p.name} ${p.room ? `in ${roomName(p.room)}` : p.home ? "home" : "away"}`,
    )
    .join(" · ");
}

/** A login's user from a room name: `espresense-office`. */
export function loginUser(room) {
  const slug = String(room ?? "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-|-$/g, "");
  return slug ? `espresense-${slug}` : "";
}

/**
 * What's odd about a 1 m signal, in words, or null. A phone 1 m from a node
 * is usually about -55 to -70 dBm. Louder means it was held closer: every
 * distance then reads too long, and a node doesn't report a device past
 * its reach, so the person drops out of rooms. Quieter, the reverse.
 */
export function calibrationNote(rssi) {
  if (typeof rssi !== "number" || !Number.isFinite(rssi)) return null;
  if (rssi > -50)
    return `${rssi} dBm is louder than a phone 1 m from a node usually is (about -55 to -70). If it was held closer, its distances read too long and nodes stop reporting it past their reach.`;
  if (rssi < -80)
    return `${rssi} dBm is quieter than a phone 1 m from a node usually is (about -55 to -70). If it was further away or covered, its distances read too short.`;
  return null;
}

/**
 * Every node, with what it hears of a person now, strongest first; nodes
 * that don't hear them last. `{ room, name, online, rssi, distance, at }`.
 */
export function signalsFor(person, nodes) {
  const sig = person?.signal ?? {};
  const dist = person?.distances ?? {};
  return (nodes ?? [])
    .map((n) => {
      const s = sig[n.room];
      const heard = s && typeof s.rssi === "number";
      return {
        room: n.room,
        name: n.name ?? n.room,
        online: n.online,
        rssi: heard ? Math.round(s.rssi) : null,
        distance: dist[n.room] ?? null,
        at: heard ? s.at : null,
      };
    })
    .sort((a, b) => (b.rssi ?? -999) - (a.rssi ?? -999));
}

export function calibrationFrom(person, room) {
  if (room) {
    const s = person?.signal?.[room];
    return s && typeof s.rssi === "number"
      ? { room, rssi: Math.round(s.rssi) }
      : null;
  }
  // The node it is held beside: the strongest signal among those heard in
  // the last 15 s. The newest alone may be a far node's, much weaker.
  const heard = Object.entries(person?.signal ?? {}).filter(
    ([, s]) => typeof s.rssi === "number",
  );
  if (!heard.length) return null;
  const newest = Math.max(...heard.map(([, s]) => Date.parse(s.at) || 0));
  const recent = heard.filter(
    ([, s]) => newest - (Date.parse(s.at) || 0) <= 15_000,
  );
  const [near, s] = recent.sort((a, b) => b[1].rssi - a[1].rssi)[0];
  return { room: near, rssi: Math.round(s.rssi) };
}

/**
 * A node asked to restart or update, as the page saw it go: `pending` is
 * `{ kind, at, uptime, offline }` from when the button was pressed. Returns
 * `{ text, tone, done }`: done once the node is back (it went offline, or
 * its uptime started again), or after two minutes without that.
 */
export function nodeAfter(pending, node, now = Date.now()) {
  const doing = pending.kind === "update" ? "Updating" : "Restarting";
  if (node?.online === false)
    return {
      text: `Offline, ${doing.toLowerCase()}`,
      tone: "warn",
      done: false,
    };
  const restarted =
    node?.online === true &&
    (pending.offline ||
      (node.uptime_s != null &&
        pending.uptime != null &&
        node.uptime_s < pending.uptime));
  if (restarted)
    return {
      text:
        pending.kind === "update"
          ? "Back up after the update"
          : "Back up after the restart",
      tone: "good",
      done: true,
    };
  if (now - pending.at > 120_000)
    return {
      text: `No sign it ${pending.kind === "update" ? "updated" : "restarted"} in 2 minutes`,
      tone: "bad",
      done: true,
    };
  return { text: `${doing}…`, tone: "warn", done: false };
}

/** The value a node runs now for a live field, as it reports it over MQTT, or null. */
function inUse(f, settings) {
  const v = f.live ? settings?.live?.[f.live] : null;
  return typeof v === "number" && Number.isFinite(v) ? v : null;
}

/** The value a node has saved for a field: its own, else its default, else null. */
function saved(f, settings) {
  const v = settings?.values?.[f.key];
  if (v != null) return v;
  return settings?.defaults?.[f.key] ?? null;
}

/**
 * Live fields whose value in use differs from the one the node has saved:
 * set over MQTT, which the node doesn't save, so it goes back on a restart.
 * `{ key: { inUse, saved } }`, `saved` null when there is none.
 */
export function settingsDrift(fields, settings) {
  const out = {};
  for (const f of fields) {
    const now = inUse(f, settings);
    if (now == null) continue;
    const kept = saved(f, settings);
    if (kept == null || Number(kept) !== now)
      out[f.key] = { inUse: now, saved: kept == null ? null : Number(kept) };
  }
  return out;
}

/**
 * A node's settings as the form shows them: each key's text, empty for the
 * default. A live field shows the value in use, which is what the node does
 * now even when its page has another saved.
 */
export function settingsDraft(fields, settings) {
  const values = settings?.values ?? {};
  const drift = settingsDrift(fields, settings);
  return Object.fromEntries(
    fields.map((f) => [
      f.key,
      drift[f.key]
        ? String(drift[f.key].inUse)
        : values[f.key] == null
          ? ""
          : String(values[f.key]),
    ]),
  );
}

/**
 * What changed in a node's settings form, by how it is sent: `live` (MQTT,
 * by attribute, at once, until the node restarts) and `board` (the node's
 * own page, kept, and the node restarts to take it). `board` also holds each
 * live value in use that the page hasn't saved, so saving keeps it.
 * `restarts` when a setting only the page holds changed: then it can only be
 * saved. An emptied live field goes back to its default, as a number, since
 * MQTT has no "default". `errors` names fields that can't be sent; nothing
 * is, while there are any.
 */
export function settingsChanges(fields, settings, draft) {
  const before = settingsDraft(fields, settings);
  const defaults = settings?.defaults ?? {};
  const live = {};
  const board = {};
  const errors = [];
  for (const f of fields) {
    const was = before[f.key].trim();
    // A number field gives a number, or null when emptied.
    const is = draft[f.key] == null ? "" : String(draft[f.key]).trim();
    if (
      f.kind === "words"
        ? was.split(/\s+/).join(" ") === is.split(/\s+/).join(" ")
        : was === is
    )
      continue;
    let value = null;
    if (is !== "") {
      value = f.kind === "words" ? is : Number(is);
      if (typeof value === "number") {
        if (!Number.isFinite(value)) {
          errors.push(`${f.label} takes a number`);
          continue;
        }
        if (f.kind === "int" && !Number.isInteger(value)) {
          errors.push(`${f.label} takes a whole number`);
          continue;
        }
        if (
          (f.min != null && value < f.min) ||
          (f.max != null && value > f.max)
        ) {
          errors.push(
            `${f.label} takes ${f.min ?? "any"} to ${f.max ?? "any"}${f.unit ? ` ${f.unit}` : ""}`,
          );
          continue;
        }
      }
    }
    board[f.key] = value;
    if (f.live) {
      const back = value ?? Number(defaults[f.key]);
      if (
        value == null &&
        (defaults[f.key] == null || !Number.isFinite(back))
      ) {
        errors.push(`${f.label} has no default to go back to; give it a value`);
        continue;
      }
      live[f.live] = back;
    }
  }
  const restarts = Object.keys(board).some(
    (k) => !fields.find((f) => f.key === k)?.live,
  );
  for (const [k, d] of Object.entries(settingsDrift(fields, settings)))
    if (!(k in board)) board[k] = d.inUse;
  return { live, board, errors, restarts };
}

/** Fields grouped by section, in their order: `[[section, fields]]`. */
export function bySection(fields) {
  const out = [];
  for (const f of fields) {
    const last = out[out.length - 1];
    if (last && last[0] === f.section) last[1].push(f);
    else out.push([f.section, [f]]);
  }
  return out;
}

/** The rooms matching a filter on the room's name or the people in it. */
export function roomsMatching(rooms, filter, nameOf) {
  const q = filter.trim().toLowerCase();
  if (!q) return rooms;
  return rooms.filter(
    (r) =>
      r.name.toLowerCase().includes(q) ||
      r.room.includes(q) ||
      r.present.some((p) => nameOf(p.id).toLowerCase().includes(q)),
  );
}

const DEVICE_WORDS = /^(i?phone|ipad|watch|pixel|galaxy|tag|airtag|tile|tablet|band|android)$/i;

/** A name's initials for an avatar: "John iPhone" → "JI", "erin" → "ER". */
export function initials(name) {
  const words = String(name ?? "")
    .trim()
    .split(/[\s_-]+/)
    .filter(Boolean);
  // A device word says nothing of whose it is: "John iPhone" is J.
  const own = words.filter((w) => !DEVICE_WORDS.test(w));
  if (own.length && own.length < words.length) words.splice(0, words.length, ...own);
  if (!words.length) return "?";
  if (words.length === 1) return words[0][0].toUpperCase();
  return (words[0][0] + words[1][0]).toUpperCase();
}

const PEOPLE = ["#5aa9e6", "#f28f6b", "#8bd17c", "#c38ce0", "#f2c14e", "#5fc9b8", "#e57fa8", "#9aa5ff"];

/** A colour of a person's own, the same on every visit: from their id. */
export function personColor(id) {
  let h = 0;
  for (const c of String(id ?? "")) h = (h * 31 + c.codePointAt(0)) >>> 0;
  return PEOPLE[h % PEOPLE.length];
}

/** How near, 0 to 1, for a bar: 1 at the node, 0 at `far` metres or more. */
export function nearness(m, far = 6) {
  if (m == null || !Number.isFinite(Number(m))) return 0;
  return Math.max(0, Math.min(1, 1 - Number(m) / far));
}

/**
 * The settings a node was sent and hasn't confirmed, by name. The plugin
 * gives `{ key, sent, secs_ago }` for each.
 */
export function unconfirmedKeys(node) {
  return (node?.unconfirmed ?? [])
    .map((u) => (typeof u === "string" ? u : u?.key))
    .filter(Boolean);
}
