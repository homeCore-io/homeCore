//! Every speaker this plugin has ever registered, by Sonos UUID, kept on disk.
//!
//! **A speaker's homeCore id comes from its UUID** (`RINCON_<MAC>01400`, from
//! its UDN), the one thing about a speaker that never changes: the local id is
//! the UUID made safe (`rincon_347e5c3d12e401400`), so the device id is
//! `sonos.rincon_347e5c3d12e401400`. A rename in the Sonos app, a restart, a
//! new IP address or a long sleep never changes it.
//!
//! The roster remembers each speaker's id, name and last address, so the
//! plugin can say "offline" for a speaker that is asleep when it starts,
//! instead of saying nothing about it, and give discovery the last address
//! each speaker was seen at.
//!
//! Nothing here ever removes a speaker on its own. `forget_speaker` is the one
//! way out, and somebody has to ask for it — except a speaker remembered
//! under an id that isn't its UUID's ([`Roster::drop_foreign_ids`]), which
//! has no topics and is remembered again when it is next found.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    pub hc_id: String,
    pub name: String,
    /// `host:port` it last answered at.
    #[serde(default)]
    pub host: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Roster {
    #[serde(default)]
    pub speakers: BTreeMap<String, Known>,
}

/// `<config dir>/.sonos-speakers.<plugin_id>.json` — beside the config, and
/// per plugin id so two Sonos plugins sharing a folder never share it.
pub fn path_for(config_path: &str, plugin_id: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".sonos-speakers.{plugin_id}.json"))
}

/// A speaker's local id, from its UUID: `RINCON_347E5C3D12E401400` →
/// `rincon_347e5c3d12e401400`. `None` for a UUID with nothing usable in it.
pub fn local_id_of(uuid: &str) -> Option<String> {
    plugin_sdk_rs::local_id(&[uuid])
}

impl Roster {
    /// Read at start (blocking, once, before the bridge runs). No file is a
    /// first start; one that cannot be read or parsed is said.
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                warn!(path = %path.display(), error = %e, "The speaker roster {} is not valid JSON: {e}. Starting with an empty roster; each speaker is remembered again when it is found", path.display());
                Self::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!(path = %path.display(), error = %e, "Could not read the speaker roster {}: {e}. Starting with an empty roster; each speaker is remembered again when it is found", path.display());
                Self::default()
            }
        }
    }

    /// Write it, through a temporary file so a crash never leaves half of
    /// it — on the runtime's blocking pool (`tokio::fs`), never a runtime
    /// thread.
    pub async fn save(&self, path: &Path) -> anyhow::Result<()> {
        use anyhow::Context;
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        tokio::fs::write(&tmp, bytes)
            .await
            .with_context(|| format!("writing {}", tmp.display()))?;
        tokio::fs::rename(&tmp, path)
            .await
            .with_context(|| format!("moving it to {}", path.display()))
    }

    /// Drop every speaker whose id isn't the one its UUID gives (`id_of`),
    /// such as a name-made id (`sonos_office_1`) from before homeCore 0.3:
    /// it has no topics. Each is named in a warning, and remembered again,
    /// with its id, when it is next found. `true` when any went, so the
    /// caller saves the roster.
    pub fn drop_foreign_ids(&mut self, id_of: impl Fn(&str) -> Option<String>) -> bool {
        let before = self.speakers.len();
        self.speakers.retain(|uuid, k| {
            let keep = id_of(uuid).as_deref() == Some(k.hc_id.as_str());
            if !keep {
                warn!(
                    uuid,
                    id = %k.hc_id,
                    name = %k.name,
                    "Forgetting remembered speaker {} ({uuid}): its id {} is not the one its \
                     UUID gives (an id from before homeCore 0.3). It is remembered again, \
                     with the right id, when it is next found",
                    k.name,
                    k.hc_id
                );
            }
            keep
        });
        self.speakers.len() != before
    }

    /// Remember a speaker. `true` when anything changed.
    pub fn remember(&mut self, uuid: &str, known: Known) -> bool {
        if self.speakers.get(uuid) == Some(&known) {
            return false;
        }
        self.speakers.insert(uuid.to_string(), known);
        true
    }

    /// The UUID behind a homeCore id.
    pub fn uuid_of(&self, hc_id: &str) -> Option<&str> {
        self.speakers
            .iter()
            .find(|(_, k)| k.hc_id == hc_id)
            .map(|(u, _)| u.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(id: &str, name: &str) -> Known {
        Known {
            hc_id: id.into(),
            name: name.into(),
            host: None,
        }
    }

    fn new_id(uuid: &str) -> Option<String> {
        local_id_of(uuid).map(|l| format!("sonos.{l}"))
    }

    #[test]
    fn the_local_id_is_the_uuid_made_safe() {
        assert_eq!(
            local_id_of("RINCON_347E5C3D12E401400").as_deref(),
            Some("rincon_347e5c3d12e401400")
        );
        assert_eq!(local_id_of(""), None);
    }

    /// A speaker remembered under a name-made id from before homeCore 0.3
    /// is dropped, with a warning; one under its UUID's id stays.
    #[test]
    fn a_speaker_under_an_old_id_is_dropped() {
        let mut r = Roster::default();
        r.remember(
            "RINCON_347E5C3D12E401400",
            known("sonos_office_1", "Office-1"),
        );
        r.remember(
            "RINCON_B8E9372A0C9A01400",
            known("sonos.rincon_b8e9372a0c9a01400", "Bathroom"),
        );
        assert!(r.drop_foreign_ids(new_id));
        assert_eq!(
            r.speakers.keys().collect::<Vec<_>>(),
            ["RINCON_B8E9372A0C9A01400"]
        );
        // A second run (every start) changes nothing.
        assert!(!r.drop_foreign_ids(new_id));
    }

    /// Renamed in the Sonos app: same speaker, same id, new name.
    #[test]
    fn remembering_a_rename_keeps_the_id() {
        let mut r = Roster::default();
        r.remember("RINCON_A", known("sonos.rincon_a", "Office-1"));
        assert!(r.remember("RINCON_A", known("sonos.rincon_a", "Study")));
        assert_eq!(r.speakers["RINCON_A"].name, "Study");
        assert_eq!(r.speakers["RINCON_A"].hc_id, "sonos.rincon_a");
        assert!(!r.remember("RINCON_A", known("sonos.rincon_a", "Study")));
    }

    #[tokio::test]
    async fn it_survives_a_restart_and_a_bad_file() {
        let dir = std::env::temp_dir().join(format!("hc-sonos-roster-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".sonos-speakers.plugin.sonos.json");
        let mut r = Roster::default();
        r.remember(
            "RINCON_A",
            Known {
                hc_id: "sonos.rincon_a".into(),
                name: "Bathroom".into(),
                host: Some("10.0.0.7:1400".into()),
            },
        );
        r.save(&path).await.unwrap();
        assert_eq!(Roster::load(&path), r);
        assert_eq!(
            Roster::load(&path).uuid_of("sonos.rincon_a"),
            Some("RINCON_A")
        );
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Roster::load(&path), Roster::default());
        assert_eq!(Roster::load(&dir.join("missing.json")), Roster::default());
        // A folder that isn't there: the save fails and says so.
        assert!(r.save(&dir.join("nowhere/x.json")).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A roster saved by 0.3.x still carries each speaker's `previous_id`:
    /// it reads, and the key is gone from the next save.
    #[test]
    fn a_roster_with_previous_ids_reads() {
        let r: Roster = serde_json::from_str(
            r#"{"speakers":{"RINCON_A":{"hc_id":"sonos.rincon_a","name":"Office-1","host":"10.0.0.7:1400","previous_id":"sonos_office_1"}}}"#,
        )
        .unwrap();
        assert_eq!(r.speakers["RINCON_A"].hc_id, "sonos.rincon_a");
        assert!(!serde_json::to_string(&r).unwrap().contains("previous_id"));
    }

    #[test]
    fn the_file_is_per_plugin_beside_the_config() {
        assert_eq!(
            path_for("/etc/hc/plugins/plugin.sonos.toml", "plugin.sonos"),
            PathBuf::from("/etc/hc/plugins/.sonos-speakers.plugin.sonos.json")
        );
    }
}
