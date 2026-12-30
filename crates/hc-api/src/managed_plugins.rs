//! The **managed-plugin store** — the runtime-mutable plugin set that layers
//! over the static `[[plugins]]` blocks in `homecore.toml`. Persisted as
//! `config/plugins/managed.toml`. Backs plugin install / uninstall (Phase A+).
//!
//! Two parts:
//! - `[[managed]]` **records** — plugins added at runtime (installed from the
//!   registry, or added manually). Empty until the install pipeline lands.
//! - `removed` **tombstones** — ids that were uninstalled. Because a plugin can
//!   also be declared statically in `homecore.toml` (which we do NOT rewrite —
//!   it holds operator comments + is the dev source), a tombstone is how an
//!   uninstall of a *static* plugin sticks: boot subtracts tombstoned ids, so it
//!   doesn't respawn. Re-installing / re-adding clears the tombstone.
//!
//! The effective plugin set at boot is: `static ∪ records − removed`, with
//! records winning on id collision.

use std::path::PathBuf;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

/// One installed/added plugin. Mirrors a static `[[plugins]]` entry plus
/// provenance (where it came from + which version).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManagedRecord {
    /// The instance: its plugin id, broker login and config file name.
    pub id: String,
    /// The package it was installed from (`plugin.zwave`), when that isn't
    /// `id`: a second copy of a package (`plugin.zwave-2`), or a package of
    /// the same name from another publisher. See [`Self::package`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub package: String,
    /// The name people see. The operator can change it.
    #[serde(default)]
    pub name: String,
    /// `registry` | `local`.
    #[serde(default)]
    pub source: String,
    /// Who published what is installed: the registry's signing key id for a
    /// registry install (`prod-1`), `local` for an uploaded package. An
    /// install over this plugin must come from the same publisher, so a
    /// package that merely uses the same id can't take over its login and
    /// devices. Empty on records made before publishers were kept: the next
    /// install over it sets it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publisher: String,
    #[serde(default)]
    pub version: String,
    /// Absolute path to the plugin binary.
    #[serde(default)]
    pub binary: String,
    /// Absolute path to the plugin's operator config file.
    #[serde(default)]
    pub config: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub installed_at: String,
    /// MQTT topic branches outside `homecore/` it owns, from its package
    /// (`plugin.toml` `topics`). Kept here, where core writes, so a plugin
    /// cannot give itself more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<String>,
    /// Whether it runs kept to its own folder (`hc-sandbox`). On for a
    /// package that did not come from homeCore's registry, unless an admin
    /// turned it off ([`ManagedPluginStore::set_contained`]); off, as ever,
    /// for homeCore's own and for a record made before containment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub contained: bool,
    /// TCP ports its package asks to listen on (`plugin.toml` `listen`).
    /// Like `topics`, kept where core writes so a plugin cannot add its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen: Vec<u16>,
    /// Device files its package asks for (`plugin.toml` `devices`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
}

impl ManagedRecord {
    /// The package this instance runs: `package`, or its own id for the
    /// first (and every record made before instances).
    pub fn package(&self) -> &str {
        if self.package.is_empty() {
            &self.id
        } else {
            &self.package
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ManagedDoc {
    /// Uninstalled ids — suppress a still-declared static plugin on boot.
    #[serde(default)]
    removed: Vec<String>,
    /// Runtime-added plugin records.
    #[serde(default, rename = "managed")]
    records: Vec<ManagedRecord>,
    /// Names the operator gave plugins, by id.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    names: std::collections::BTreeMap<String, String>,
}

/// File-backed store; all mutations persist immediately.
pub struct ManagedPluginStore {
    path: PathBuf,
    /// Set when the file on disk is unusable and still in place: nothing is
    /// written over it.
    blocked: Option<String>,
    doc: RwLock<ManagedDoc>,
}

impl ManagedPluginStore {
    /// Load `<config_plugins_dir>/managed.toml`. No file is a house with
    /// nothing installed yet: an empty store.
    ///
    /// A file that is there but cannot be read or understood is something
    /// else, and used to be treated the same: every installed plugin was
    /// silently gone at that start, and the next install, rename or switch
    /// wrote the near-empty list over the old one. Now it is said, at error
    /// level, and the file is moved aside (`managed.toml.unreadable-<time>`)
    /// so nothing written afterwards can destroy it. If it cannot even be
    /// moved, nothing is written at all until someone looks.
    pub fn load(config_plugins_dir: PathBuf) -> Self {
        let path = config_plugins_dir.join("managed.toml");
        let mut blocked = None;
        let doc = match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<ManagedDoc>(&text) {
                Ok(doc) => doc,
                Err(e) => {
                    blocked = Self::set_aside(&path, &format!("it is not valid: {e}"));
                    ManagedDoc::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ManagedDoc::default(),
            Err(e) => {
                blocked = Self::set_aside(&path, &format!("it could not be read: {e}"));
                ManagedDoc::default()
            }
        };
        Self {
            path,
            doc: RwLock::new(doc),
            blocked,
        }
    }

    /// Move an unusable list aside and say so. Returns why nothing may be
    /// written, when the move itself failed.
    fn set_aside(path: &std::path::Path, why: &str) -> Option<String> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let aside = path.with_file_name(format!("managed.toml.unreadable-{stamp}"));
        match std::fs::rename(path, &aside) {
            Ok(()) => {
                tracing::error!(
                    file = %path.display(), kept = %aside.display(),
                    "The list of installed plugins ({}) can't be used: {why}. homeCore starts with no installed plugins, so none of them run. The file is kept as {}: repair it and move it back, or restore a backup, then restart homeCore",
                    path.display(), aside.display()
                );
                None
            }
            Err(e) => {
                tracing::error!(
                    file = %path.display(), error = %e,
                    "The list of installed plugins ({}) can't be used: {why}. It couldn't be moved aside either ({e}), so homeCore starts with no installed plugins and will not save any change to them, to leave the file as it is. Repair or remove the file, then restart homeCore",
                    path.display()
                );
                Some(format!(
                    "{} can't be used ({why}) and couldn't be moved aside ({e}); repair or remove it and restart homeCore",
                    path.display()
                ))
            }
        }
    }

    /// Tombstoned (uninstalled) ids.
    pub fn removed_ids(&self) -> Vec<String> {
        self.doc.read().unwrap().removed.clone()
    }

    /// Runtime-added plugin records (installed / manually added).
    pub fn records(&self) -> Vec<ManagedRecord> {
        self.doc.read().unwrap().records.clone()
    }

    /// The managed record for `id`, if any.
    pub fn record(&self, id: &str) -> Option<ManagedRecord> {
        self.doc
            .read()
            .unwrap()
            .records
            .iter()
            .find(|r| r.id == id)
            .cloned()
    }

    /// Mark a plugin uninstalled: drop any managed record + tombstone the id so a
    /// still-declared static `[[plugins]]` entry is suppressed on the next boot.
    pub fn uninstall(&self, id: &str) -> std::io::Result<()> {
        {
            let mut doc = self.doc.write().unwrap();
            doc.records.retain(|r| r.id != id);
            doc.names.remove(id);
            if !doc.removed.iter().any(|r| r == id) {
                doc.removed.push(id.to_string());
            }
        }
        self.persist()
    }

    /// Turn an installed plugin on or off for good. `false` when the id isn't
    /// a managed record (a static `[[plugins]]` entry is persisted in
    /// homecore.toml instead).
    pub fn set_enabled(&self, id: &str, enabled: bool) -> std::io::Result<bool> {
        {
            let mut doc = self.doc.write().unwrap();
            let Some(rec) = doc.records.iter_mut().find(|r| r.id == id) else {
                return Ok(false);
            };
            rec.enabled = enabled;
        }
        self.persist().map(|()| true)
    }

    /// Turn containment on or off for an installed plugin. `false` when the
    /// id isn't a managed record: only an installed package has one.
    pub fn set_contained(&self, id: &str, contained: bool) -> std::io::Result<bool> {
        {
            let mut doc = self.doc.write().unwrap();
            let Some(rec) = doc.records.iter_mut().find(|r| r.id == id) else {
                return Ok(false);
            };
            rec.contained = contained;
        }
        self.persist().map(|()| true)
    }

    /// Record where an installed plugin's settings file is. `false` when the
    /// id isn't a managed record.
    pub fn set_config(&self, id: &str, config: &str) -> std::io::Result<bool> {
        {
            let mut doc = self.doc.write().unwrap();
            let Some(rec) = doc.records.iter_mut().find(|r| r.id == id) else {
                return Ok(false);
            };
            rec.config = config.to_string();
        }
        self.persist().map(|()| true)
    }

    /// Give a plugin the name people see ("Z-Wave upstairs"), whether core
    /// installed it, a runtime runs it or homecore.toml declares it. An empty
    /// name goes back to the plugin's own.
    pub fn set_name(&self, id: &str, name: &str) -> std::io::Result<()> {
        {
            let mut doc = self.doc.write().unwrap();
            let name = name.trim();
            if name.is_empty() {
                doc.names.remove(id);
            } else {
                doc.names.insert(id.to_string(), name.to_string());
            }
        }
        self.persist()
    }

    /// The name the operator gave a plugin, if any.
    pub fn name_of(&self, id: &str) -> Option<String> {
        self.doc.read().unwrap().names.get(id).cloned()
    }

    /// Whether an installed plugin is on, if it is a managed record.
    pub fn enabled_of(&self, id: &str) -> Option<bool> {
        self.doc
            .read()
            .unwrap()
            .records
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.enabled)
    }

    /// Add or replace a managed record and clear any tombstone (install / add).
    pub fn install(&self, rec: ManagedRecord) -> std::io::Result<()> {
        {
            let mut doc = self.doc.write().unwrap();
            doc.removed.retain(|r| r != &rec.id);
            doc.records.retain(|r| r.id != rec.id);
            doc.records.push(rec);
        }
        self.persist()
    }

    /// The version installed for a plugin, from what core keeps on disk —
    /// known whether or not the plugin is running, since only a running one
    /// says its own version.
    ///
    /// The install record's version first. Failing that, the version folder
    /// an install put the binary in (`plugins/<id>/<version>/<binary>`), which
    /// also covers a `[[plugins]]` entry pointed at an installed binary by
    /// hand. A plugin configured by hand anywhere else has no installed
    /// version core could know: `None`.
    pub fn installed_version(&self, id: &str, binary: &str) -> Option<String> {
        let recorded = self
            .doc
            .read()
            .unwrap()
            .records
            .iter()
            .find(|r| r.id == id)
            .map(|r| (r.version.trim().to_string(), r.binary.clone()));
        match recorded {
            Some((version, _)) if !version.is_empty() => Some(version),
            Some((_, rec_binary)) => version_from_install_path(id, &rec_binary)
                .or_else(|| version_from_install_path(id, binary)),
            None => version_from_install_path(id, binary),
        }
    }

    fn persist(&self) -> std::io::Result<()> {
        let doc = self.doc.read().unwrap();
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(why) = &self.blocked {
            return Err(std::io::Error::other(why.clone()));
        }
        let s = toml::to_string_pretty(&*doc).map_err(std::io::Error::other)?;
        // Whole or not at all: a plain write truncates first, and a full
        // disk or a kill at that moment left an empty list.
        crate::config_writer::write_atomic(&self.path, s.as_bytes())
    }
}

/// The version folder of an installed binary, `…/<id>/<version>/<binary>` as
/// `plugin_install` lays it out. Only a folder named for this plugin holding
/// one that reads as a version counts: `target/debug/hc-hue` is no install.
fn version_from_install_path(id: &str, binary: &str) -> Option<String> {
    let path = std::path::Path::new(binary);
    let version_dir = path.parent()?;
    let id_dir = version_dir.parent()?;
    if id_dir.file_name()?.to_str()? != id {
        return None;
    }
    let version = version_dir.file_name()?.to_str()?;
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    let looks_like_version = parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    looks_like_version.then(|| version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list that is there but damaged read as "nothing installed", and the
    /// next change saved that over it.
    #[test]
    fn a_damaged_list_is_kept_aside_not_written_over() {
        let dir = tmp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("managed.toml");
        std::fs::write(&file, "[[plugins]]\nid = \"plugin.hue\"\nvers").unwrap();

        let store = ManagedPluginStore::load(dir.clone());
        assert!(store.records().is_empty());
        let kept: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("managed.toml.unreadable-"))
            .collect();
        assert_eq!(kept.len(), 1, "the damaged list was not kept");
        let text = std::fs::read_to_string(dir.join(&kept[0])).unwrap();
        assert!(text.contains("plugin.hue"));

        // A later install writes a new list and leaves the kept one alone.
        store
            .install(ManagedRecord {
                id: "plugin.wled".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(std::fs::read_to_string(dir.join(&kept[0]))
            .unwrap()
            .contains("plugin.hue"));
        assert_eq!(ManagedPluginStore::load(dir).records().len(), 1);
    }

    #[test]
    fn a_stopped_plugin_still_has_its_installed_version() {
        let dir = tmp_dir();
        let store = ManagedPluginStore::load(dir.clone());
        store
            .install(ManagedRecord {
                id: "plugin.hue".into(),
                version: "0.2.7".into(),
                binary: "/home/hc/plugins/plugin.hue/0.2.7/hc-hue".into(),
                enabled: false,
                ..Default::default()
            })
            .unwrap();
        // From the record, which survives a restart.
        let reloaded = ManagedPluginStore::load(dir);
        assert_eq!(
            reloaded.installed_version("plugin.hue", "/anything"),
            Some("0.2.7".into())
        );
    }

    #[test]
    fn the_install_folder_says_the_version_when_the_record_does_not() {
        let store = ManagedPluginStore::load(tmp_dir());
        store
            .install(ManagedRecord {
                id: "plugin.roku".into(),
                binary: "/home/hc/plugins/plugin.roku/0.1.4/hc-roku".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            store.installed_version("plugin.roku", ""),
            Some("0.1.4".into())
        );
        // A `[[plugins]]` entry pointed at an installed binary, no record.
        assert_eq!(
            store.installed_version(
                "plugin.caseta",
                "plugins/plugin.caseta/0.3.0-rc.1/hc-caseta"
            ),
            Some("0.3.0-rc.1".into())
        );
    }

    #[test]
    fn a_plugin_configured_by_hand_has_no_installed_version() {
        let store = ManagedPluginStore::load(tmp_dir());
        for binary in [
            "/home/dev/homeCore/core/target/debug/hc-hue",
            "plugins/hc-hue/bin/hc-hue",
            // Another plugin's install folder is not this one's.
            "/home/hc/plugins/plugin.lutron/0.1.24/hc-hue",
            "/home/hc/plugins/plugin.hue/latest/hc-hue",
            "hc-hue",
        ] {
            assert_eq!(
                store.installed_version("plugin.hue", binary),
                None,
                "{binary}"
            );
        }
    }

    fn tmp_dir() -> PathBuf {
        let mut p = std::env::temp_dir();
        // Unique-ish without Date/rand (unavailable in some harnesses): use the
        // store's own address via a counter isn't possible here, so use PID +
        // an atomic counter.
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        p.push(format!(
            "hc-managed-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn uninstall_tombstones_and_persists_across_reload() {
        let dir = tmp_dir();
        let store = ManagedPluginStore::load(dir.clone());
        assert!(store.removed_ids().is_empty());

        store.uninstall("plugin.hue").unwrap();
        assert_eq!(store.removed_ids(), vec!["plugin.hue".to_string()]);

        // Reload from disk — tombstone survives.
        let reloaded = ManagedPluginStore::load(dir);
        assert_eq!(reloaded.removed_ids(), vec!["plugin.hue".to_string()]);
    }

    #[test]
    fn turning_an_installed_plugin_off_survives_a_reload() {
        let dir = tmp_dir();
        let store = ManagedPluginStore::load(dir.clone());
        store
            .install(ManagedRecord {
                id: "plugin.wled".into(),
                enabled: true,
                ..Default::default()
            })
            .unwrap();
        assert!(store.set_enabled("plugin.wled", false).unwrap());
        assert!(
            !store.set_enabled("plugin.static", false).unwrap(),
            "not a managed record"
        );
        let reloaded = ManagedPluginStore::load(dir);
        assert_eq!(reloaded.enabled_of("plugin.wled"), Some(false));
        assert_eq!(reloaded.enabled_of("plugin.static"), None);
    }

    /// Containment and what a package asks for are kept across a restart,
    /// and a list written before containment reads as "not contained":
    /// nothing already installed changes how it runs.
    #[test]
    fn containment_survives_a_reload_and_older_records_are_not_contained() {
        let dir = tmp_dir();
        std::fs::write(
            dir.join("managed.toml"),
            "[[managed]]\nid = \"plugin.old\"\nsource = \"local\"\npublisher = \"local\"\n",
        )
        .unwrap();
        let store = ManagedPluginStore::load(dir.clone());
        assert!(!store.record("plugin.old").unwrap().contained);

        store
            .install(ManagedRecord {
                id: "plugin.shelly".into(),
                source: "local".into(),
                contained: true,
                listen: vec![8123],
                devices: vec!["/dev/ttyUSB0".into()],
                ..Default::default()
            })
            .unwrap();
        let reloaded = ManagedPluginStore::load(dir.clone());
        let rec = reloaded.record("plugin.shelly").unwrap();
        assert!(rec.contained);
        assert_eq!(rec.listen, vec![8123]);
        assert_eq!(rec.devices, vec!["/dev/ttyUSB0".to_string()]);

        assert!(reloaded.set_contained("plugin.shelly", false).unwrap());
        assert!(
            !reloaded.set_contained("plugin.static", true).unwrap(),
            "not a managed record"
        );
        let again = ManagedPluginStore::load(dir);
        assert!(!again.record("plugin.shelly").unwrap().contained);
        // Turning it off keeps what it asks for, for when it is turned on.
        assert_eq!(again.record("plugin.shelly").unwrap().listen, vec![8123]);
    }

    #[test]
    fn install_clears_tombstone_and_records_the_plugin() {
        let dir = tmp_dir();
        let store = ManagedPluginStore::load(dir);
        store.uninstall("plugin.hue").unwrap();

        store
            .install(ManagedRecord {
                id: "plugin.hue".into(),
                package: String::new(),
                name: "Hue".into(),
                source: "registry".into(),
                publisher: "prod-1".into(),
                version: "1.0.0".into(),
                binary: "/opt/hue".into(),
                config: "/cfg/hue.toml".into(),
                enabled: true,
                installed_at: "2026-07-16".into(),
                topics: Vec::new(),
                contained: false,
                listen: Vec::new(),
                devices: Vec::new(),
            })
            .unwrap();

        assert!(
            store.removed_ids().is_empty(),
            "install clears the tombstone"
        );
        let recs = store.records();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "plugin.hue");
    }
}
