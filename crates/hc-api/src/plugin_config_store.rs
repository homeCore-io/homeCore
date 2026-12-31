//! Core-owned store for plugin configuration files.
//!
//! Historically each plugin's config lived *inside* the plugin's own directory
//! (`plugins/hc-<name>/config/config.toml`) and was passed to the plugin as
//! `argv[1]`.  That location is fragile: a fetch+uncompress upgrade of a plugin
//! can clobber it, and there was no single place the API, the editor, and an
//! operator editing a file all agreed on.
//!
//! `PluginConfigStore` gives each plugin one authoritative config file under a
//! core-owned directory (`{base}/config/plugins/<plugin_id>.toml`).  The
//! supervisor passes that path as `argv[1]`, so plugins keep reading a file
//! exactly as before — only the *location* moved out of the plugin's tree.
//!
//! Since core 0.3.26 a plugin homeCore installs keeps everything of its own
//! in one folder, its settings included:
//!
//! ```text
//! plugins/<id>/
//!   <version>/            its program and screens (replaced by an update)
//!   data/                 everything it reads and writes
//!     config/<id>.toml    its settings; its lock, device list and files
//!                         folder sit beside it, where plugins put them
//!     logs/               its log files (the SDK writes them two levels up
//!                         from the settings file, in `logs/`)
//!     tmp/                its temporary files
//! ```
//!
//! [`PluginConfigStore::path_for`] answers with that file when it is there
//! and with the shared folder's otherwise, so everything that asks finds a
//! plugin's settings wherever they are: an installed plugin's in its folder,
//! and in `config/plugins/` those of a plugin listed in homecore.toml by
//! hand, of one placed on a plugin runtime (core only keeps its settings),
//! and of an installed plugin not yet moved ([`crate::plugin_layout`]).
//! `managed.toml`, the list of installed plugins, stays in `config/plugins/`
//! and is in no plugin's folder.
//!
//! Like [`crate::rule_file_store::RuleFileStore`], operations are synchronous
//! blocking I/O — config files are tiny, so this is safe to call directly from
//! async contexts.  Writes go through [`crate::config_writer::write_atomic`]
//! (temp file + rename) so a reader (or a future file watcher) never observes a
//! half-written file.

use crate::config_writer::write_atomic;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The canonical store for plugin config files.
#[derive(Clone)]
pub struct PluginConfigStore {
    dir: PathBuf,
    /// The install root (`{base}/plugins`), under which an installed plugin
    /// keeps its own folder. `None` for a source of the shared folder alone.
    plugins_dir: Option<PathBuf>,
}

/// The folder inside `plugins/<id>/` that holds everything the plugin reads
/// and writes. Beside its version folders, so an update leaves it alone.
pub const DATA_DIR_NAME: &str = "data";
/// The folder inside that which holds its settings file. Named so that the
/// SDKs' `logs/` (two levels up from the settings file) lands in `data/`.
pub const CONFIG_DIR_NAME: &str = "config";

/// A plugin's own folder for what it reads and writes: `<plugins_dir>/<id>/data`.
pub fn plugin_data_dir(plugins_dir: &Path, id: &str) -> PathBuf {
    plugins_dir.join(slug(id)).join(DATA_DIR_NAME)
}

/// Where an installed plugin's settings file is:
/// `<plugins_dir>/<id>/data/config/<id>.toml`.
pub fn own_config_path(plugins_dir: &Path, id: &str) -> PathBuf {
    plugin_data_dir(plugins_dir, id)
        .join(CONFIG_DIR_NAME)
        .join(format!("{}.toml", slug(id)))
}

impl PluginConfigStore {
    /// Create a store rooted at `dir` (typically `{base}/config/plugins`).
    /// Does not touch the filesystem; the directory is created lazily on first
    /// write/import.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            plugins_dir: None,
        }
    }

    /// Also look in each installed plugin's own folder under `plugins_dir`
    /// (`{base}/plugins`), which is where an installed plugin's settings are.
    pub fn with_plugin_folders(mut self, plugins_dir: impl Into<PathBuf>) -> Self {
        self.plugins_dir = Some(plugins_dir.into());
        self
    }

    /// For a home folder: `{base}/config/plugins` and `{base}/plugins`.
    pub fn for_home(base: &Path) -> Self {
        Self::new(base.join("config").join("plugins")).with_plugin_folders(base.join("plugins"))
    }

    /// The install root this source looks for plugin folders under.
    pub fn plugins_dir(&self) -> Option<&Path> {
        self.plugins_dir.as_deref()
    }

    /// The settings file in a plugin's own folder, whether or not it is
    /// there. `None` for a source of the shared folder alone.
    pub fn own_path_for(&self, plugin_id: &str) -> Option<PathBuf> {
        // An id is a folder name here: never one that leads elsewhere.
        if plugin_id.is_empty() || plugin_id.starts_with('.') {
            return None;
        }
        self.plugins_dir
            .as_deref()
            .map(|d| own_config_path(d, plugin_id))
    }

    /// The settings file in the shared folder, whether or not it is there.
    pub fn shared_path_for(&self, plugin_id: &str) -> PathBuf {
        self.dir.join(format!("{}.toml", slug(plugin_id)))
    }

    /// Whether the plugin's settings are in its own folder.
    pub fn in_own_folder(&self, plugin_id: &str) -> bool {
        self.own_path_for(plugin_id).is_some_and(|p| p.is_file())
    }

    /// Write a plugin's settings into its own folder, making the folder.
    /// Where a new install's first settings go.
    pub fn write_own(&self, plugin_id: &str, raw: &str) -> Result<PathBuf> {
        let path = self
            .own_path_for(plugin_id)
            .context("this source has no plugin folders to write into")?;
        write_atomic(&path, raw.as_bytes()).with_context(|| format!("write {}", path.display()))?;
        Ok(path)
    }

    /// Every plugin settings file there is, as (plugin id, path): each
    /// installed plugin's own, then those of the shared folder that no
    /// plugin folder answers for. `managed.toml` is not one.
    pub fn all(&self) -> std::io::Result<Vec<(String, PathBuf)>> {
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        if let Some(plugins_dir) = &self.plugins_dir {
            match std::fs::read_dir(plugins_dir) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let Ok(id) = entry.file_name().into_string() else {
                            continue;
                        };
                        let path = own_config_path(plugins_dir, &id);
                        if slug(&id) == id && path.is_file() {
                            found.push((id, path));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        match std::fs::read_dir(&self.dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(id) = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.strip_suffix(".toml"))
                        .filter(|id| !id.starts_with('.') && *id != "managed")
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    if path.is_file() && !found.iter().any(|(f, _)| *f == id) {
                        found.push((id, path));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        found.sort();
        Ok(found)
    }

    /// The directory holding the config files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Canonical path for a plugin's config file: `{dir}/<slug(id)>.toml`.
    ///
    /// The id is slugged defensively so it can never escape `dir` (path
    /// separators and other unusual characters collapse to `_`).  Ordinary
    /// dotted ids like `plugin.yolink` map to `plugin.yolink.toml` unchanged.
    ///
    /// A plugin with settings in its own folder
    /// (`plugins/<id>/data/config/<id>.toml`) is answered with those: that
    /// file being there is what says the plugin lives in its own folder.
    pub fn path_for(&self, plugin_id: &str) -> PathBuf {
        match self.own_path_for(plugin_id) {
            Some(own) if own.is_file() => own,
            _ => self.shared_path_for(plugin_id),
        }
    }

    /// Whether a central config file already exists for this plugin.
    pub fn exists(&self, plugin_id: &str) -> bool {
        self.path_for(plugin_id).exists()
    }

    /// Read the raw TOML text for a plugin.
    pub fn read(&self, plugin_id: &str) -> Result<String> {
        let path = self.path_for(plugin_id);
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
    }

    /// Atomically write raw TOML text for a plugin, creating the directory if
    /// needed.
    pub fn write(&self, plugin_id: &str, raw: &str) -> Result<()> {
        let path = self.path_for(plugin_id);
        write_atomic(&path, raw.as_bytes()).with_context(|| format!("write {}", path.display()))
    }

    /// Delete a plugin's config file. `Ok(false)` if there was nothing there.
    ///
    /// Uninstall used to leave this behind. Nothing in core removed it, so a
    /// removed plugin kept its bridge host, its credentials and every device
    /// row it had been given — and reinstalling silently adopted them, which
    /// looks like the new install arriving pre-broken.
    ///
    /// Goes through [`Self::path_for`] rather than joining a name directly, so
    /// the same slugging that stops `../../etc/passwd` becoming a read also
    /// stops it becoming a *delete*.
    ///
    /// Both places are cleared: the plugin's own folder and the shared one,
    /// where a copy from before it had a folder may still be.
    pub fn remove(&self, plugin_id: &str) -> Result<bool> {
        let mut gone = false;
        for path in self
            .own_path_for(plugin_id)
            .into_iter()
            .chain([self.shared_path_for(plugin_id)])
        {
            match std::fs::remove_file(&path) {
                Ok(()) => gone = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("remove {}", path.display())),
            }
        }
        Ok(gone)
    }

    /// One-time import: byte-copy `legacy` into the canonical location **iff**
    /// no central file exists yet.  Returns `Ok(true)` if a copy was made,
    /// `Ok(false)` if the central file already existed (idempotent — the central
    /// copy is always authoritative once present).
    ///
    /// A raw byte copy preserves the operator's comments, formatting, and
    /// secret values exactly.
    pub fn import_legacy(&self, plugin_id: &str, legacy: &Path) -> Result<bool> {
        if self.exists(plugin_id) {
            return Ok(false);
        }
        let bytes = std::fs::read(legacy)
            .with_context(|| format!("read legacy config {}", legacy.display()))?;
        let dest = self.shared_path_for(plugin_id);
        write_atomic(&dest, &bytes).with_context(|| format!("write {}", dest.display()))?;
        Ok(true)
    }
}

/// Gives a plugin config with a `[homecore]` table, but no broker password
/// there, one of its own, keeping the rest of the file as it is. `Ok(true)`
/// when one was added.
///
/// A config written before installs minted passwords, or by hand, has none.
/// While the broker is anonymous and loopback-only that never shows; the
/// moment it asks for logins (opened to the network for ESPresense nodes, a
/// runtime) the broker turns the plugin away, and nothing would ever give it
/// one: a reinstall keeps the config it finds. The broker checks a plugin's
/// login against this same file, so the new password is good at once.
pub fn ensure_broker_password(path: &Path) -> Result<bool> {
    let _edit = crate::config_writer::plugin_config_lock();
    let _file = crate::config_writer::lock_plugin_config_file(path);
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("{} isn't valid TOML", path.display()))?;
    let Some(hc) = doc.get_mut("homecore").and_then(|t| t.as_table_like_mut()) else {
        return Ok(false);
    };
    let has = hc
        .get("password")
        .and_then(|p| p.as_str())
        .is_some_and(|p| !p.is_empty());
    if has {
        return Ok(false);
    }
    let password = uuid::Uuid::new_v4().simple().to_string();
    hc.insert("password", toml_edit::value(password));
    write_atomic(path, doc.to_string().as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(true)
}

/// Collapse anything that isn't a safe filename character to `_`, guaranteeing
/// the result stays a single path component inside the store directory.
///
/// `pub(crate)` so the uninstall path can slug a plugin id the same way before
/// deleting its *binary* directory. Two different sanitisers guarding two
/// deletes that take the same untrusted id is how one of them ends up weaker.
pub(crate) fn slug(id: &str) -> String {
    id.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => c,
            _ => '_',
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_without_a_broker_password_is_given_one_once() {
        let dir = std::env::temp_dir().join(format!("hc-cfg-pw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plugin.zwave.toml");
        let before = "# mine\n[homecore]\nbroker_host = \"127.0.0.1\"\nplugin_id = \"plugin.zwave\"\n\n[server]\nurl = \"ws://x:3000\"\n";
        std::fs::write(&path, before).unwrap();
        assert!(ensure_broker_password(&path).unwrap());
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with("# mine\n"), "the rest kept: {after}");
        assert!(after.contains("url = \"ws://x:3000\""));
        let doc: toml::Value = toml::from_str(&after).unwrap();
        let pw = doc["homecore"]["password"].as_str().unwrap().to_string();
        assert_eq!(pw.len(), 32);
        // Once: one that has a password keeps it.
        assert!(!ensure_broker_password(&path).unwrap());
        assert!(std::fs::read_to_string(&path).unwrap().contains(&pw));
        // An empty one counts as none.
        std::fs::write(&path, "[homecore]\npassword = \"\"\n").unwrap();
        assert!(ensure_broker_password(&path).unwrap());
        // Not a homeCore plugin config, or no file: left alone.
        std::fs::write(&path, "[server]\nurl = \"x\"\n").unwrap();
        assert!(!ensure_broker_password(&path).unwrap());
        assert!(!ensure_broker_password(&dir.join("none.toml")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn path_for_maps_dotted_id_and_sanitizes_separators() {
        let store = PluginConfigStore::new("/tmp/hc-cfg");
        assert_eq!(
            store.path_for("plugin.yolink"),
            PathBuf::from("/tmp/hc-cfg/plugin.yolink.toml")
        );
        // A separator or traversal attempt can never leave the store dir.
        let evil = store.path_for("../../etc/passwd");
        assert_eq!(evil.parent().unwrap(), Path::new("/tmp/hc-cfg"));
        assert!(!evil.to_string_lossy().contains('/') || evil.starts_with("/tmp/hc-cfg"));
    }

    #[test]
    fn write_then_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = PluginConfigStore::new(dir.path());
        let body = "[homecore]\npassword = \"s3cr3t\"\n# keep me\n";
        store.write("plugin.hue", body).unwrap();
        assert_eq!(store.read("plugin.hue").unwrap(), body);
        // No partial/tmp file left behind by the atomic write.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "atomic write left a tmp file");
    }

    #[test]
    fn remove_deletes_the_config_and_is_idempotent() {
        // Uninstall left this file behind, so a reinstall silently adopted the
        // removed plugin's bridge host, credentials and device rows.
        let dir = tempfile::tempdir().unwrap();
        let store = PluginConfigStore::new(dir.path());
        store
            .write("plugin.caseta", "[caseta]\nhost = \"10.0.0.5\"\n")
            .unwrap();
        assert!(store.exists("plugin.caseta"));

        assert!(
            store.remove("plugin.caseta").unwrap(),
            "first remove deletes"
        );
        assert!(!store.exists("plugin.caseta"));
        // Uninstalling something already gone is not an error — the handler
        // reports what it removed rather than failing the whole operation.
        assert!(
            !store.remove("plugin.caseta").unwrap(),
            "second remove is a no-op"
        );
    }

    #[test]
    fn remove_cannot_escape_the_store_directory() {
        // The id arrives in a URL path. A delete that joined it raw would let
        // `../../` reach outside the store; slugging keeps it one component.
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("passwd");
        std::fs::write(&victim, "do not delete me").unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = PluginConfigStore::new(dir.path());
        let _ = store.remove("../../../../../../../../..{}/passwd");

        assert!(
            victim.exists(),
            "traversal in a plugin id must not delete outside the store"
        );
    }

    #[test]
    fn import_legacy_copies_when_absent_then_is_idempotent() {
        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy = legacy_dir.path().join("config.toml");
        let original = "[yolink]\nmode = \"local\"\n# operator comment\n";
        std::fs::write(&legacy, original).unwrap();

        let store_dir = tempfile::tempdir().unwrap();
        let store = PluginConfigStore::new(store_dir.path());

        // First import copies byte-for-byte.
        assert!(store.import_legacy("plugin.yolink", &legacy).unwrap());
        assert_eq!(store.read("plugin.yolink").unwrap(), original);

        // A subsequent legacy edit must NOT overwrite the now-authoritative
        // central copy; import is a no-op once the central file exists.
        std::fs::write(&legacy, "changed = true\n").unwrap();
        assert!(!store.import_legacy("plugin.yolink", &legacy).unwrap());
        assert_eq!(store.read("plugin.yolink").unwrap(), original);
    }

    #[test]
    fn import_legacy_reports_missing_source() {
        let store_dir = tempfile::tempdir().unwrap();
        let store = PluginConfigStore::new(store_dir.path());
        let err = store.import_legacy("plugin.ghost", Path::new("/no/such/file.toml"));
        assert!(err.is_err());
    }
}
