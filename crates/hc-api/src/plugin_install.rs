//! Plugin **install pipeline** (Phase B). Unpacks a `.tar.zst` artifact, installs
//! the binary under `HOMECORE_HOME/plugins/<id>/<version>/`, mints an MQTT
//! credential + seeds operator config, and produces a managed-plugin record for
//! the caller to persist. Activation is on the next core start (dynamic spawn is
//! a follow-up).
//!
//! In Phase B the artifact is a local path; the remote registry (Phase C) hands
//! this the same on-disk `.tar.zst`, so the pipeline is unchanged.
//!
//! Artifact layout (`.tar.zst`):
//! ```text
//!   plugin.toml        # the manifest below
//!   hc-<name>          # the plugin binary (name from manifest.binary)
//!   config.default.toml  # optional seed operator config (manifest.default_config)
//! ```

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::managed_plugins::ManagedRecord;
use crate::plugin_config_store::PluginConfigStore;

/// A request to spawn a just-installed plugin into the running supervisor
/// (dynamic activation — no restart). The install handler sends this to a
/// listener in `main.rs` that owns the supervisor handles (which live in the
/// binary crate, out of reach of hc-api).
#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    pub id: String,
    pub binary: String,
    pub config: String,
    pub enabled: bool,
}

/// The `plugin.toml` manifest inside an artifact.
#[derive(Debug, Clone, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    /// Binary filename within the archive.
    pub binary: String,
    /// Optional seed operator-config filename within the archive.
    #[serde(default)]
    pub default_config: Option<String>,
    /// The plugin's own screens: a folder within the archive, installed
    /// beside the binary as `ui/`, where the SDK serves them from.
    #[serde(default)]
    pub ui: Option<String>,
    /// The package runs once per homeCore (the Assistant): no second copy.
    #[serde(default)]
    pub single_instance: bool,
    /// MQTT topic branches outside `homecore/` it owns (`espresense`), for
    /// devices that speak only their own topics. One plugin per branch: a
    /// copy of the package owns each with its mark (`espresense-2`).
    #[serde(default)]
    pub topics: Vec<String>,
    /// TCP ports it listens on (an Ecowitt receiver's 8090; `0` for "a free
    /// port the system picks"). A contained plugin may listen on these and no
    /// others; the admin is shown them at install.
    #[serde(default)]
    pub listen: Vec<u16>,
    /// Device files it opens (`/dev/ttyUSB0` for a radio stick). A contained
    /// plugin may open these and no others under `/dev`.
    #[serde(default)]
    pub devices: Vec<String>,
    /// Files and folders it keeps beside its settings that are caches: what
    /// it fetches or makes again (`.weather-files`). No backup carries them.
    #[serde(default)]
    pub cache: Vec<String>,
    /// Its icon: a file at the top of the archive, SVG or PNG. Checked and
    /// copied beside the binary (`plugin_icon`); a bad one is left out.
    #[serde(default)]
    pub icon: Option<String>,
    /// The icon for dark themes.
    #[serde(default)]
    pub icon_dark: Option<String>,
}

/// Refuse a package whose `cache` names anything but files or folders right
/// beside its settings: one plain name each, never its settings file.
pub fn check_cache(id: &str, cache: &[String]) -> Result<()> {
    if cache.len() > MAX_ASKS {
        bail!(
            "plugin.toml: `cache` names {} files; at most {MAX_ASKS}",
            cache.len()
        );
    }
    let plain = |n: &str| {
        !n.is_empty()
            && n != "."
            && n != ".."
            && n.len() <= 255
            && !n.contains(['/', '\\', '\0'])
            && !n.ends_with(".toml")
    };
    if let Some(bad) = cache.iter().find(|n| !plain(n)) {
        bail!(
            "plugin.toml: `cache` entry {bad:?} is not the name of a file or folder beside \
             {id}'s settings: one name, no path, and not a settings file"
        );
    }
    Ok(())
}

/// The most ports or devices one package may ask for: more is a mistake or
/// an attempt to ask for everything.
const MAX_ASKS: usize = 32;

/// Refuse a package whose `listen` or `devices` is not what those are.
pub fn check_asks(listen: &[u16], devices: &[String]) -> Result<()> {
    if listen.len() > MAX_ASKS {
        bail!(
            "plugin.toml: `listen` names {} ports; at most {MAX_ASKS}",
            listen.len()
        );
    }
    if devices.len() > MAX_ASKS {
        bail!(
            "plugin.toml: `devices` names {} devices; at most {MAX_ASKS}",
            devices.len()
        );
    }
    if let Some(bad) = devices.iter().find(|d| !hc_sandbox::valid_device_path(d)) {
        bail!(
            "plugin.toml: `devices` entry {bad:?} is not a device: it must be a file under \
             /dev, named in full (/dev/ttyUSB0)"
        );
    }
    Ok(())
}

/// What a source's index said a version asks for beyond its own folder: what
/// the person installing was shown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedAsks {
    #[serde(default)]
    pub devices: Vec<String>,
    #[serde(default)]
    pub listen: Vec<u16>,
}

/// Refuse a package that asks for a port or a device its source's index did
/// not list: what was agreed to is what the index said.
pub fn check_asks_listed(listed: &ListedAsks, listen: &[u16], devices: &[String]) -> Result<()> {
    let ports: Vec<String> = listen
        .iter()
        .filter(|p| !listed.listen.contains(p))
        .map(|p| format!("port {p}"))
        .collect();
    let devs: Vec<String> = devices
        .iter()
        .filter(|d| !listed.devices.contains(d))
        .cloned()
        .collect();
    let more: Vec<String> = ports.into_iter().chain(devs).collect();
    if !more.is_empty() {
        bail!(
            "the package asks for more than its listing said it would ({}), so it was not \
             installed. Its publisher has to release it again with a listing that matches",
            more.join(", ")
        );
    }
    Ok(())
}

/// The folder under `plugins/<id>/` that is the plugin's own to write in:
/// its settings, what it keeps, its logs, and `tmp/`. Beside its version
/// folders, so an uninstall takes it and an update does not
/// ([`remove_old_versions`]).
pub use crate::plugin_config_store::{plugin_data_dir, DATA_DIR_NAME};

/// Where + how core installs plugins. Built once from config in `main.rs` and
/// held on `AppState`.
#[derive(Clone)]
pub struct InstallContext {
    /// `HOMECORE_HOME/plugins` — install root for binaries.
    pub plugins_dir: PathBuf,
    /// `HOMECORE_HOME/config/plugins` — the central operator-config store.
    pub config_plugins_dir: PathBuf,
    /// Broker coordinates written into the generated `[homecore]` bootstrap.
    pub broker_host: String,
    pub broker_port: u16,
    /// Topic branches declared by `[[plugins]] topics` in homecore.toml, for
    /// plugins that aren't installed packages: they own their branch before
    /// any install does, as the broker sees it.
    pub listed_topics: Vec<(String, Vec<String>)>,
}

impl InstallContext {
    /// Where plugin settings are found: each installed plugin's own folder,
    /// and the shared folder for the rest.
    pub fn config_store(&self) -> PluginConfigStore {
        PluginConfigStore::new(self.config_plugins_dir.clone())
            .with_plugin_folders(self.plugins_dir.clone())
    }
}

/// The result of an install — the record to persist + whether existing operator
/// config was preserved (reinstall).
pub struct InstallOutcome {
    pub record: ManagedRecord,
    pub reinstall: bool,
    /// Something the install went on without: an icon that was refused.
    pub warning: Option<String>,
}

/// Where a package came from, and so who published it.
#[derive(Debug, Clone)]
pub struct InstallOrigin {
    /// `registry` | `local`.
    pub source: String,
    /// The registry's signing key id, or `local`.
    pub publisher: String,
    /// The id the package was asked for by. A registry entry's artifact must
    /// install under the id it is listed as, never another plugin's.
    pub expected_id: Option<String>,
    /// What the index it came from said it asks for, when the index says.
    /// The package may ask for no more ([`check_asks_listed`]).
    pub listed_asks: Option<ListedAsks>,
}

impl InstallOrigin {
    /// With what the index listed this version as asking for.
    pub fn with_listed_asks(mut self, asks: Option<ListedAsks>) -> Self {
        self.listed_asks = asks;
        self
    }

    pub fn registry(id: &str, key_id: &str) -> Self {
        Self {
            source: "registry".into(),
            publisher: key_id.to_string(),
            expected_id: Some(id.to_string()),
            listed_asks: None,
        }
    }

    pub fn local() -> Self {
        Self {
            source: "local".into(),
            publisher: "local".into(),
            expected_id: None,
            listed_asks: None,
        }
    }

    /// Whether a package from here runs contained unless an admin says
    /// otherwise: everything that did not come from homeCore's own registry,
    /// which today is an uploaded package.
    pub fn contained_by_default(&self) -> bool {
        self.source != "registry"
    }
}

/// What already runs under an id, as far as its publisher goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Installed {
    /// Nothing: a fresh install.
    Nothing,
    /// Installed before publishers were kept. The install sets it.
    Unpinned,
    /// Installed by core from this publisher.
    Pinned(String),
    /// Placed on a plugin runtime. Placements come only from the registry.
    Placed,
    /// Declared in `homecore.toml` by hand: core can't know its publisher.
    Declared,
}

/// A package from another publisher offered under an installed plugin's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublisherConflict {
    pub id: String,
    pub installed: String,
    pub offered: String,
}

impl std::fmt::Display for PublisherConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` is installed from {}; this package is from {}. Installing it \
             would hand it that plugin's login and devices, so it is refused \
             unless you replace the publisher on purpose (`replace_publisher`)",
            self.id,
            describe_publisher(&self.installed),
            describe_publisher(&self.offered),
        )
    }
}

impl std::error::Error for PublisherConflict {}

/// A publisher as a person reads it. Everything in the registry is homeCore's:
/// one project key signs the index, and the key id names which of its keys
/// (`prod-1`). When other publishers sign their own plugins, the index will
/// name them, and so will this.
pub fn describe_publisher(p: &str) -> String {
    describe_publisher_as(p, None, None)
}

/// The same, with what the source it came from adds when homeCore still has
/// that source: its name ("homeCore community plugins") in place of its id,
/// and the repo as GitHub spells it ("homeCore-io/hc-shelly") in place of
/// the pin's lowercase.
pub fn describe_publisher_as(p: &str, source_name: Option<&str>, repo: Option<&str>) -> String {
    match p {
        "local" => "an uploaded package".into(),
        "declared" => "homecore.toml (by hand)".into(),
        "runtime" => "homeCore, on a plugin runtime".into(),
        "runtime-host" => "homeCore (a plugin runtime)".into(),
        // A source's plugin: `<source id>:<who the source says published it>`.
        pinned if pinned.contains(':') => {
            let (source, who) = pinned.split_once(':').unwrap_or((pinned, ""));
            // The community plugins source names a publisher by its repo:
            // `community:dana/hc-shelly`. The repo is what a person knows.
            let who = who.strip_prefix("community:").unwrap_or(who);
            // Only the spelling may differ: the pin is what is compared.
            let who = repo.filter(|r| r.eq_ignore_ascii_case(who)).unwrap_or(who);
            let listed = match source_name.map(str::trim).filter(|n| !n.is_empty()) {
                Some(name) => name.to_string(),
                None => format!("the source `{source}`"),
            };
            if who.is_empty() || who == source {
                listed
            } else {
                format!("{who}, listed in {listed}")
            }
        }
        key => format!("homeCore (registry key `{key}`)"),
    }
}

/// May a package from `offered` install over what runs under `id`?
/// `replace` is the operator choosing, on purpose, to change publisher.
pub fn check_publisher(
    id: &str,
    installed: &Installed,
    offered: &InstallOrigin,
    replace: bool,
) -> std::result::Result<(), PublisherConflict> {
    let conflict = |installed: &str| PublisherConflict {
        id: id.to_string(),
        installed: installed.to_string(),
        offered: offered.publisher.clone(),
    };
    match installed {
        Installed::Nothing | Installed::Unpinned => Ok(()),
        _ if replace => Ok(()),
        Installed::Pinned(p) if *p == offered.publisher => Ok(()),
        Installed::Pinned(p) => Err(conflict(p)),
        Installed::Placed if offered.source == "registry" => Ok(()),
        Installed::Placed => Err(conflict("runtime")),
        Installed::Declared => Err(conflict("declared")),
    }
}

/// What an install is for, as the request says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAs {
    /// The package under its own id: a first install, a reinstall or an
    /// update of the first copy. A package of that name from another
    /// publisher becomes a new copy instead, unless the publisher is being
    /// replaced on purpose.
    Default,
    /// An instance already installed: updating a copy (`plugin.zwave-2`).
    Instance(String),
    /// Another copy of the package: a second Z-Wave network.
    NewInstance,
}

/// Why an install can't go under the instance asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRefused(pub String);

impl std::fmt::Display for InstanceRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InstanceRefused {}

/// What core knows of the instances already there, for [`choose_instance`].
pub struct Instances<'a> {
    /// Who published what runs under an id.
    pub installed: &'a dyn Fn(&str) -> Installed,
    /// The package an installed id runs, if it is installed.
    pub package_of: &'a dyn Fn(&str) -> Option<String>,
    /// Whether an id is in use or was: a plugin, a record, a removed one, a
    /// config file. A copy never reuses one, since a removed plugin's
    /// device ids are never reused either.
    pub taken: &'a dyn Fn(&str) -> bool,
    /// The installed copies of a package under other ids (`plugin.mcp-2`
    /// of `plugin.mcp`).
    pub copies: &'a dyn Fn(&str) -> Vec<String>,
}

/// The id a package installs under.
///
/// `single` is a package that says it runs once (the Assistant): it gets no
/// second copy, and a same-named package from another publisher is refused
/// rather than installed beside it.
pub fn choose_instance(
    package: &str,
    as_: &InstallAs,
    single: bool,
    known: &Instances<'_>,
    offered: &InstallOrigin,
    replace: bool,
) -> std::result::Result<String, anyhow::Error> {
    let id = choose_any_instance(package, as_, single, known, offered, replace)?;
    match instance_clash(&id, known.taken) {
        Some(why) => Err(InstanceRefused(why).into()),
        None => Ok(id),
    }
}

/// Why `id` can't be a plugin's: it would share a device branch with core
/// (`core`, `core.…`) or with a plugin already there under another spelling
/// of the same instance (`hue` beside `plugin.hue`), and so its devices.
pub fn instance_clash(id: &str, taken: &dyn Fn(&str) -> bool) -> Option<String> {
    let instance = hc_types::device_id::instance_of(id);
    if instance == "core" || id == "plugin.core" {
        return Some(format!("{id} is a name of homeCore's own; refused"));
    }
    [instance.to_string(), format!("plugin.{instance}")]
        .into_iter()
        .find(|other| other != id && taken(other))
        .map(|other| format!("{id} would share {other}'s devices; refused"))
}

fn choose_any_instance(
    package: &str,
    as_: &InstallAs,
    single: bool,
    known: &Instances<'_>,
    offered: &InstallOrigin,
    replace: bool,
) -> std::result::Result<String, anyhow::Error> {
    let new_copy = || -> std::result::Result<String, anyhow::Error> {
        if single {
            return Err(InstanceRefused(format!(
                "{package} runs once per homeCore; it can't be installed again beside the one there"
            ))
            .into());
        }
        next_instance_id(package, known.taken).ok_or_else(|| {
            InstanceRefused(format!("no free name for another copy of {package}")).into()
        })
    };
    match as_ {
        InstallAs::Instance(id) => {
            match (known.package_of)(id) {
                Some(p) if p == package => {}
                Some(p) => {
                    return Err(InstanceRefused(format!("{id} runs {p}, not {package}")).into())
                }
                None => return Err(InstanceRefused(format!("{id} is not installed")).into()),
            }
            check_publisher(id, &(known.installed)(id), offered, replace)?;
            Ok(id.clone())
        }
        InstallAs::NewInstance => new_copy(),
        InstallAs::Default => {
            // The id is a copy of another package (`plugin.hello-node-2` of
            // `plugin.hello_node`): beside it, never over it.
            if (known.package_of)(package).is_some_and(|p| p != package) {
                return new_copy();
            }
            // A package that runs once, not under its own id but as a copy
            // made before it said so (`plugin.mcp-2`, the first removed):
            // that copy is the one, updated rather than joined by another.
            if single && (known.package_of)(package).is_none() {
                match (known.copies)(package).as_slice() {
                    [] => {}
                    [only] => {
                        check_publisher(only, &(known.installed)(only), offered, replace)?;
                        return Ok(only.clone());
                    }
                    several => {
                        return Err(InstanceRefused(format!(
                            "{package} runs once per homeCore, and copies of it are installed \
                             ({}): remove all but one, or update one by name",
                            several.join(", ")
                        ))
                        .into())
                    }
                }
            }
            match check_publisher(package, &(known.installed)(package), offered, replace) {
                Ok(()) => Ok(package.to_string()),
                // The same name from someone else: beside it, never over it.
                Err(c) if single => Err(c.into()),
                Err(_) => new_copy(),
            }
        }
    }
}

/// The next free id for another copy of `package`: `plugin.zwave` →
/// `plugin.zwave-2`, `plugin.zwave-3`, … `_` in a package name becomes `-`,
/// since an instance has none. `None` when nothing up to 99 is free.
pub fn next_instance_id(package: &str, taken: &dyn Fn(&str) -> bool) -> Option<String> {
    let base = hc_types::device_id::instance_of(package).replace('_', "-");
    (2..100)
        .map(|n| format!("{base}-{n}"))
        .filter(|instance| hc_types::device_id::valid_instance(instance) && !taken(instance))
        .map(|instance| format!("plugin.{instance}"))
        .find(|id| !taken(id))
}

/// The name a copy is shown by until the operator names it: the package's
/// name and the copy's number, "Z-Wave 2".
pub fn copy_name(package_name: &str, instance_id: &str) -> String {
    match instance_id.rsplit_once('-') {
        Some((_, n)) if n.chars().all(|c| c.is_ascii_digit()) => format!("{package_name} {n}"),
        _ => format!("{package_name} ({instance_id})"),
    }
}

/// Install a plugin from a local `.tar.zst`. Pure of the managed store (caller
/// persists `record` via `ManagedPluginStore::install`) so it stays testable.
///
/// `admit` is given the manifest before anything is written and says which
/// id it installs under: the package's own, or a copy's (`plugin.zwave-2`).
/// An error from it refuses the install (the publisher check).
/// error from it refuses the install (the publisher check).
pub fn install_from_archive(
    archive: &Path,
    ctx: &InstallContext,
    origin: &InstallOrigin,
    admit: &dyn Fn(&PluginManifest) -> Result<String>,
) -> Result<InstallOutcome> {
    // 1. Decompress + unpack to a temp dir.
    let tmp = tempfile::tempdir().context("creating temp dir for install")?;
    unpack_tar_zst(archive, tmp.path())
        .with_context(|| format!("unpacking {}", archive.display()))?;

    // 2. Read + validate the manifest.
    let manifest: PluginManifest = toml::from_str(
        &std::fs::read_to_string(tmp.path().join("plugin.toml"))
            .context("reading plugin.toml from artifact")?,
    )
    .context("parsing plugin.toml")?;
    if manifest.id.trim().is_empty() {
        bail!("plugin.toml: `id` is required");
    }
    // Each becomes one folder or file name under the install root, and the id
    // the config file's name too: none may leave its folder, and the id must
    // be its config file's name as it is, or it would share another plugin's.
    if !plain_name(&manifest.id) || crate::plugin_config_store::slug(&manifest.id) != manifest.id {
        bail!("plugin.toml: `id` {:?} is not a plugin id", manifest.id);
    }
    if !manifest.version.trim().is_empty() && !plain_name(&manifest.version) {
        bail!(
            "plugin.toml: `version` {:?} is not a version",
            manifest.version
        );
    }
    if !plain_name(&manifest.binary) {
        bail!(
            "plugin.toml: `binary` {:?} is not a file name",
            manifest.binary
        );
    }
    if manifest.version == DATA_DIR_NAME {
        bail!(
            "plugin.toml: `version` {:?} is not a version",
            manifest.version
        );
    }
    crate::topic_access::check_branches(&manifest.topics)?;
    check_asks(&manifest.listen, &manifest.devices)?;
    check_cache(&manifest.id, &manifest.cache)?;
    if let Some(listed) = &origin.listed_asks {
        check_asks_listed(listed, &manifest.listen, &manifest.devices)?;
    }
    if let Some(expected) = origin.expected_id.as_deref() {
        if manifest.id != expected {
            bail!(
                "the registry lists this package as `{expected}` but it says it is `{}`; refused",
                manifest.id
            );
        }
    }
    let id = admit(&manifest)?;
    let topics = crate::topic_access::copy_branches(&manifest.id, &id, &manifest.topics)?;
    let package = manifest.id.clone();
    let version = if manifest.version.trim().is_empty() {
        "0.0.0".to_string()
    } else {
        manifest.version.clone()
    };

    // 3. Install the binary under plugins/<id>/<version>/.
    let src_bin = tmp.path().join(&manifest.binary);
    if !src_bin.is_file() {
        bail!("artifact is missing its binary `{}`", manifest.binary);
    }
    let install_dir = ctx.plugins_dir.join(&id).join(&version);
    std::fs::create_dir_all(&install_dir)
        .with_context(|| format!("creating {}", install_dir.display()))?;
    let dst_bin = install_dir.join(&manifest.binary);
    // Stage to a sibling temp file and atomically rename over the destination.
    // A plain copy over dst_bin fails with ETXTBSY ("Text file busy") when that
    // binary is the currently-running plugin — i.e. an in-place upgrade of a
    // live plugin. rename() swaps the directory entry instead: the running
    // process keeps the old, now-unlinked inode and the next launch picks up
    // the new binary. Same directory, so the rename stays on one filesystem.
    let tmp_bin = install_dir.join(format!(".{}.new", manifest.binary));
    std::fs::copy(&src_bin, &tmp_bin)
        .with_context(|| format!("staging plugin binary at {}", tmp_bin.display()))?;
    make_executable(&tmp_bin)?;
    std::fs::rename(&tmp_bin, &dst_bin).context("installing plugin binary")?;

    // 3b. Its screens, beside it — staged, then swapped in whole, so a
    //     reinstall never leaves a mix of two builds' files.
    if let Some(ui) = manifest.ui.as_deref().filter(|u| !u.trim().is_empty()) {
        let src_ui = tmp.path().join(ui);
        if !src_ui.is_dir() {
            bail!("artifact is missing its UI folder `{ui}`");
        }
        let staged = install_dir.join(".ui.new");
        let _ = std::fs::remove_dir_all(&staged);
        copy_dir(&src_ui, &staged).context("staging the plugin's UI")?;
        let dst_ui = install_dir.join("ui");
        let _ = std::fs::remove_dir_all(&dst_ui);
        std::fs::rename(&staged, &dst_ui).context("installing the plugin's UI")?;
    }

    // 3c. Its icon, beside it. Never a reason to refuse the install.
    let icons = crate::plugin_icon::install_icons(
        tmp.path(),
        &install_dir,
        manifest.icon.as_deref(),
        manifest.icon_dark.as_deref(),
    );

    // 4. Seed operator config — only when none exists, so a reinstall never
    //    clobbers operator edits. Injects the [homecore] bootstrap + a freshly
    //    minted MQTT password ("generate the API key on install").
    //    They go in the plugin's own folder. Settings found in the shared
    //    folder (kept from an uninstall made before plugins had folders, or
    //    a plugin once listed by hand) are adopted where they are, as they
    //    always were; `plugin_layout` moves them, with the plugin's other
    //    files, once nothing is running on them.
    let config_store = ctx.config_store();
    let reinstall = config_store.exists(&id);
    if !reinstall {
        let seed = match &manifest.default_config {
            Some(f) => std::fs::read_to_string(tmp.path().join(f)).unwrap_or_default(),
            None => String::new(),
        };
        let password = uuid::Uuid::new_v4().simple().to_string();
        let bootstrap = format!(
            "[homecore]\nbroker_host = \"{}\"\nbroker_port = {}\nplugin_id = \"{}\"\npassword = \"{}\"\n\n",
            ctx.broker_host, ctx.broker_port, id, password,
        );
        config_store
            .write_own(&id, &format!("{bootstrap}{seed}"))
            .context("writing seeded operator config")?;
    } else if crate::plugin_config_store::ensure_broker_password(&config_store.path_for(&id))
        .context("giving the kept config a broker password")?
    {
        // Kept from before installs minted one: the broker would refuse it
        // once it asks for logins.
        tracing::info!(
            plugin_id = %id,
            "Gave reinstalled plugin {id} a broker password: the config kept from before had \
             none, and the broker would refuse it without one"
        );
    }

    let package_name = if manifest.name.trim().is_empty() {
        package.clone()
    } else {
        manifest.name.clone()
    };
    let config_path = config_store.path_for(&id).to_string_lossy().into_owned();
    let record = ManagedRecord {
        name: if id == package {
            package_name
        } else {
            copy_name(&package_name, &id)
        },
        package: if id == package {
            String::new()
        } else {
            package
        },
        id,
        source: origin.source.clone(),
        publisher: origin.publisher.clone(),
        version,
        binary: dst_bin.to_string_lossy().into_owned(),
        config: config_path,
        enabled: true,
        installed_at: String::new(), // stamped by the caller (no clock here)
        topics,
        // The caller keeps an admin's earlier choice over this default.
        contained: origin.contained_by_default(),
        listen: {
            let mut ports = manifest.listen.clone();
            ports.sort_unstable();
            ports.dedup();
            ports
        },
        devices: manifest.devices.clone(),
        cache: manifest.cache.clone(),
        icon: icons.icon,
        icon_dark: icons.icon_dark,
        uncontained_by: String::new(),
        uncontained_at: String::new(),
    };
    // Its logs folder is there from the start: a contained plugin cannot
    // make folders outside the ones it is given.
    if config_store.in_own_folder(&record.id) {
        let logs = plugin_data_dir(&ctx.plugins_dir, &record.id).join("logs");
        std::fs::create_dir_all(&logs)
            .with_context(|| format!("making the plugin's logs folder {}", logs.display()))?;
    }

    Ok(InstallOutcome {
        record,
        reinstall,
        warning: icons.warning,
    })
}

/// Remove the version folders of `record`'s plugin other than the one its
/// binary is in, once that record is saved. The names removed.
///
/// Every update installs into `plugins/<id>/<version>/` and nothing took the
/// last version's folder away, so each plugin kept every build it had ever
/// run: a binary and its screens per update, for good.
///
/// Only folders directly under `plugins/<id>/` are touched, and only when the
/// record's binary is in one of them: a plugin whose binary lives elsewhere
/// (declared by hand) has no folder here that is ours to clear. A plugin
/// still running the old build keeps running it; the file is gone from the
/// folder, not from the process. A folder that can't be removed is logged
/// and tried again at the next install.
pub fn remove_old_versions(ctx: &InstallContext, record: &ManagedRecord) -> Vec<String> {
    let home = ctx.plugins_dir.join(&record.id);
    let binary = Path::new(&record.binary);
    let Some(keep) = binary
        .parent()
        .filter(|dir| dir.parent() == Some(home.as_path()))
        .and_then(|dir| dir.file_name())
    else {
        return Vec::new();
    };
    let entries = match std::fs::read_dir(&home) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(
                plugin_id = %record.id,
                path = %home.display(),
                error = %e,
                "Could not list {} to remove the versions of {} installed before {} ({e}); they \
                 stay on disk until its next install",
                home.display(),
                record.id,
                record.version
            );
            return Vec::new();
        }
    };
    let mut removed = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(
                    plugin_id = %record.id,
                    path = %home.display(),
                    error = %e,
                    "Could not read an entry of {} while removing old versions of {} ({e}); it \
                     stays on disk until the plugin's next install",
                    home.display(),
                    record.id
                );
                continue;
            }
        };
        let name = entry.file_name();
        // A link is not followed: only a real folder here is an old version.
        // The plugin's private folder is no version: it outlives them all.
        if name == keep || name == DATA_DIR_NAME || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = entry.path();
        let shown = name.to_string_lossy().into_owned();
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                tracing::info!(
                    plugin_id = %record.id,
                    path = %path.display(),
                    "Removed {}, version {shown} of {}: version {} replaced it",
                    path.display(),
                    record.id,
                    record.version
                );
                removed.push(shown);
            }
            Err(e) => tracing::warn!(
                plugin_id = %record.id,
                path = %path.display(),
                error = %e,
                "Could not remove {}, version {shown} of {} that version {} replaced ({e}); it \
                 stays on disk and is tried again at the plugin's next install",
                path.display(),
                record.id,
                record.version
            ),
        }
    }
    removed.sort();
    removed
}

/// Remove an uninstalled plugin's folder, `plugins/<id>/`: its program and
/// everything it kept. With `keep_settings`, its settings file alone stays
/// (`data/config/<id>.toml`), where installing it again finds it. Whether
/// anything was removed.
pub fn remove_plugin_folder(plugins_dir: &Path, id: &str, keep_settings: bool) -> Result<bool> {
    let dir = plugins_dir.join(crate::plugin_config_store::slug(id));
    if !dir.is_dir() {
        return Ok(false);
    }
    let settings = crate::plugin_config_store::own_config_path(plugins_dir, id);
    if !keep_settings || !settings.is_file() {
        std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
        return Ok(true);
    }
    // Everything but the path down to the settings file.
    let mut keep: &Path = &settings;
    let mut removed = false;
    while let Some(parent) = keep.parent() {
        for entry in
            std::fs::read_dir(parent).with_context(|| format!("listing {}", parent.display()))?
        {
            let path = entry
                .with_context(|| format!("listing {}", parent.display()))?
                .path();
            if path == keep {
                continue;
            }
            // A link is removed, never followed.
            let is_dir = std::fs::symlink_metadata(&path)
                .with_context(|| format!("looking at {}", path.display()))?
                .is_dir();
            if is_dir {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            }
            .with_context(|| format!("removing {}", path.display()))?;
            removed = true;
        }
        if parent == dir {
            break;
        }
        keep = parent;
    }
    Ok(removed)
}

/// One file or folder name: no separator, not `.` or `..`.
fn plain_name(s: &str) -> bool {
    let mut parts = Path::new(s).components();
    !s.contains(['/', '\\'])
        && matches!(
            (parts.next(), parts.next()),
            (Some(std::path::Component::Normal(_)), None)
        )
}

fn unpack_tar_zst(archive: &Path, dest: &Path) -> Result<()> {
    let f =
        std::fs::File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let decoder = zstd::stream::read::Decoder::new(f).context("initialising zstd decoder")?;
    let mut tar = tar::Archive::new(decoder);
    for entry in tar.entries().context("reading tar entries")? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        // Defence in depth (tar's unpack_in already refuses these).
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            bail!(
                "artifact entry escapes the archive root: {}",
                path.display()
            );
        }
        entry.unpack_in(dest)?;
    }
    Ok(())
}

/// Copy a folder's regular files and folders (never a link) into `to`.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let kind = e.file_type()?;
        let dst = to.join(e.file_name());
        if kind.is_dir() {
            copy_dir(&e.path(), &dst)?;
        } else if kind.is_file() {
            std::fs::copy(e.path(), &dst)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn make_executable(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perm = std::fs::metadata(p)?.permissions();
    perm.set_mode(0o755);
    std::fs::set_permissions(p, perm)?;
    Ok(())
}
#[cfg(not(unix))]
fn make_executable(_p: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_plugins_publisher_reads_as_github_and_the_source_spell_it() {
        let pin = "community:community:homecore-io/hc-example-plugin";
        assert_eq!(
            describe_publisher_as(
                pin,
                Some("homeCore community plugins"),
                Some("homeCore-io/hc-example-plugin")
            ),
            "homeCore-io/hc-example-plugin, listed in homeCore community plugins"
        );
        // The source is gone: its id, and the pin's own spelling.
        assert_eq!(
            describe_publisher(pin),
            "homecore-io/hc-example-plugin, listed in the source `community`"
        );
        // A repo that is not the pinned one is not shown in its place.
        assert_eq!(
            describe_publisher_as(pin, Some("Sam's plugins"), Some("mallory/other")),
            "homecore-io/hc-example-plugin, listed in Sam's plugins"
        );
        // A source that names no publisher is the publisher.
        assert_eq!(
            describe_publisher_as("sam:sam", Some("Sam's plugins"), None),
            "Sam's plugins"
        );
        assert_eq!(describe_publisher("sam:sam"), "the source `sam`");
    }

    /// The package under its own id.
    fn admit_any(m: &PluginManifest) -> Result<String> {
        Ok(m.id.clone())
    }

    #[test]
    fn a_package_from_another_publisher_is_never_an_upgrade() {
        let registry = InstallOrigin::registry("plugin.hue", "prod-1");
        let other_key = InstallOrigin::registry("plugin.hue", "someone-else");
        let local = InstallOrigin::local();
        let pinned = Installed::Pinned("prod-1".into());

        assert!(check_publisher("plugin.hue", &pinned, &registry, false).is_ok());
        let refused = check_publisher("plugin.hue", &pinned, &local, false).unwrap_err();
        assert_eq!(refused.installed, "prod-1");
        assert_eq!(refused.offered, "local");
        assert!(
            refused.to_string().contains("installed from homeCore"),
            "{refused}"
        );
        assert!(check_publisher("plugin.hue", &pinned, &other_key, false).is_err());
        // Only on purpose.
        assert!(check_publisher("plugin.hue", &pinned, &local, true).is_ok());

        // A local install is upgraded by local packages only.
        let local_pin = Installed::Pinned("local".into());
        assert!(check_publisher("plugin.hue", &local_pin, &local, false).is_ok());
        assert!(check_publisher("plugin.hue", &local_pin, &registry, false).is_err());
    }

    #[test]
    fn fresh_and_older_installs_take_the_package_s_publisher() {
        let local = InstallOrigin::local();
        assert!(check_publisher("plugin.x", &Installed::Nothing, &local, false).is_ok());
        assert!(check_publisher("plugin.x", &Installed::Unpinned, &local, false).is_ok());
    }

    #[test]
    fn hand_declared_and_runtime_plugins_are_replaced_only_on_purpose() {
        let local = InstallOrigin::local();
        let registry = InstallOrigin::registry("plugin.x", "prod-1");
        assert!(check_publisher("plugin.x", &Installed::Declared, &registry, false).is_err());
        assert!(check_publisher("plugin.x", &Installed::Declared, &local, true).is_ok());
        assert!(check_publisher("plugin.x", &Installed::Placed, &registry, false).is_ok());
        assert!(check_publisher("plugin.x", &Installed::Placed, &local, false).is_err());
    }

    #[test]
    fn a_refused_package_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());
        let refuse = |m: &PluginManifest| -> Result<String> { anyhow::bail!("not {}", m.id) };
        let err = install_from_archive(&archive, &ctx, &InstallOrigin::local(), &refuse)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("not plugin.demo"), "{err:#}");
        assert!(!tmp.path().join("plugins/plugin.demo").exists());
        assert!(!tmp
            .path()
            .join("plugins/plugin.demo/data/config/plugin.demo.toml")
            .exists());
    }

    #[test]
    fn a_registry_package_installs_only_under_the_id_it_is_listed_as() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());
        let listed_as_other = InstallOrigin::registry("plugin.other", "prod-1");
        let err = install_from_archive(&archive, &ctx, &listed_as_other, &admit_any)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("plugin.other"), "{err:#}");
        assert!(!tmp.path().join("plugins/plugin.demo").exists());

        let listed = InstallOrigin::registry("plugin.demo", "prod-1");
        let out = install_from_archive(&archive, &ctx, &listed, &admit_any).unwrap();
        assert_eq!(out.record.source, "registry");
        assert_eq!(out.record.publisher, "prod-1");
    }

    /// Pack a minimal artifact (`plugin.toml` + binary + default config) into a
    /// real `.tar.zst`, returning its path.
    fn make_fixture(dir: &Path) -> PathBuf {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("plugin.toml"),
            "id = \"plugin.demo\"\nname = \"Demo\"\nversion = \"1.2.3\"\n\
             binary = \"hc-demo\"\ndefault_config = \"config.default.toml\"\n",
        )
        .unwrap();
        std::fs::write(src.join("hc-demo"), b"#!/bin/sh\necho demo\n").unwrap();
        std::fs::write(src.join("config.default.toml"), "[demo]\nfoo = 1\n").unwrap();

        let archive = dir.join("demo.tar.zst");
        let f = std::fs::File::create(&archive).unwrap();
        let enc = zstd::stream::write::Encoder::new(f, 0).unwrap();
        let mut tar = tar::Builder::new(enc);
        for name in ["plugin.toml", "hc-demo", "config.default.toml"] {
            tar.append_path_with_name(src.join(name), name).unwrap();
        }
        let enc = tar.into_inner().unwrap();
        enc.finish().unwrap();
        archive
    }

    /// An artifact with this `plugin.toml` and an `hc-demo` binary.
    fn archive_with(dir: &Path, manifest: &str) -> PathBuf {
        let src = dir.join("odd-src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("plugin.toml"), manifest).unwrap();
        std::fs::write(src.join("hc-demo"), b"#!/bin/sh\n").unwrap();
        let archive = dir.join("odd.tar.zst");
        let f = std::fs::File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(f, 0).unwrap());
        for name in ["plugin.toml", "hc-demo"] {
            tar.append_path_with_name(src.join(name), name).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        archive
    }

    /// A package names the files beside its settings that are caches, and
    /// its installed record keeps the list (no backup carries them). A name
    /// that is a path, or a settings file, is refused.
    #[test]
    fn a_package_names_its_caches() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let manifest = |cache: &str| {
            format!(
                "id = \"plugin.shelly\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\n\
                 cache = {cache}\n"
            )
        };
        let archive = archive_with(dir.path(), &manifest(r#"[".shelly-files", "tiles.db"]"#));
        let got =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert_eq!(got.record.cache, vec![".shelly-files", "tiles.db"]);
        let none = archive_with(
            dir.path(),
            "id = \"plugin.shelly\"\nversion = \"0.1.1\"\nbinary = \"hc-demo\"\n",
        );
        let got = install_from_archive(&none, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert!(got.record.cache.is_empty());
        for bad in [
            r#"["../x"]"#,
            r#"["a/b"]"#,
            r#"[""]"#,
            r#"["."]"#,
            r#"["plugin.shelly.toml"]"#,
        ] {
            let archive = archive_with(dir.path(), &manifest(bad));
            let err =
                match install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any) {
                    Ok(_) => panic!("installed with cache = {bad}"),
                    Err(e) => e.to_string(),
                };
            assert!(err.contains("`cache` entry"), "{bad}: {err}");
        }
    }

    /// A manifest's id, version and binary become paths under the install
    /// root and the config store; one that would leave its own folder, or
    /// name another plugin's config file, is refused before anything is
    /// written.
    #[test]
    fn a_manifest_cannot_name_another_plugin_s_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx(tmp.path());
        // Another plugin, installed.
        let hue_bin = ctx.plugins_dir.join("plugin.hue/0.2.7/hc-demo");
        std::fs::create_dir_all(hue_bin.parent().unwrap()).unwrap();
        std::fs::write(&hue_bin, "hue").unwrap();
        let cfg = ctx.config_plugins_dir.join("plugin.a_b.toml");
        std::fs::create_dir_all(&ctx.config_plugins_dir).unwrap();
        std::fs::write(&cfg, "[homecore]\nplugin_id = \"plugin.a_b\"\n").unwrap();

        for manifest in [
            // Into another plugin's version folder.
            "id = \"plugin.demo\"\nversion = \"../plugin.hue/0.2.7\"\nbinary = \"hc-demo\"\n",
            "id = \"plugin.demo/../plugin.hue\"\nversion = \"0.2.7\"\nbinary = \"hc-demo\"\n",
            "id = \"..\"\nversion = \"plugin.hue/0.2.7\"\nbinary = \"hc-demo\"\n",
            // The config store slugs ` ` to `_`: plugin.a_b's file and login.
            "id = \"plugin.a b\"\nversion = \"1.0.0\"\nbinary = \"hc-demo\"\n",
        ] {
            let archive = archive_with(tmp.path(), manifest);
            let got = install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any);
            assert!(got.is_err(), "{manifest} was installed");
            assert_eq!(
                std::fs::read_to_string(&hue_bin).unwrap(),
                "hue",
                "{manifest}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            "[homecore]\nplugin_id = \"plugin.a_b\"\n"
        );
    }

    /// The MQTT branches a package owns are kept on its record, where only
    /// core writes; one it may not own refuses the install.
    #[test]
    fn a_package_s_topic_branches_go_on_its_record() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ctx(tmp.path());
        let archive = archive_with(
            tmp.path(),
            "id = \"plugin.espresense\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\ntopics = [\"espresense\"]\n",
        );
        let got =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert_eq!(got.record.topics, vec!["espresense".to_string()]);
        for bad in ["homecore", "#", "esp/x"] {
            let archive = archive_with(
                tmp.path(),
                &format!("id = \"plugin.bad\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\ntopics = [\"{bad}\"]\n"),
            );
            assert!(
                install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).is_err(),
                "{bad}"
            );
        }
    }

    /// A package says which ports it listens on and which devices it opens;
    /// both go on its record, and an uploaded package is contained.
    #[test]
    fn what_a_package_asks_for_goes_on_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let archive = archive_with(
            dir.path(),
            "id = \"plugin.shelly\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\n\
             listen = [8123, 0, 8123]\ndevices = [\"/dev/ttyUSB0\"]\n",
        );
        let got =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert_eq!(got.record.listen, vec![0, 8123]);
        assert_eq!(got.record.devices, vec!["/dev/ttyUSB0".to_string()]);
        assert!(got.record.contained, "an uploaded package runs contained");

        // One that asks for nothing asks for nothing.
        let plain = archive_with(
            dir.path(),
            "id = \"plugin.plain\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\n",
        );
        let got = install_from_archive(&plain, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert!(got.record.listen.is_empty() && got.record.devices.is_empty());
    }

    /// A source's index says what a version asks for, and the person
    /// installing agrees to that. A package asking for a port or a device
    /// the index did not list is refused, and nothing of it is written.
    #[test]
    fn a_package_asking_for_more_than_its_listing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let archive = archive_with(
            dir.path(),
            "id = \"plugin.shelly\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\n\
             listen = [8123]\ndevices = [\"/dev/ttyUSB0\"]\n",
        );
        let listed = |listen: &[u16], devices: &[&str]| {
            InstallOrigin::registry("plugin.shelly", "source-1").with_listed_asks(Some(
                ListedAsks {
                    listen: listen.to_vec(),
                    devices: devices.iter().map(|d| d.to_string()).collect(),
                },
            ))
        };
        for (origin, named) in [
            (listed(&[], &[]), "port 8123, /dev/ttyUSB0"),
            (listed(&[8123], &[]), "/dev/ttyUSB0"),
            (listed(&[80], &["/dev/ttyUSB0"]), "port 8123"),
            (listed(&[8123], &["/dev/ttyUSB1"]), "/dev/ttyUSB0"),
        ] {
            let err = match install_from_archive(&archive, &ctx, &origin, &admit_any) {
                Ok(_) => panic!("installed, though it asks for {named} unlisted"),
                Err(e) => e.to_string(),
            };
            assert!(err.contains("more than its listing"), "{err}");
            assert!(err.contains(named), "{named}: {err}");
            assert!(!dir.path().join("plugins/plugin.shelly").exists());
        }
        // Exactly what was listed, or less, installs.
        let got = install_from_archive(
            &archive,
            &ctx,
            &listed(&[8123, 9000], &["/dev/ttyUSB0"]),
            &admit_any,
        )
        .unwrap();
        assert_eq!(got.record.listen, vec![8123]);
        // An index that says nothing about asks (homeCore's own registry
        // today) limits nothing.
        let unlisted = InstallOrigin::registry("plugin.shelly", "source-1");
        assert!(install_from_archive(&archive, &ctx, &unlisted, &admit_any).is_ok());
        // What an index entry looks like.
        let asks: ListedAsks =
            serde_json::from_str(r#"{"devices": ["/dev/ttyUSB0"], "listen": [8123]}"#).unwrap();
        assert_eq!(asks.listen, vec![8123]);
    }

    /// homeCore's own packages run as they always have.
    #[test]
    fn a_registry_package_is_not_contained_and_an_uploaded_one_is() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let archive = archive_with(
            dir.path(),
            "id = \"plugin.demo\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\n",
        );
        let origin = InstallOrigin::registry("plugin.demo", "prod-1");
        let got = install_from_archive(&archive, &ctx, &origin, &admit_any).unwrap();
        assert!(!got.record.contained);
        assert!(!origin.contained_by_default());
        assert!(InstallOrigin::local().contained_by_default());
    }

    /// "Devices" that are not devices would open someone's files to it.
    #[test]
    fn a_package_cannot_ask_for_a_folder_as_a_device() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        for bad in [
            "/home",
            "/dev/../etc",
            "/etc/passwd",
            "ttyUSB0",
            "/dev",
            "/",
        ] {
            let archive = archive_with(
                dir.path(),
                &format!(
                    "id = \"plugin.bad\"\nversion = \"0.1.0\"\nbinary = \"hc-demo\"\n\
                     devices = [\"{bad}\"]\n"
                ),
            );
            let err = install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any)
                .err()
                .unwrap_or_else(|| panic!("{bad} was accepted as a device"));
            assert!(format!("{err:#}").contains("not a device"), "{err:#}");
            assert!(!ctx.plugins_dir.join("plugin.bad").exists());
        }
        // Nor a version folder named for the private folder.
        let archive = archive_with(
            dir.path(),
            "id = \"plugin.bad\"\nversion = \"data\"\nbinary = \"hc-demo\"\n",
        );
        assert!(install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).is_err());
    }

    /// An update removes the versions before it, never what the plugin keeps.
    #[test]
    fn an_update_keeps_the_plugin_s_private_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let home = ctx.plugins_dir.join("plugin.demo");
        for v in ["0.1.0", "0.2.0"] {
            std::fs::create_dir_all(home.join(v)).unwrap();
        }
        let data = plugin_data_dir(&ctx.plugins_dir, "plugin.demo");
        assert_eq!(data, home.join("data"));
        std::fs::create_dir_all(data.join("tmp")).unwrap();
        std::fs::write(data.join("kept.json"), "{}").unwrap();
        let record = ManagedRecord {
            id: "plugin.demo".into(),
            version: "0.2.0".into(),
            binary: home.join("0.2.0").join("hc-demo").display().to_string(),
            ..Default::default()
        };
        assert_eq!(
            remove_old_versions(&ctx, &record),
            vec!["0.1.0".to_string()]
        );
        assert!(data.join("kept.json").exists());
    }

    fn ctx(root: &Path) -> InstallContext {
        InstallContext {
            plugins_dir: root.join("plugins"),
            config_plugins_dir: root.join("config").join("plugins"),
            broker_host: "127.0.0.1".into(),
            broker_port: 1883,
            listed_topics: Vec::new(),
        }
    }

    #[test]
    fn a_plugin_s_ui_folder_is_installed_beside_it_and_replaced_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("ui/assets")).unwrap();
        std::fs::write(
            src.join("plugin.toml"),
            "id = \"plugin.demo\"\nversion = \"1.2.3\"\nbinary = \"hc-demo\"\nui = \"ui\"\n",
        )
        .unwrap();
        std::fs::write(src.join("hc-demo"), b"#!/bin/sh\n").unwrap();
        std::fs::write(src.join("ui/manifest.json"), "{}").unwrap();
        std::fs::write(src.join("ui/assets/a.css"), "a{}").unwrap();
        let archive = tmp.path().join("demo.tar.zst");
        let f = std::fs::File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(f, 0).unwrap());
        tar.append_dir_all(".", &src).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let ctx = ctx(tmp.path());
        let dir = ctx.plugins_dir.join("plugin.demo").join("1.2.3");
        // Something left from before: gone after the install.
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        std::fs::write(dir.join("ui/old.js"), "x").unwrap();

        install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert!(dir.join("ui/manifest.json").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join("ui/assets/a.css")).unwrap(),
            "a{}"
        );
        assert!(!dir.join("ui/old.js").exists());
        assert!(!dir.join(".ui.new").exists());
    }

    /// Each update installs into a folder named for its version, and the
    /// folders of the versions before it were never removed: a plugin kept
    /// every build it had run. They go once the new one is installed; the new
    /// one, other plugins and a binary kept elsewhere are left alone.
    #[test]
    fn the_versions_installed_before_are_removed_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());
        let home = ctx.plugins_dir.join("plugin.demo");
        for old in ["1.2.1", "1.2.2"] {
            std::fs::create_dir_all(home.join(old).join("ui")).unwrap();
            std::fs::write(home.join(old).join("hc-demo"), "old").unwrap();
        }
        std::fs::write(home.join("note.txt"), "not a version").unwrap();
        let other = ctx.plugins_dir.join("plugin.other/0.1.0");
        std::fs::create_dir_all(&other).unwrap();

        let out =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert_eq!(
            remove_old_versions(&ctx, &out.record),
            vec!["1.2.1", "1.2.2"]
        );
        assert!(home.join("1.2.3/hc-demo").is_file(), "the new one stays");
        assert!(!home.join("1.2.1").exists());
        assert!(!home.join("1.2.2").exists());
        assert!(home.join("note.txt").is_file());
        assert!(other.is_dir(), "another plugin's folder is not this one's");
        assert!(remove_old_versions(&ctx, &out.record).is_empty());

        // A binary that isn't in a version folder here: nothing is ours to clear.
        let mut elsewhere = out.record.clone();
        elsewhere.binary = tmp
            .path()
            .join("bin/hc-demo")
            .to_string_lossy()
            .into_owned();
        assert!(remove_old_versions(&ctx, &elsewhere).is_empty());
        assert!(home.join("1.2.3/hc-demo").is_file());
    }

    #[test]
    fn install_unpacks_binary_seeds_config_and_builds_record() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());

        let out =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert!(!out.reinstall);
        assert_eq!(out.record.id, "plugin.demo");
        assert_eq!(out.record.name, "Demo");
        assert_eq!(out.record.version, "1.2.3");
        assert_eq!(out.record.source, "local");

        // Binary installed under plugins/<id>/<version>/.
        let bin = tmp.path().join("plugins/plugin.demo/1.2.3/hc-demo");
        assert!(bin.is_file(), "binary should be installed");

        // Config seeded: bootstrap block + minted password + the default config.
        let cfg = std::fs::read_to_string(
            tmp.path()
                .join("plugins/plugin.demo/data/config/plugin.demo.toml"),
        )
        .unwrap();
        assert!(cfg.contains("[homecore]"));
        assert!(cfg.contains("plugin_id = \"plugin.demo\""));
        assert!(cfg.contains("password = \""), "a credential is minted");
        assert!(cfg.contains("[demo]"), "default_config is merged in");
    }

    /// A second copy has its own folder, config, login and name, and says
    /// which package it runs; the first is untouched.
    #[test]
    fn a_copy_installs_beside_the_first() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());
        install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        let first = std::fs::read_to_string(
            tmp.path()
                .join("plugins/plugin.demo/data/config/plugin.demo.toml"),
        )
        .unwrap();

        let as_copy = |_: &PluginManifest| -> Result<String> { Ok("plugin.demo-2".into()) };
        let out = install_from_archive(&archive, &ctx, &InstallOrigin::local(), &as_copy).unwrap();
        assert!(!out.reinstall);
        assert_eq!(out.record.id, "plugin.demo-2");
        assert_eq!(out.record.package(), "plugin.demo");
        assert_eq!(out.record.name, "Demo 2");
        assert!(tmp
            .path()
            .join("plugins/plugin.demo-2/1.2.3/hc-demo")
            .is_file());
        let cfg = std::fs::read_to_string(
            tmp.path()
                .join("plugins/plugin.demo-2/data/config/plugin.demo-2.toml"),
        )
        .unwrap();
        assert!(cfg.contains("plugin_id = \"plugin.demo-2\""));
        let password = |c: &str| {
            c.lines()
                .find(|l| l.starts_with("password"))
                .map(str::to_string)
        };
        assert_ne!(password(&cfg), password(&first), "its own login");
        assert_eq!(
            std::fs::read_to_string(
                tmp.path()
                    .join("plugins/plugin.demo/data/config/plugin.demo.toml")
            )
            .unwrap(),
            first
        );
    }

    fn known<'a>(
        installed: &'a dyn Fn(&str) -> Installed,
        package_of: &'a dyn Fn(&str) -> Option<String>,
        taken: &'a dyn Fn(&str) -> bool,
    ) -> Instances<'a> {
        Instances {
            installed,
            package_of,
            taken,
            copies: &|_| Vec::new(),
        }
    }

    /// `plugin.mcp-2` was installed before the package said it runs once,
    /// and `plugin.mcp` was removed since. Installing the package again
    /// updates that copy instead of putting a second beside it.
    #[test]
    fn a_package_that_runs_once_updates_the_copy_already_there() {
        let ours = InstallOrigin::registry("plugin.mcp", "prod-1");
        let theirs = InstallOrigin::registry("plugin.mcp", "acme-1");
        let copies_there = std::cell::RefCell::new(vec!["plugin.mcp-2".to_string()]);
        let installed = |id: &str| {
            if copies_there.borrow().iter().any(|c| c == id) {
                Installed::Pinned("prod-1".into())
            } else {
                Installed::Nothing
            }
        };
        let package_of = |id: &str| {
            copies_there
                .borrow()
                .iter()
                .any(|c| c == id)
                .then(|| "plugin.mcp".to_string())
        };
        let taken = |id: &str| id == "plugin.mcp" || package_of(id).is_some();
        let copies = |p: &str| {
            if p == "plugin.mcp" {
                copies_there.borrow().clone()
            } else {
                Vec::new()
            }
        };
        let k = Instances {
            installed: &installed,
            package_of: &package_of,
            taken: &taken,
            copies: &copies,
        };
        let choose = |single, offered: &InstallOrigin| {
            choose_instance(
                "plugin.mcp",
                &InstallAs::Default,
                single,
                &k,
                offered,
                false,
            )
            .map_err(|e| e.to_string())
        };
        assert_eq!(choose(true, &ours).unwrap(), "plugin.mcp-2");
        // From someone else: refused, as over the package's own id.
        assert!(choose(true, &theirs).is_err());
        // A package that may run more than once is installed as before.
        assert_eq!(choose(false, &ours).unwrap(), "plugin.mcp");
        // Two copies: which one is the operator's to say.
        copies_there.borrow_mut().push("plugin.mcp-3".into());
        assert!(choose(true, &ours)
            .unwrap_err()
            .contains("plugin.mcp-2, plugin.mcp-3"));
    }

    #[test]
    fn instances_are_chosen() {
        let ours = InstallOrigin::registry("plugin.zwave", "prod-1");
        let theirs = InstallOrigin::registry("plugin.zwave", "acme-1");
        // `plugin.zwave` from prod-1 is installed; `plugin.zwave-2` was once.
        let installed = |id: &str| match id {
            "plugin.zwave" => Installed::Pinned("prod-1".into()),
            _ => Installed::Nothing,
        };
        let package_of = |id: &str| (id == "plugin.zwave").then(|| "plugin.zwave".to_string());
        let taken = |id: &str| id == "plugin.zwave" || id == "plugin.zwave-2";
        let k = known(&installed, &package_of, &taken);
        let choose = |as_: InstallAs, single, offered: &InstallOrigin, replace| {
            choose_instance("plugin.zwave", &as_, single, &k, offered, replace)
                .map_err(|e| e.to_string())
        };

        // An update of the first goes to it.
        assert_eq!(
            choose(InstallAs::Default, false, &ours, false).unwrap(),
            "plugin.zwave"
        );
        // Another copy never takes an id used before.
        assert_eq!(
            choose(InstallAs::NewInstance, false, &ours, false).unwrap(),
            "plugin.zwave-3"
        );
        // The same name from someone else goes beside it, not over it ...
        assert_eq!(
            choose(InstallAs::Default, false, &theirs, false).unwrap(),
            "plugin.zwave-3"
        );
        // ... unless the publisher is replaced on purpose.
        assert_eq!(
            choose(InstallAs::Default, false, &theirs, true).unwrap(),
            "plugin.zwave"
        );
        // A package that runs once gets no copy, and isn't put beside one.
        assert!(choose(InstallAs::NewInstance, true, &ours, false)
            .unwrap_err()
            .contains("runs once"));
        assert!(choose(InstallAs::Default, true, &theirs, false).is_err());
        // An update of a copy must be of that copy's package.
        assert_eq!(
            choose(
                InstallAs::Instance("plugin.zwave".into()),
                false,
                &ours,
                false
            )
            .unwrap(),
            "plugin.zwave"
        );
        assert!(choose(
            InstallAs::Instance("plugin.hue".into()),
            false,
            &ours,
            false
        )
        .unwrap_err()
        .contains("not installed"));
    }

    /// A package whose id is already a copy of another package's
    /// (`plugin.hello-node-2`, a copy of `plugin.hello_node`) goes beside
    /// that copy, never over it.
    #[test]
    fn a_package_never_installs_over_another_package_s_copy() {
        let local = InstallOrigin::local();
        let installed = |id: &str| match id {
            "plugin.hello_node" | "plugin.hello-node-2" => Installed::Pinned("local".into()),
            _ => Installed::Nothing,
        };
        let package_of = |id: &str| match id {
            "plugin.hello_node" | "plugin.hello-node-2" => Some("plugin.hello_node".to_string()),
            _ => None,
        };
        let taken = |id: &str| package_of(id).is_some();
        let k = known(&installed, &package_of, &taken);
        let got = choose_instance(
            "plugin.hello-node-2",
            &InstallAs::Default,
            false,
            &k,
            &local,
            false,
        )
        .unwrap();
        assert_ne!(got, "plugin.hello-node-2");
        assert_eq!(got, "plugin.hello-node-2-2");
    }

    /// A plugin id that would share a device branch, core's or another
    /// plugin's, is refused: its devices would be theirs.
    #[test]
    fn an_id_sharing_a_branch_is_refused() {
        let local = InstallOrigin::local();
        let installed = |id: &str| match id {
            "plugin.hue" | "wled" => Installed::Pinned("local".into()),
            _ => Installed::Nothing,
        };
        let package_of = |id: &str| matches!(id, "plugin.hue" | "wled").then(|| id.to_string());
        let taken = |id: &str| package_of(id).is_some();
        let k = known(&installed, &package_of, &taken);
        let choose = |package: &str| {
            choose_instance(package, &InstallAs::Default, false, &k, &local, false)
                .map_err(|e| e.to_string())
        };
        for clash in [
            "plugin.core",
            "core",
            "core.glue",
            "core.x",
            "hue",
            "plugin.wled",
        ] {
            assert!(choose(clash).is_err(), "{clash} was installed");
        }
        assert_eq!(choose("plugin.hue").unwrap(), "plugin.hue");
        assert_eq!(choose("plugin.sonos").unwrap(), "plugin.sonos");
        // A copy skips a number another spelling has.
        let taken = |id: &str| id == "hue-2";
        assert_eq!(
            next_instance_id("plugin.hue", &taken).as_deref(),
            Some("plugin.hue-3")
        );
    }

    #[test]
    fn copies_are_named() {
        let none = |_: &str| false;
        assert_eq!(
            next_instance_id("plugin.zwave", &none).as_deref(),
            Some("plugin.zwave-2")
        );
        // An instance has no `_`.
        assert_eq!(
            next_instance_id("plugin.hello_node", &none).as_deref(),
            Some("plugin.hello-node-2")
        );
        let all = |_: &str| true;
        assert_eq!(next_instance_id("plugin.zwave", &all), None);
        assert_eq!(copy_name("Z-Wave", "plugin.zwave-2"), "Z-Wave 2");
    }

    #[test]
    fn reinstall_preserves_operator_config() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());

        install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        // Simulate an operator edit, then reinstall.
        let cfg_path = tmp
            .path()
            .join("plugins/plugin.demo/data/config/plugin.demo.toml");
        std::fs::write(&cfg_path, "edited = true\n").unwrap();

        let out =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert!(out.reinstall);
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            "edited = true\n",
            "reinstall must not clobber operator config"
        );
    }

    /// Everything of an installed plugin is in its one folder: nothing of
    /// it is written to the folder plugins used to share. Uninstalling
    /// removes the folder whole; keeping the settings keeps that one file,
    /// which the next install adopts.
    #[test]
    fn a_plugin_is_installed_into_and_removed_from_one_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());
        let out =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        let folder = tmp.path().join("plugins/plugin.demo");
        let settings = folder.join("data/config/plugin.demo.toml");
        assert_eq!(out.record.config, settings.display().to_string());
        assert_eq!(ctx.config_store().path_for("plugin.demo"), settings);
        assert!(
            !ctx.config_plugins_dir.exists(),
            "something was written to the shared settings folder"
        );
        // Its logs folder is there before it first runs.
        assert!(folder.join("data/logs").is_dir());
        // What it then keeps: its device list, files, logs.
        std::fs::write(
            folder.join("data/config/.published-device-ids.plugin.demo.json"),
            "[]",
        )
        .unwrap();
        std::fs::create_dir_all(folder.join("data/config/.demo-files")).unwrap();
        std::fs::write(folder.join("data/config/.demo-files/a.png"), "png").unwrap();
        std::fs::create_dir_all(folder.join("data/logs")).unwrap();
        std::fs::write(folder.join("data/logs/hc-demo.log"), "log").unwrap();

        // Keeping the settings: that file, and nothing else.
        let edited = "edited = true\n";
        std::fs::write(&settings, edited).unwrap();
        assert!(remove_plugin_folder(&ctx.plugins_dir, "plugin.demo", true).unwrap());
        let mut left = Vec::new();
        for entry in walk(&folder) {
            left.push(entry.strip_prefix(&folder).unwrap().display().to_string());
        }
        assert_eq!(left, vec!["data/config/plugin.demo.toml"]);
        let again =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert!(again.reinstall);
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), edited);

        // Not keeping them: nothing is left.
        assert!(remove_plugin_folder(&ctx.plugins_dir, "plugin.demo", false).unwrap());
        assert!(!folder.exists());
        assert!(!remove_plugin_folder(&ctx.plugins_dir, "plugin.demo", false).unwrap());
    }

    /// Every file under `dir`, sorted.
    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out.sort();
        out
    }

    /// Settings kept in the shared folder by an older homeCore are adopted
    /// where they are: the install does not copy them out from under a
    /// plugin that may be running on them.
    #[test]
    fn settings_kept_in_the_shared_folder_are_adopted_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_fixture(tmp.path());
        let ctx = ctx(tmp.path());
        let shared = ctx.config_plugins_dir.join("plugin.demo.toml");
        std::fs::create_dir_all(&ctx.config_plugins_dir).unwrap();
        std::fs::write(&shared, "[homecore]\npassword = \"kept\"\n").unwrap();
        let out =
            install_from_archive(&archive, &ctx, &InstallOrigin::local(), &admit_any).unwrap();
        assert!(out.reinstall);
        assert_eq!(out.record.config, shared.display().to_string());
        assert!(!ctx.config_store().in_own_folder("plugin.demo"));
    }
}
