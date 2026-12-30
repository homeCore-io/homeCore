//! File-based rule loader and hot-reload watcher.
//!
//! # Directory layout
//!
//! Each automation rule lives in its own RON file under the configured rules
//! directory (default: `{base_dir}/rules/`).  The filename stem is the rule's
//! slug; the `name` field inside the file provides a human-readable display
//! name (defaults to the slug if omitted).
//!
//! Legacy `.toml` files are still loaded for backwards compatibility but new
//! rules are always written as `.ron`.
//!
//! # Hot reload
//!
//! `RuleWatcher` uses the `notify` crate to monitor the directory.  Any
//! `.ron` or `.toml` create / modify / delete event triggers a debounced
//! reload (200 ms).  All files are re-parsed and validated before the live
//! rule set is atomically replaced.

use crate::RuleSet;
use anyhow::{Context, Result};
use hc_state::StateStore;
use hc_types::rule::{Rule, RuleAction};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Recognised rule file extensions.
fn is_rule_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ron") | Some("toml")
    )
}

/// Write a rule file whole or not at all.
///
/// A plain write let the watcher read a half-written file: it became a
/// `[BROKEN]` stub under a new id, and the real rule's state and runs went
/// with it. This writes a temporary beside `path`, flushes it to disk and
/// renames it over `path`. The temporary is named `.<file>.<pid>.<n>.tmp`,
/// which [`is_rule_file`] never loads or watches, even if a crash leaves it.
pub fn write_rule_file(path: &Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(contents.as_ref())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // The rename itself; not every platform can open a directory.
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

// ── Public load function ─────────────────────────────────────────────────────

/// Parse every `*.ron` and `*.toml` file in `dir` into a `Vec<Rule>`.
///
/// Never returns `Err` due to individual file parse failures or duplicate IDs.
/// Instead, broken files produce a disabled stub rule with `error` set so the
/// problem is visible in the API and logs without preventing startup or reload.
///
/// The only failure modes are I/O errors reading the directory itself.
pub fn load_all(dir: &Path) -> Result<Vec<Rule>> {
    if !dir.exists() {
        return Ok(vec![]);
    }

    let mut rules = Vec::new();

    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("reading rules directory {}", dir.display()))?;

    for entry in entries {
        let path = entry?.path();
        if !is_rule_file(&path) {
            continue;
        }
        match load_file(&path) {
            Ok(rule) => rules.push(rule),
            Err(e) => {
                warn!(file = %path.display(), error = %e, "Rule file {} could not be read as a rule: {e}. It is listed as a disabled rule with this error until the file is fixed", path.display());
                rules.push(broken_stub(&path, &e));
            }
        }
    }

    // Duplicate UUID check — keep the first occurrence, stub the rest.
    let mut seen: HashSet<uuid::Uuid> = HashSet::new();
    for rule in rules.iter_mut() {
        if !seen.insert(rule.id) {
            let msg = format!(
                "duplicate rule ID {} — rule disabled until ID is fixed",
                rule.id
            );
            warn!(rule_name = %rule.name, rule_id = %rule.id, "Rule {:?} has the same id ({}) as another rule file; it is disabled until its id is changed or removed (a new one is then made)", rule.name, rule.id);
            rule.enabled = false;
            rule.error = Some(msg);
            // Assign a fresh ID so the stub doesn't conflict in the set.
            rule.id = uuid::Uuid::new_v4();
        }
    }

    // Sort by priority descending so the engine evaluates high-priority rules first.
    rules.sort_by_key(|r| std::cmp::Reverse(r.priority));

    Ok(rules)
}

/// Build a disabled placeholder `Rule` for a file that could not be parsed.
///
/// Uses a UUID v5 derived from the file path so the stub has a stable ID
/// across reloads (the broken file doesn't change between reloads).
fn broken_stub(path: &Path, err: &anyhow::Error) -> Rule {
    use hc_types::rule::{Condition, Trigger};

    let stub_id = stub_id(path);

    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    Rule {
        id: stub_id,
        name: format!("{name} [BROKEN]"),
        enabled: false,
        priority: 0,
        tags: Vec::new(),
        trigger: Trigger::ManualTrigger,
        triggers: Vec::new(),
        conditions: Vec::<Condition>::new(),
        actions: Vec::<RuleAction>::new(),
        error: Some(format!("parse error: {err}")),
        cooldown_secs: None,
        log_events: false,
        log_triggers: false,
        log_actions: false,
        required_expression: None,
        cancel_on_false: false,
        trigger_condition: None,
        variables: std::collections::HashMap::new(),
        trigger_label: None,
        run_mode: hc_types::rule::RunMode::Parallel,
    }
}

/// The id a broken file's stub carries: stable for the path, so repeated
/// reloads yield the same id.
fn stub_id(path: &Path) -> uuid::Uuid {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        path.to_string_lossy().as_bytes(),
    )
}

/// Parse a single rule file (RON or legacy TOML, detected by extension).
///
/// For RON files: if the rule has a nil UUID (all zeros), a fresh UUID v4 is
/// generated and the file is rewritten with the new ID.
///
/// For TOML files (legacy): the old `id = ""` / missing-id logic still works.
pub fn load_file(path: &Path) -> Result<Rule> {
    let content =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

    let mut rule: Rule = match ext {
        "ron" => {
            ron::from_str(&content).with_context(|| format!("parsing RON in {}", path.display()))?
        }
        "toml" => toml::from_str(&content)
            .with_context(|| format!("parsing TOML in {}", path.display()))?,
        _ => anyhow::bail!("unsupported rule file extension: {ext}"),
    };

    // Auto-generate UUID if nil (RON) or missing/empty (TOML).
    if rule.id.is_nil() {
        let new_id = uuid::Uuid::new_v4();
        rule.id = new_id;
        // Rewrite the file with the generated ID.
        if ext == "ron" {
            let cfg = ron::ser::PrettyConfig::default().struct_names(true);
            let updated =
                ron::ser::to_string_pretty(&rule, cfg).context("serializing rule to RON")?;
            write_rule_file(path, &updated)
                .with_context(|| format!("writing generated id back to {}", path.display()))?;
        } else {
            // Legacy TOML rewrite
            let updated = if has_empty_id(&content) {
                replace_empty_id(&content, &new_id.to_string())
            } else if is_missing_id(&content) {
                format!("id = \"{new_id}\"\n{content}")
            } else {
                // ID was present but parsed as nil — rewrite whole file
                toml::to_string_pretty(&rule).context("serializing rule to TOML")?
            };
            write_rule_file(path, &updated)
                .with_context(|| format!("writing generated id back to {}", path.display()))?;
        }
        info!(file = %path.display(), id = %new_id, "Rule file {} had no id; gave it {new_id} and wrote it into the file", path.display());
    }

    // Derive display name from filename if the `name` field is empty.
    if rule.name.is_empty() {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            rule.name = stem.to_string();
        }
    }

    Ok(rule)
}

// ── Legacy TOML ID helpers ──────────────────────────────────────────────────

/// Regex-free check: does the file's `id` field contain an empty string?
fn has_empty_id(content: &str) -> bool {
    for line in content.lines() {
        let t = line.trim();
        if let Some(after_key) = t.strip_prefix("id") {
            let after_key = after_key.trim_start();
            if let Some(after_eq) = after_key.strip_prefix('=') {
                return after_eq.trim() == r#""""#;
            }
        }
    }
    false
}

/// Returns `true` if the file has no `id = ...` key at all (top-level only).
fn is_missing_id(content: &str) -> bool {
    !content.lines().any(|line| {
        let t = line.trim();
        if !t.starts_with("id") {
            return false;
        }
        let after_key = t["id".len()..].trim_start();
        after_key.starts_with('=')
    })
}

/// Replace `id = ""` (any whitespace variant) with `id = "{new_id}"` in content.
fn replace_empty_id(content: &str, new_id: &str) -> String {
    let mut result = String::with_capacity(content.len() + 40);
    let mut replaced = false;
    for line in content.lines() {
        if !replaced {
            let t = line.trim();
            if let Some(after_key) = t.strip_prefix("id") {
                let after_key = after_key.trim_start();
                if let Some(after_eq) = after_key.strip_prefix('=') {
                    if after_eq.trim() == r#""""# {
                        result.push_str(&format!("id = \"{new_id}\""));
                        result.push('\n');
                        replaced = true;
                        continue;
                    }
                }
            }
        }
        result.push_str(line);
        result.push('\n');
    }
    result
}

/// Write a single rule to a RON file in `dir`.
///
/// The file is named after the rule's `name` field (slugified).
pub fn write_rule(dir: &Path, rule: &Rule) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating rules directory {}", dir.display()))?;

    let slug = slugify(&rule.name);
    let path = dir.join(format!("{slug}.ron"));

    let cfg = ron::ser::PrettyConfig::default().struct_names(true);
    let content = ron::ser::to_string_pretty(rule, cfg).context("serializing rule to RON")?;

    write_rule_file(&path, &content)
        .with_context(|| format!("writing rule file {}", path.display()))?;

    Ok(path)
}

/// Convert a display name to a filesystem-safe slug.
fn slugify(name: &str) -> String {
    let raw: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    raw.split('_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

// ── RuleWatcher ──────────────────────────────────────────────────────────────

/// Watches a rules directory for filesystem changes and hot-reloads the live
/// rule set atomically.
/// Optional callback fired after rules reload from disk — used by the
/// engine to purge per-rule state for rules that disappeared.
/// Aliased to keep signatures under clippy's `type_complexity` threshold.
pub type RulesReloadCallback = Arc<dyn Fn(&[Rule]) + Send + Sync>;

pub struct RuleWatcher {
    _watcher: RecommendedWatcher,
}

impl RuleWatcher {
    /// Start watching `dir`.
    ///
    /// On any `.ron` or `.toml` create / modify / delete event the watcher:
    /// 1. Debounces 200 ms to coalesce rapid edits.
    /// 2. Calls `load_all` on a blocking thread.
    /// 3. Validates the full set (parse + duplicate ID check).
    /// 4. On success: atomically swaps `handle` and logs at INFO.
    /// 5. On failure: logs a warning and leaves `handle` unchanged.
    pub fn start(
        dir: PathBuf,
        store: StateStore,
        source_handle: Arc<RuleSet>,
        handle: Arc<RuleSet>,
        on_reload: Option<RulesReloadCallback>,
    ) -> Result<Self> {
        // Watcher sends `WatchSignal` messages — either targeted path changes
        // for a surgical reload, or `FullReload` when the OS can't tell us
        // which files changed.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<WatchSignal>(64);

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else { return };
            if !matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            ) {
                return;
            }
            for p in event.paths.iter().filter(|p| is_rule_file(p)) {
                let _ = tx.blocking_send(WatchSignal::Path(p.clone()));
            }
        })?;

        watcher.watch(&dir, RecursiveMode::NonRecursive)?;
        info!(dir = %dir.display(), "Watching {} for rule file changes; edits there are loaded without a restart", dir.display());

        // Track the canonical filename that each rule was loaded from, so
        // path-based reloads can locate the right entry in the live set.
        let path_index: Arc<RwLock<HashMap<PathBuf, uuid::Uuid>>> =
            Arc::new(RwLock::new(HashMap::new()));

        // Seed the path index from the current rules directory so the first
        // reload after startup doesn't have to fall back to a full rescan.
        {
            let dir_seed = dir.clone();
            let path_index_seed = Arc::clone(&path_index);
            tokio::spawn(async move {
                let scan = tokio::task::spawn_blocking(move || scan_paths(&dir_seed)).await;
                if let Ok(map) = scan {
                    *path_index_seed.write().await = map;
                }
            });
        }

        let dir_clone = dir.clone();
        tokio::spawn(async move {
            loop {
                let first = match rx.recv().await {
                    Some(s) => s,
                    None => break,
                };
                let mut changed_paths: HashSet<PathBuf> = HashSet::new();
                let mut need_full = matches!(first, WatchSignal::FullReload);
                if let WatchSignal::Path(p) = first {
                    changed_paths.insert(p);
                }
                // Debounce: drain additional events within 200 ms, collecting
                // all changed paths.
                let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
                loop {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Some(WatchSignal::Path(p))) => {
                            changed_paths.insert(p);
                        }
                        Ok(Some(WatchSignal::FullReload)) => need_full = true,
                        _ => break,
                    }
                }

                let did_surgical = if !need_full && !changed_paths.is_empty() {
                    surgical_reload(
                        &changed_paths,
                        &store,
                        &source_handle,
                        &handle,
                        &path_index,
                        &on_reload,
                    )
                    .await
                } else {
                    false
                };
                if did_surgical {
                    continue;
                }

                // Full reload fallback.
                full_reload(
                    &dir_clone,
                    &store,
                    &source_handle,
                    &handle,
                    &path_index,
                    &on_reload,
                )
                .await;
            }
        });

        Ok(Self { _watcher: watcher })
    }
}

/// Load every rule file again and swap the result in.
async fn full_reload(
    dir: &Path,
    store: &StateStore,
    source_handle: &Arc<RuleSet>,
    handle: &Arc<RuleSet>,
    path_index: &Arc<RwLock<HashMap<PathBuf, uuid::Uuid>>>,
    on_reload: &Option<RulesReloadCallback>,
) {
    let dir2 = dir.to_path_buf();
    match tokio::task::spawn_blocking(move || load_all(&dir2)).await {
        Ok(Ok(new_rules)) => {
            *source_handle.write().await = new_rules.clone();
            let compiled = match crate::rule_resolver::compile_rules_for_store(store, new_rules)
                .await
            {
                Ok(rules) => rules,
                Err(e) => {
                    warn!(dir = %dir.display(), error = %e, "Rule files in {} changed but the rules could not be prepared to run: {e}. The rules that were running keep running; fix the files and save again", dir.display());
                    return;
                }
            };
            let count = compiled.len();
            *handle.write().await = compiled;
            let dir3 = dir.to_path_buf();
            match tokio::task::spawn_blocking(move || scan_paths(&dir3)).await {
                Ok(map) => *path_index.write().await = map,
                Err(e) => {
                    warn!(dir = %dir.display(), error = %e, "Listing the rule files in {} crashed after loading them: {e}. The rules are loaded; the next change to one file loads every file again instead of that one", dir.display())
                }
            }
            // The rules as they run, not as written. Handed the rules as
            // written, the engine took one that no longer compiles (a
            // device it names is gone) for on, and left its runs in flight
            // and its waits going, though it had just been held off.
            if let Some(cb) = on_reload {
                cb(&handle.read().await);
            }
            info!(
                count,
                "Rule files in {} changed; loaded all {count} rules again",
                dir.display()
            );
        }
        Ok(Err(e)) => {
            warn!(dir = %dir.display(), error = %e, "Rule files in {} changed but the folder could not be read: {e}. The rules that were running keep running", dir.display());
        }
        Err(e) => {
            warn!(dir = %dir.display(), error = %e, "Loading the rule files in {} again crashed: {e}. The rules that were running keep running; the next change to a file there tries again", dir.display());
        }
    }
}

/// Signal from the filesystem watcher to the debounce/reload loop.
enum WatchSignal {
    /// A single rule file changed (created, modified, or removed).
    Path(PathBuf),
    /// The watcher couldn't attribute the change to a specific file — force a
    /// full directory rescan. Reserved for future use.
    #[allow(dead_code)]
    FullReload,
}

/// Scan the rules directory and return a `path → rule_id` map for every rule
/// file — a broken one maps to its stub's id.
///
/// Broken files used to be left out, so deleting or fixing one never found
/// the `[BROKEN]` stub it had made: the stub stayed in the rule list beside
/// the fixed rule until a restart.
fn scan_paths(dir: &Path) -> HashMap<PathBuf, uuid::Uuid> {
    let mut out = HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_rule_file(&path) {
            continue;
        }
        let id = match load_file(&path) {
            Ok(rule) => rule.id,
            Err(_) => stub_id(&path),
        };
        out.insert(path, id);
    }
    out
}

/// Reload only the rule files that changed during the debounce window.
///
/// Returns `true` if the surgical path completed successfully. On any
/// unrecoverable inconsistency returns `false` so the caller falls back to a
/// full rescan.
async fn surgical_reload(
    changed: &HashSet<PathBuf>,
    store: &StateStore,
    source_handle: &Arc<RuleSet>,
    handle: &Arc<RuleSet>,
    path_index: &Arc<RwLock<HashMap<PathBuf, uuid::Uuid>>>,
    on_reload: &Option<RulesReloadCallback>,
) -> bool {
    // Partition changes into (path, rule) pairs for files that still exist,
    // and a separate list for deleted paths.
    let mut reloaded: Vec<(PathBuf, Rule)> = Vec::new();
    let mut removed_paths: Vec<PathBuf> = Vec::new();
    for path in changed {
        if path.exists() {
            match load_file(path) {
                Ok(rule) => reloaded.push((path.clone(), rule)),
                Err(e) => {
                    warn!(file = %path.display(), error = %e,
                        "Rule file {} changed but could not be read as a rule: {e}. It is listed as a disabled rule with this error until the file is fixed", path.display());
                    reloaded.push((path.clone(), broken_stub(path, &e)));
                }
            }
        } else {
            removed_paths.push(path.clone());
        }
    }

    // Resolve deleted paths to the rule IDs they used to map to, and include
    // any rule IDs whose file now points to a *different* rule (unlikely but
    // possible if a user renames+replaces). We treat those as "replaced".
    let idx_read = path_index.read().await;
    let mut removed_ids: HashSet<uuid::Uuid> = removed_paths
        .iter()
        .filter_map(|p| idx_read.get(p).copied())
        .collect();
    // If a reloaded path now maps to a different rule ID than before, the
    // previous rule is effectively removed.
    for (path, rule) in &reloaded {
        if let Some(prev_id) = idx_read.get(path) {
            if *prev_id != rule.id {
                removed_ids.insert(*prev_id);
            }
        }
    }
    drop(idx_read);

    // Refresh the path index for this batch, then keep any rule whose id
    // another file still holds. Renaming a rule writes its new file and
    // removes the old one; when the removal landed in a later batch than the
    // write, the rule was dropped although its new file was right there.
    {
        let mut idx = path_index.write().await;
        for path in &removed_paths {
            idx.remove(path);
        }
        for (path, rule) in &reloaded {
            idx.insert(path.clone(), rule.id);
        }
        removed_ids.retain(|id| !idx.values().any(|held| held == id));
    }

    // Compile only the rules we actually loaded.
    let rules_only: Vec<Rule> = reloaded.iter().map(|(_, r)| r.clone()).collect();
    let compiled = match crate::rule_resolver::compile_rules_for_store(store, rules_only.clone())
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!(files = changed.len(), error = %e, "{} changed rule files could not be prepared to run on their own: {e}. Loading every rule file again instead", changed.len());
            return false;
        }
    };

    // Apply the diff to both handles.
    {
        let mut src = source_handle.write().await;
        apply_rule_diff(&mut src, &rules_only, &removed_ids);
    }
    {
        let mut live = handle.write().await;
        apply_rule_diff(&mut live, &compiled, &removed_ids);
    }

    // Purge stale per-rule DashMap state for removed rule IDs.
    if let Some(cb) = on_reload {
        let live = handle.read().await;
        cb(&live);
    }

    let added_or_updated = compiled.len();
    let removed = removed_ids.len();
    info!(added_or_updated, removed, "Rule files changed: loaded {added_or_updated} added or changed rules and removed {removed}");
    true
}

/// Put each of `new_rules` into `rules`: in place of the rule with its id,
/// or at the end when there is none.
///
/// For the API, which writes a rule's file and then adds the rule itself
/// rather than waiting for the watcher. The file lands whole (one rename), so
/// the watcher can load it first; appending after that held the rule twice,
/// and it ran twice, until the next restart.
pub fn upsert_rules(rules: &mut Vec<Rule>, new_rules: impl IntoIterator<Item = Rule>) {
    for rule in new_rules {
        match rules.iter().position(|r| r.id == rule.id) {
            Some(i) => rules[i] = rule,
            None => rules.push(rule),
        }
    }
}

/// Merge `new_rules` and remove `removed_ids` into the live `rules` slice.
///
/// Rules in `new_rules` with a matching ID replace the existing entry;
/// otherwise they're appended. Rules whose ID appears in `removed_ids` are
/// dropped.
fn apply_rule_diff(rules: &mut Vec<Rule>, new_rules: &[Rule], removed_ids: &HashSet<uuid::Uuid>) {
    // Drop removed IDs and IDs that are being replaced.
    let replacing: HashSet<uuid::Uuid> = new_rules.iter().map(|r| r.id).collect();
    rules.retain(|r| !removed_ids.contains(&r.id) && !replacing.contains(&r.id));
    rules.extend(new_rules.iter().cloned());
    // Keep priority-desc ordering consistent with `load_all`.
    rules.sort_by_key(|r| std::cmp::Reverse(r.priority));
}

#[cfg(test)]
mod watcher_tests {
    use super::*;
    use notify::{EventKind, RecursiveMode, Watcher};
    use std::sync::mpsc;
    use std::time::Duration;

    const ID: &str = "6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d1c44";

    fn rule_text(name: &str) -> String {
        format!(
            r#"Rule(id: "{ID}", name: "{name}", enabled: true, priority: 0, trigger: ManualTrigger, actions: [])"#
        )
    }

    struct Reloader {
        _dir: tempfile::TempDir,
        rules: PathBuf,
        store: StateStore,
        source: Arc<RuleSet>,
        live: Arc<RuleSet>,
        index: Arc<RwLock<HashMap<PathBuf, uuid::Uuid>>>,
    }

    impl Reloader {
        async fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let rules = dir.path().join("rules");
            std::fs::create_dir_all(&rules).unwrap();
            for (name, text) in files {
                std::fs::write(rules.join(name), text).unwrap();
            }
            let store = StateStore::open(
                dir.path().join("state.redb").to_str().unwrap(),
                dir.path().join("history.db").to_str().unwrap(),
            )
            .await
            .unwrap();
            let loaded = load_all(&rules).unwrap();
            Self {
                source: Arc::new(RuleSet::new(loaded.clone())),
                live: Arc::new(RuleSet::new(loaded)),
                index: Arc::new(RwLock::new(scan_paths(&rules))),
                _dir: dir,
                rules,
                store,
            }
        }

        async fn batch(&self, names: &[&str]) {
            let changed = names.iter().map(|n| self.rules.join(n)).collect();
            assert!(
                surgical_reload(
                    &changed,
                    &self.store,
                    &self.source,
                    &self.live,
                    &self.index,
                    &None
                )
                .await
            );
        }

        async fn names(&self) -> Vec<String> {
            let mut n: Vec<String> = self
                .live
                .read()
                .await
                .iter()
                .map(|r| r.name.clone())
                .collect();
            n.sort();
            n
        }
    }

    /// Renaming a rule writes its new file, then removes the old one. When
    /// the removal reached the reloader in a later batch than the write, the
    /// rule was dropped though its new file held it.
    #[tokio::test]
    async fn a_rename_seen_in_two_batches_keeps_the_rule() {
        let r = Reloader::new(&[("old.ron", &rule_text("Old"))]).await;
        std::fs::write(r.rules.join("new.ron"), rule_text("New")).unwrap();
        r.batch(&["new.ron"]).await;
        std::fs::remove_file(r.rules.join("old.ron")).unwrap();
        r.batch(&["old.ron"]).await;
        assert_eq!(r.names().await, vec!["New".to_string()]);
    }

    /// Loading every file again told the engine about the rules as written.
    /// One that no longer compiles (it names a device that is gone) is held
    /// off, but as written it is on: its runs in flight and its waits were
    /// left going. One changed file's reload already told it the truth.
    #[tokio::test]
    async fn a_full_reload_tells_the_engine_which_rules_are_held_off() {
        let ghost = format!(
            r#"Rule(id: "{ID}", name: "Ghost", enabled: true, priority: 0, trigger: ManualTrigger, actions: [(action: SetDeviceState(device_id: "test.ghost", state: {{"on": true}}))])"#
        );
        let r = Reloader::new(&[("ghost.ron", &ghost)]).await;
        let told: Arc<std::sync::Mutex<Vec<(String, bool)>>> = Default::default();
        let sink = Arc::clone(&told);
        let cb: RulesReloadCallback = Arc::new(move |rules: &[Rule]| {
            *sink.lock().unwrap() = rules.iter().map(|r| (r.name.clone(), r.enabled)).collect();
        });
        full_reload(&r.rules, &r.store, &r.source, &r.live, &r.index, &Some(cb)).await;
        assert_eq!(*told.lock().unwrap(), vec![("Ghost".to_string(), false)]);
        // As written it is still on, so it runs again once the device is back.
        assert!(r.source.read().await[0].enabled);
        assert!(r.live.read().await[0].error.is_some());
    }

    /// A broken file makes a `[BROKEN]` stub. Fixing it, or deleting it,
    /// must take the stub away — it stayed until a restart.
    #[tokio::test]
    async fn fixing_or_deleting_a_broken_file_drops_its_stub() {
        let r = Reloader::new(&[("a.ron", "Rule(oops")]).await;
        assert_eq!(r.names().await, vec!["a [BROKEN]".to_string()]);
        std::fs::write(r.rules.join("a.ron"), rule_text("Fixed")).unwrap();
        r.batch(&["a.ron"]).await;
        assert_eq!(r.names().await, vec!["Fixed".to_string()]);

        let r = Reloader::new(&[("b.ron", "Rule(oops")]).await;
        std::fs::remove_file(r.rules.join("b.ron")).unwrap();
        r.batch(&["b.ron"]).await;
        assert!(r.names().await.is_empty());
    }

    /// Rules hot-reload rests entirely on `notify` delivering a filesystem
    /// event, and nothing else in this crate's tests actually waits for one —
    /// they exercise the logic *around* the watcher with synthetic events. So a
    /// major bump of notify could stop delivering and every test would still
    /// pass while rule edits silently required a restart.
    ///
    /// This drives the real thing: watch a directory the way `spawn` does,
    /// write a rule file, and wait for an event naming it.
    #[test]
    fn notify_still_delivers_an_event_for_a_written_rule_file() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else { return };
            // The same filter spawn() applies.
            if !matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            ) {
                return;
            }
            for p in event.paths.iter().filter(|p| is_rule_file(p)) {
                let _ = tx.send(p.clone());
            }
        })
        .unwrap();
        watcher
            .watch(dir.path(), RecursiveMode::NonRecursive)
            .unwrap();

        let rule = dir.path().join("hot.ron");
        std::fs::write(&rule, "(id: \"\", name: \"x\")\n").unwrap();

        // Generous: inotify is prompt, but CI machines are not, and this test
        // is about "does an event arrive at all", not how fast.
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("no filesystem event within 10s — rules hot-reload is dead");
        assert_eq!(got.file_name(), rule.file_name());
    }

    /// The filter is half the mechanism: an editor's swap file or a `.bak`
    /// landing in the rules directory must not trigger a reload.
    #[test]
    fn only_rule_extensions_are_watched() {
        assert!(is_rule_file(Path::new("/rules/a.ron")));
        assert!(is_rule_file(Path::new("/rules/a.toml")));
        assert!(!is_rule_file(Path::new("/rules/a.ron.swp")));
        assert!(!is_rule_file(Path::new("/rules/a.bak")));
        assert!(!is_rule_file(Path::new("/rules/README")));
    }

    /// A rule file is replaced whole, and nothing is left beside it.
    #[test]
    fn rule_files_are_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ron");
        std::fs::write(&path, "old").unwrap();
        write_rule_file(&path, rule_text("A")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), rule_text("A"));
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("a.ron")]);
    }

    /// The watcher saw a half-written rule file, so writes go through a
    /// temporary: one a crash leaves behind must never load as a rule.
    #[test]
    fn a_leftover_temporary_is_not_a_rule() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ron"), rule_text("A")).unwrap();
        let tmp = dir.path().join(".a.ron.1234.0.tmp");
        std::fs::write(&tmp, "Rule(id: \"6f2f1a3e-6b1f-4f0c-9a7e-3b6b0a2d").unwrap();
        assert!(!is_rule_file(&tmp));
        let rules = load_all(dir.path()).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "A");
        assert!(rules[0].error.is_none());
    }

    /// The id written back on first load goes through the same whole write.
    #[test]
    fn a_generated_id_is_written_back_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.ron");
        std::fs::write(
            &path,
            "Rule(id: \"00000000-0000-0000-0000-000000000000\", name: \"x\", enabled: true, priority: 0, trigger: ManualTrigger, actions: [])",
        )
        .unwrap();
        let rule = load_file(&path).unwrap();
        assert!(!rule.id.is_nil());
        assert_eq!(load_file(&path).unwrap().id, rule.id);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "a temporary was left behind: {names:?}");
    }
}

#[cfg(test)]
mod upsert_tests {
    use super::*;

    fn rule(id: uuid::Uuid, name: &str) -> Rule {
        let text = format!(
            r#"Rule(id: "{id}", name: "{name}", enabled: true, priority: 0, trigger: ManualTrigger, actions: [])"#
        );
        ron::from_str(&text).expect("a rule")
    }

    /// A rule the watcher loaded first is replaced, not held twice: twice
    /// held, it ran twice on every trigger.
    #[test]
    fn a_rule_already_held_is_replaced_not_added_again() {
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let mut rules = vec![rule(a, "as the watcher loaded it")];
        upsert_rules(&mut rules, [rule(a, "as the API wrote it"), rule(b, "new")]);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].id, a);
        assert_eq!(rules[0].name, "as the API wrote it");
        assert_eq!(rules[1].id, b);
    }
}
