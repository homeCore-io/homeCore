//! What the plugin remembers across restarts that its settings do not say:
//! Pico layouts learned from presses. A small JSON file beside the config,
//! like the published device ids; losing it costs nothing worse than a re-learn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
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
                warn!(
                    path = %path.display(),
                    error = %e,
                    "The memory file {} is not valid JSON ({e}), so it is ignored; Pico button layouts learned from presses are learned again on the next press",
                    path.display()
                );
                Self::default()
            }),
            // No file yet: nothing learned, nothing to say.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!(
                    path = %path.display(),
                    error = %e,
                    "Could not read the memory file {}: {e}. Starting with nothing remembered; Pico button layouts are learned again on the next press",
                    path.display()
                );
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) {
        let text = match serde_json::to_string_pretty(self) {
            Ok(t) => t,
            Err(e) => {
                return warn!(
                    path = %path.display(),
                    error = %e,
                    "Could not turn the learned Pico layouts into JSON for {}: {e}. They are kept for this run only and learned again after a restart",
                    path.display()
                )
            }
        };
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path)) {
            warn!(
                path = %path.display(),
                error = %e,
                "Could not write the memory file {}: {e}. The learned Pico layouts are kept for this run only and learned again after a restart; check the folder is writable",
                path.display()
            );
        }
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

    /// A file written by 0.3.x still loads: its `scene_ids` (the scenes' old
    /// device ids) are no longer read and go at the next save; layouts are
    /// read by local id only.
    #[test]
    fn a_file_with_the_old_scene_ids_still_loads() {
        let text = r#"{
            "scene_ids": { "1:3": "caseta_scene_sonos_play" },
            "learned_buttons": {
                "9": { "buttons": [8, 9, 10, 11], "over": [] }
            }
        }"#;
        let m: Memory = serde_json::from_str(text).unwrap();
        assert_eq!(m.learned_for("9", &[]), Some(vec![8, 9, 10, 11]));
        let saved = serde_json::to_value(&m).unwrap();
        assert!(saved.get("scene_ids").is_none(), "{saved}");
    }
}
