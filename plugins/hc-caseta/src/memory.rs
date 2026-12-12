//! What the plugin remembers across restarts that its settings do not say:
//! Pico layouts learned from presses, and (until the transition layer goes)
//! each scene's old device id. A small JSON file beside the config, like the published
//! device ids; losing it costs nothing worse than a re-learn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    /// TRANSITION(plugin-identity): `bridge_id:button` → the scene's device
    /// id from before ids carried their instance (`caseta_scene_sonos_play`),
    /// kept only to send as `previous_id`. A scene's id is now its button, so
    /// nothing else needs it; it goes with the transition layer.
    #[serde(default)]
    pub scene_ids: BTreeMap<String, String>,
    /// Pico local id (its integration ID, `"9"`) → the buttons a press showed
    /// it has.
    #[serde(default)]
    pub learned_buttons: BTreeMap<String, Learned>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Learned {
    pub buttons: Vec<u32>,
    /// The configured `buttons` it was learned over. When the operator sets
    /// them to something else, theirs wins and this is forgotten.
    #[serde(default)]
    pub over: Vec<u32>,
}

impl Memory {
    /// One per copy of the plugin: integration ids repeat on every bridge.
    pub fn path_for(config_path: &str, plugin_id: &str) -> PathBuf {
        let path = Path::new(config_path)
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".caseta-memory.json");
        plugin_sdk_rs::instance_file(&path, plugin_id, crate::config::PACKAGE)
    }

    /// The file's contents, or nothing remembered when it is missing or
    /// unreadable.
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                warn!(path = %path.display(), error = %e, "Ignoring an unreadable memory file");
                Self::default()
            }),
            // No file yet: nothing learned, nothing to say.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!(path = %path.display(), error = %e, "Could not read the memory file; starting with nothing remembered");
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) {
        let text = match serde_json::to_string_pretty(self) {
            Ok(t) => t,
            Err(e) => return warn!(error = %e, "Could not serialise the memory file"),
        };
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path)) {
            warn!(path = %path.display(), error = %e, "Could not write the memory file");
        }
    }

    /// TRANSITION(plugin-identity): learned layouts kept under a Pico's old
    /// device id (`caseta_9`, from before ids carried their instance) moved to
    /// its local id (`9`). A layout already under the new key wins. Any
    /// Pico's, configured now or not. True when something moved, so the
    /// caller saves the file. Goes with the transition layer.
    pub fn migrate_old_ids(&mut self) -> bool {
        let old: Vec<(String, String)> = self
            .learned_buttons
            .keys()
            .filter_map(|k| {
                // Exactly the old formula, `caseta_{integration_id}`.
                let n = k.strip_prefix("caseta_")?.parse::<u32>().ok()?;
                (format!("caseta_{n}") == *k).then(|| (k.clone(), n.to_string()))
            })
            .collect();
        for (old_key, new_key) in &old {
            if let Some(l) = self.learned_buttons.remove(old_key) {
                self.learned_buttons.entry(new_key.clone()).or_insert(l);
            }
        }
        !old.is_empty()
    }

    /// The learned layout for a Pico configured with `configured`, if one
    /// still applies.
    pub fn learned_for(&self, local_id: &str, configured: &[u32]) -> Option<Vec<u32>> {
        let l = self.learned_buttons.get(local_id)?;
        let mut a = l.over.clone();
        let mut b = configured.to_vec();
        a.sort_unstable();
        b.sort_unstable();
        (a == b).then(|| l.buttons.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_round_trips_and_a_missing_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("caseta-mem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".caseta-memory.json");
        let _ = std::fs::remove_file(&path);
        assert_eq!(Memory::load(&path), Memory::default());

        let mut m = Memory::default();
        m.scene_ids
            .insert("1:3".into(), "caseta_scene_sonos_play".into());
        m.learned_buttons.insert(
            "9".into(),
            Learned {
                buttons: vec![8, 9, 10, 11],
                over: vec![],
            },
        );
        m.save(&path);
        assert_eq!(Memory::load(&path), m);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(Memory::load(&path), Memory::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Learned over nothing configured; once the operator lists buttons,
    /// theirs win.
    #[test]
    fn settings_beat_what_was_learned() {
        let mut m = Memory::default();
        m.learned_buttons.insert(
            "9".into(),
            Learned {
                buttons: vec![8, 9, 10, 11],
                over: vec![],
            },
        );
        assert_eq!(m.learned_for("9", &[]), Some(vec![8, 9, 10, 11]));
        assert_eq!(m.learned_for("9", &[2, 4]), None);
        assert_eq!(m.learned_for("6", &[]), None);
    }

    /// TRANSITION(plugin-identity): a file written before ids carried their
    /// instance: learned layouts move from the old device ids to the local
    /// ids, once; one already under the new key wins; the scenes' old ids
    /// stay as they are, for `previous_id`.
    #[test]
    fn old_ids_in_the_file_move_to_local_ids() {
        let text = r#"{
            "scene_ids": { "1:3": "caseta_scene_sonos_play" },
            "learned_buttons": {
                "caseta_9": { "buttons": [8, 9, 10, 11], "over": [] },
                "caseta_6": { "buttons": [2, 4], "over": [] },
                "6": { "buttons": [2, 3, 4], "over": [] },
                "caseta_09": { "buttons": [1], "over": [] }
            }
        }"#;
        let mut m: Memory = serde_json::from_str(text).unwrap();
        assert!(m.migrate_old_ids());
        assert_eq!(m.learned_for("9", &[]), Some(vec![8, 9, 10, 11]));
        assert_eq!(
            m.learned_for("6", &[]),
            Some(vec![2, 3, 4]),
            "the newer one wins"
        );
        assert!(!m.learned_buttons.contains_key("caseta_9"));
        assert!(!m.learned_buttons.contains_key("caseta_6"));
        assert!(
            m.learned_buttons.contains_key("caseta_09"),
            "not the old formula, left alone"
        );
        assert_eq!(m.scene_ids["1:3"], "caseta_scene_sonos_play");
        assert!(!m.migrate_old_ids(), "once: nothing left to move");
    }
}
