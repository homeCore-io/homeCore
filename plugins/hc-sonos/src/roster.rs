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
//! TRANSITION(plugin-identity): ids used to be made from the speaker's name
//! (`Office-1` → `sonos_office_1`) and kept here. [`Roster::migrate`] moves
//! each old id to `previous_id` and puts the new one in its place, and the
//! speaker is registered with that previous id so core renames the device
//! (and its rules, history and scenes) to the new one.
//!
//! Nothing here ever removes a speaker on its own. `forget_speaker` is the one
//! way out, and somebody has to ask for it.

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
    /// TRANSITION(plugin-identity): the id it had before ids came from the
    /// UUID (`sonos_office_1`), sent at registration so core renames the
    /// device. Goes with the transition layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_id: Option<String>,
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
                warn!(path = %path.display(), error = %e, "Speaker roster unreadable; starting a new one");
                Self::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!(path = %path.display(), error = %e, "Speaker roster could not be read; starting a new one");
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

    /// TRANSITION(plugin-identity): give every speaker its id from its UUID
    /// (`id_of`), keeping an id it had from before as its `previous_id`.
    /// Run once at load; a second run changes nothing. `true` when anything
    /// changed, so the caller saves it.
    pub fn migrate(&mut self, id_of: impl Fn(&str) -> Option<String>) -> bool {
        let mut changed = false;
        for (uuid, k) in self.speakers.iter_mut() {
            let Some(new) = id_of(uuid) else {
                continue;
            };
            if k.hc_id == new {
                continue;
            }
            let old = std::mem::replace(&mut k.hc_id, new);
            if k.previous_id.is_none() && !old.is_empty() {
                k.previous_id = Some(old);
            }
            changed = true;
        }
        changed
    }

    /// Remember a speaker. `true` when anything changed. A previous id it
    /// had is kept when `known` doesn't say one.
    pub fn remember(&mut self, uuid: &str, mut known: Known) -> bool {
        if known.previous_id.is_none() {
            known.previous_id = self.speakers.get(uuid).and_then(|k| k.previous_id.clone());
        }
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

    /// TRANSITION(plugin-identity): the speaker's id now, for an id it had
    /// before (`sonos_office_1`), so an action still naming the old one (a
    /// "group with" in a rule) finds it.
    pub fn current_id_of(&self, previous: &str) -> Option<&str> {
        self.speakers
            .values()
            .find(|k| k.previous_id.as_deref() == Some(previous))
            .map(|k| k.hc_id.as_str())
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
            previous_id: None,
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

    /// TRANSITION(plugin-identity): the house's `sonos_office_1` (named
    /// "Office-1") becomes `sonos.rincon_…`, remembering the old id.
    #[test]
    fn migrate_moves_the_old_id_to_previous() {
        let mut r = Roster::default();
        r.remember(
            "RINCON_347E5C3D12E401400",
            known("sonos_office_1", "Office-1"),
        );
        r.remember(
            "RINCON_B8E9372A0C9A01400",
            known("sonos_bathroom", "Bathroom"),
        );
        assert!(r.migrate(new_id));
        let k = &r.speakers["RINCON_347E5C3D12E401400"];
        assert_eq!(k.hc_id, "sonos.rincon_347e5c3d12e401400");
        assert_eq!(k.previous_id.as_deref(), Some("sonos_office_1"));
        assert_eq!(k.name, "Office-1");
        assert_eq!(
            r.current_id_of("sonos_bathroom"),
            Some("sonos.rincon_b8e9372a0c9a01400")
        );
        // A second run (every start) changes nothing.
        let before = r.clone();
        assert!(!r.migrate(new_id));
        assert_eq!(r, before);
    }

    /// A new id that later changes again (another instance name) keeps the
    /// first previous id: that is the one core's device still has until the
    /// first rename lands.
    #[test]
    fn migrate_keeps_the_first_previous_id() {
        let mut r = Roster::default();
        r.remember("RINCON_A", known("sonos_office_1", "Office-1"));
        r.migrate(new_id);
        r.migrate(|u| local_id_of(u).map(|l| format!("sonos-2.{l}")));
        let k = &r.speakers["RINCON_A"];
        assert_eq!(k.hc_id, "sonos-2.rincon_a");
        assert_eq!(k.previous_id.as_deref(), Some("sonos_office_1"));
    }

    #[test]
    fn remembering_keeps_the_previous_id() {
        let mut r = Roster::default();
        r.remember("RINCON_A", known("sonos_office_1", "Office-1"));
        r.migrate(new_id);
        // Renamed "Study" in the Sonos app: same speaker, same id.
        assert!(r.remember("RINCON_A", known("sonos.rincon_a", "Study")));
        let k = &r.speakers["RINCON_A"];
        assert_eq!(k.hc_id, "sonos.rincon_a");
        assert_eq!(k.previous_id.as_deref(), Some("sonos_office_1"));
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
                previous_id: Some("sonos_bathroom".into()),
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

    /// TRANSITION(plugin-identity): a roster written before the new ids
    /// (no `previous_id`) still reads.
    #[test]
    fn an_old_roster_file_reads() {
        let r: Roster = serde_json::from_str(
            r#"{"speakers":{"RINCON_A":{"hc_id":"sonos_office_1","name":"Office-1","host":"10.0.0.7:1400"}}}"#,
        )
        .unwrap();
        assert_eq!(r.speakers["RINCON_A"].hc_id, "sonos_office_1");
        assert_eq!(r.speakers["RINCON_A"].previous_id, None);
    }

    #[test]
    fn the_file_is_per_plugin_beside_the_config() {
        assert_eq!(
            path_for("/etc/hc/plugins/plugin.sonos.toml", "plugin.sonos"),
            PathBuf::from("/etc/hc/plugins/.sonos-speakers.plugin.sonos.json")
        );
    }
}
