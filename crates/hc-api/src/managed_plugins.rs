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
    /// Files and folders it keeps beside its settings that are caches: what
    /// it can fetch or make again. No backup carries them. From the
    /// package's `plugin.toml`; empty for one installed before packages
    /// said (then homeCore's own list of official names is used).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache: Vec<String>,
    /// Its icon, a file beside its program (`icon.svg` or `icon.png`), from
    /// its package and checked at install (`plugin_icon`). Empty for none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    /// The icon for dark themes (`icon-dark.svg` or `icon-dark.png`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon_dark: String,
    /// Who turned containment off, while it is off: the plugin's page says
    /// so for as long as it runs that way. Empty when contained, and for a
    /// plugin that never was.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uncontained_by: String,
    /// When they did (RFC 3339).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uncontained_at: String,
}

/// The file beside `managed.toml` that keeps each installed plugin's
/// containment choice: `{"plugin.x": true}`.
///
/// `managed.toml` says it too (`contained`), but a homeCore from before
/// containment rewrites that file without the field, and a house that ran
/// one for a day came back with every contained plugin uncontained and
/// nothing said. This file such a homeCore never touches, and a contained
/// plugin cannot write it (it is not in any plugin's folder). When the two
/// disagree the plugin runs contained.
pub const CONTAINMENT_FILE: &str = "containment.json";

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

/// The installed records in `<config_plugins_dir>/managed.toml`, read and
/// nothing else: for a backup, which must not move an unusable list aside
/// the way [`ManagedPluginStore::load`] does. No file is no records.
pub fn read_records(config_plugins_dir: &std::path::Path) -> Result<Vec<ManagedRecord>, String> {
    let path = config_plugins_dir.join("managed.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str::<ManagedDoc>(&text)
            .map(|doc| doc.records)
            .map_err(|e| format!("{} is not valid: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{} could not be read: {e}", path.display())),
    }
}

/// File-backed store; all mutations persist immediately.
pub struct ManagedPluginStore {
    path: PathBuf,
    /// Set when the file on disk is unusable and still in place: nothing is
    /// written over it.
    blocked: Option<String>,
    doc: RwLock<ManagedDoc>,
    /// Plugins `managed.toml` and the containment file disagreed about when
    /// this was loaded, each with what `managed.toml` said. They are
    /// contained here; [`Self::reconcile_containment`] saves that.
    disagreed: Vec<(String, bool)>,
    /// Why the containment file could not be used, when it is there and
    /// could not be.
    choices_unusable: Option<String>,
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
        // The containment choices kept apart from the list. Where they
        // disagree with it, contained wins.
        let mut doc = doc;
        let mut disagreed = Vec::new();
        let mut choices_unusable = None;
        let choices_path = path.with_file_name(CONTAINMENT_FILE);
        match std::fs::read(&choices_path) {
            Ok(bytes) => {
                match serde_json::from_slice::<std::collections::BTreeMap<String, bool>>(&bytes) {
                    Ok(choices) => {
                        for rec in &mut doc.records {
                            if let Some(kept) = choices.get(&rec.id) {
                                if *kept != rec.contained {
                                    disagreed.push((rec.id.clone(), rec.contained));
                                    rec.contained = true;
                                }
                            }
                        }
                    }
                    Err(e) => choices_unusable = Some(format!("it is not valid: {e}")),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => choices_unusable = Some(format!("it could not be read: {e}")),
        }
        Self {
            path,
            doc: RwLock::new(doc),
            blocked,
            disagreed,
            choices_unusable,
        }
    }

    /// Where the containment choices are kept, beside the list.
    pub fn containment_path(&self) -> PathBuf {
        self.path.with_file_name(CONTAINMENT_FILE)
    }

    /// Once, when homeCore starts: save what loading settled about
    /// containment (both files then agree again) and say what was found.
    /// Returns the plugins kept contained against what `managed.toml` said.
    pub fn reconcile_containment(&self) -> Vec<String> {
        if let Some(why) = &self.choices_unusable {
            tracing::warn!(
                file = %self.containment_path().display(),
                "The record of which plugins run contained ({}) can't be used: {why}. \
                 homeCore goes by the list of installed plugins ({}) alone at this start, \
                 and writes the record anew from it. If homeCore ran as a version before \
                 0.3.25 since it was last right, check each uploaded plugin's containment \
                 on its page",
                self.containment_path().display(),
                self.path.display()
            );
        }
        for (id, listed) in &self.disagreed {
            tracing::warn!(
                plugin_id = %id,
                "{id} is kept contained: the list of installed plugins ({}) says it {}, and \
                 the record of containment choices ({}) says it {}. The two differ after \
                 homeCore ran as a version before 0.3.25 (which drops the choice from the \
                 list) or after a backup was restored. When they differ the plugin runs \
                 contained; an admin can turn that off on its page",
                self.path.display(),
                if *listed { "is contained" } else { "is not" },
                self.containment_path().display(),
                if *listed { "is not" } else { "is contained" },
            );
        }
        let stale = !self.containment_path().is_file() && !self.records().is_empty();
        if !self.disagreed.is_empty() || self.choices_unusable.is_some() || stale {
            if let Err(e) = self.persist() {
                tracing::warn!(
                    error = %e,
                    "Could not save the containment choices to {} and {} ({e}). They hold \
                     for this run; homeCore settles them again at its next start",
                    self.path.display(),
                    self.containment_path().display()
                );
            }
        }
        self.disagreed.iter().map(|(id, _)| id.clone()).collect()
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
    ///
    /// `by` is who did it: kept with the time while containment is off, and
    /// forgotten when it is back on.
    pub fn set_contained(&self, id: &str, contained: bool, by: &str) -> std::io::Result<bool> {
        {
            let mut doc = self.doc.write().unwrap();
            let Some(rec) = doc.records.iter_mut().find(|r| r.id == id) else {
                return Ok(false);
            };
            rec.contained = contained;
            if contained {
                rec.uncontained_by.clear();
                rec.uncontained_at.clear();
            } else {
                rec.uncontained_by = by.to_string();
                rec.uncontained_at = chrono::Utc::now().to_rfc3339();
            }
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
        // The containment choices first, kept in step with the list: if
        // only one of the two writes lands, a plugin newly contained is
        // contained (the two disagree), and one newly released stays
        // contained until the change is made again. Never the reverse.
        let choices: std::collections::BTreeMap<&str, bool> = doc
            .records
            .iter()
            .map(|r| (r.id.as_str(), r.contained))
            .collect();
        let json = serde_json::to_vec_pretty(&choices).map_err(std::io::Error::other)?;
        crate::config_writer::write_atomic(&self.path.with_file_name(CONTAINMENT_FILE), &json)?;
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

        assert!(reloaded
            .set_contained("plugin.shelly", false, "user:kim")
            .unwrap());
        // Who turned it off is kept while it is off, and forgotten after.
        let off = reloaded.record("plugin.shelly").unwrap();
        assert_eq!(off.uncontained_by, "user:kim");
        assert!(!off.uncontained_at.is_empty());
        assert!(reloaded
            .set_contained("plugin.shelly", true, "user:kim")
            .unwrap());
        assert!(reloaded
            .record("plugin.shelly")
            .unwrap()
            .uncontained_by
            .is_empty());
        assert!(reloaded
            .set_contained("plugin.shelly", false, "user:kim")
            .unwrap());
        assert!(
            !reloaded
                .set_contained("plugin.static", true, "user:kim")
                .unwrap(),
            "not a managed record"
        );
        let again = ManagedPluginStore::load(dir);
        assert!(!again.record("plugin.shelly").unwrap().contained);
        // Turning it off keeps what it asks for, for when it is turned on.
        assert_eq!(again.record("plugin.shelly").unwrap().listen, vec![8123]);
    }

    /// A homeCore from before containment rewrites `managed.toml` without
    /// the choice. Back on this one, a plugin that was contained still is:
    /// the choice is kept in a file of its own that the older version never
    /// writes, and when the two disagree the plugin runs contained. It used
    /// to come back uncontained, with nothing said.
    #[test]
    fn a_contained_plugin_stays_contained_after_an_older_homecore_rewrote_the_list() {
        let dir = tmp_dir();
        let store = ManagedPluginStore::load(dir.clone());
        for (id, contained) in [("plugin.shelly", true), ("plugin.hue", false)] {
            store
                .install(ManagedRecord {
                    id: id.into(),
                    source: "local".into(),
                    contained,
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(store.reconcile_containment().is_empty());
        let list = dir.join("managed.toml");
        let with_choice = std::fs::read_to_string(&list).unwrap();
        assert!(with_choice.contains("contained = true"));

        // What 0.3.24 writes back: the same list, without the field.
        std::fs::write(&list, with_choice.replace("contained = true\n", "")).unwrap();
        let back = ManagedPluginStore::load(dir.clone());
        assert!(back.record("plugin.shelly").unwrap().contained);
        assert!(!back.record("plugin.hue").unwrap().contained);
        // Said once at start, and the list is put right again.
        assert_eq!(
            back.reconcile_containment(),
            vec!["plugin.shelly".to_string()]
        );
        assert!(std::fs::read_to_string(&list)
            .unwrap()
            .contains("contained = true"));
        assert!(ManagedPluginStore::load(dir.clone())
            .reconcile_containment()
            .is_empty());

        // An admin's change is kept in both, so turning it off holds.
        assert!(back
            .set_contained("plugin.shelly", false, "user:kim")
            .unwrap());
        let off = ManagedPluginStore::load(dir.clone());
        assert!(!off.record("plugin.shelly").unwrap().contained);
        assert!(off.reconcile_containment().is_empty());
        // The other way round (the list says contained, the choices do not,
        // as after restoring an older backup's list): contained.
        std::fs::write(dir.join(CONTAINMENT_FILE), r#"{"plugin.hue": true}"#).unwrap();
        let differs = ManagedPluginStore::load(dir.clone());
        assert!(differs.record("plugin.hue").unwrap().contained);
        // A choices file that cannot be used is said, and written anew from
        // the list; an uninstalled plugin leaves it.
        std::fs::write(dir.join(CONTAINMENT_FILE), "not json").unwrap();
        let broken = ManagedPluginStore::load(dir.clone());
        assert!(broken.reconcile_containment().is_empty());
        broken.uninstall("plugin.hue").unwrap();
        let choices: std::collections::BTreeMap<String, bool> =
            serde_json::from_slice(&std::fs::read(dir.join(CONTAINMENT_FILE)).unwrap()).unwrap();
        assert_eq!(choices.keys().collect::<Vec<_>>(), vec!["plugin.shelly"]);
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
                cache: vec![],
                icon: String::new(),
                icon_dark: String::new(),
                uncontained_by: String::new(),
                uncontained_at: String::new(),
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
