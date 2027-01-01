//! Write-through file store for automation rules.
//!
//! When the REST API creates, updates, or deletes a rule, `RuleFileStore`
//! writes (or removes) the corresponding `.ron` file in the rules directory.
//! The `hc_core::rule_loader::RuleWatcher` detects the change and reloads the
//! live rule set — no manual signalling required.
//!
//! Legacy `.toml` files are still found/deleted but new writes always use RON.
//!
//! # File naming
//!
//! Filenames are derived from the rule's `name` field via [`slugify`]:
//! `"Morning Lights"` → `morning_lights.ron`.
//!
//! # Import note
//!
//! `RuleFileStore` is deliberately synchronous (blocking filesystem calls) so
//! it can be called directly from async handlers without needing
//! `spawn_blocking`.  Rule files are small; the I/O is negligible.

use anyhow::{Context, Result};
use hc_types::device::DeviceState;
use hc_types::rule::Rule;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Recognised rule file extensions (RON preferred, TOML legacy).
pub(crate) fn is_rule_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ron") | Some("toml")
    )
}

/// Provides create / update / delete operations on rule files.
#[derive(Clone)]
pub struct RuleFileStore {
    pub dir: PathBuf,
    /// Recent device removals and the rules each turned off: see
    /// [`RuleFileStore::device_removed`].
    removals: std::sync::Arc<tokio::sync::Mutex<Removals>>,
}

/// Device id → when its rules were followed, and which were turned off.
type Removals = std::collections::HashMap<String, (std::time::Instant, Vec<String>)>;

/// How long a removal's answer is kept for the other caller of the pair.
const REMOVAL_MEMORY: std::time::Duration = std::time::Duration::from_secs(10);

impl RuleFileStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            removals: Default::default(),
        }
    }

    /// A device left: every rule naming it gets a `DELETED:<id>` placeholder,
    /// is turned off and says why. Returns those rules, by name.
    ///
    /// Two callers can see one removal: the handler that removed the device
    /// (which answers with the list) and [`Self::follow_removals`], which
    /// covers every other way a device goes (a plugin unregistering it, a
    /// mode deleted). Whichever comes second gets the first one's answer, so
    /// the rewrite happens once and the handler's list is right either way.
    /// `devices` is the house as it was, the device included, so a rule
    /// naming it by name is found.
    pub async fn device_removed(&self, device_id: &str, devices: Vec<DeviceState>) -> Vec<String> {
        let mut removals = self.removals.lock().await;
        removals.retain(|_, (at, _)| at.elapsed() < REMOVAL_MEMORY);
        if let Some((_, names)) = removals.get(device_id) {
            return names.clone();
        }
        let (dir, id) = (self.dir.clone(), device_id.to_string());
        let names = match tokio::task::spawn_blocking(move || {
            nullify_device_refs(&dir, &id, &devices)
        })
        .await
        {
            Ok(Ok(names)) => names,
            Ok(Err(e)) => {
                tracing::warn!(
                    device_id,
                    error = %format!("{e:#}"),
                    "Rules naming removed device {device_id} were not turned off: rewriting the \
                     rule files failed ({e:#}). They keep its id; check the rules directory"
                );
                Vec::new()
            }
            Err(e) => {
                tracing::warn!(
                    device_id,
                    error = %e,
                    "Rules naming removed device {device_id} were not turned off: the task \
                     rewriting the rule files failed ({e}). They keep its id"
                );
                Vec::new()
            }
        };
        removals.insert(
            device_id.to_string(),
            (std::time::Instant::now(), names.clone()),
        );
        names
    }

    /// Follow every device removal announced on `bus`, whatever removed it.
    pub fn follow_removals(&self, bus: &hc_core::EventBus, store: hc_state::StateStore) {
        let me = self.clone();
        let mut rx = bus.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(hc_types::event::Event::DeviceRemoved {
                        device_id, removed, ..
                    }) => {
                        let mut devices = match store.list_devices().await {
                            Ok(d) => d,
                            Err(e) => {
                                // Rules naming it by name may then be missed.
                                tracing::warn!(
                                    device = %device_id, error = %e,
                                    "Device {device_id} was removed but the device list can't be \
                                     read ({e}), so rules naming it by name (not id) may be missed \
                                     and stay on"
                                );
                                Vec::new()
                            }
                        };
                        if let Some(d) = removed {
                            devices.push((*d).clone());
                        }
                        let off = me.device_removed(&device_id, devices).await;
                        if !off.is_empty() {
                            tracing::warn!(
                                device_id = %device_id,
                                rules = ?off,
                                "Turned off automations {off:?}: they used device {device_id}, \
                                 which was removed. Point them at another device to turn them on"
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            "Rules: fell behind the event bus and missed {n} events; a rule \
                             naming a device removed meanwhile is not rewritten now, and is held \
                             off when it is next loaded but keeps the device's id"
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// Serialize `rule` and write it to the appropriate `.ron` file.
    ///
    /// If a file already exists in the rules directory whose `id` matches
    /// `rule.id`, that file is overwritten in-place (preserving the original
    /// filename and extension).  Otherwise a new file is created at
    /// `{dir}/{slug}.ron` where `slug` is derived from `rule.name`.
    ///
    /// Creates the directory if it does not exist.  Returns the path written.
    pub fn write_rule(&self, rule: &Rule) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating rules directory {}", self.dir.display()))?;

        // Prefer overwriting the existing file (if any) so a rule whose file
        // was manually named never produces a duplicate.
        let path = match self.find_file(rule.id)? {
            Some(existing) => existing,
            // No file for this id yet, so the name decides the filename — and
            // the name is not unique. Two rules may legitimately share one:
            // `POST /automations/import` assigns every imported rule a fresh
            // id, so importing a house's own export gives every rule a twin
            // with the same name and therefore the same slug.
            //
            // Writing there anyway silently destroyed the original: one file
            // held the new rule, core held both in memory, and a restart
            // dropped the one that no longer had a file. Deleting the import
            // removed the shared file and took the original with it. Neither
            // step logged anything.
            None => self.free_path(&file_slug(rule)),
        };

        let content = serialize_rule(rule, &path)?;

        hc_core::rule_loader::write_rule_file(&path, content)
            .with_context(|| format!("writing rule file {}", path.display()))?;

        Ok(path)
    }

    /// `{slug}.ron`, or the first `{slug}-2.ron`, `{slug}-3.ron`… that is free.
    ///
    /// Only called when no file holds this rule's id, so anything already at
    /// the path belongs to a different rule and must not be written over.
    fn free_path(&self, slug: &str) -> PathBuf {
        let first = self.dir.join(format!("{slug}.ron"));
        if !first.exists() {
            return first;
        }
        // Bounded: a name colliding thousands of times is a bug elsewhere, and
        // an unbounded loop here would hang the request rather than report it.
        for n in 2..1000 {
            let candidate = self.dir.join(format!("{slug}-{n}.ron"));
            if !candidate.exists() {
                return candidate;
            }
        }
        // Give up on a readable name rather than overwrite someone's rule.
        self.dir.join(format!("{slug}-{}.ron", Uuid::new_v4()))
    }

    /// Delete the `.toml` file whose `id` field matches `id`.
    ///
    /// Returns `true` if a file was found and deleted, `false` if no matching
    /// file was found.
    pub fn delete_rule(&self, id: Uuid) -> Result<bool> {
        match self.find_file(id)? {
            Some(path) => {
                std::fs::remove_file(&path)
                    .with_context(|| format!("deleting rule file {}", path.display()))?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Scan the rules directory and return the path of the file whose `id`
    /// field matches `id`.  Checks both `.ron` and `.toml` files.
    /// Returns `None` if not found.
    pub fn find_file(&self, id: Uuid) -> Result<Option<PathBuf>> {
        if !self.dir.exists() {
            return Ok(None);
        }
        let id_str = id.to_string();
        for entry in std::fs::read_dir(&self.dir)
            .with_context(|| format!("scanning {}", self.dir.display()))?
        {
            let path = entry?.path();
            if !is_rule_file(&path) {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                // Fast pre-filter: skip files that don't contain the UUID string.
                if content.contains(&id_str) {
                    if let Some(rule) = parse_rule_file(&path, &content) {
                        if rule.id == id {
                            return Ok(Some(path));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Write a rule to its slug-derived filename, deleting the old file when
    /// the rule is renamed.
    ///
    /// Finds the current file on disk by rule ID.  If the file's path no
    /// longer matches the slug of `rule.name` (i.e. the rule was renamed or
    /// the original file had a custom name), the old file is deleted after the
    /// new one is written.  New files always use `.ron` extension.
    pub fn write_rule_renamed(&self, rule: &Rule, old_name: &str) -> Result<PathBuf> {
        // Find the existing file (by ID) before writing the new one.
        let existing_path = self.find_file(rule.id)?;

        let new_slug = file_slug(rule);
        let wanted = self.dir.join(format!("{new_slug}.ron"));
        // The name decides the filename, and names are not unique. Writing
        // to `{slug}.ron` whoever held it put this rule into another rule's
        // file: the watcher then saw that file change hands and dropped the
        // other rule from the engine, with a 200 and nothing logged. So:
        // its own file when that already carries this name (`x.ron`, or the
        // `x-2.ron` a twin was given), the plain name when it is free, and
        // otherwise the next free one.
        let new_path = match &existing_path {
            Some(own) if names_this(own, &new_slug) => own.clone(),
            _ if !wanted.exists() => wanted,
            _ => self.free_path(&new_slug),
        };

        let cfg = ron::ser::PrettyConfig::default().struct_names(true);
        let content = ron::ser::to_string_pretty(rule, cfg).context("serializing rule to RON")?;

        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating rules directory {}", self.dir.display()))?;

        hc_core::rule_loader::write_rule_file(&new_path, &content)
            .with_context(|| format!("writing rule file {}", new_path.display()))?;

        // Delete the old file if it exists at a different path than where we
        // just wrote (covers slug-mismatch, renamed files, and .toml→.ron migration).
        if let Some(old) = existing_path {
            if old != new_path && old.exists() {
                std::fs::remove_file(&old)
                    .with_context(|| format!("removing old rule file {}", old.display()))?;
            }
        } else {
            // No existing file found by ID — fall back to deleting by old slug.
            let old_slug = slugify(old_name);
            if old_slug != new_slug {
                // Check both extensions.
                for ext in ["ron", "toml"] {
                    let old_path = self.dir.join(format!("{old_slug}.{ext}"));
                    if old_path.exists() {
                        std::fs::remove_file(&old_path).with_context(|| {
                            format!("removing old rule file {}", old_path.display())
                        })?;
                    }
                }
            }
        }

        Ok(new_path)
    }
}

/// Convert a display name to a filesystem-safe slug.
///
/// Rules: lowercase, non-alphanumeric characters become underscores,
/// consecutive underscores are collapsed, leading/trailing underscores removed.
///
/// Examples: `"Morning Lights"` → `"morning_lights"`,
///           `"CO₂ Sensor!"` → `"co_2_sensor"`.
pub fn slugify(name: &str) -> String {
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

    // Collapse runs of underscores and strip leading/trailing ones.
    raw.split('_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// The slug a rule's file is named by: its name's, or `rule-<id>` for a name
/// with no letters or digits ("🌙", "!!!"). An empty slug made the file
/// `.ron`, which has no extension as far as the loader and the watcher are
/// concerned: the rule was gone at the next start, and a rename to such a
/// name dropped it from the engine at once.
fn file_slug(rule: &Rule) -> String {
    let slug = slugify(&rule.name);
    if slug.is_empty() {
        format!("rule-{}", rule.id)
    } else {
        slug
    }
}

/// Whether `path` is a file this slug names: `slug.ron`, or `slug-<n>.ron`
/// as [`RuleFileStore::free_path`] gives a twin.
fn names_this(path: &Path, slug: &str) -> bool {
    if path.extension().and_then(|e| e.to_str()) != Some("ron") {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    stem == slug
        || stem
            .strip_prefix(slug)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Resolve the path of a rule file given its name, without reading the file.
pub fn rule_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.ron", slugify(name)))
}

/// Parse a rule file based on its extension.
pub(crate) fn parse_rule_file(path: &Path, content: &str) -> Option<Rule> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("ron") => ron::from_str(content).ok(),
        Some("toml") => toml::from_str(content).ok(),
        _ => None,
    }
}

/// Serialize a rule to a string based on the target file extension.
fn serialize_rule(rule: &Rule, path: &Path) -> Result<String> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("toml") => toml::to_string_pretty(rule).context("serializing rule to TOML"),
        _ => {
            let cfg = ron::ser::PrettyConfig::default().struct_names(true);
            ron::ser::to_string_pretty(rule, cfg).context("serializing rule to RON")
        }
    }
}

// ── Device-deletion cascading ─────────────────────────────────────────────────

/// What a rule's `error` says after a device it names was deleted.
const DELETED_DEVICE_ERROR: &str = hc_core::device_uses::RULE_DELETED_DEVICE_ERROR;
/// Added to that error when the rule was off before the deletion, so pointing
/// it at another device later doesn't turn on a rule a person turned off.
/// Files written before this was recorded have no such ending and behave as
/// they always did: turned on again when repointed.
const ALREADY_OFF: &str = "; it was already off";

fn deleted_device_error(device_id: &str, turned_off_by_deletion: bool) -> String {
    if turned_off_by_deletion {
        format!("{DELETED_DEVICE_ERROR}{device_id}")
    } else {
        format!("{DELETED_DEVICE_ERROR}{device_id}{ALREADY_OFF}")
    }
}

/// Whether a deletion is why `rule` is (or is about to be) off: it is on now,
/// or an earlier deletion turned it off.
fn turned_off_by_deletion(rule: &Rule) -> bool {
    rule.enabled
        || rule
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with(DELETED_DEVICE_ERROR) && !e.ends_with(ALREADY_OFF))
}

/// Scan every rule file and replace all references to `device_id` with a
/// `"DELETED:{device_id}"` placeholder.  Affected rules are disabled and
/// annotated with `error`.
///
/// Returns the names of rules that were modified and written back to disk.
pub fn nullify_device_refs(
    dir: &Path,
    device_id: &str,
    devices: &[DeviceState],
) -> Result<Vec<String>> {
    if !dir.exists() {
        return Ok(vec![]);
    }

    let placeholder = format!("DELETED:{device_id}");
    let mut affected = Vec::new();

    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("scanning rules directory {}", dir.display()))?
    {
        let path = entry?.path();
        if !is_rule_file(&path) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(mut rule) = parse_rule_file(&path, &content) else {
            continue;
        };

        if rule_references_device(&rule, device_id, devices) {
            replace_device_refs(&mut rule, device_id, &placeholder, devices);
            rule.error = Some(deleted_device_error(
                device_id,
                turned_off_by_deletion(&rule),
            ));
            rule.enabled = false;

            let updated = serialize_rule(&rule, &path)
                .with_context(|| format!("serialising rule {}", rule.name))?;
            hc_core::rule_loader::write_rule_file(&path, updated)
                .with_context(|| format!("writing {}", path.display()))?;

            tracing::warn!(
                rule_name = %rule.name,
                rule_id   = %rule.id,
                device_id = %device_id,
                "Turned off rule {:?} ({}): it references device {device_id}, which was deleted",
                rule.name,
                rule.id
            );
            affected.push(rule.name.clone());
        }
    }

    Ok(affected)
}

/// The rules that name any of `device_ids` (by id or by name), as
/// `(id, name, enabled)`: what removing them would turn off. Reads only.
pub fn rules_naming(
    dir: &Path,
    device_ids: &[String],
    devices: &[DeviceState],
) -> Result<Vec<(Uuid, String, bool)>> {
    if !dir.exists() || device_ids.is_empty() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("scanning rules directory {}", dir.display()))?
    {
        let path = entry?.path();
        if !is_rule_file(&path) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(rule) = parse_rule_file(&path, &content) else {
            continue;
        };
        if device_ids
            .iter()
            .any(|id| rule_references_device(&rule, id, devices))
        {
            out.push((rule.id, rule.name, rule.enabled));
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

/// Point every rule that names `from` — as it is, or as the `DELETED:from`
/// placeholder its deletion left — at `to` instead. A rule turned off only
/// because `from` was deleted is turned on again. Returns the rules changed,
/// by name.
pub fn repoint_device_refs(
    dir: &Path,
    from: &str,
    to: &str,
    devices: &[DeviceState],
) -> Result<Vec<String>> {
    Ok(
        repoint_many(dir, &[(from.to_string(), to.to_string())], devices)?
            .into_iter()
            .map(|r| r.name)
            .collect(),
    )
}

/// [`repoint_device_refs`], returning each rule as it now is, for the
/// caller to announce.
pub fn repoint_rules(
    dir: &Path,
    from: &str,
    to: &str,
    devices: &[DeviceState],
) -> Result<Vec<Rule>> {
    repoint_many(dir, &[(from.to_string(), to.to_string())], devices)
}

/// Every rule as its file has it now: the ones that parse.
pub fn read_rules(dir: &Path) -> Result<Vec<Rule>> {
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("scanning rules directory {}", dir.display()))?
    {
        let path = entry?.path();
        if !is_rule_file(&path) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(rule) = parse_rule_file(&path, &content) {
            out.push(rule);
        }
    }
    Ok(out)
}

/// Every rule naming device `id` by one of its names now names it by its id,
/// so the reference still finds it after the device is renamed. Returns the
/// rules changed.
pub fn pin_device_refs(dir: &Path, id: &str, devices: &[DeviceState]) -> Result<Vec<Rule>> {
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut changed = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("scanning rules directory {}", dir.display()))?
    {
        let path = entry?.path();
        if !is_rule_file(&path) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(mut rule) = parse_rule_file(&path, &content) else {
            continue;
        };
        let mut hit = false;
        let _ = hc_core::rule_resolver::visit_device_refs_mut(&mut rule, &mut |r| {
            if r != id && hc_core::rule_resolver::reference_points_to_device(r, id, devices) {
                *r = id.to_string();
                hit = true;
            }
            Ok(())
        });
        if !hit {
            continue;
        }
        let updated = serialize_rule(&rule, &path)
            .with_context(|| format!("serialising rule {}", rule.name))?;
        hc_core::rule_loader::write_rule_file(&path, updated)
            .with_context(|| format!("writing {}", path.display()))?;
        tracing::info!(
            rule_name = %rule.name,
            device_id = id,
            "Rule {:?} now names device {id} by its id, as the device is taking another name",
            rule.name
        );
        changed.push(rule);
    }
    Ok(changed)
}

/// [`repoint_device_refs`] for several renames, reading each rule once.
fn repoint_many(
    dir: &Path,
    renames: &[(String, String)],
    devices: &[DeviceState],
) -> Result<Vec<Rule>> {
    if !dir.exists() || renames.is_empty() {
        return Ok(vec![]);
    }
    // References resolve against the house's devices, and a deleted one is in
    // neither form: stand-ins let the same matching find them.
    let mut known = devices.to_vec();
    for (from, _) in renames {
        for id in [format!("DELETED:{from}"), from.clone()] {
            if !known.iter().any(|d| d.device_id == id) {
                known.push(DeviceState::new(&id, &id, "core.repoint"));
            }
        }
    }
    let mut changed = Vec::new();

    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("scanning rules directory {}", dir.display()))?
    {
        let path = entry?.path();
        if !is_rule_file(&path) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(mut rule) = parse_rule_file(&path, &content) else {
            continue;
        };
        let mut hit = false;
        for (from, to) in renames {
            let placeholder = format!("DELETED:{from}");
            let names_it = rule_references_device(&rule, from, &known)
                || rule_references_device(&rule, &placeholder, &known);
            if !names_it {
                continue;
            }
            replace_device_refs(&mut rule, &placeholder, to, &known);
            replace_device_refs(&mut rule, from, to, &known);
            // Turned on again only if the deletion is what turned it off. A
            // rule the person had off before the device went carries the
            // "already off" form of the error and stays off: every rule naming
            // the deleted device used to come back on, wanted or not.
            if rule.error.as_deref() == Some(deleted_device_error(from, true).as_str()) {
                rule.error = None;
                rule.enabled = true;
            } else if rule.error.as_deref() == Some(deleted_device_error(from, false).as_str()) {
                rule.error = None;
            }
            tracing::info!(
                rule_name = %rule.name,
                from,
                to,
                "Rule {:?} now uses device {to} in place of {from}",
                rule.name
            );
            hit = true;
        }
        if !hit {
            continue;
        }
        let updated = serialize_rule(&rule, &path)
            .with_context(|| format!("serialising rule {}", rule.name))?;
        hc_core::rule_loader::write_rule_file(&path, updated)
            .with_context(|| format!("writing {}", path.display()))?;
        changed.push(rule);
    }
    Ok(changed)
}

/// Returns `true` if any trigger, check, or step in `rule` directly
/// references `device_id` (does not search inside Rhai script strings):
/// as a device, by id or name, or as a mode, by id (a mode is a device too).
/// The fields searched are the resolver's own lists,
/// [`hc_core::rule_resolver::visit_device_refs_mut`] and
/// [`hc_core::rule_resolver::visit_mode_refs_mut`].
fn rule_references_device(rule: &Rule, device_id: &str, devices: &[DeviceState]) -> bool {
    hc_core::rule_resolver::device_refs(rule)
        .iter()
        .any(|id| hc_core::rule_resolver::reference_points_to_device(id, device_id, devices))
        || hc_core::rule_resolver::mode_refs(rule)
            .iter()
            .any(|id| id == device_id)
}

/// Mutably replace all occurrences of `device_id` with `placeholder` in a rule.
fn replace_device_refs(
    rule: &mut Rule,
    device_id: &str,
    placeholder: &str,
    devices: &[DeviceState],
) {
    let _ = hc_core::rule_resolver::visit_device_refs_mut(rule, &mut |id| {
        if hc_core::rule_resolver::reference_points_to_device(id, device_id, devices) {
            *id = placeholder.to_string();
        }
        Ok(())
    });
    let _ = hc_core::rule_resolver::visit_mode_refs_mut(rule, &mut |id| {
        if id == device_id {
            *id = placeholder.to_string();
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::slugify;

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Morning Lights"), "morning_lights");
        assert_eq!(slugify("front_door_arrival"), "front_door_arrival");
        assert_eq!(slugify("  My Rule!  "), "my_rule");
        assert_eq!(slugify("CO2 Sensor"), "co2_sensor");
    }

    /// Two rules, same name, different ids — which is exactly what
    /// `POST /automations/import` produces from a house's own export, since it
    /// assigns every imported rule a fresh id.
    ///
    /// Before this was fixed, the second write landed on the first rule's
    /// file. Core then held both rules in memory over a single file, so a
    /// restart dropped the original, and deleting the import deleted the file
    /// the original was living in. A rule the operator never touched
    /// disappeared, and nothing logged it.
    #[test]
    fn an_imported_twin_does_not_overwrite_the_original() {
        use super::{Rule, RuleFileStore};
        use hc_types::rule::Trigger;
        use uuid::Uuid;

        fn named(name: &str) -> Rule {
            Rule {
                id: Uuid::new_v4(),
                name: name.to_string(),
                enabled: true,
                priority: 0,
                tags: vec![],
                trigger: Trigger::ManualTrigger,
                triggers: Vec::new(),
                conditions: vec![],
                actions: vec![],
                error: None,
                cooldown_secs: None,
                log_events: false,
                log_triggers: false,
                log_actions: false,
                required_expression: None,
                cancel_on_false: false,
                trigger_condition: None,
                variables: Default::default(),
                trigger_label: None,
                run_mode: Default::default(),
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());

        let original = named("All Deck Doors Closed");
        let first = store.write_rule(&original).unwrap();

        // The import: same name, new id.
        let twin = named("All Deck Doors Closed");
        let second = store.write_rule(&twin).unwrap();

        assert_ne!(
            first, second,
            "the twin took the original's filename and overwrote it"
        );
        assert!(first.exists(), "the original's file is gone");
        assert!(second.exists());

        // And the original's file still holds the original.
        let kept = std::fs::read_to_string(&first).unwrap();
        assert!(
            kept.contains(&original.id.to_string()),
            "the original's file no longer contains the original rule"
        );
    }

    fn plain(name: &str) -> super::Rule {
        super::Rule {
            id: uuid::Uuid::new_v4(),
            name: name.to_string(),
            enabled: true,
            priority: 0,
            tags: vec![],
            trigger: hc_types::rule::Trigger::ManualTrigger,
            triggers: Vec::new(),
            conditions: vec![],
            actions: vec![],
            error: None,
            cooldown_secs: None,
            log_events: false,
            log_triggers: false,
            log_actions: false,
            required_expression: None,
            cancel_on_false: false,
            trigger_condition: None,
            variables: Default::default(),
            trigger_label: None,
            run_mode: Default::default(),
        }
    }

    /// Saving a rule whose name makes the same filename as another rule's
    /// wrote into that rule's file: the other rule was dropped from the
    /// engine and from disk, by an edit that never mentioned it.
    #[test]
    fn saving_a_rule_never_writes_into_another_rules_file() {
        use super::RuleFileStore;
        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());

        let a = plain("Porch Light");
        let a_file = store.write_rule(&a).unwrap();
        let mut b = plain("Side door");
        let b_file = store.write_rule(&b).unwrap();

        // B is renamed to a name that makes A's filename.
        b.name = "Porch-light".into();
        let b_new = store.write_rule_renamed(&b, "Side door").unwrap();
        assert_ne!(b_new, a_file, "B was written into A's file");
        assert!(!b_file.exists(), "B's old file was left behind");
        let kept = std::fs::read_to_string(&a_file).unwrap();
        assert!(
            kept.contains(&a.id.to_string()),
            "A's file no longer holds A"
        );
        assert_eq!(store.find_file(b.id).unwrap(), Some(b_new.clone()));

        // Saving B again keeps the file it has, rather than moving it each time.
        let again = store.write_rule_renamed(&b, "Porch-light").unwrap();
        assert_eq!(again, b_new);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// A name with no letters or digits made the file `.ron`, which nothing
    /// reads as a rule file.
    #[test]
    fn a_name_with_no_letters_still_gets_a_file_that_is_read() {
        use super::RuleFileStore;
        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());

        let moon = plain("🌙");
        let file = store.write_rule(&moon).unwrap();
        assert!(super::is_rule_file(&file), "{} is not read", file.display());
        assert_eq!(store.find_file(moon.id).unwrap(), Some(file));

        let mut named = plain("Evening");
        store.write_rule(&named).unwrap();
        named.name = "!!!".into();
        let file = store.write_rule_renamed(&named, "Evening").unwrap();
        assert!(super::is_rule_file(&file), "{} is not read", file.display());
        assert_eq!(store.find_file(named.id).unwrap(), Some(file));
    }

    #[test]
    fn a_device_is_repointed_in_every_rule_even_after_its_deletion() {
        use super::{nullify_device_refs, repoint_device_refs, Rule, RuleFileStore};
        use hc_types::device::DeviceState;
        use hc_types::rule::Trigger;

        use uuid::Uuid;

        let rule = |name: &str, device: &str| Rule {
            id: Uuid::new_v4(),
            name: name.to_string(),
            enabled: true,
            priority: 0,
            tags: vec![],
            trigger: serde_json::from_value(serde_json::json!({
                "DeviceStateChanged": { "device_id": device, "attribute": "open", "to": true }
            }))
            .unwrap(),
            triggers: Vec::new(),
            conditions: vec![],
            actions: vec![],
            error: None,
            cooldown_secs: None,
            log_events: false,
            log_triggers: false,
            log_actions: false,
            required_expression: None,
            cancel_on_false: false,
            trigger_condition: None,
            variables: Default::default(),
            trigger_label: None,
            run_mode: Default::default(),
        };
        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());
        store.write_rule(&rule("Door A", "old_door")).unwrap();
        store.write_rule(&rule("Door B", "old_door")).unwrap();
        store.write_rule(&rule("Other", "other_door")).unwrap();
        let mut devices = vec![
            DeviceState::new("old_door", "Old door", "test"),
            DeviceState::new("new_door", "New door", "test"),
            DeviceState::new("other_door", "Other door", "test"),
        ];

        // The old door is deleted: its rules are turned off, naming it so.
        let off = nullify_device_refs(dir.path(), "old_door", &devices).unwrap();
        assert_eq!(off.len(), 2);
        devices.retain(|d| d.device_id != "old_door");

        let mut changed =
            repoint_device_refs(dir.path(), "old_door", "new_door", &devices).unwrap();
        changed.sort();
        assert_eq!(changed, ["Door A", "Door B"]);
        let rules: Vec<Rule> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| {
                let path = e.unwrap().path();
                let text = std::fs::read_to_string(&path).ok()?;
                super::parse_rule_file(&path, &text)
            })
            .collect();
        for r in rules.iter().filter(|r| r.name.starts_with("Door")) {
            assert!(r.enabled, "{} is on again", r.name);
            assert!(r.error.is_none());
            let Trigger::DeviceStateChanged { device_id, .. } = &r.trigger else {
                panic!()
            };
            assert_eq!(device_id, "new_door");
        }
        let other = rules.iter().find(|r| r.name == "Other").unwrap();
        let Trigger::DeviceStateChanged { device_id, .. } = &other.trigger else {
            panic!()
        };
        assert_eq!(device_id, "other_door");
    }

    /// Pointing a deleted device's rules at its replacement used to turn on
    /// every one of them, including a rule the person had turned off before
    /// the device went. Only the rules the deletion turned off come back on;
    /// a file written before this was recorded still comes back on.
    #[test]
    fn repointing_a_deleted_device_leaves_off_a_rule_that_was_off_before() {
        use super::{nullify_device_refs, repoint_device_refs, Rule, RuleFileStore};
        use hc_types::device::DeviceState;
        use hc_types::rule::Action;

        let rule = |name: &str, enabled: bool, error: Option<&str>| -> Rule {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4(),
                "name": name,
                "enabled": enabled,
                "error": error,
                "priority": 0,
                "tags": [],
                "trigger": "ManualTrigger",
                "actions": [{ "action": { "SetDeviceState": {
                    "device_id": "lamp_1", "state": { "on": true }
                } } }],
            }))
            .unwrap()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());
        store.write_rule(&rule("Was on", true, None)).unwrap();
        store.write_rule(&rule("Was off", false, None)).unwrap();
        let read = || -> Vec<Rule> {
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| {
                    let path = e.unwrap().path();
                    let text = std::fs::read_to_string(&path).ok()?;
                    super::parse_rule_file(&path, &text)
                })
                .collect()
        };
        let devices = vec![DeviceState::new("lamp_1", "Lamp", "test")];

        let off = nullify_device_refs(dir.path(), "lamp_1", &devices).unwrap();
        assert_eq!(off.len(), 2);
        assert!(read().iter().all(|r| !r.enabled
            && r.error
                .as_deref()
                .is_some_and(|e| e.starts_with("references deleted device: lamp_1"))));
        // As a file from before this was recorded: off, with the plain error.
        let mut old = rule("Old file", false, None);
        old.error = Some("references deleted device: lamp_1".into());
        let Action::SetDeviceState { device_id, .. } = &mut old.actions[0].action else {
            panic!()
        };
        *device_id = "DELETED:lamp_1".into();
        store.write_rule(&old).unwrap();

        let changed = repoint_device_refs(dir.path(), "lamp_1", "lamp_2", &[]).unwrap();
        assert_eq!(changed.len(), 3);
        for r in read() {
            assert!(r.error.is_none(), "{}: {:?}", r.name, r.error);
            assert_eq!(r.enabled, r.name != "Was off", "{}", r.name);
        }
    }

    /// Deleting a device turns off a rule that names it only in a field the
    /// reference walk used to skip: a picture to send, or a step nested in a
    /// for each alert.
    #[test]
    fn deleting_a_device_finds_it_in_every_field_the_resolver_knows() {
        use super::{nullify_device_refs, Rule, RuleFileStore};
        use hc_types::device::DeviceState;
        use hc_types::rule::{Action, RuleAction};

        let rule = |name: &str, action: serde_json::Value| -> Rule {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4(),
                "name": name,
                "enabled": true,
                "priority": 0,
                "tags": [],
                "trigger": "ManualTrigger",
                "actions": [{ "action": action }],
            }))
            .unwrap()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());
        store
            .write_rule(&rule(
                "Picture",
                serde_json::json!({ "Notify": {
                    "channel": "phone", "message": "hi", "picture_from": "cam_1"
                } }),
            ))
            .unwrap();
        store
            .write_rule(&rule(
                "Each",
                serde_json::json!({ "ForEachAlert": { "actions": [
                    { "SetDeviceState": { "device_id": "cam_1", "state": { "on": true } } }
                ] } }),
            ))
            .unwrap();
        let devices = vec![DeviceState::new("cam_1", "Porch Camera", "test")];

        let mut off = nullify_device_refs(dir.path(), "cam_1", &devices).unwrap();
        off.sort();
        assert_eq!(off, ["Each", "Picture"]);

        let rules: Vec<Rule> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| {
                let path = e.unwrap().path();
                let text = std::fs::read_to_string(&path).ok()?;
                super::parse_rule_file(&path, &text)
            })
            .collect();
        for r in &rules {
            match &r.actions[0] {
                RuleAction {
                    action: Action::Notify { picture_from, .. },
                    ..
                } => assert_eq!(picture_from.as_deref(), Some("DELETED:cam_1")),
                RuleAction {
                    action: Action::ForEachAlert { actions, .. },
                    ..
                } => assert!(matches!(
                    &actions[0],
                    Action::SetDeviceState { device_id, .. } if device_id == "DELETED:cam_1"
                )),
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    /// Deleting a mode turns off the rules naming it, wherever they do — a
    /// mode moment, check or step — with the `DELETED:` placeholder a deleted
    /// device leaves, and repointing it at another mode turns them on again.
    #[test]
    fn deleting_a_mode_turns_off_the_rules_naming_it() {
        use super::{nullify_device_refs, repoint_device_refs, Rule, RuleFileStore};

        let rule = |name: &str, v: serde_json::Value| -> Rule {
            let mut base = serde_json::json!({
                "id": uuid::Uuid::new_v4(),
                "name": name,
                "enabled": true,
                "priority": 0,
                "tags": [],
                "trigger": "ManualTrigger",
                "actions": [],
            });
            for (k, x) in v.as_object().unwrap() {
                base[k] = x.clone();
            }
            serde_json::from_value(base).unwrap()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());
        for r in [
            rule(
                "Check",
                serde_json::json!({ "conditions": [
                    { "ModeIs": { "mode_id": "core.mode_away", "on": true } }
                ] }),
            ),
            rule(
                "Moment",
                serde_json::json!({ "trigger": { "ModeChanged": { "mode_id": "core.mode_away" } } }),
            ),
            rule(
                "Step",
                serde_json::json!({ "actions": [{ "action":
                    { "SetMode": { "mode_id": "core.mode_away", "command": "On" } } }] }),
            ),
            rule(
                "Other",
                serde_json::json!({ "conditions": [
                    { "ModeIs": { "mode_id": "core.mode_night", "on": true } }
                ] }),
            ),
        ] {
            store.write_rule(&r).unwrap();
        }

        let mut off = nullify_device_refs(dir.path(), "core.mode_away", &[]).unwrap();
        off.sort();
        assert_eq!(off, ["Check", "Moment", "Step"]);
        let rules = || -> Vec<Rule> {
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| {
                    let path = e.unwrap().path();
                    let text = std::fs::read_to_string(&path).ok()?;
                    super::parse_rule_file(&path, &text)
                })
                .collect()
        };
        for r in rules() {
            let modes = hc_core::rule_resolver::mode_refs(&r);
            if r.name == "Other" {
                assert!(r.enabled);
                assert_eq!(modes, ["core.mode_night"]);
            } else {
                assert!(!r.enabled, "{} left on", r.name);
                assert_eq!(modes, ["DELETED:core.mode_away"], "{}", r.name);
                assert_eq!(
                    r.error.as_deref(),
                    Some("references deleted device: core.mode_away")
                );
            }
        }
        // And they are what the alert engine says are off.
        let off = hc_core::alerts::automations_off(
            &rules(),
            &std::collections::BTreeMap::new(),
            chrono::Utc::now(),
        );
        assert_eq!(off.len(), 3);
        assert!(off.values().all(|a| a
            .message
            .ends_with("is off: it used core.mode_away, which was removed")
            && a.reason.contains("Choose another mode")));

        let mut back =
            repoint_device_refs(dir.path(), "core.mode_away", "core.mode_guest", &[]).unwrap();
        back.sort();
        assert_eq!(back, ["Check", "Moment", "Step"]);
        for r in rules().into_iter().filter(|r| r.name != "Other") {
            assert!(r.enabled, "{} still off", r.name);
            assert_eq!(hc_core::rule_resolver::mode_refs(&r), ["core.mode_guest"]);
        }
    }

    /// A device removed outside the API (its plugin unregistering it, a mode
    /// deleted) turns its rules off too, including one naming it by name,
    /// and the API caller of the same removal gets the same list.
    #[tokio::test]
    async fn rules_follow_a_device_out_however_it_goes() {
        use super::{Rule, RuleFileStore};
        use hc_types::device::DeviceState;

        let rule = |name: &str, device: &str| -> Rule {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4(),
                "name": name,
                "enabled": true,
                "priority": 0,
                "tags": [],
                "trigger": { "DeviceStateChanged": { "device_id": device, "attribute": "on" } },
                "actions": [],
            }))
            .unwrap()
        };
        let base = std::env::temp_dir().join(format!("hc_rule_follow_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(base.join("rules")).unwrap();
        let state = hc_state::StateStore::open(
            &base.join("state.redb").to_string_lossy(),
            &base.join("history.sqlite").to_string_lossy(),
        )
        .await
        .unwrap();
        let bus = hc_core::EventBus::new(64);
        {
            let bus = bus.clone();
            state.on_change(move |e| {
                let _ = bus.publish(e);
            });
        }
        let rules = RuleFileStore::new(base.join("rules"));
        rules.write_rule(&rule("By id", "lamp_1")).unwrap();
        rules.write_rule(&rule("By name", "Hall Lamp")).unwrap();
        rules.write_rule(&rule("Unrelated", "fan_1")).unwrap();
        state
            .upsert_device(&DeviceState::new("lamp_1", "Hall Lamp", "plugin.demo"))
            .await
            .unwrap();
        state
            .upsert_device(&DeviceState::new("fan_1", "Fan", "plugin.demo"))
            .await
            .unwrap();
        rules.follow_removals(&bus, state.clone());
        // Let the listener subscribe.
        tokio::task::yield_now().await;

        // Removed the way a plugin's unregister does: the store only.
        assert!(state.delete_device("lamp_1").await.unwrap());
        let mut off = Vec::new();
        // Up to 10 s: the rewrite is quick, but a loaded machine is slow.
        for _ in 0..500 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            off = hc_core::rule_loader::load_all(&rules.dir)
                .unwrap()
                .into_iter()
                .filter(|r| !r.enabled)
                .map(|r| r.name)
                .collect::<Vec<_>>();
            if off.len() == 2 {
                break;
            }
        }
        off.sort();
        assert_eq!(off, ["By id", "By name"]);
        let unrelated = hc_core::rule_loader::load_all(&rules.dir)
            .unwrap()
            .into_iter()
            .find(|r| r.name == "Unrelated")
            .unwrap();
        assert!(unrelated.enabled);

        // The API's own call for the same removal gets the same answer,
        // though the listener got there first.
        let mut again = rules.device_removed("lamp_1", Vec::new()).await;
        again.sort();
        assert_eq!(again, ["By id", "By name"]);
        let _ = std::fs::remove_dir_all(&base);
    }
    /// The uninstall preview lists the rules a plugin's devices would turn
    /// off, by id or by name, and writes nothing.
    #[test]
    fn the_rules_a_removal_would_turn_off_are_listed_untouched() {
        use super::{rules_naming, Rule, RuleFileStore};
        use hc_types::device::DeviceState;

        let rule = |name: &str, device: &str| -> Rule {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4(),
                "name": name,
                "enabled": true,
                "priority": 0,
                "tags": [],
                "trigger": { "DeviceStateChanged": { "device_id": device, "attribute": "on" } },
                "actions": [],
            }))
            .unwrap()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let store = RuleFileStore::new(dir.path());
        store.write_rule(&rule("Zed", "hue_1")).unwrap();
        store.write_rule(&rule("Alpha", "Desk Lamp")).unwrap();
        store.write_rule(&rule("Other", "fan_1")).unwrap();
        let devices = vec![
            DeviceState::new("hue_1", "Hall", "plugin.hue"),
            DeviceState::new("hue_2", "Desk Lamp", "plugin.hue"),
            DeviceState::new("fan_1", "Fan", "plugin.other"),
        ];
        let before = hc_core::rule_loader::load_all(dir.path()).unwrap();
        let found = rules_naming(
            dir.path(),
            &["hue_1".to_string(), "hue_2".to_string()],
            &devices,
        )
        .unwrap();
        let names: Vec<&str> = found.iter().map(|(_, n, _)| n.as_str()).collect();
        assert_eq!(names, ["Alpha", "Zed"]);
        let after = hc_core::rule_loader::load_all(dir.path()).unwrap();
        assert_eq!(
            before.iter().filter(|r| r.enabled).count(),
            after.iter().filter(|r| r.enabled).count()
        );
    }
}
