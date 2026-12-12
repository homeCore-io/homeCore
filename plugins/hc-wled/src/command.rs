//! A homeCore command, in homeCore's words, as the body WLED's JSON API takes
//! (`POST /json/state`).
//!
//! Every word here is one a client or a rule can send to a WLED device:
//!
//! Shared ideas use the shared names and units (`hc_types::device_vocabulary`),
//! converted here to WLED's scales.
//!
//! **The controller:** `on` (true, false or `"toggle"`), `brightness_pct`
//! (0–100; above 0 is never off), `transition_ms` (the fade for this change;
//! WLED's `tt`, in tenths of a second), `preset_id`, `playlist_id` (a playlist
//! is a preset), `main_segment`,
//! `nightlight` (`{on, duration_min, mode, target_pct}`), `sync_send`,
//! `sync_receive`, `sync_send_groups`, `sync_receive_groups` (bitmasks),
//! `live_override` (0 off, 1 until the stream ends, 2 until restart),
//! `stop_live` (leave live data now), `next_in_playlist`,
//! `audio` (the AudioReactive usermod on or off). Restarting is the declared
//! `restart` action, handled by the bridge.
//!
//! **Presets:** `save_preset` (a slot) with `preset_name`,
//! `preset_quick_label`, `include_brightness`, `include_segments`,
//! `selected_only`; `delete_preset` (a slot).
//!
//! **A segment's look**, sent at the top level for `segment` (an id,
//! `"all"`, `"selected"`; segment 0 when left out, as it always was) or as
//! `segments: [{id, …}]` for several at once: `segment_on`,
//! `segment_brightness_pct`, `color_rgb` (the primary colour), `color2`
//! (background), `color3` or `colors` (each `{r,g,b}` — also taken as
//! `{r,g,b,w}`, `[r,g,b]`, `[r,g,b,w]` or `"#rrggbb"`), `color_temp` (kelvin,
//! 1900–10091), `effect_id`, `effect_speed`, `effect_intensity`,
//! `custom1`–`custom3`, `option1`–`option3`, `palette_id`, `start`, `stop`,
//! `grouping`, `spacing`,
//! `offset`, `reverse`, `mirror`, `freeze`, `selected`, `name`, `blend_mode`,
//! `sound_sim`, `mapping_1d2d`.
//!
//! **Segments themselves:** `add_segment` (`{start, stop, name}`),
//! `delete_segment` (an id).
//!
//! **Anything else WLED takes:** `raw` — an object merged into the body as
//! it is, for what this list doesn't name yet.
//!
//! Some words need to know the strip as it is (how many segments, which are
//! selected, the next free id); [`build`] is given it, and asks for it with
//! [`needs_state`].

use serde_json::{json, Map, Value};

use crate::state::{byte_of_pct, cct_of_kelvin, tenths_of_ms};

/// What the strip is now, for the words that depend on it.
#[derive(Debug, Clone, Default)]
pub struct Strip {
    /// The ids of the segments that exist, in order.
    pub segment_ids: Vec<u64>,
    /// The ids of those selected.
    pub selected: Vec<u64>,
}

impl Strip {
    pub fn from_state(state: &Value) -> Self {
        let segs = state
            .get("seg")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let live: Vec<&Value> = segs
            .iter()
            .filter(|s| s.get("stop").and_then(Value::as_u64) != Some(0))
            .collect();
        Self {
            segment_ids: live
                .iter()
                .filter_map(|s| s.get("id").and_then(Value::as_u64))
                .collect(),
            selected: live
                .iter()
                .filter(|s| s.get("sel").and_then(Value::as_bool).unwrap_or(false))
                .filter_map(|s| s.get("id").and_then(Value::as_u64))
                .collect(),
        }
    }
}

/// Whether [`build`] needs the strip as it is to translate `cmd`.
pub fn needs_state(cmd: &Value) -> bool {
    matches!(
        cmd.get("segment").and_then(Value::as_str),
        Some("all") | Some("selected")
    ) || cmd.get("add_segment").is_some()
}

/// The keys of a segment's look, homeCore's name → WLED's, with how each
/// value is taken.
const SEGMENT_KEYS: &[(&str, &str, Kind)] = &[
    ("segment_on", "on", Kind::Bool),
    ("segment_brightness_pct", "bri", Kind::Pct),
    ("color_temp", "cct", Kind::Kelvin),
    ("effect_id", "fx", Kind::Uint),
    ("effect_speed", "sx", Kind::Byte),
    ("effect_intensity", "ix", Kind::Byte),
    ("custom1", "c1", Kind::Byte),
    ("custom2", "c2", Kind::Byte),
    ("custom3", "c3", Kind::Uint),
    ("option1", "o1", Kind::Bool),
    ("option2", "o2", Kind::Bool),
    ("option3", "o3", Kind::Bool),
    ("palette_id", "pal", Kind::Uint),
    ("start", "start", Kind::Uint),
    ("stop", "stop", Kind::Uint),
    ("grouping", "grp", Kind::Uint),
    ("spacing", "spc", Kind::Uint),
    ("offset", "of", Kind::Uint),
    ("reverse", "rev", Kind::Bool),
    ("mirror", "mi", Kind::Bool),
    ("freeze", "frz", Kind::Bool),
    ("selected", "sel", Kind::Bool),
    ("name", "n", Kind::Text),
    ("blend_mode", "bm", Kind::Uint),
    ("sound_sim", "si", Kind::Uint),
    ("mapping_1d2d", "m12", Kind::Uint),
];

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    Byte,
    Pct,
    Kelvin,
    Uint,
    Text,
}

fn take(kind: Kind, v: &Value) -> Option<Value> {
    match kind {
        // WLED's effect defaults say an option as 0 or 1.
        Kind::Bool => v
            .as_bool()
            .or_else(|| match v.as_u64() {
                Some(0) => Some(false),
                Some(1) => Some(true),
                _ => None,
            })
            .map(Value::Bool),
        Kind::Byte => number(v).map(|n| json!(n.clamp(0.0, 255.0).round() as u64)),
        Kind::Pct => number(v).map(|p| json!(byte_of_pct(p))),
        Kind::Kelvin => number(v).map(|k| json!(cct_of_kelvin(k))),
        Kind::Uint => number(v).filter(|n| *n >= 0.0).map(|n| json!(n as u64)),
        Kind::Text => v.as_str().map(|s| json!(s)),
    }
}

/// A colour in any of the shapes a client sends, as WLED's `[r,g,b]` (or
/// `[r,g,b,w]`).
pub fn colour(v: &Value) -> Option<Value> {
    let byte = |x: &Value| x.as_f64().map(|n| n.clamp(0.0, 255.0).round() as u64);
    match v {
        Value::Array(a) if (3..=4).contains(&a.len()) => {
            let c: Option<Vec<u64>> = a.iter().map(byte).collect();
            c.map(|c| json!(c))
        }
        Value::Object(o) => {
            let mut c = vec![byte(o.get("r")?)?, byte(o.get("g")?)?, byte(o.get("b")?)?];
            if let Some(w) = o.get("w").and_then(byte) {
                c.push(w);
            }
            Some(json!(c))
        }
        Value::String(s) => {
            let h = s.trim().trim_start_matches('#');
            if h.len() != 6 && h.len() != 8 {
                return None;
            }
            let part = |i: usize| u64::from_str_radix(&h[i..i + 2], 16).ok();
            let mut c = vec![part(0)?, part(2)?, part(4)?];
            if h.len() == 8 {
                c.push(part(6)?);
            }
            Some(json!(c))
        }
        _ => None,
    }
}

/// One of `segments` as it is published (`state::segment`), in the words a
/// command takes: there its power and level are `on` and `brightness_pct`,
/// which at the top level are the controller's.
fn published_segment(o: &Map<String, Value>) -> Map<String, Value> {
    let mut o = o.clone();
    for (published, word) in [
        ("on", "segment_on"),
        ("brightness_pct", "segment_brightness_pct"),
    ] {
        if let Some(v) = o.remove(published) {
            o.entry(word).or_insert(v);
        }
    }
    o
}

/// The look words in `src` as a WLED segment object (without its `id`).
fn segment_look(src: &Map<String, Value>) -> Map<String, Value> {
    let mut seg = Map::new();
    for (ours, theirs, kind) in SEGMENT_KEYS {
        if let Some(v) = src.get(*ours).and_then(|v| take(*kind, v)) {
            seg.insert((*theirs).into(), v);
        }
    }
    // Colours: `colors` whole, or one slot at a time. A slot left out is
    // sent as `[]`, which WLED reads as "leave this one".
    let mut cols: Vec<Value> = match src.get("colors").and_then(Value::as_array) {
        Some(list) => list.iter().take(3).filter_map(colour).collect(),
        None => Vec::new(),
    };
    // `color` was the primary's old name; still taken, never published.
    let primary = src.get("color_rgb").or_else(|| src.get("color"));
    for (i, given) in [primary, src.get("color2"), src.get("color3")]
        .into_iter()
        .enumerate()
    {
        if let Some(c) = given.and_then(colour) {
            while cols.len() <= i {
                cols.push(json!([]));
            }
            cols[i] = c;
        }
    }
    if !cols.is_empty() {
        seg.insert("col".into(), Value::Array(cols));
    }
    seg
}

/// The words that take a number (or a number as text), and those that take
/// `true` or `false`, wherever a command may carry them.
const NUMBERS: &[&str] = &[
    "brightness_pct",
    "transition_ms",
    "transition",
    "preset_id",
    "playlist_id",
    "main_segment",
    "live_override",
    "save_preset",
    "delete_preset",
];
const BOOLS: &[&str] = &[
    "sync_send",
    "sync_receive",
    "stop_live",
    "next_in_playlist",
    "audio",
    "audio_reactive",
    "include_brightness",
    "include_segments",
    "selected_only",
];

/// Why `cmd` can't be sent as asked — a word given a value it doesn't take
/// (`{"brightness_pct": "bright"}`, `{"on": "yes"}`) — or `None`. Such a
/// value used to be passed over in silence, and the rest of the command
/// sent without it.
pub fn refused(cmd: &Value) -> Option<String> {
    let src = cmd.as_object()?;
    let wrong = |k: &str, v: &Value, what: &str| Some(format!("`{k}` takes {what}, not {v}"));
    match src.get("on") {
        None | Some(Value::Bool(_)) => {}
        Some(Value::String(s)) if s == "toggle" => {}
        Some(v) => return wrong("on", v, "true, false or \"toggle\""),
    }
    for k in NUMBERS {
        if let Some(v) = src.get(*k) {
            if number(v).is_none() {
                return wrong(k, v, "a number");
            }
        }
    }
    for k in BOOLS {
        if let Some(v) = src.get(*k) {
            if !v.is_boolean() {
                return wrong(k, v, "true or false");
            }
        }
    }
    match src.get("segment") {
        None => {}
        Some(Value::String(s)) if s == "all" || s == "selected" => {}
        Some(v) if number(v).is_some_and(|n| n >= 0.0) => {}
        Some(v) => return wrong("segment", v, "a segment's id, \"all\" or \"selected\""),
    }
    let mut looks = vec![src.clone()];
    if let Some(list) = src.get("segments").and_then(Value::as_array) {
        looks.extend(
            list.iter()
                .filter_map(Value::as_object)
                .map(published_segment),
        );
    }
    if let Some(add) = src.get("add_segment").and_then(Value::as_object) {
        looks.push(add.clone());
    }
    for look in &looks {
        for (ours, _, kind) in SEGMENT_KEYS {
            // Null, as a segment is published with what it doesn't have,
            // leaves it as it is.
            if let Some(v) = look.get(*ours).filter(|v| !v.is_null()) {
                if take(*kind, v).is_none() {
                    let what = match kind {
                        Kind::Bool => "true or false",
                        Kind::Text => "text",
                        Kind::Uint => "a number from 0",
                        _ => "a number",
                    };
                    return wrong(ours, v, what);
                }
            }
        }
        for k in ["color_rgb", "color", "color2", "color3"] {
            if let Some(v) = look.get(k).filter(|v| !v.is_null()) {
                if colour(v).is_none() {
                    return wrong(k, v, "a colour ({r, g, b}, [r, g, b] or \"#rrggbb\")");
                }
            }
        }
    }
    None
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// The body to `POST /json/state` for `cmd`, or `None` when it says nothing
/// WLED would act on. `strip` answers the words that depend on the strip.
/// What puts a controller back as `before` (its `/json/state`) after an
/// identify's flash: on and brightness, each segment's look, and a running
/// playlist, which the flash stopped, started again.
pub fn restore_after_identify(before: &Value) -> Value {
    const LOOK: [&str; 14] = [
        "id", "on", "bri", "col", "fx", "pal", "sx", "ix", "c1", "c2", "c3", "o1", "o2", "o3",
    ];
    let segs: Vec<Value> = before
        .get("seg")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_object)
                .map(|s| {
                    let mut out = Map::new();
                    for k in LOOK {
                        if let Some(v) = s.get(k) {
                            out.insert(k.into(), v.clone());
                        }
                    }
                    Value::Object(out)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut back = Map::new();
    for k in ["on", "bri"] {
        if let Some(v) = before.get(k) {
            back.insert(k.into(), v.clone());
        }
    }
    back.insert("seg".into(), Value::Array(segs));
    if let Some(pl) = before.get("pl").and_then(Value::as_i64).filter(|p| *p > 0) {
        back.insert("ps".into(), json!(pl));
    }
    Value::Object(back)
}

pub fn build(cmd: &Value, strip: &Strip) -> Option<Value> {
    let src = cmd.as_object()?;
    let mut body = Map::new();
    // A screen's choice may arrive as text ("2"); a number is a number.
    let num = |k: &str| src.get(k).and_then(number);
    let int = |k: &str| num(k).map(|n| n as i64);
    let action = src.get("action").and_then(Value::as_str);

    match src.get("on") {
        Some(Value::Bool(b)) => {
            body.insert("on".into(), json!(b));
        }
        Some(Value::String(s)) if s == "toggle" => {
            body.insert("on".into(), json!("t"));
        }
        _ => {}
    }
    // 0–255 `brightness` is not taken: its scale meant different things on
    // different plugins.
    if let Some(p) = num("brightness_pct") {
        body.insert("bri".into(), json!(byte_of_pct(p)));
    }
    // `transition` (also ms) was the old name; still taken, never published.
    if let Some(ms) = num("transition_ms").or_else(|| num("transition")) {
        body.insert("tt".into(), json!(tenths_of_ms(ms)));
    }
    // A playlist is stored — and started — as a preset.
    if let Some(ps) = ["preset_id", "playlist_id"].iter().find_map(|k| int(k)) {
        body.insert("ps".into(), json!(ps));
    }
    if let Some(m) = int("main_segment") {
        body.insert("mainseg".into(), json!(m));
    }
    // The nightlight action sends it flat; a rule may send it whole.
    let flat_nl: Map<String, Value> = [
        ("nightlight_on", "on"),
        ("nightlight_duration_min", "duration_min"),
        ("nightlight_mode", "mode"),
        ("nightlight_target_pct", "target_pct"),
    ]
    .iter()
    .filter_map(|(ours, inner)| src.get(*ours).map(|v| ((*inner).to_string(), v.clone())))
    .collect();
    let nl_source = src
        .get("nightlight")
        .and_then(Value::as_object)
        .cloned()
        .or((!flat_nl.is_empty()).then_some(flat_nl));
    if let Some(nl) = nl_source.as_ref() {
        let mut out = Map::new();
        if let Some(on) = nl.get("on").and_then(Value::as_bool) {
            out.insert("on".into(), json!(on));
        }
        if let Some(d) = nl.get("duration_min").and_then(number) {
            out.insert("dur".into(), json!(d.clamp(1.0, 255.0).round() as u64));
        }
        if let Some(m) = nl.get("mode").and_then(Value::as_str) {
            let mode = match m {
                "instant" => 0,
                "fade" => 1,
                "color" | "colour" | "color_fade" => 2,
                "sunrise" => 3,
                _ => 1,
            };
            out.insert("mode".into(), json!(mode));
        }
        if let Some(p) = nl.get("target_pct").and_then(number) {
            out.insert("tbri".into(), json!(byte_of_pct(p)));
        }
        if !out.is_empty() {
            body.insert("nl".into(), Value::Object(out));
        }
    }
    // WLED takes `send` and the two group masks; it reports `recv`, but only
    // as "receive groups isn't empty" (json.cpp) — so following others is
    // switched with the receive mask: off is none, on is the groups given,
    // else group 1.
    // `sync` is how it is published (`{send, receive, send_groups,
    // receive_groups}`); written whole, it says the same as the flat words.
    let sync = src.get("sync").and_then(Value::as_object);
    let sync_word = |flat: &str, inner: &str| {
        src.get(flat)
            .or_else(|| sync.and_then(|s| s.get(inner)))
            .filter(|v| !v.is_null())
    };
    let mut udpn = Map::new();
    if let Some(b) = sync_word("sync_send", "send").and_then(Value::as_bool) {
        udpn.insert("send".into(), json!(b));
    }
    if let Some(n) = sync_word("sync_send_groups", "send_groups").and_then(Value::as_u64) {
        udpn.insert("sgrp".into(), json!(n.min(255)));
    }
    let rgrp = sync_word("sync_receive_groups", "receive_groups").and_then(Value::as_u64);
    match sync_word("sync_receive", "receive").and_then(Value::as_bool) {
        Some(false) => {
            udpn.insert("rgrp".into(), json!(0));
        }
        Some(true) => {
            udpn.insert("rgrp".into(), json!(rgrp.unwrap_or(1).clamp(1, 255)));
        }
        None => {
            if let Some(n) = rgrp {
                udpn.insert("rgrp".into(), json!(n.min(255)));
            }
        }
    }
    if !udpn.is_empty() {
        body.insert("udpn".into(), Value::Object(udpn));
    }
    if let Some(l) = int("live_override") {
        body.insert("lor".into(), json!(l.clamp(0, 2)));
    }
    if src.get("stop_live").and_then(Value::as_bool) == Some(true) || action == Some("stop_live") {
        body.insert("live".into(), json!(false));
    }
    if src.get("next_in_playlist").and_then(Value::as_bool) == Some(true)
        || action == Some("next_in_playlist")
    {
        body.insert("np".into(), json!(true));
    }
    // `audio_reactive` is how it is published.
    if let Some(a) = src
        .get("audio")
        .or_else(|| src.get("audio_reactive"))
        .and_then(Value::as_bool)
    {
        body.insert("AudioReactive".into(), json!({ "on": a }));
    }

    // Presets.
    if let Some(slot) = int("save_preset") {
        body.insert("psave".into(), json!(slot));
        if let Some(n) = src.get("preset_name").and_then(Value::as_str) {
            body.insert("n".into(), json!(n));
        }
        if let Some(q) = src.get("preset_quick_label").and_then(Value::as_str) {
            body.insert("ql".into(), json!(q));
        }
        for (ours, theirs, default) in [
            ("include_brightness", "ib", true),
            ("include_segments", "sb", false),
            ("selected_only", "sc", false),
        ] {
            let v = src.get(ours).and_then(Value::as_bool).unwrap_or(default);
            body.insert(theirs.into(), json!(v));
        }
    }
    if let Some(slot) = int("delete_preset") {
        body.insert("pdel".into(), json!(slot));
    }

    // Segments: the look words for one target, `segments` for several, and
    // adding or removing one.
    let mut segs: Vec<Value> = Vec::new();
    let look = segment_look(src);
    if !look.is_empty() {
        let ids: Vec<u64> = match src.get("segment") {
            Some(Value::String(s)) if s == "all" => strip.segment_ids.clone(),
            Some(Value::String(s)) if s == "selected" => strip.selected.clone(),
            Some(v) => number(v).map(|n| n as u64).into_iter().collect(),
            None => vec![0],
        };
        for id in ids {
            let mut s = look.clone();
            s.insert("id".into(), json!(id));
            segs.push(Value::Object(s));
        }
    }
    if let Some(list) = src.get("segments").and_then(Value::as_array) {
        for item in list {
            let Some(o) = item.as_object() else { continue };
            let Some(id) = o.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let mut s = segment_look(&published_segment(o));
            s.insert("id".into(), json!(id));
            segs.push(Value::Object(s));
        }
    }
    if let Some(add) = src.get("add_segment").and_then(Value::as_object) {
        let next = (0..)
            .find(|i| !strip.segment_ids.contains(i))
            .unwrap_or_default();
        let mut s = segment_look(add);
        s.insert("id".into(), json!(next));
        segs.push(Value::Object(s));
    }
    if let Some(id) = src.get("delete_segment").and_then(Value::as_u64) {
        // A segment whose stop is 0 is deleted.
        segs.push(json!({ "id": id, "stop": 0 }));
    }
    // Identify: bright white on every segment, from the first LED.
    let identify =
        src.get("identify").and_then(Value::as_bool) == Some(true) || action == Some("identify");
    if identify {
        body.insert("on".into(), json!(true));
        body.insert("bri".into(), json!(255));
        let ids = if strip.segment_ids.is_empty() {
            vec![0]
        } else {
            strip.segment_ids.clone()
        };
        for id in ids {
            segs.push(json!({ "id": id, "col": [[255, 255, 255]], "fx": 0 }));
        }
    }
    if !segs.is_empty() {
        body.insert("seg".into(), Value::Array(segs));
    }

    if let Some(raw) = src.get("raw").and_then(Value::as_object) {
        for (k, v) in raw {
            body.insert(k.clone(), v.clone());
        }
    }

    // A command that sets nothing but asks for the state back would be a
    // wasted request.
    (!body.is_empty()).then_some(Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(cmd: Value) -> Value {
        build(&cmd, &Strip::default()).expect("a body")
    }

    #[test]
    fn the_controller_words_become_wled_s() {
        let b = one(json!({
            "on": "toggle", "brightness_pct": 50, "transition_ms": 2000, "preset_id": 14,
            "nightlight": {"on": true, "duration_min": 30, "mode": "sunrise", "target_pct": 0},
            "sync_send": false, "sync_receive": true, "live_override": 1, "audio": true
        }));
        assert_eq!(b["on"], "t");
        assert_eq!(b["bri"], 128);
        assert_eq!(b["tt"], 20);
        assert_eq!(b["ps"], 14);
        assert_eq!(
            b["nl"],
            json!({"on": true, "dur": 30, "mode": 3, "tbri": 0})
        );
        assert_eq!(b["udpn"], json!({"send": false, "rgrp": 1}));
        assert_eq!(b["lor"], 1);
        assert_eq!(b["AudioReactive"], json!({"on": true}));
        let b = one(
            json!({"sync_receive": false, "sync_send_groups": 3, "stop_live": true, "next_in_playlist": true}),
        );
        assert_eq!(b["udpn"], json!({"sgrp": 3, "rgrp": 0}));
        assert_eq!(
            (b["live"].clone(), b["np"].clone()),
            (json!(false), json!(true))
        );
    }

    #[test]
    fn a_look_goes_to_segment_zero_unless_told() {
        let b = one(json!({
            "effect_id": 51, "effect_speed": 300, "custom1": 12, "option2": true,
            "palette_id": 3, "color_rgb": {"r": 106, "g": 13, "b": 173}, "color3": "#00ff3c",
            "color_temp": 2700
        }));
        assert_eq!(
            b["seg"],
            json!([{
                "id": 0, "fx": 51, "sx": 255, "c1": 12, "o2": true, "pal": 3, "cct": 2700,
                "col": [[106, 13, 173], [], [0, 255, 60]]
            }])
        );
    }

    #[test]
    fn all_and_selected_need_the_strip() {
        let cmd = json!({"segment": "all", "effect_id": 2});
        assert!(needs_state(&cmd));
        let strip = Strip::from_state(&json!({"seg": [
            {"id": 0, "stop": 240, "sel": true},
            {"id": 1, "stop": 320, "sel": false},
            {"id": 3, "stop": 0}
        ]}));
        assert_eq!(strip.segment_ids, vec![0, 1]);
        let b = build(&cmd, &strip).unwrap();
        assert_eq!(b["seg"], json!([{"id": 0, "fx": 2}, {"id": 1, "fx": 2}]));
        let b = build(&json!({"segment": "selected", "segment_on": false}), &strip).unwrap();
        assert_eq!(b["seg"], json!([{"id": 0, "on": false}]));
        // Adding takes the first free id; deleting stops it at 0.
        let b = build(
            &json!({"add_segment": {"start": 320, "stop": 400, "name": "Garage"}}),
            &strip,
        )
        .unwrap();
        assert_eq!(
            b["seg"],
            json!([{"id": 2, "start": 320, "stop": 400, "n": "Garage"}])
        );
        let b = one(json!({"delete_segment": 1}));
        assert_eq!(b["seg"], json!([{"id": 1, "stop": 0}]));
    }

    /// Choosing an effect sends its defaults from the catalogue
    /// (`catalog::effect`), where WLED's `o1=1` and `rev=0` are numbers: they
    /// are its options, on or off, not values to pass over.
    #[test]
    fn an_effect_s_defaults_set_its_options() {
        let cmd = json!({"segment": 0, "effect_id": 5, "effect_speed": 128, "option1": 1, "option2": 0, "reverse": 0});
        assert!(refused(&cmd).is_none(), "{:?}", refused(&cmd));
        assert_eq!(
            one(cmd)["seg"],
            json!([{"id": 0, "fx": 5, "sx": 128, "o1": true, "o2": false, "rev": false}])
        );
        assert!(refused(&json!({"option1": 2})).is_some());
    }

    #[test]
    fn several_segments_at_once() {
        let b = one(json!({"segments": [
            {"id": 0, "segment_brightness_pct": 100, "reverse": true},
            {"id": 1, "colors": [[255, 0, 0], "#00ff00"], "name": "Posts"},
            {"no_id": true}
        ]}));
        assert_eq!(
            b["seg"],
            json!([
                {"id": 0, "bri": 255, "rev": true},
                {"id": 1, "col": [[255, 0, 0], [0, 255, 0]], "n": "Posts"}
            ])
        );
    }

    #[test]
    fn presets_are_saved_and_deleted() {
        let b = one(json!({
            "save_preset": 20, "preset_name": "Halloween night", "preset_quick_label": "🎃",
            "include_segments": true
        }));
        assert_eq!(b["psave"], 20);
        assert_eq!(b["n"], "Halloween night");
        assert_eq!(b["ql"], "🎃");
        assert_eq!(
            (b["ib"].clone(), b["sb"].clone(), b["sc"].clone()),
            (json!(true), json!(true), json!(false))
        );
        assert_eq!(one(json!({"delete_preset": 3}))["pdel"], 3);
    }

    #[test]
    fn the_nightlight_action_s_flat_words_and_text_numbers_work() {
        let b = one(json!({
            "action": "nightlight", "nightlight_on": true, "nightlight_duration_min": "30",
            "nightlight_mode": "fade", "nightlight_target_pct": 0
        }));
        assert_eq!(
            b["nl"],
            json!({"on": true, "dur": 30, "mode": 1, "tbri": 0})
        );
        assert_eq!(
            one(json!({"action": "set_live_override", "live_override": "2"}))["lor"],
            2
        );
        assert_eq!(one(json!({"action": "next_in_playlist"}))["np"], true);
        assert_eq!(
            one(json!({"effect_id": 9, "segment": "1"}))["seg"][0]["id"],
            1
        );
    }

    #[test]
    fn two_old_spellings_are_still_taken_and_the_rest_are_not() {
        // `transition` and `color` meant what the new names mean.
        let b = one(json!({"transition": 700, "color": [1, 2, 3]}));
        assert_eq!(b["tt"], 7);
        assert_eq!(b["seg"], json!([{"id": 0, "col": [[1, 2, 3]]}]));
        // One spelling each for preset, effect and palette; `brightness`
        // (0–255 here, other scales elsewhere) and `cct` (0–255) are gone.
        for gone in [
            json!({"preset": 2}),
            json!({"apply_preset": 5}),
            json!({"effect": 9}),
            json!({"palette": 1}),
            json!({"brightness": 128}),
            json!({"cct": 127}),
            json!({"reboot": true}),
            json!({"segment_brightness": 10}),
        ] {
            assert!(build(&gone, &Strip::default()).is_none(), "{gone}");
        }
    }

    #[test]
    fn levels_are_converted_to_wled_s_scales() {
        assert_eq!(one(json!({"brightness_pct": 0}))["bri"], 0);
        assert_eq!(one(json!({"brightness_pct": 0.2}))["bri"], 1);
        assert_eq!(one(json!({"brightness_pct": 100}))["bri"], 255);
        assert_eq!(one(json!({"transition_ms": 0}))["tt"], 0);
        assert_eq!(one(json!({"transition_ms": 250}))["tt"], 3);
        assert_eq!(
            one(json!({"color_temp": 1000}))["seg"][0]["cct"],
            1900,
            "below WLED's kelvin range it would be read as 0–255"
        );
        assert_eq!(
            one(json!({"segment_brightness_pct": 1}))["seg"][0]["bri"],
            3
        );
    }

    #[test]
    fn identify_lights_every_segment_white_and_raw_passes_through() {
        let strip = Strip {
            segment_ids: vec![0, 1],
            selected: vec![],
        };
        let b = build(&json!({"action": "identify"}), &strip).unwrap();
        assert_eq!(b["bri"], 255);
        assert_eq!(b["seg"].as_array().unwrap().len(), 2);
        let b = one(json!({"raw": {"lor": 2, "v": true}}));
        assert_eq!(b, json!({"lor": 2, "v": true}));
        assert!(build(&json!({"nothing": 1}), &Strip::default()).is_none());
    }

    #[test]
    fn after_identify_its_whole_look_and_playlist_come_back() {
        let before = json!({
            "on": true, "bri": 77, "pl": 12, "ps": 3,
            "seg": [
                { "id": 0, "start": 0, "stop": 30, "on": true, "bri": 200, "col": [[1, 2, 3]], "fx": 9, "pal": 4, "sx": 10, "ix": 20, "c1": 5, "o1": true, "n": "Left" },
                { "id": 1, "col": [[9, 9, 9]], "fx": 0 }
            ]
        });
        let back = restore_after_identify(&before);
        assert_eq!(back["on"], true);
        assert_eq!(back["bri"], 77);
        // The playlist the flash stopped starts again.
        assert_eq!(back["ps"], 12);
        let s0 = &back["seg"][0];
        for k in [
            "id", "on", "bri", "col", "fx", "pal", "sx", "ix", "c1", "o1",
        ] {
            assert_eq!(s0[k], before["seg"][0][k], "{k}");
        }
        // Not its bounds or name.
        assert!(s0.get("start").is_none() && s0.get("n").is_none());
        assert_eq!(back["seg"][1]["col"], json!([[9, 9, 9]]));
        // No playlist running: none started.
        assert!(restore_after_identify(&json!({ "pl": -1, "seg": [] }))
            .get("ps")
            .is_none());
    }
}
