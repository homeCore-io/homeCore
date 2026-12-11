//! Persistent store for criteria-driven mode definitions.
//!
//! Definitions live beside `config/modes.toml` as `config/mode_definitions.json`.
//! Each definition owns a set of generated rule IDs that reconcile the mode's
//! boolean state from native homeCore rule conditions.

use anyhow::{Context, Result};
use hc_types::rule::Condition;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CriteriaOffBehavior {
    #[default]
    Inverse,
    Explicit,
}

fn default_reevaluate_minutes() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CriteriaModeConfig {
    pub on_condition: Condition,
    #[serde(default)]
    pub off_behavior: CriteriaOffBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_condition: Option<Condition>,
    #[serde(default = "default_reevaluate_minutes")]
    pub reevaluate_every_n_minutes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeDefinition {
    pub mode_id: String,
    pub criteria: CriteriaModeConfig,
    #[serde(default)]
    pub generated_rule_ids: Vec<Uuid>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct ModeDefinitionsFile {
    #[serde(default)]
    definitions: Vec<ModeDefinition>,
}

#[derive(Clone)]
pub struct ModeDefinitionStore {
    pub path: PathBuf,
}

impl ModeDefinitionStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn load(&self) -> Result<Vec<ModeDefinition>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("reading mode definitions {}", self.path.display()))?;
        let file: ModeDefinitionsFile = serde_json::from_str(&raw)
            .with_context(|| format!("parsing mode definitions {}", self.path.display()))?;
        Ok(file.definitions)
    }

    pub fn save(&self, definitions: &[ModeDefinition]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&ModeDefinitionsFile {
            definitions: definitions.to_vec(),
        })
        .context("serialising mode definitions")?;
        std::fs::write(&self.path, json)
            .with_context(|| format!("writing mode definitions {}", self.path.display()))
    }
}

impl ModeDefinitionStore {
    /// TRANSITION(plugin-identity): every condition naming `from` names `to`
    /// instead. Returns the modes changed. The rules a mode made are in the
    /// rules directory and follow on their own; this keeps the definition
    /// they are made from in step, so editing the mode doesn't bring the old
    /// id back.
    pub fn repoint_device(&self, from: &str, to: &str) -> Result<Vec<String>> {
        if !self.path.exists() {
            return Ok(vec![]);
        }
        let mut defs = self.load()?;
        let mut changed = Vec::new();
        for d in &mut defs {
            let mut hit = false;
            let mut swap = |id: &mut String| -> Result<()> {
                if id == from {
                    *id = to.to_string();
                    hit = true;
                }
                Ok(())
            };
            hc_core::rule_resolver::visit_condition_device_refs_mut(
                &mut d.criteria.on_condition,
                &mut swap,
            )?;
            if let Some(off) = d.criteria.off_condition.as_mut() {
                hc_core::rule_resolver::visit_condition_device_refs_mut(off, &mut swap)?;
            }
            if hit {
                changed.push(d.mode_id.clone());
            }
        }
        if !changed.is_empty() {
            self.save(&defs)?;
        }
        Ok(changed)
    }

    /// Point definitions at every rename the store keeps whose old id is not
    /// a device: renames whose event was missed (core stopped before they
    /// followed it, or the bus ran ahead). Run at start and after missed
    /// events; a rename already followed finds nothing to change.
    pub async fn catch_up_renames(&self, store: &hc_state::StateStore) {
        let renamed = match store.list_renamed_devices().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "modes could not catch up with renamed devices");
                return;
            }
        };
        let renames: Vec<(String, String)> = renamed
            .into_iter()
            .filter(|r| r.from != r.to && store.get_device_shared(&r.from).is_none())
            .map(|r| (r.from, r.to))
            .collect();
        if renames.is_empty() {
            return;
        }
        let me = self.clone();
        let caught_up = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let mut modes = Vec::new();
            for (from, to) in &renames {
                modes.extend(me.repoint_device(from, to)?);
            }
            Ok(modes)
        })
        .await;
        match caught_up {
            Ok(Ok(modes)) if !modes.is_empty() => {
                tracing::info!(?modes, "Modes caught up with renamed devices")
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "modes could not catch up with renamed devices")
            }
            Err(e) => tracing::warn!(error = %e, "mode rename catch-up task failed"),
        }
    }

    /// Follow every device rename announced on `bus`, and catch up at start
    /// with any it missed.
    pub fn follow_renames(self, bus: &hc_core::EventBus, store: hc_state::StateStore) {
        let mut rx = bus.subscribe();
        tokio::spawn(async move {
            // Subscribed first, so a rename now is caught by one or the other.
            self.catch_up_renames(&store).await;
            loop {
                match rx.recv().await {
                    Ok(hc_types::event::Event::DeviceRenamed { from, to, .. }) => {
                        let me = self.clone();
                        let (f, t) = (from.clone(), to.clone());
                        match tokio::task::spawn_blocking(move || me.repoint_device(&f, &t)).await {
                            Ok(Ok(modes)) if !modes.is_empty() => {
                                tracing::info!(from, to, ?modes, "Modes follow a renamed device")
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => tracing::warn!(from, to, error = %e,
                                "mode definitions naming a renamed device were not updated"),
                            Err(e) => tracing::warn!(error = %e, "mode rename task failed"),
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            "modes: missed {n} events; catching up with renamed devices"
                        );
                        self.catch_up_renames(&store).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}
pub fn mode_definitions_path(modes_path: &Path) -> PathBuf {
    modes_path
        .parent()
        .unwrap_or(modes_path)
        .join("mode_definitions.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::rule::CompareOp;

    #[test]
    fn a_renamed_device_is_renamed_in_mode_definitions() {
        let dir = tempfile::tempdir().unwrap();
        let store = ModeDefinitionStore::new(dir.path().join("mode_definitions.json"));
        let cond = |id: &str| Condition::DeviceState {
            device_id: id.to_string(),
            attribute: "motion".to_string(),
            op: CompareOp::Eq,
            value: serde_json::json!(true),
        };
        let def = |mode: &str, id: &str| ModeDefinition {
            mode_id: mode.to_string(),
            criteria: CriteriaModeConfig {
                on_condition: cond(id),
                off_behavior: CriteriaOffBehavior::Inverse,
                off_condition: Some(cond(id)),
                reevaluate_every_n_minutes: 1,
            },
            generated_rule_ids: Vec::new(),
        };
        store
            .save(&[def("mode_party", "hue_a"), def("mode_quiet", "other")])
            .unwrap();
        assert_eq!(
            store.repoint_device("hue_a", "hue.a").unwrap(),
            ["mode_party"]
        );
        let defs = store.load().unwrap();
        assert_eq!(defs[0].criteria.on_condition, cond("hue.a"));
        assert_eq!(defs[0].criteria.off_condition, Some(cond("hue.a")));
        assert_eq!(defs[1].criteria.on_condition, cond("other"));
        assert!(store.repoint_device("hue_a", "hue.a").unwrap().is_empty());
    }

    /// TRANSITION(plugin-identity): a rename whose event the definitions
    /// missed (core stopped first, or the bus ran ahead) is caught up from
    /// the store's renames.
    #[tokio::test]
    async fn mode_definitions_catch_up_with_a_rename_whose_event_they_missed() {
        let dir = tempfile::tempdir().unwrap();
        let state = hc_state::StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        state
            .upsert_device(&hc_types::device::DeviceState::new(
                "hue_a",
                "Lamp",
                "plugin.hue",
            ))
            .await
            .unwrap();
        let store = ModeDefinitionStore::new(dir.path().join("mode_definitions.json"));
        let cond = |id: &str| Condition::DeviceState {
            device_id: id.to_string(),
            attribute: "on".to_string(),
            op: CompareOp::Eq,
            value: serde_json::json!(true),
        };
        store
            .save(&[ModeDefinition {
                mode_id: "mode_party".into(),
                criteria: CriteriaModeConfig {
                    on_condition: cond("hue_a"),
                    off_behavior: CriteriaOffBehavior::Inverse,
                    off_condition: None,
                    reevaluate_every_n_minutes: 1,
                },
                generated_rule_ids: Vec::new(),
            }])
            .unwrap();
        state
            .rename_device("hue_a", "hue.a")
            .await
            .unwrap()
            .unwrap();

        store.catch_up_renames(&state).await;

        assert_eq!(
            store.load().unwrap()[0].criteria.on_condition,
            cond("hue.a")
        );
    }
}
