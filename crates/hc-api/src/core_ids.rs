//! TRANSITION(core-ids): the one-time move of core's own devices from bare
//! ids (`mode_night`, `timer_bathroom`, `switch_auto_garage_door`) to
//! `core.<local id>` (`core.mode_night`), the shape every device id has. Run
//! at start, before rules, modes and glue load. Removed the release after
//! (checklist: `claude-notes/plans/plugin_identity.md`, "core-ids").
//!
//! What moves, old id → `core.<old id>`:
//! - every stored device with no instance whose plugin is core's (`core`,
//!   `core.mode`, `core.glue`…), with all the store holds that names it
//!   ([`hc_state::StateStore::rename_device`]: other devices, schema,
//!   history, scenes, rotations, room lights, alert rules and ignores; the
//!   renamed-devices list the app follows);
//! - each mode in `modes.toml` and glue device in `glue.toml` with a bare id;
//! - every place a rule file, `mode_definitions.json`, `modes.toml` or
//!   `glue.toml` names one of those ids as an exact quoted string, Rhai
//!   scripts inside rules included (`device_state("mode_night")`), and the
//!   `mode:<id>` tag of a mode's generated rules.
//!
//! Before it writes anything it makes a backup (the kept-backups folder; and
//! `glue.toml.pre-core-ids`, which backups don't hold). Each device moved is
//! said at info, each file rewritten too; a mention it could not rewrite (an
//! old id built up in a script, say) is a warning naming the file. A second
//! start finds nothing to do and writes nothing.

use anyhow::{Context, Result};
use hc_core::core_ids::CORE;
use hc_types::device_id::split;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// The files the move rewrites.
#[derive(Debug, Clone)]
pub struct Files {
    pub rules_dir: PathBuf,
    pub modes_path: PathBuf,
    pub mode_definitions_path: PathBuf,
    pub glue_path: PathBuf,
    /// Only read: a mention of a moved id there is warned of, not rewritten.
    pub config_path: Option<PathBuf>,
}

/// What a run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Old id → new id, every id moved or rewritten.
    pub renames: BTreeMap<String, String>,
    /// Devices moved in the store.
    pub devices_moved: usize,
    /// Files rewritten.
    pub files: Vec<PathBuf>,
    /// The backup made first, when anything was to change.
    pub backup: Option<String>,
    /// Things it could not do, each already warned of.
    pub problems: Vec<String>,
}

impl Outcome {
    /// The ids whose old flat topics (`homecore/devices/<old>/…`) may still
    /// hold retained messages core published for them.
    pub fn old_ids(&self) -> impl Iterator<Item = &str> {
        self.renames.keys().map(String::as_str)
    }
}

/// `core.<id>` for a bare id of core's, when that is a valid device id.
fn core_id(old: &str) -> Option<String> {
    let new = format!("{CORE}.{old}");
    split(&new).is_some().then_some(new)
}

fn is_core_plugin(plugin_id: &str) -> bool {
    plugin_id == CORE || plugin_id.starts_with("core.")
}

/// Run the move. `backup` makes the backup and returns its name; it is
/// called once, only when something is about to change. Failing to make it
/// stops the move (nothing changed; tried again at the next start).
pub async fn migrate<B, F>(
    store: &hc_state::StateStore,
    files: &Files,
    backup: B,
) -> Result<Outcome>
where
    B: FnOnce() -> F,
    F: std::future::Future<Output = Result<String>>,
{
    let mut out = Outcome::default();

    // ── What moves ──────────────────────────────────────────────────────
    let mut store_moves = BTreeMap::new();
    for d in store.list_devices_shared() {
        if split(&d.device_id).is_some() || !is_core_plugin(&d.plugin_id) {
            continue;
        }
        match core_id(&d.device_id) {
            Some(new) => {
                store_moves.insert(d.device_id.clone(), new);
            }
            None => {
                let p = format!(
                    "core device {:?} can't move: core.{} is not a valid device id",
                    d.device_id, d.device_id
                );
                warn!(device_id = %d.device_id, "{p}; it keeps its id and gets no commands");
                out.problems.push(p);
            }
        }
    }
    let mut renames = store_moves.clone();
    // Moved by an earlier run whose file rewrite didn't finish: the store
    // remembers each move.
    for r in store.list_renamed_devices().await? {
        if core_id(&r.from).as_deref() == Some(r.to.as_str()) {
            renames.entry(r.from).or_insert(r.to);
        }
    }
    // Modes and glue devices named in their files, made or not.
    for old in bare_mode_ids(&files.modes_path)? {
        if let Some(new) = core_id(&old) {
            renames.entry(old).or_insert(new);
        }
    }
    let glue_ids = bare_glue_ids(&files.glue_path)?;
    for (_, old) in &glue_ids {
        if let Some(new) = core_id(old) {
            renames.entry(old.clone()).or_insert(new);
        }
    }

    // ── What changes in the files ───────────────────────────────────────
    let mut writes: Vec<(PathBuf, String)> = Vec::new();
    for path in rule_files(&files.rules_dir)? {
        let text = read(&path)?;
        let new = rewrite_quoted(&text, &renames, true);
        if new != text {
            if crate::rule_file_store::parse_rule_file(&path, &new).is_none() {
                let p = format!(
                    "{} would not parse rewritten; left as it is",
                    path.display()
                );
                warn!(file = %path.display(), "Core device ids not rewritten: the rule would not parse");
                out.problems.push(p);
                continue;
            }
            writes.push((path, new));
        }
    }
    for path in [&files.modes_path, &files.mode_definitions_path] {
        if let Some(text) = read_if_there(path)? {
            let new = rewrite_quoted(&text, &renames, false);
            if new != text {
                let parses = if path.extension().is_some_and(|e| e == "json") {
                    serde_json::from_str::<serde_json::Value>(&new).is_ok()
                } else {
                    toml::from_str::<toml::Value>(&new).is_ok()
                };
                if !parses {
                    let p = format!(
                        "{} would not parse rewritten; left as it is",
                        path.display()
                    );
                    warn!(file = %path.display(), "Core device ids not rewritten: the file would not parse");
                    out.problems.push(p);
                    continue;
                }
                writes.push((path.clone(), new));
            }
        }
    }
    if let Some(text) = read_if_there(&files.glue_path)? {
        let new = rewrite_glue(&text, &glue_ids, &renames)
            .with_context(|| format!("rewriting {}", files.glue_path.display()))?;
        if new != text {
            writes.push((files.glue_path.clone(), new));
        }
    }

    if store_moves.is_empty() && writes.is_empty() {
        return Ok(out);
    }

    // ── Backup, then the store, then the files ──────────────────────────
    let name = backup()
        .await
        .context("no backup could be made before moving core's device ids; nothing was changed")?;
    info!(backup = %name, "Backup made before moving core's device ids to core.<id>");
    out.backup = Some(name);

    for (old, new) in &store_moves {
        match store.rename_device(old, new).await {
            Ok(Some(report)) => {
                info!(from = %old, to = %new, ?report, "Core device moved to its new id");
                out.devices_moved += 1;
            }
            Ok(None) => {}
            Err(e) => {
                let p = format!("core device {old} not moved to {new}: {e:#}");
                warn!(from = %old, to = %new, error = %format!("{e:#}"),
                    "Core device not moved; tried again at the next start");
                out.problems.push(p);
            }
        }
    }

    for (path, text) in writes {
        if path == files.glue_path {
            let copy = path.with_extension("toml.pre-core-ids");
            if !copy.exists() {
                std::fs::copy(&path, &copy)
                    .with_context(|| format!("copying {} before rewriting it", path.display()))?;
            }
        }
        hc_core::rule_loader::write_rule_file(&path, &text)
            .with_context(|| format!("writing {}", path.display()))?;
        info!(file = %path.display(), "Rewritten with core's device ids (core.<id>)");
        out.files.push(path);
    }

    // What names a moved id in a way not rewritten.
    let mut checked: Vec<PathBuf> = rule_files(&files.rules_dir)?;
    checked.extend([
        files.modes_path.clone(),
        files.mode_definitions_path.clone(),
        files.glue_path.clone(),
    ]);
    checked.extend(files.config_path.clone());
    for path in checked {
        let Some(text) = read_if_there(&path)? else {
            continue;
        };
        for old in renames.keys() {
            let n = leftover_mentions(&text, old);
            if n > 0 {
                let p = format!(
                    "{} still names {old} {n} time(s) in a way not rewritten",
                    path.display()
                );
                warn!(file = %path.display(), old_id = %old, mentions = n,
                    new_id = %renames[old],
                    "Still names a moved core device by its old id (not an exact quoted id); change it by hand");
                out.problems.push(p);
            }
        }
    }

    out.renames = renames;
    Ok(out)
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

fn read_if_there(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn rule_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let path = entry
            .with_context(|| format!("listing {}", dir.display()))?
            .path();
        if crate::rule_file_store::is_rule_file(&path) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

/// The bare mode ids in `modes.toml`.
fn bare_mode_ids(path: &Path) -> Result<Vec<String>> {
    let Some(text) = read_if_there(path)? else {
        return Ok(Vec::new());
    };
    let v: toml::Value =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(v.get("modes")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("id")?.as_str())
        .filter(|id| split(id).is_none())
        .map(str::to_string)
        .collect())
}

/// The glue devices in `glue.toml` with a bare id, by their index, with the
/// device id each had: its `id`, given its type's prefix when it had none
/// (`garage_close` of a timer was `timer_garage_close`).
fn bare_glue_ids(path: &Path) -> Result<Vec<(usize, String)>> {
    let Some(text) = read_if_there(path)? else {
        return Ok(Vec::new());
    };
    let v: toml::Value =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut out = Vec::new();
    for (i, g) in v
        .get("glue")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let (Some(id), Some(kind)) = (
            g.get("id").and_then(toml::Value::as_str),
            g.get("type").and_then(toml::Value::as_str),
        ) else {
            continue;
        };
        let Some(prefix) = hc_core::glue::config::id_prefix(kind) else {
            continue;
        };
        if split(id).is_some() {
            continue;
        }
        let old = if id.starts_with(prefix) {
            id.to_string()
        } else {
            format!("{prefix}{id}")
        };
        out.push((i, old));
    }
    Ok(out)
}

/// `glue.toml` with each bare `id` made its device's new id, and each
/// `members` entry and `source_device_id` naming a moved device made the
/// new one. Comments and layout are kept.
fn rewrite_glue(
    text: &str,
    ids: &[(usize, String)],
    renames: &BTreeMap<String, String>,
) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    let Some(glue) = doc
        .get_mut("glue")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
    else {
        return Ok(text.to_string());
    };
    for (i, table) in glue.iter_mut().enumerate() {
        if let Some((_, old)) = ids.iter().find(|(j, _)| *j == i) {
            if let (Some(new), Some(v)) = (
                renames.get(old),
                table.get_mut("id").and_then(toml_edit::Item::as_value_mut),
            ) {
                set_keeping_decor(v, new);
            }
        }
        if let Some(v) = table
            .get_mut("source_device_id")
            .and_then(toml_edit::Item::as_value_mut)
        {
            if let Some(new) = v.as_str().and_then(|s| renames.get(s)) {
                set_keeping_decor(v, new);
            }
        }
        if let Some(members) = table
            .get_mut("members")
            .and_then(toml_edit::Item::as_array_mut)
        {
            for m in members.iter_mut() {
                if let Some(new) = m.as_str().and_then(|s| renames.get(s)) {
                    set_keeping_decor(m, new);
                }
            }
        }
    }
    Ok(doc.to_string())
}

/// Make `v` the string `new`, keeping the spaces and comment around it.
fn set_keeping_decor(v: &mut toml_edit::Value, new: &str) {
    let decor = v.decor().clone();
    *v = toml_edit::Value::from(new);
    *v.decor_mut() = decor;
}

/// `text` with each exact quoted old id — `"mode_night"`, `'mode_night'`,
/// and `\"mode_night\"` inside a string (a Rhai script in a rule) — made the
/// new one. In a rule (`rule`), also the `"mode:<id>"` tag a mode's
/// generated rules carry. Nothing else: an id that is part of a longer
/// string is left alone.
fn rewrite_quoted(text: &str, renames: &BTreeMap<String, String>, rule: bool) -> String {
    let mut out = text.to_string();
    for (old, new) in renames {
        for (q_open, q_close) in [("\"", "\""), ("'", "'"), ("\\\"", "\\\"")] {
            out = out.replace(
                &format!("{q_open}{old}{q_close}"),
                &format!("{q_open}{new}{q_close}"),
            );
        }
        if rule {
            out = out.replace(&format!("\"mode:{old}\""), &format!("\"mode:{new}\""));
        }
    }
    out
}

/// How often `text` still names `old` as a word of its own (not part of a
/// longer id, not already `core.<old>`), leaving out the lines that only
/// name a rule (its `name` and `trigger_label`, which carry a mode's id as
/// words for people).
fn leftover_mentions(text: &str, old: &str) -> usize {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.';
    text.lines()
        .filter(|l| {
            let l = l.trim_start();
            !(l.starts_with("name:")
                || l.starts_with("name =")
                || l.starts_with("trigger_label:")
                || l.starts_with("#"))
        })
        .map(|l| {
            l.match_indices(old)
                .filter(|(i, _)| {
                    let before = l[..*i].chars().next_back();
                    let after = l[i + old.len()..].chars().next();
                    !before.is_some_and(word) && !after.is_some_and(word)
                })
                .count()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::device::DeviceState;

    const HOUSE: [&str; 7] = [
        "mode_day",
        "mode_night",
        "switch_auto_garage_door",
        "timer_bathroom",
        "timer_deck_lights_off",
        "timer_garage_close",
        "timer_garage_lights",
    ];

    fn plugin_of(id: &str) -> &'static str {
        if id.starts_with("mode_") {
            "core.mode"
        } else {
            "core.glue"
        }
    }

    /// A rule as the house writes them: a trigger on one device, a check on
    /// a mode, a timer started, and a script condition naming a mode.
    const RULE: &str = r#"Rule(
    id: "2426ba67-23ca-4e27-a6fa-ea56cdecfffa",
    name: "Garage: close at night",
    enabled: true,
    priority: 0,
    tags: ["mode:mode_night"],
    trigger: DeviceStateChanged(
        device_id: "timer_garage_close",
        attribute: Some("state"),
    ),
    conditions: [
        ModeIs(
            mode_id: "mode_night",
            on: true,
        ),
        DeviceState(
            device_id: "switch_auto_garage_door",
            attribute: "on",
            op: Eq,
            value: true,
        ),
        ScriptExpression(
            script: "device_state(\"mode_day\")[\"on\"] == false && device_state(\"timer_bathroom\").state != \"running\"",
        ),
    ],
    actions: [
        RuleAction(
            enabled: true,
            action: SetDeviceState(
                device_id: "timer_garage_lights",
                state: {"command": "start"},
            ),
        ),
        RuleAction(
            enabled: true,
            action: SetMode(
                mode_id: "mode_day",
                command: Off,
            ),
        ),
    ],
    log_events: false,
    log_triggers: false,
    log_actions: false,
    cancel_on_false: false,
)"#;

    const MODES: &str = r#"[[modes]]
id = "mode_night"
name = "Night Mode"
kind = "solar"
on_event = "Sunset"
off_event = "Sunrise"

[[modes]]
id = "mode_day"
name = "Day Mode"
kind = "solar"
on_event = "Sunrise"
off_event = "Sunset"
"#;

    const GLUE: &str = r#"# The house's helpers.
[[glue]]
type = "timer"
id   = "garage_close"   # prefix added by core
name = "Garage close"

[[glue]]
type    = "group"
id      = "group_doors"
name    = "Doors"
members = ["switch_auto_garage_door", "hue.x"]
"#;

    struct House {
        _dir: tempfile::TempDir,
        store: hc_state::StateStore,
        files: Files,
    }

    async fn house() -> House {
        let dir = tempfile::tempdir().unwrap();
        let store = hc_state::StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        for id in HOUSE {
            let mut d = DeviceState::new(id, id, plugin_of(id));
            d.attributes.insert("on".into(), serde_json::json!(false));
            store.upsert_device(&d).await.unwrap();
        }
        // A plugin's device is left alone, and so is a bare id that isn't core's.
        store
            .upsert_device(&DeviceState::new("hue.x", "Lamp", "plugin.hue"))
            .await
            .unwrap();
        store
            .upsert_device(&DeviceState::new("shelly_1", "Plug", "shelly"))
            .await
            .unwrap();
        let rules_dir = dir.path().join("rules");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(rules_dir.join("garage.ron"), RULE).unwrap();
        let config = dir.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("modes.toml"), MODES).unwrap();
        std::fs::write(
            config.join("mode_definitions.json"),
            r#"{"definitions":[{"mode_id":"mode_night","criteria":{"on_condition":{"DeviceState":{"device_id":"timer_bathroom","attribute":"state","op":"Eq","value":"running"}}},"generated_rule_ids":[]}]}"#,
        )
        .unwrap();
        std::fs::write(config.join("glue.toml"), GLUE).unwrap();
        let files = Files {
            rules_dir,
            modes_path: config.join("modes.toml"),
            mode_definitions_path: config.join("mode_definitions.json"),
            glue_path: config.join("glue.toml"),
            config_path: None,
        };
        House {
            _dir: dir,
            store,
            files,
        }
    }

    #[tokio::test]
    async fn core_devices_move_to_core_ids_once() {
        let h = house().await;
        let mut backups = 0;
        let out = migrate(&h.store, &h.files, || {
            backups += 1;
            async { Ok("b.zip".to_string()) }
        })
        .await
        .unwrap();
        assert_eq!(backups, 1);
        assert_eq!(out.devices_moved, 7);
        assert!(out.problems.is_empty(), "{:?}", out.problems);
        for id in HOUSE {
            assert!(h.store.get_device(id).await.unwrap().is_none(), "{id}");
            let d = h
                .store
                .get_device(&format!("core.{id}"))
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("core.{id}"));
            assert_eq!(d.plugin_id, plugin_of(id));
        }
        assert!(h.store.get_device("hue.x").await.unwrap().is_some());
        assert!(h.store.get_device("shelly_1").await.unwrap().is_some());
        // The app follows from the renamed list.
        assert_eq!(h.store.list_renamed_devices().await.unwrap().len(), 7);

        let rule = std::fs::read_to_string(h.files.rules_dir.join("garage.ron")).unwrap();
        let parsed =
            crate::rule_file_store::parse_rule_file(&h.files.rules_dir.join("garage.ron"), &rule)
                .expect("the rewritten rule parses");
        assert_eq!(parsed.tags, ["mode:core.mode_night"]);
        for id in [
            "timer_garage_close",
            "mode_night",
            "switch_auto_garage_door",
        ] {
            assert!(rule.contains(&format!("\"core.{id}\"")), "{id}: {rule}");
        }
        assert!(
            rule.contains(r#"device_state(\"core.mode_day\")"#),
            "{rule}"
        );
        assert!(
            rule.contains(r#"device_state(\"core.timer_bathroom\")"#),
            "{rule}"
        );
        assert!(rule.contains(r#"mode_id: "core.mode_day""#), "{rule}");
        assert!(
            rule.contains(r#"device_id: "core.timer_garage_lights""#),
            "{rule}"
        );
        // A string that only contains an id is not an id.
        assert!(rule.contains(r#"\"running\""#));

        let modes = hc_core::mode_manager::load_modes(&h.files.modes_path).unwrap();
        assert_eq!(
            modes.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["core.mode_night", "core.mode_day"]
        );
        let defs = std::fs::read_to_string(&h.files.mode_definitions_path).unwrap();
        assert!(defs.contains(r#""mode_id":"core.mode_night""#), "{defs}");
        assert!(
            defs.contains(r#""device_id":"core.timer_bathroom""#),
            "{defs}"
        );
        let glue = std::fs::read_to_string(&h.files.glue_path).unwrap();
        assert!(
            glue.contains(r#"id   = "core.timer_garage_close"   # prefix added by core"#),
            "{glue}"
        );
        assert!(glue.contains(r#"id      = "core.group_doors""#), "{glue}");
        assert!(
            glue.contains(r#"["core.switch_auto_garage_door", "hue.x"]"#),
            "{glue}"
        );
        assert!(glue.starts_with("# The house's helpers."));
        assert_eq!(
            std::fs::read_to_string(h.files.glue_path.with_extension("toml.pre-core-ids")).unwrap(),
            GLUE
        );

        // A second start: nothing to do, no backup, nothing written.
        let before: Vec<String> = [&h.files.modes_path, &h.files.glue_path]
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        let again = migrate(&h.store, &h.files, || async {
            panic!("no backup when nothing changes")
        })
        .await
        .unwrap();
        assert_eq!(again, Outcome::default());
        let after: Vec<String> = [&h.files.modes_path, &h.files.glue_path]
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        assert_eq!(before, after);
    }

    /// No backup, no change: the move waits for the next start.
    #[tokio::test]
    async fn without_a_backup_nothing_moves() {
        let h = house().await;
        let err = migrate(&h.store, &h.files, || async { anyhow::bail!("disk full") })
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("disk full"));
        assert!(h.store.get_device("mode_night").await.unwrap().is_some());
        assert_eq!(std::fs::read_to_string(&h.files.modes_path).unwrap(), MODES);
    }

    /// A mention the move can't rewrite safely is said, not passed over.
    #[test]
    fn a_mention_not_quoted_whole_is_left_and_counted() {
        let renames = BTreeMap::from([("mode_night".to_string(), "core.mode_night".to_string())]);
        let text = "name: \"Night mode_night\",\nscript: \"let m = \\\"mode_\\\" + \\\"night\\\"; device_state(mode_night)\",\nx: \"mode_nights\"";
        let new = rewrite_quoted(text, &renames, true);
        assert_eq!(new, text);
        assert_eq!(leftover_mentions(&new, "mode_night"), 1);
        assert_eq!(leftover_mentions("\"core.mode_night\"", "mode_night"), 0);
    }
}
