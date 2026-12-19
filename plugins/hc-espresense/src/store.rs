//! What the household set up, kept in a file beside the config: who is
//! tracked, and each room's people and scenes. Written whole on each change
//! (to a temporary file, flushed to disk, then renamed), so a crash or a
//! power cut never leaves half a file. Readable by its owner only.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::periods::{OnChange, Period, PeriodScenes};
use crate::priority::Ranking;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tracked {
    /// What people call it ("Alex's phone"). Empty: ESPresense's name, or the id.
    #[serde(default)]
    pub name: String,
}

/// A room's people and what happens when it changes hands.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoomSetup {
    #[serde(flatten)]
    pub ranking: Ranking,
    /// Each person's scene (a homeCore scene id), activated when the room
    /// becomes theirs.
    #[serde(default)]
    pub scenes: BTreeMap<String, String>,
    /// Activated when the room empties.
    #[serde(default)]
    pub empty_scene: Option<String>,
    /// Each person's rotation (a homeCore rotation id), played after their
    /// scene (or alone): music, a playlist, the TV's next pick.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rotations: BTreeMap<String, String>,
    /// Played when the room empties, after its empty scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_rotation: Option<String>,
    /// Scenes follow the room's people. Off: the room only says who is there.
    #[serde(default)]
    pub follow: bool,
    /// Scenes by period (its id): those given replace the ones above then.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_period: BTreeMap<String, PeriodScenes>,
    /// What happens when the period changes while someone is here.
    #[serde(default)]
    pub on_change: OnChange,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Doc {
    /// By ESPresense id (`irk:…`, `iBeacon:…`).
    #[serde(default)]
    pub tracked: BTreeMap<String, Tracked>,
    /// Enrolled ids the household chose not to track.
    #[serde(default)]
    pub ignored: BTreeSet<String>,
    /// By ESPresense room (the node's name).
    #[serde(default)]
    pub rooms: BTreeMap<String, RoomSetup>,
    /// ESPresense's own device configs (`espresense/settings/<id>/config`:
    /// an enrolled phone's name, its 1 m signal), as last heard. The nodes
    /// keep them only as retained messages, which homeCore's own broker
    /// loses when it restarts; the plugin puts back any that are missing.
    #[serde(default)]
    pub configs: BTreeMap<String, serde_json::Value>,
    /// The house's times of day, in the order they are shown.
    #[serde(default)]
    pub periods: Vec<Period>,
    /// Every node (by room) heard since it was set up, until it is
    /// forgotten: one unplugged while homeCore restarts left nothing on the
    /// broker to say it exists, and its devices would have been removed.
    #[serde(default)]
    pub nodes: BTreeSet<String>,
}

pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The saved setup. No file yet is nothing set up; a file that can't be
    /// read is an error, so it is said and never quietly replaced.
    pub fn load(&self) -> anyhow::Result<Doc> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => Ok(serde_json::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Doc::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, doc: &Doc) -> anyhow::Result<()> {
        use std::io::Write;
        let tmp = self.path.with_extension("json.new");
        // One left by a crash keeps its old mode unless made afresh.
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create(true).truncate(true);
        // Device configs hold phones' identity keys: for this user only.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        let mut file = open.open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(doc)?)?;
        // On disk before the rename, so a power cut never leaves an empty
        // file in place of the setup.
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &self.path)?;
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setup_survives_a_save() {
        let dir = std::env::temp_dir().join(format!("hc-espresense-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::new(dir.join("setup.json"));
        assert_eq!(store.load().unwrap(), Doc::default());
        let mut doc = Doc::default();
        doc.tracked.insert(
            "irk:ab".into(),
            Tracked {
                name: "Alex".into(),
            },
        );
        let mut room = RoomSetup {
            follow: true,
            empty_scene: Some("s-off".into()),
            ..Default::default()
        };
        room.ranking.ranks = vec!["irk:ab".into()];
        room.ranking.overrides.insert("irk:ab".into());
        room.scenes.insert("irk:ab".into(), "s-alex".into());
        doc.rooms.insert("office".into(), room);
        store.save(&doc).unwrap();
        assert_eq!(store.load().unwrap(), doc);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "phones' keys are for this user only");
        }
        // Rotations beside the scenes survive too.
        let room = doc.rooms.get_mut("office").unwrap();
        room.rotations.insert("irk:ab".into(), "r-jazz".into());
        room.empty_rotation = Some("r-radio".into());
        store.save(&doc).unwrap();
        assert_eq!(store.load().unwrap(), doc);
        std::fs::write(store.path(), "not json").unwrap();
        assert!(store.load().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_setup_saved_before_rotations_loads_as_it_was() {
        let old = serde_json::json!({
            "rooms": { "office": {
                "ranks": ["irk:ab"], "overrides": [], "follow": true,
                "scenes": { "irk:ab": "s-alex" }, "empty_scene": "s-off",
                "by_period": { "evening": { "scenes": { "irk:ab": "s-warm" }, "empty": "s-dim" } }
            } }
        });
        let doc: Doc = serde_json::from_value(old).unwrap();
        let room = &doc.rooms["office"];
        assert_eq!(room.scenes["irk:ab"], "s-alex");
        assert_eq!(room.empty_scene.as_deref(), Some("s-off"));
        assert!(room.rotations.is_empty() && room.empty_rotation.is_none());
        let ev = &room.by_period["evening"];
        assert_eq!(ev.empty.as_deref(), Some("s-dim"));
        assert!(ev.rotations.is_empty() && ev.empty_rotation.is_none());
        // Saved again, nothing about rotations is written.
        let saved = serde_json::to_string(&doc).unwrap();
        assert!(!saved.contains("rotation"), "{saved}");
    }
}
