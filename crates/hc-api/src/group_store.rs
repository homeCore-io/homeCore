//! Persistent store for rule groups.
//!
//! Rule groups are named bundles of rule IDs that can be enabled or disabled
//! as a unit via `POST /automations/groups/{id}/enable|disable`.  They are
//! stored as a JSON array in `{rules_dir}/groups.json` and loaded at startup.
//!
//! Groups are purely organisational — they do not affect rule evaluation order
//! or priorities.  A rule can belong to multiple groups.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// A named collection of rule IDs that can be toggled together.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleGroup {
    pub id: Uuid,
    pub name: String,
    /// Optional human-readable description (e.g. "Rules to pause while on vacation").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Ordered list of rule UUIDs that belong to this group.
    #[serde(default)]
    pub rule_ids: Vec<Uuid>,
}

/// Synchronous JSON file store for rule groups.
///
/// All operations are blocking filesystem calls and are safe to call
/// directly from async handlers (files are small; I/O is negligible).
#[derive(Clone)]
pub struct GroupStore {
    pub path: PathBuf,
}

impl GroupStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Load all groups from the JSON file.  Returns an empty vec if the file
    /// does not exist (first run).
    pub fn load(&self) -> Result<Vec<RuleGroup>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("reading groups file {}", self.path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("parsing groups file {}", self.path.display()))
    }

    /// Persist the full group list to the JSON file (pretty-printed).
    ///
    /// Written beside the file and renamed in. It used to be truncated and
    /// rewritten in place, so a crash or a full disk mid-write left an empty
    /// or cut-off file: every group gone at the next start.
    pub fn save(&self, groups: &[RuleGroup]) -> Result<()> {
        let json = serde_json::to_string_pretty(groups).context("serialising groups")?;
        crate::config_writer::write_atomic(&self.path, json.as_bytes())
            .with_context(|| format!("writing groups file {}", self.path.display()))
    }
}

/// Derive the groups file path from the rules directory.
pub fn groups_path(rules_dir: &Path) -> PathBuf {
    rules_dir.join("groups.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A save truncated groups.json and wrote it in place: a write that
    /// failed partway left a file that no longer parsed. It goes through a
    /// temporary now, so the folder holds the whole file and nothing else.
    #[test]
    fn a_save_replaces_the_file_whole_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let store = GroupStore::new(groups_path(&dir.path().join("rules")));
        assert!(store.load().unwrap().is_empty(), "no file is no groups");
        let group = RuleGroup {
            id: Uuid::new_v4(),
            name: "Vacation".into(),
            description: None,
            rule_ids: vec![Uuid::new_v4()],
        };
        store.save(std::slice::from_ref(&group)).unwrap();
        store.save(&[group.clone(), group.clone()]).unwrap();
        assert_eq!(store.load().unwrap().len(), 2);
        let names: Vec<String> = std::fs::read_dir(dir.path().join("rules"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["groups.json".to_string()]);
    }
}
