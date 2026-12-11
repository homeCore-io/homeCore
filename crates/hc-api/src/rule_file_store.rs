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
fn is_rule_file(path: &Path) -> bool {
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
                tracing::warn!(device_id, error = %e, "rules naming a removed device were not updated");
                Vec::new()
            }
            Err(e) => {
                tracing::warn!(device_id, error = %e, "rules naming a removed device were not updated");
                Vec::new()
            }
        };
        removals.insert(
            device_id.to_string(),
            (std::time::Instant::now(), names.clone()),
        );
        names
    }

    /// TRANSITION(plugin-identity): point rules at every rename the store
    /// keeps whose old id is not a device. Rules follow a rename from its
    /// event, which lives only in memory: core stopped before they followed
    /// it, or this follower fell behind the bus, and they would name an id
    /// nothing has any more, for good. Run at start and after missed events;
    /// a rename already followed finds nothing to change.
    pub async fn catch_up_renames(&self, store: &hc_state::StateStore) {
        let renamed = match store.list_renamed_devices().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "rules could not catch up with renamed devices");
                return;
            }
        };
        let devices = store.list_devices().await.unwrap_or_default();
        // An old id that is a device again (moved back) is itself.
        let renames: Vec<(String, String)> = renamed
            .into_iter()
            .filter(|r| r.from != r.to && !devices.iter().any(|d| d.device_id == r.from))
            .map(|r| (r.from, r.to))
            .collect();
        if renames.is_empty() {
            return;
        }
        let dir = self.dir.clone();
        match tokio::task::spawn_blocking(move || repoint_many(&dir, &renames, &devices)).await {
            Ok(Ok(rules)) if !rules.is_empty() => {
                tracing::info!(?rules, "Automations caught up with renamed devices")
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "rules could not catch up with renamed devices")
            }
            Err(e) => tracing::warn!(error = %e, "rule rename catch-up task failed"),
        }
    }

    /// Follow every device removal announced on `bus`, whatever removed it.
    pub fn follow_removals(&self, bus: &hc_core::EventBus, store: hc_state::StateStore) {
        let me = self.clone();
        let mut rx = bus.subscribe();
        tokio::spawn(async move {
            // Subscribed first, so a rename now is caught by one or the other.
            me.catch_up_renames(&store).await;
            loop {
                match rx.recv().await {
                    Ok(hc_types::event::Event::DeviceRemoved {
                        device_id, removed, ..
                    }) => {
                        let mut devices = store.list_devices().await.unwrap_or_default();
                        if let Some(d) = removed {
                            devices.push((*d).clone());
                        }
                        let off = me.device_removed(&device_id, devices).await;
                        if !off.is_empty() {
                            tracing::warn!(
                                device_id = %device_id,
                                rules = ?off,
                                "Automations turned off: they used a device that was removed"
                            );
                        }
                    }
                    // TRANSITION(plugin-identity): rules follow a device to
                    // its new id.
                    Ok(hc_types::event::Event::DeviceRenamed { from, to, .. }) => {
                        let devices = store.list_devices().await.unwrap_or_default();
                        let dir = me.dir.clone();
                        let (f, t) = (from.clone(), to.clone());
                        match tokio::task::spawn_blocking(move || {
                            repoint_device_refs(&dir, &f, &t, &devices)
                        })
                        .await
                        {
                            Ok(Ok(rules)) if !rules.is_empty() => {
                                tracing::info!(
                                    from,
                                    to,
                                    ?rules,
                                    "Automations follow a renamed device"
                                )
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => tracing::warn!(from, to, error = %e,
                                "rules naming a renamed device were not updated"),
                            Err(e) => tracing::warn!(error = %e, "rule rename task failed"),
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            "rules: missed {n} events; a rule naming a device removed meanwhile \
                             is held off when it is next loaded, but keeps the device's id"
                        );
                        me.catch_up_renames(&store).await;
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
            None => self.free_path(&slugify(&rule.name)),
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

        let new_slug = slugify(&rule.name);
        let new_path = self.dir.join(format!("{new_slug}.ron"));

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

/// Resolve the path of a rule file given its name, without reading the file.
pub fn rule_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.ron", slugify(name)))
}

/// Parse a rule file based on its extension.
fn parse_rule_file(path: &Path, content: &str) -> Option<Rule> {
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
            rule.enabled = false;
            rule.error = Some(format!("references deleted device: {device_id}"));

            let updated = serialize_rule(&rule, &path)
                .with_context(|| format!("serialising rule {}", rule.name))?;
            hc_core::rule_loader::write_rule_file(&path, updated)
                .with_context(|| format!("writing {}", path.display()))?;

            tracing::warn!(
                rule_name = %rule.name,
                rule_id   = %rule.id,
                device_id = %device_id,
                "Rule disabled: references deleted device"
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
    repoint_many(dir, &[(from.to_string(), to.to_string())], devices)
}

/// [`repoint_device_refs`] for several renames, reading each rule once.
fn repoint_many(
    dir: &Path,
    renames: &[(String, String)],
    devices: &[DeviceState],
) -> Result<Vec<String>> {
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
            let deleted_error = format!("references deleted device: {from}");
            if rule.error.as_deref() == Some(deleted_error.as_str()) {
                rule.error = None;
                rule.enabled = true;
            }
            tracing::info!(rule_name = %rule.name, from, to, "Rule repointed");
            hit = true;
        }
        if !hit {
            continue;
        }
        let updated = serialize_rule(&rule, &path)
            .with_context(|| format!("serialising rule {}", rule.name))?;
        hc_core::rule_loader::write_rule_file(&path, updated)
            .with_context(|| format!("writing {}", path.display()))?;
        changed.push(rule.name.clone());
    }
    Ok(changed)
}

/// Returns `true` if any trigger, check, or step in `rule` directly
/// references `device_id` (does not search inside Rhai script strings).
/// The fields searched are the resolver's own list,
/// [`hc_core::rule_resolver::visit_device_refs_mut`].
fn rule_references_device(rule: &Rule, device_id: &str, devices: &[DeviceState]) -> bool {
    hc_core::rule_resolver::device_refs(rule)
        .iter()
        .any(|id| hc_core::rule_resolver::reference_points_to_device(id, device_id, devices))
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

    /// TRANSITION(plugin-identity): rules follow a rename from its event,
    /// which is in memory only. Core stopped before they followed it (or the
    /// follower fell behind the bus): the store has the device under its new
    /// id and the rules still name the old one, which is nothing any more.
    /// They catch up from the store's renames, but not for an old id that is
    /// a device again.
    #[tokio::test]
    async fn rules_catch_up_with_a_rename_whose_event_they_missed() {
        use super::{parse_rule_file, Rule, RuleFileStore};
        use hc_types::device::DeviceState;
        use hc_types::rule::Trigger;

        let rule = |name: &str, device: &str| -> Rule {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4(), "name": name, "enabled": true, "priority": 0,
                "trigger": { "DeviceStateChanged": { "device_id": device } },
                "conditions": [], "actions": []
            }))
            .unwrap()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let state = hc_state::StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        for id in ["hue_a", "hue_b"] {
            state
                .upsert_device(&DeviceState::new(id, id, "plugin.hue"))
                .await
                .unwrap();
        }
        let (hall, den) = (rule("Hall", "hue_a"), rule("Den", "hue_b"));
        let rules = RuleFileStore::new(dir.path().join("rules"));
        rules.write_rule(&hall).unwrap();
        rules.write_rule(&den).unwrap();
        state
            .rename_device("hue_a", "hue.a")
            .await
            .unwrap()
            .unwrap();
        // Renamed and renamed back: `hue_b` is a device, its rule is right.
        state
            .rename_device("hue_b", "hue.b")
            .await
            .unwrap()
            .unwrap();
        state
            .rename_device("hue.b", "hue_b")
            .await
            .unwrap()
            .unwrap();

        rules.catch_up_renames(&state).await;

        let named = |r: &Rule| {
            let path = rules.find_file(r.id).unwrap().unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let r = parse_rule_file(&path, &text).unwrap();
            let Trigger::DeviceStateChanged { device_id, .. } = r.trigger else {
                panic!()
            };
            device_id
        };
        assert_eq!(named(&hall), "hue.a");
        assert_eq!(named(&den), "hue_b");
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
        for _ in 0..100 {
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
