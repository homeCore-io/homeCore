//! Turning an artifact into something that can be launched.
//!
//! One directory per plugin per version, which is how core stores binary plugins
//! too — an upgrade installs alongside rather than over, so a rollback is a
//! placement change rather than a re-download:
//!
//! ```text
//! <data>/plugins/plugin.foo/0.2.1+python-3.13.18/
//! ├── pkg/          the unpacked artifact
//! ├── env/          whatever the adapter's create_env made
//! ├── config.toml   what core sent, verbatim
//! ├── artifact.tar.zst  the package, for an interpreter update to reuse
//! ├── .interpreter  the interpreter env/ was made from, when there is one
//! ├── .engines      the engines it runs with, one `<kind>-<version>` a line
//! └── .installed    written last, and only on success
//! <data>/interpreters/python-3.13.18/
//! ├── python/       the unpacked interpreter
//! └── .installed
//! <data>/engines/zigbee2mqtt-2.14.4/
//! ├── zigbee2mqtt/  the unpacked engine, which the plugin starts itself
//! └── .installed
//! ```
//!
//! An engine is a program a plugin runs beside itself, too large or too tied
//! to one CPU to ship inside it. The plugin is told where each is in
//! `HC_ENGINE_<KIND>`. A plugin directory is named for its engines too
//! (`0.1.0+node-24.22.3+zigbee2mqtt-2.14.4`, recorded in `.engines`), so an
//! engine update is a new install beside the old one, and the old one, with
//! its engine, is the way back.
//!
//! A directory is named for the plugin version and the interpreter together,
//! because an environment belongs to the interpreter it was made from. An
//! interpreter update is a new directory beside the old one, made from the
//! wheels the package already carries.
//!
//! The marker is written last on purpose. A venv that was half-built when the
//! container was killed is indistinguishable from a finished one by looking at
//! it, and the failure it causes — an import error at launch — points nowhere
//! near the interrupted install.

use crate::adapter::{self, Adapter};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The extra fields a runtime plugin's `plugin.toml` carries beyond a binary
/// one's. Everything else in the file is core's business, not the host's.
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    /// What the adapter's `launch` means by an entrypoint, e.g. `hc_foo.main`.
    pub entrypoint: String,
    /// The distribution name inside the wheelhouse, e.g. `hc-foo`. Optional
    /// because an ecosystem whose install step takes a directory does not need
    /// one; `{package}` and `{plugin_wheel}` are then unavailable, and an
    /// adapter that asks for them fails with the placeholder named.
    #[serde(default)]
    pub package: Option<String>,
    /// The plugin's own screens: a folder in the package, which the plugin
    /// serves itself. Its path is handed to the plugin as `HC_PLUGIN_UI_DIR`.
    #[serde(default)]
    pub ui: Option<String>,
    /// TCP ports it asks to listen on, for when it runs contained.
    #[serde(default)]
    pub listen: Vec<u16>,
    /// Device files it asks for (`/dev/ttyUSB0`), for when it runs contained.
    #[serde(default)]
    pub devices: Vec<String>,
}

/// A plugin installed and ready to launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub plugin_id: String,
    pub version: String,
    pub env: PathBuf,
    /// The unpacked artifact.
    pub pkg: PathBuf,
    /// The interpreter it was installed for, when there is one.
    pub interpreter: Option<PathBuf>,
    /// Its engines, each as its kind and where it is unpacked.
    pub engines: Vec<(String, PathBuf)>,
    pub entrypoint: String,
    pub config: PathBuf,
    /// The unpacked UI folder, when the package carries one.
    pub ui_dir: Option<PathBuf>,
    /// What its package asks for beyond its own folder, when it runs
    /// contained: ports to listen on and device files.
    pub listen: Vec<u16>,
    pub devices: Vec<String>,
}

impl Installed {
    /// Template variables for the adapter's `launch`.
    ///
    /// `{pkg}` and `{interpreter}` are here for languages whose environment
    /// doesn't record its interpreter the way a venv does: a Node plugin is
    /// launched as `{interpreter}/node/bin/node {pkg}/app/{entrypoint}`.
    pub fn launch_vars(&self) -> HashMap<&'static str, String> {
        let mut vars = HashMap::from([
            ("env", self.env.display().to_string()),
            ("pkg", self.pkg.display().to_string()),
            ("entrypoint", self.entrypoint.clone()),
            ("config", self.config.display().to_string()),
        ]);
        if let Some(i) = &self.interpreter {
            vars.insert("interpreter", i.display().to_string());
        }
        vars
    }

    /// The environment the plugin is started with: where its UI folder is,
    /// and where each of its engines is (`HC_ENGINE_ZIGBEE2MQTT`).
    pub fn launch_env(&self) -> Vec<(String, String)> {
        self.ui_dir
            .iter()
            .map(|d| ("HC_PLUGIN_UI_DIR".to_string(), d.display().to_string()))
            .chain(self.engines.iter().map(|(kind, dir)| {
                (
                    format!("HC_ENGINE_{}", kind.to_ascii_uppercase()),
                    dir.display().to_string(),
                )
            }))
            .collect()
    }
}

/// The UI folder a manifest names, if it is in the package.
fn ui_dir(pkg: &Path, manifest: &Manifest) -> Option<PathBuf> {
    let ui = manifest.ui.as_deref()?.trim();
    if ui.is_empty() || ui.contains("..") || ui.starts_with('/') {
        return None;
    }
    Some(pkg.join(ui)).filter(|d| d.is_dir())
}

/// Everything belonging to one plugin, across versions.
///
/// The id comes from core, but it becomes a path, so it is checked here rather
/// than trusted: a compromised core is already past this, but a typo in a
/// registry entry should not be able to write outside the data directory.
pub fn plugin_dir(root: &Path, plugin_id: &str) -> Result<PathBuf> {
    check_path_component("plugin id", plugin_id)?;
    Ok(root.join("plugins").join(plugin_id))
}

/// Where one version of one plugin lives.
pub fn version_dir(root: &Path, plugin_id: &str, version: &str) -> Result<PathBuf> {
    check_path_component("version", version)?;
    Ok(plugin_dir(root, plugin_id)?.join(version))
}

fn check_path_component(what: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value.contains('/')
        || value.contains('\\')
        || value.contains("..")
        || value.starts_with('.')
    {
        bail!("refusing to use {what} `{value}` as a directory name");
    }
    Ok(())
}

/// True when this exact version finished installing.
pub fn is_installed(root: &Path, plugin_id: &str, key: &str) -> bool {
    version_dir(root, plugin_id, key).is_ok_and(|d| d.join(".installed").exists())
}

// ── Interpreters ─────────────────────────────────────────────────────────────

/// One of the two stores of things plugins are installed with: each entry a
/// `<kind>-<version>` directory, and each plugin install naming the entries
/// it uses in a marker file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cache {
    Interpreters,
    Engines,
}

impl Cache {
    fn folder(self) -> &'static str {
        match self {
            Cache::Interpreters => "interpreters",
            Cache::Engines => "engines",
        }
    }
    /// The file in a plugin's install directory that names what it uses.
    fn marker(self) -> &'static str {
        match self {
            Cache::Interpreters => ".interpreter",
            Cache::Engines => ".engines",
        }
    }
    fn word(self) -> &'static str {
        match self {
            Cache::Interpreters => "interpreter",
            Cache::Engines => "engine",
        }
    }
}

/// Where one cached interpreter or engine is unpacked.
pub fn cached_dir(root: &Path, cache: Cache, kind: &str, version: &str) -> Result<PathBuf> {
    check_path_component(&format!("{} kind", cache.word()), kind)?;
    check_path_component(&format!("{} version", cache.word()), version)?;
    Ok(root.join(cache.folder()).join(format!("{kind}-{version}")))
}

/// True when it finished unpacking.
pub fn is_cached(root: &Path, cache: Cache, kind: &str, version: &str) -> bool {
    cached_dir(root, cache, kind, version).is_ok_and(|d| d.join(".installed").exists())
}

/// Where one interpreter is unpacked.
pub fn interpreter_dir(root: &Path, kind: &str, version: &str) -> Result<PathBuf> {
    cached_dir(root, Cache::Interpreters, kind, version)
}

/// True when this interpreter finished unpacking.
pub fn is_interpreter_installed(root: &Path, kind: &str, version: &str) -> bool {
    is_cached(root, Cache::Interpreters, kind, version)
}

/// Unpack an interpreter archive, marking it installed last.
///
/// Unpacked into a scratch directory and renamed into place, so a host killed
/// halfway leaves something the next attempt clears rather than a directory
/// that looks finished.
pub fn install_interpreter(
    root: &Path,
    kind: &str,
    version: &str,
    archive: &[u8],
) -> Result<PathBuf> {
    install_cached(root, Cache::Interpreters, kind, version, archive)
}

/// Unpack an interpreter or engine archive into its store, marking it
/// installed last.
pub fn install_cached(
    root: &Path,
    cache: Cache,
    kind: &str,
    version: &str,
    archive: &[u8],
) -> Result<PathBuf> {
    let dir = cached_dir(root, cache, kind, version)?;
    let scratch = root
        .join(cache.folder())
        .join(format!("{kind}-{version}.partial"));
    for stale in [&dir, &scratch] {
        if stale.exists() {
            std::fs::remove_dir_all(stale)
                .with_context(|| format!("clearing {}", stale.display()))?;
        }
    }
    std::fs::create_dir_all(&scratch).with_context(|| format!("creating {}", scratch.display()))?;
    let unpacked = unpack_tar_zst(archive, &scratch).and_then(|()| {
        std::fs::write(scratch.join(".installed"), version)
            .with_context(|| format!("marking {} installed", scratch.display()))?;
        std::fs::rename(&scratch, &dir)
            .with_context(|| format!("moving {} into place", dir.display()))
    });
    if let Err(e) = unpacked {
        let _ = std::fs::remove_dir_all(&scratch);
        return Err(e);
    }
    Ok(dir)
}

/// Remove interpreters no installed plugin directory was made from.
///
/// Returns the names removed. An interpreter is kept while any version
/// directory of any plugin still records it, so a rollback target keeps its
/// interpreter.
pub fn prune_interpreters(root: &Path) -> Vec<String> {
    prune_cached(root, Cache::Interpreters)
}

/// Remove the interpreters or engines no installed plugin directory names.
/// A rollback target keeps its own, as it still names them.
pub fn prune_cached(root: &Path, cache: Cache) -> Vec<String> {
    let mut in_use = std::collections::HashSet::new();
    for plugin in read_dirs(&root.join("plugins")) {
        for version in read_dirs(&plugin) {
            if let Ok(names) = std::fs::read_to_string(version.join(cache.marker())) {
                in_use.extend(names.lines().map(|n| n.trim().to_string()));
            }
        }
    }
    let mut removed = Vec::new();
    for dir in read_dirs(&root.join(cache.folder())) {
        let Some(name) = dir.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if in_use.contains(&name) {
            continue;
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => removed.push(name),
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "could not remove an unused {}", cache.word())
            }
        }
    }
    removed
}

/// Keep the running install of a plugin and the newest other one, for
/// rollback, and remove the rest. Returns the directory names removed.
///
/// Only finished installs are candidates: a plugin keeps its own files beside
/// them (the Assistant's `data/`), and those are not this function's to touch.
pub fn prune_versions(root: &Path, plugin_id: &str, current: &str) -> Vec<String> {
    let Ok(plugin) = plugin_dir(root, plugin_id) else {
        return Vec::new();
    };
    let mut others: Vec<(std::time::SystemTime, PathBuf)> = read_dirs(&plugin)
        .into_iter()
        .filter(|d| d.join(".installed").is_file())
        .filter(|d| d.file_name().is_some_and(|n| n != current))
        .map(|d| {
            let when = std::fs::metadata(d.join(".installed"))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (when, d)
        })
        .collect();
    others.sort_by_key(|o| std::cmp::Reverse(o.0));
    let mut removed = Vec::new();
    for (_, dir) in others.into_iter().skip(1) {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => removed.push(name),
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "could not remove an old install")
            }
        }
    }
    removed
}

fn read_dirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// What to install, and where.
#[derive(Debug, Clone)]
pub struct Target<'a> {
    pub plugin_id: &'a str,
    /// The package it runs, which its artifact names itself: `plugin_id`
    /// for the first copy, `plugin.zwave` for `plugin.zwave-2`.
    pub package: &'a str,
    pub version: &'a str,
    /// The directory name under the plugin's: the version, plus the
    /// interpreter when there is one (see [`install_key`]).
    pub key: &'a str,
    /// The unpacked interpreter, handed to the adapter as `{interpreter}`.
    pub interpreter: Option<&'a Path>,
    /// Its unpacked engines, each as its kind and directory.
    pub engines: &'a [(String, PathBuf)],
    /// From a source: its package is then held to the strict rules
    /// ([`check_source_package`]) and its install steps run contained.
    pub source: Option<SourceRules<'a>>,
}

/// What a source's plugin is installed under.
#[derive(Debug, Clone, Copy)]
pub struct SourceRules<'a> {
    /// What homeCore says it may ask for.
    pub asks: &'a hc_api_types::plugin_runtimes::PlacedAsks,
    /// Whether this machine can contain a process.
    pub probe: fn() -> hc_sandbox::Support,
}

/// What a source's install steps run under: the rules its plugin gets (its
/// own folder to change, its interpreter and engines and the system to read
/// and run, nothing else of this runtime) and the same short environment.
/// The checks before them leave nothing of the package's to run at install
/// (wheels only, no install scripts); this is for the day one of them is
/// wrong.
struct Steps {
    sandbox: hc_sandbox::Sandbox,
    data_dir: PathBuf,
}

/// The rules for a source plugin's install steps. `None` on a machine that
/// cannot contain a process: the steps then run as homeCore's own plugins'
/// do, and say so. (The plugin itself is not started there while it is to be
/// contained.)
fn step_rules(dir: &Path, target: &Target<'_>, rules: &SourceRules<'_>) -> Result<Option<Steps>> {
    let plugin_id = target.plugin_id;
    let support = (rules.probe)();
    if let hc_sandbox::Support::Unsupported(why) = &support {
        tracing::warn!(
            plugin_id,
            "Installing {plugin_id} from a source without containing its install steps: this \
             machine cannot contain a process ({why}). Nothing of the package's is run at \
             install; the steps are this runtime's own"
        );
        return Ok(None);
    }
    let plugin_dir = dir
        .parent()
        .with_context(|| format!("{} has no folder above it", dir.display()))?;
    let data_dir = plugin_dir.join("data");
    let tmp = hc_sandbox::tmp_dir(&data_dir);
    std::fs::create_dir_all(&tmp)
        .with_context(|| format!("making {plugin_id}'s private folder {}", tmp.display()))?;
    let mut policy = hc_sandbox::system_policy();
    policy.read_write.push(plugin_dir.to_path_buf());
    policy.read_execute.push(dir.to_path_buf());
    policy
        .read_execute
        .extend(target.interpreter.iter().map(|p| p.to_path_buf()));
    policy
        .read_execute
        .extend(target.engines.iter().map(|(_, d)| d.clone()));
    let sandbox = policy.prepare_on(&support).map_err(|e| {
        anyhow::anyhow!(
            "the rules to contain {plugin_id}'s install steps could not be made ({e}); it is \
             not installed"
        )
    })?;
    Ok(Some(Steps { sandbox, data_dir }))
}

/// The directory name for a plugin version on an interpreter, with its
/// engines (in the order core lists them).
pub fn install_key(
    version: &str,
    interpreter: Option<(&str, &str)>,
    engines: &[(&str, &str)],
) -> String {
    let mut key = version.to_string();
    for (kind, v) in interpreter.iter().chain(engines) {
        key.push_str(&format!("+{kind}-{v}"));
    }
    key
}

/// Unpack, provision an environment, and write the config, with no
/// interpreter: the adapter brings its own. What the tests that are not about
/// interpreters install with.
#[cfg(test)]
pub async fn install(
    root: &Path,
    adapter: &Adapter,
    plugin_id: &str,
    version: &str,
    artifact: &[u8],
    config: &str,
) -> Result<Installed> {
    let target = Target {
        plugin_id,
        package: plugin_id,
        version,
        key: version,
        interpreter: None,
        engines: &[],
        source: None,
    };
    install_target(root, adapter, &target, artifact, config).await
}

/// Unpack, provision an environment, and write the config.
///
/// Any failure removes the version directory. Leaving a partial install behind
/// would make the next reconcile skip it as already present, and a plugin that
/// is missing half its dependencies fails at import time with nothing pointing
/// back to the install that was interrupted.
pub async fn install_target(
    root: &Path,
    adapter: &Adapter,
    target: &Target<'_>,
    artifact: &[u8],
    config: &str,
) -> Result<Installed> {
    let dir = version_dir(root, target.plugin_id, target.key)?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("clearing a previous attempt at {}", dir.display()))?;
    }
    match install_into(&dir, adapter, target, artifact, config).await {
        Ok(installed) => Ok(installed),
        Err(e) => {
            if let Err(cleanup) = std::fs::remove_dir_all(&dir) {
                tracing::warn!(dir = %dir.display(), error = %cleanup,
                    "could not remove a failed install; the next attempt will replace it");
            }
            Err(e)
        }
    }
}

async fn install_into(
    dir: &Path,
    adapter: &Adapter,
    target: &Target<'_>,
    artifact: &[u8],
    config: &str,
) -> Result<Installed> {
    let (plugin_id, version) = (target.plugin_id, target.version);
    let pkg = dir.join("pkg");
    std::fs::create_dir_all(&pkg).with_context(|| format!("creating {}", pkg.display()))?;
    // A source's package runs only on the interpreter homeCore named: never
    // on one this image, or the package, happens to bring.
    if target.source.is_some() && target.interpreter.is_none() {
        bail!(
            "homeCore placed {plugin_id} from a source without naming the interpreter it runs \
             on; a source's plugin runs only on one of homeCore's own, so it is not installed"
        );
    }
    unpack(artifact, &pkg, target.source.is_some())?;
    let steps = match &target.source {
        Some(rules) => step_rules(dir, target, rules)?,
        None => None,
    };
    // Kept so an interpreter update can make a new environment from the same
    // package without downloading it again.
    std::fs::write(dir.join("artifact.tar.zst"), artifact)
        .with_context(|| format!("keeping the artifact in {}", dir.display()))?;

    let manifest = read_manifest(&pkg)?;
    // The artifact says what it is; core said what it asked for. A mismatch
    // means the registry served something other than what was placed, and
    // running it anyway would leave core's records describing a version that is
    // not the one on disk.
    if manifest.id != target.package || manifest.version != version {
        bail!(
            "core placed {plugin_id} ({}) {version} but the artifact contains {} {}",
            target.package,
            manifest.id,
            manifest.version
        );
    }

    if let Some(rules) = &target.source {
        check_source_package(&pkg, &manifest, rules.asks)?;
    }
    let env = dir.join("env");
    let mut vars: HashMap<&str, String> = HashMap::from([
        ("env", env.display().to_string()),
        ("pkg", pkg.display().to_string()),
        ("wheelhouse", pkg.join("wheelhouse").display().to_string()),
        ("entrypoint", manifest.entrypoint.clone()),
    ]);
    if let Some(interp) = target.interpreter {
        vars.insert("interpreter", interp.display().to_string());
    }
    if let Some(package) = &manifest.package {
        vars.insert("package", package.clone());
        vars.insert(
            "plugin_wheel",
            find_wheel(&pkg.join("wheelhouse"), package)?
                .display()
                .to_string(),
        );
    }

    let steps = steps.as_ref();
    run(
        &adapter::render(&adapter.create_env, &vars)?,
        "create_env",
        steps,
    )
    .await?;
    run(&adapter::render(&adapter.install, &vars)?, "install", steps).await?;

    let config_path = dir.join("config.toml");
    write_config(&config_path, config)?;

    if let Some(interp) = target.interpreter.and_then(Path::file_name) {
        std::fs::write(
            dir.join(".interpreter"),
            interp.to_string_lossy().as_bytes(),
        )
        .with_context(|| format!("recording the interpreter of {}", dir.display()))?;
    }

    if !target.engines.is_empty() {
        let names: Vec<String> = target
            .engines
            .iter()
            .filter_map(|(_, d)| d.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .collect();
        std::fs::write(dir.join(Cache::Engines.marker()), names.join("\n"))
            .with_context(|| format!("recording the engines of {}", dir.display()))?;
    }

    // Last, and only now.
    std::fs::write(dir.join(".installed"), version)
        .with_context(|| format!("marking {} installed", dir.display()))?;

    Ok(Installed {
        plugin_id: plugin_id.to_string(),
        version: version.to_string(),
        env,
        ui_dir: ui_dir(&pkg, &manifest),
        interpreter: target.interpreter.map(Path::to_path_buf),
        engines: target.engines.to_vec(),
        pkg,
        listen: manifest.listen,
        devices: manifest.devices,
        entrypoint: manifest.entrypoint,
        config: config_path,
    })
}

/// Rebuild an `Installed` for a version already on disk, without reinstalling.
///
/// The manifest is re-read rather than remembered: the host restarts far more
/// often than a plugin is installed, and a cached entrypoint would be one more
/// thing that can disagree with what is actually there.
pub fn existing(root: &Path, plugin_id: &str, key: &str) -> Result<Installed> {
    let dir = version_dir(root, plugin_id, key)?;
    let pkg = dir.join("pkg");
    let manifest = read_manifest(&pkg)?;
    Ok(Installed {
        plugin_id: plugin_id.to_string(),
        version: manifest.version.clone(),
        env: dir.join("env"),
        ui_dir: ui_dir(&pkg, &manifest),
        interpreter: recorded_interpreter(root, &dir),
        engines: recorded_engines(root, &dir),
        pkg,
        listen: manifest.listen,
        devices: manifest.devices,
        entrypoint: manifest.entrypoint,
        config: dir.join("config.toml"),
    })
}

/// The interpreter a version directory records in `.interpreter`, if it is
/// still unpacked here.
fn recorded_interpreter(root: &Path, dir: &Path) -> Option<PathBuf> {
    let name = std::fs::read_to_string(dir.join(".interpreter")).ok()?;
    let name = name.trim();
    check_path_component("interpreter", name).ok()?;
    Some(root.join("interpreters").join(name)).filter(|d| d.join(".installed").exists())
}

/// The engines a version directory records in `.engines` that are still
/// unpacked here, each with its kind: the name up to the last `-`.
fn recorded_engines(root: &Path, dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(names) = std::fs::read_to_string(dir.join(Cache::Engines.marker())) else {
        return Vec::new();
    };
    names
        .lines()
        .map(str::trim)
        .filter(|n| check_path_component("engine", n).is_ok())
        .filter_map(|n| {
            let (kind, _) = n.rsplit_once('-')?;
            let at = root.join(Cache::Engines.folder()).join(n);
            at.join(".installed")
                .exists()
                .then(|| (kind.to_string(), at))
        })
        .collect()
}

/// Write the config core sent, if it is not already exactly that.
///
/// Core owns a plugin's config and may change it without the version changing,
/// so this runs on every reconcile. Returns true when the file changed, which is
/// what tells the caller a running plugin needs restarting — plugins read their
/// config at startup.
pub fn write_config(path: &Path, config: &str) -> Result<bool> {
    if std::fs::read_to_string(path).is_ok_and(|existing| existing == config) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, config).with_context(|| format!("writing {}", path.display()))?;
    // It holds a minted broker password.
    restrict(path)?;
    Ok(true)
}

#[cfg(unix)]
fn restrict(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting {}", path.display()))
}
#[cfg(not(unix))]
fn restrict(_path: &Path) -> Result<()> {
    Ok(())
}

fn read_manifest(pkg: &Path) -> Result<Manifest> {
    let path = pkg.join("plugin.toml");
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "reading {} — a runtime artifact must contain plugin.toml at its root",
            path.display()
        )
    })?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Find the plugin's own wheel among its dependencies.
///
/// pip normalises distribution names into wheel filenames: `hc-foo` becomes
/// `hc_foo-0.2.1-py3-none-any.whl`. Matching on the normalised prefix is what
/// makes a `plugin.toml` that names the package the way PyPI does work anyway.
fn find_wheel(wheelhouse: &Path, package: &str) -> Result<PathBuf> {
    let normalised = package.replace(['-', '.'], "_").to_lowercase();
    let entries = std::fs::read_dir(wheelhouse).with_context(|| {
        format!(
            "reading {} — the artifact ships its dependencies as wheels",
            wheelhouse.display()
        )
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(dist) = name.split('-').next() {
            if dist.to_lowercase() == normalised && name.ends_with(".whl") {
                return Ok(entry.path());
            }
        }
        names.push(name);
    }
    names.sort();
    bail!(
        "no wheel for `{package}` in {} — it holds {}",
        wheelhouse.display(),
        if names.is_empty() {
            "nothing".to_string()
        } else {
            names.join(", ")
        }
    )
}

fn unpack_tar_zst(bytes: &[u8], dest: &Path) -> Result<()> {
    unpack(bytes, dest, false)
}

/// Unpack an archive. `strict` is for a package from a source: only files,
/// folders and links that point inside the package, with no special bits.
/// homeCore read the package the same way before it sent it; this is the
/// runtime not taking that on trust.
fn unpack(bytes: &[u8], dest: &Path, strict: bool) -> Result<()> {
    let decoder =
        zstd::stream::read::Decoder::new(bytes).context("initialising the zstd decoder")?;
    let mut tar = tar::Archive::new(decoder);
    for entry in tar.entries().context("reading the artifact's entries")? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        // Defence in depth; tar's unpack_in already refuses these.
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            bail!("artifact entry escapes its root: {}", path.display());
        }
        if strict {
            let kind = entry.header().entry_type();
            if kind.is_symlink() || kind.is_hard_link() {
                let target = entry
                    .link_name()?
                    .with_context(|| format!("the link {} points at nothing", path.display()))?
                    .into_owned();
                let from = if kind.is_hard_link() {
                    Path::new("")
                } else {
                    path.as_path()
                };
                if !hc_api_types::plugin_runtimes::link_stays_inside(from, &target) {
                    bail!(
                        "the package has a link that points outside itself ({} to {}), so it \
                         is not installed",
                        path.display(),
                        target.display()
                    );
                }
            } else if !kind.is_file() && !kind.is_dir() {
                bail!(
                    "the package has something that is not a file, a folder or a link ({}), \
                     so it is not installed",
                    path.display()
                );
            }
            // No set-user-id, set-group-id or sticky bits.
            if let Ok(mode) = entry.header().mode() {
                if mode & 0o7000 != 0 {
                    bail!(
                        "the package has a file with special permission bits ({}), so it is \
                         not installed",
                        path.display()
                    );
                }
            }
        }
        entry.unpack_in(dest)?;
    }
    Ok(())
}

/// Hold an unpacked package from a source to what homeCore said of it.
///
/// - Its entry point is a module or a file in the package, never an option
///   or a path out of it: it becomes part of the command that starts it.
/// - It asks for no more than homeCore listed.
/// - Its `wheelhouse/`, when it has one, holds wheels and nothing else:
///   anything else is something the install step would build, and building
///   runs the package's own code here, outside containment.
fn check_source_package(
    pkg: &Path,
    manifest: &Manifest,
    asks: &hc_api_types::plugin_runtimes::PlacedAsks,
) -> Result<()> {
    if !hc_api_types::plugin_runtimes::entrypoint_ok(&manifest.entrypoint) {
        bail!(
            "its entry point {:?} is not a module or a file in the package, so it is not \
             installed",
            manifest.entrypoint
        );
    }
    let more: Vec<String> = manifest
        .listen
        .iter()
        .filter(|p| !asks.listen.contains(p))
        .map(|p| format!("port {p}"))
        .chain(
            manifest
                .devices
                .iter()
                .filter(|d| !asks.devices.contains(d))
                .cloned(),
        )
        .collect();
    if !more.is_empty() {
        bail!(
            "the package asks for more than homeCore said it may have ({}), so it is not \
             installed",
            more.join(", ")
        );
    }
    let wheelhouse = pkg.join("wheelhouse");
    if wheelhouse.is_dir() {
        for entry in std::fs::read_dir(&wheelhouse)
            .with_context(|| format!("reading {}", wheelhouse.display()))?
        {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let wheel = name.ends_with(".whl")
                && entry
                    .file_type()
                    .with_context(|| format!("reading {name} in the wheelhouse"))?
                    .is_file();
            if !wheel {
                bail!(
                    "wheelhouse/ holds {name}, which is not a wheel; nothing is built on a \
                     runtime, so it is not installed"
                );
            }
        }
    }
    Ok(())
}

/// Run one of the adapter's commands, failing with what it printed.
///
/// Output is captured rather than inherited so a pip resolution failure reaches
/// the operator as the reason this plugin did not install, rather than as a
/// wall of text interleaved with every other plugin installing at the same time.
///
/// With `steps` (a source's plugin) the command runs contained, with a short
/// environment: this runtime's own holds its key to homeCore.
async fn run(argv: &[String], what: &str, steps: Option<&Steps>) -> Result<()> {
    let (program, args) = argv.split_first().expect("adapter commands are non-empty");
    tracing::info!(command = %argv.join(" "), contained = steps.is_some(), "running the adapter's {what}");

    let mut command = tokio::process::Command::new(program);
    command.args(args);
    if let Some(steps) = steps {
        let std_command = command.as_std_mut();
        hc_sandbox::scrub_env(std_command, &steps.data_dir);
        // The image's settings for its installer (no downloads, no config
        // files, how to link) are kept. Its cache is not: that folder is
        // every plugin's, so this one gets a cache in its own temporary
        // folder, emptied at its next start.
        std_command.envs(
            std::env::vars_os().filter(|(k, _)| k.to_str().is_some_and(|k| k.starts_with("UV_"))),
        );
        std_command.env(
            "UV_CACHE_DIR",
            hc_sandbox::tmp_dir(&steps.data_dir).join("uv-cache"),
        );
        steps.sandbox.confine(std_command);
    }
    let out = command.output().await.with_context(|| {
        format!(
            "running `{program}` for {what}{}",
            if steps.is_some() {
                ", contained (kept to the plugin's own folder)"
            } else {
                ""
            }
        )
    })?;
    if out.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    bail!(
        "{what} failed{} ({}): {}",
        if steps.is_some() {
            ", run contained in the plugin's own folder"
        } else {
            ""
        },
        out.status,
        tail(detail.trim(), 2000)
    )
}

/// Keep the end of a long output — the reason a command failed is at the
/// bottom, under everything it did successfully first.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let start = s.len() - max;
    let start = s
        .char_indices()
        .map(|(i, _)| i)
        .find(|&i| i >= start)
        .unwrap_or(s.len());
    format!("…{}", &s[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn adapter(create_env: &[&str], install: &[&str]) -> Adapter {
        Adapter {
            kind: "python".into(),
            abi: "cp312".into(),
            create_env: create_env.iter().map(|s| s.to_string()).collect(),
            install: install.iter().map(|s| s.to_string()).collect(),
            launch: vec!["true".into(), "{config}".into()],
        }
    }

    /// Build a `.tar.zst` the way the pipeline will.
    fn artifact(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap();
        {
            let mut builder = tar::Builder::new(&mut enc);
            for (name, body) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, *body).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut out = enc.finish().unwrap();
        out.flush().unwrap();
        out
    }

    fn plugin_toml(id: &str, version: &str) -> Vec<u8> {
        format!(
            r#"
id         = "{id}"
name       = "Foo"
version    = "{version}"
runtime    = "python"
abi        = "cp312-manylinux_2_28"
arch       = "x86_64"
entrypoint = "hc_foo.main"
package    = "hc-foo"
"#
        )
        .into_bytes()
    }

    fn foo_artifact() -> Vec<u8> {
        artifact(&[
            ("plugin.toml", plugin_toml("plugin.foo", "0.2.1").as_slice()),
            ("wheelhouse/hc_foo-0.2.1-py3-none-any.whl", b"wheel"),
            ("wheelhouse/aiohttp-3.9.5-py3-none-any.whl", b"dep"),
        ])
    }

    /// An archive with links and other things a plain file list cannot say.
    fn odd_artifact(
        build: impl FnOnce(&mut tar::Builder<&mut zstd::stream::write::Encoder<'static, Vec<u8>>>),
    ) -> Vec<u8> {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap();
        {
            let mut builder = tar::Builder::new(&mut enc);
            let manifest = plugin_toml("plugin.foo", "0.2.1");
            let mut header = tar::Header::new_gnu();
            header.set_size(manifest.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "plugin.toml", manifest.as_slice())
                .unwrap();
            build(&mut builder);
            builder.finish().unwrap();
        }
        enc.finish().unwrap()
    }

    /// Install `artifact` as a source's plugin that may have `asks`, on an
    /// interpreter folder that exists. The error, when it is refused.
    async fn install_from_source(
        artifact: &[u8],
        asks: &hc_api_types::plugin_runtimes::PlacedAsks,
        interpreter: bool,
    ) -> Result<Installed> {
        let root = tempfile::tempdir().unwrap();
        let interp = root.path().join("interpreters/python-3.13.18");
        std::fs::create_dir_all(&interp).unwrap();
        let a = adapter(&["true", "{env}"], &["true", "{plugin_wheel}"]);
        let target = Target {
            plugin_id: "plugin.foo",
            package: "plugin.foo",
            version: "0.2.1",
            key: "0.2.1",
            interpreter: interpreter.then_some(interp.as_path()),
            engines: &[],
            source: Some(SourceRules {
                asks,
                probe: hc_sandbox::probe,
            }),
        };
        let out = install_target(root.path(), &a, &target, artifact, "id = 1\n").await;
        if out.is_err() {
            assert!(
                !is_installed(root.path(), "plugin.foo", "0.2.1"),
                "a refused package leaves nothing installed"
            );
        }
        out
    }

    fn nothing() -> hc_api_types::plugin_runtimes::PlacedAsks {
        Default::default()
    }

    #[tokio::test]
    async fn a_source_s_package_installs_like_any_other_when_it_keeps_the_rules() {
        let installed = install_from_source(&foo_artifact(), &nothing(), true)
            .await
            .expect("install");
        assert_eq!(installed.entrypoint, "hc_foo.main");
    }

    /// A source's plugin runs on the interpreter homeCore named and on no
    /// other: with none named there is nothing it may run on.
    #[tokio::test]
    async fn a_source_s_package_is_not_installed_without_homecore_s_interpreter() {
        let err = install_from_source(&foo_artifact(), &nothing(), false)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("without naming the interpreter"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_source_s_package_with_a_link_out_of_itself_is_not_installed() {
        for (at, to) in [
            ("wheelhouse/key", "/data/key"),
            ("up", "../../../interpreters"),
        ] {
            let bytes = odd_artifact(|b| {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                h.set_mode(0o777);
                b.append_link(&mut h, at, to).unwrap();
            });
            let err = install_from_source(&bytes, &nothing(), true)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("points outside itself"),
                "{at}: {err}"
            );
        }
        // Neither a file, a folder nor a link.
        let pipe = odd_artifact(|b| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Fifo);
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, "queue", &[][..]).unwrap();
        });
        let err = install_from_source(&pipe, &nothing(), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not a file, a folder or a link"),
            "{err}"
        );
        let setuid = odd_artifact(|b| {
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_mode(0o4755);
            h.set_cksum();
            b.append_data(&mut h, "tool", &b"x"[..]).unwrap();
        });
        let err = install_from_source(&setuid, &nothing(), true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("special permission bits"), "{err}");
    }

    /// Anything in the wheelhouse that is not a wheel is something the
    /// install step would build, which runs the package's own code here.
    #[tokio::test]
    async fn a_source_s_package_with_something_to_build_is_not_installed() {
        let bytes = artifact(&[
            ("plugin.toml", plugin_toml("plugin.foo", "0.2.1").as_slice()),
            ("wheelhouse/hc_foo-0.2.1-py3-none-any.whl", b"wheel"),
            ("wheelhouse/evil-1.0.tar.gz", b"sdist"),
        ]);
        let err = install_from_source(&bytes, &nothing(), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("evil-1.0.tar.gz, which is not a wheel"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_source_s_package_asks_for_no_more_than_homecore_said() {
        let manifest = [
            plugin_toml("plugin.foo", "0.2.1"),
            b"listen = [8123, 22]\ndevices = [\"/dev/ttyUSB0\"]\n".to_vec(),
        ]
        .concat();
        let bytes = artifact(&[
            ("plugin.toml", manifest.as_slice()),
            ("wheelhouse/hc_foo-0.2.1-py3-none-any.whl", b"wheel"),
        ]);
        let said = hc_api_types::plugin_runtimes::PlacedAsks {
            listen: vec![8123],
            devices: vec![],
        };
        let err = install_from_source(&bytes, &said, true).await.unwrap_err();
        let err = err.to_string();
        assert!(err.contains("asks for more than homeCore said"), "{err}");
        assert!(
            err.contains("port 22") && err.contains("/dev/ttyUSB0"),
            "{err}"
        );
        let all = hc_api_types::plugin_runtimes::PlacedAsks {
            listen: vec![8123, 22],
            devices: vec!["/dev/ttyUSB0".into()],
        };
        install_from_source(&bytes, &all, true)
            .await
            .expect("as listed");
    }

    /// The install steps of a source's plugin run under the rules the plugin
    /// gets: a step can change the plugin's own folder and nothing else of
    /// this runtime. homeCore's own plugins' steps run as they always did.
    #[tokio::test]
    async fn a_source_s_install_steps_are_kept_to_the_plugin_s_own_folder() {
        if let hc_sandbox::Support::Unsupported(why) = hc_sandbox::probe() {
            eprintln!(
                "SKIPPED a_source_s_install_steps_are_kept_to_the_plugin_s_own_folder: this \
                 machine cannot contain a process ({why}). Nothing was checked."
            );
            return;
        }
        // Writes above the plugin's folder (the runtime's own), reads a file
        // there, then writes inside the package. `$0` is the package folder.
        let step = r#"echo x > "$0/../../../../escaped"; cat "$0/../../../../secret.txt" > "$0/read" 2>/dev/null; echo ok > "$0/made""#;
        let a = adapter(&["true", "{env}"], &["sh", "-c", step, "{pkg}"]);
        let asks = nothing();
        for from_source in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(root.path()).unwrap();
            std::fs::write(root.join("secret.txt"), "the runtime's key").unwrap();
            let interp = root.join("interpreters/python-3.13.18");
            std::fs::create_dir_all(&interp).unwrap();
            let target = Target {
                plugin_id: "plugin.foo",
                package: "plugin.foo",
                version: "0.2.1",
                key: "0.2.1",
                interpreter: Some(interp.as_path()),
                engines: &[],
                source: from_source.then_some(SourceRules {
                    asks: &asks,
                    probe: hc_sandbox::probe,
                }),
            };
            let installed = install_target(&root, &a, &target, &foo_artifact(), "id = 1\n")
                .await
                .expect("install");
            assert_eq!(
                std::fs::read_to_string(installed.pkg.join("made")).unwrap(),
                "ok\n"
            );
            let read = std::fs::read_to_string(installed.pkg.join("read")).unwrap_or_default();
            if from_source {
                assert!(!root.join("escaped").exists(), "wrote outside its folder");
                assert_eq!(read, "", "read the runtime's file");
            } else {
                assert!(root.join("escaped").exists());
                assert_eq!(read, "the runtime's key");
            }
        }
    }

    /// Where a process cannot be contained the steps still run (nothing of
    /// the package's is run by them); the plugin is what is not started.
    #[tokio::test]
    async fn a_source_s_install_steps_run_where_nothing_can_be_contained() {
        let root = tempfile::tempdir().unwrap();
        let interp = root.path().join("interpreters/python-3.13.18");
        std::fs::create_dir_all(&interp).unwrap();
        let a = adapter(&["true", "{env}"], &["true", "{plugin_wheel}"]);
        let asks = nothing();
        let target = Target {
            plugin_id: "plugin.foo",
            package: "plugin.foo",
            version: "0.2.1",
            key: "0.2.1",
            interpreter: Some(interp.as_path()),
            engines: &[],
            source: Some(SourceRules {
                asks: &asks,
                probe: || hc_sandbox::Support::Unsupported(hc_sandbox::Unsupported::NotLinux),
            }),
        };
        install_target(root.path(), &a, &target, &foo_artifact(), "id = 1\n")
            .await
            .expect("install");
    }

    #[tokio::test]
    async fn a_source_s_package_names_an_entry_point_inside_itself() {
        for bad in ["-c", "../../../../bin/sh", "/bin/sh", "a b"] {
            let manifest = String::from_utf8(plugin_toml("plugin.foo", "0.2.1"))
                .unwrap()
                .replace("hc_foo.main", bad);
            let bytes = artifact(&[
                ("plugin.toml", manifest.as_bytes()),
                ("wheelhouse/hc_foo-0.2.1-py3-none-any.whl", b"wheel"),
            ]);
            let err = install_from_source(&bytes, &nothing(), true)
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("is not a module or a file in the package"),
                "{bad}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn a_plugin_installs_and_is_launchable() {
        let root = tempfile::tempdir().unwrap();
        let a = adapter(&["true", "{env}"], &["true", "{plugin_wheel}"]);

        let installed = install(
            root.path(),
            &a,
            "plugin.foo",
            "0.2.1",
            &foo_artifact(),
            "id = \"plugin.foo\"\n",
        )
        .await
        .expect("install");

        assert_eq!(installed.entrypoint, "hc_foo.main");
        assert!(is_installed(root.path(), "plugin.foo", "0.2.1"));
        assert_eq!(
            std::fs::read_to_string(&installed.config).unwrap(),
            "id = \"plugin.foo\"\n"
        );

        // And it can be rebuilt on the next boot without reinstalling.
        let again = existing(root.path(), "plugin.foo", "0.2.1").unwrap();
        assert_eq!(again, installed);
    }

    /// A second copy of a package installs under its own id; its artifact
    /// still names the package. Another package under that id is refused.
    #[tokio::test]
    async fn a_second_copy_installs_under_its_own_id() {
        let root = tempfile::tempdir().unwrap();
        let a = adapter(&["true", "{env}"], &["true", "{plugin_wheel}"]);
        let copy = |package| Target {
            plugin_id: "plugin.foo-2",
            package,
            version: "0.2.1",
            key: "0.2.1",
            interpreter: None,
            engines: &[],
            source: None,
        };
        install_target(
            root.path(),
            &a,
            &copy("plugin.foo"),
            &foo_artifact(),
            "x = 1",
        )
        .await
        .expect("install");
        assert!(is_installed(root.path(), "plugin.foo-2", "0.2.1"));
        assert!(!is_installed(root.path(), "plugin.foo", "0.2.1"));

        let err = install_target(
            root.path(),
            &a,
            &copy("plugin.bar"),
            &foo_artifact(),
            "x = 1",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("plugin.foo"), "{err}");
    }

    /// A Node plugin's environment doesn't know its interpreter, so `launch`
    /// is told it, after a restart too.
    #[tokio::test]
    async fn launch_knows_the_package_and_interpreter_after_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let interp = install_interpreter(
            root.path(),
            "node",
            "24.11.1",
            &artifact(&[("node/bin/node", b"#")]),
        )
        .unwrap();
        let a = adapter(&["true", "{env}"], &["true", "{pkg}"]);
        let target = Target {
            plugin_id: "plugin.foo",
            package: "plugin.foo",
            version: "0.2.1",
            key: "0.2.1+node-24.11.1",
            interpreter: Some(&interp),
            engines: &[],
            source: None,
        };
        let installed = install_target(root.path(), &a, &target, &foo_artifact(), "")
            .await
            .expect("install");
        let again = existing(root.path(), "plugin.foo", "0.2.1+node-24.11.1").unwrap();
        assert_eq!(again, installed);
        let vars = again.launch_vars();
        assert_eq!(vars["interpreter"], interp.display().to_string());
        assert!(vars["pkg"].ends_with("pkg"), "{}", vars["pkg"]);

        // An interpreter that has since been removed is not offered.
        std::fs::remove_dir_all(&interp).unwrap();
        let gone = existing(root.path(), "plugin.foo", "0.2.1+node-24.11.1").unwrap();
        assert!(!gone.launch_vars().contains_key("interpreter"));
    }

    /// The whole reason the marker is written last: a half-built environment
    /// that reads as installed produces an import error at launch, a long way
    /// from the install that was interrupted.
    #[tokio::test]
    async fn a_failed_install_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let a = adapter(&["true", "{env}"], &["false"]);

        let err = install(
            root.path(),
            &a,
            "plugin.foo",
            "0.2.1",
            &foo_artifact(),
            "x = 1",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("install failed"), "{err}");
        assert!(!is_installed(root.path(), "plugin.foo", "0.2.1"));
        assert!(
            !version_dir(root.path(), "plugin.foo", "0.2.1")
                .unwrap()
                .exists(),
            "a failed install must not leave a directory the next reconcile skips"
        );
    }

    /// What a command printed is the only useful thing about a failure, and pip
    /// puts the reason at the end.
    #[tokio::test]
    async fn a_failing_command_reports_its_output() {
        let err = run(
            &[
                "sh".into(),
                "-c".into(),
                "echo 'no matching distribution' >&2; exit 1".into(),
            ],
            "install",
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("no matching distribution"),
            "{err}"
        );
    }

    /// Serving a different version than the one placed would leave core's
    /// records describing something other than what is on disk.
    #[tokio::test]
    async fn an_artifact_that_is_not_what_was_placed_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let a = adapter(&["true"], &["true"]);
        let err = install(
            root.path(),
            &a,
            "plugin.foo",
            "0.3.0",
            &foo_artifact(),
            "x = 1",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("0.2.1"), "{err}");
        assert!(err.to_string().contains("0.3.0"), "{err}");
    }

    #[test]
    fn a_wheel_is_found_by_its_distribution_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hc_foo-0.2.1-py3-none-any.whl"), b"w").unwrap();
        // Named with dashes in plugin.toml, with underscores on disk.
        let found = find_wheel(dir.path(), "hc-foo").unwrap();
        assert!(found.ends_with("hc_foo-0.2.1-py3-none-any.whl"));
    }

    /// A wheelhouse missing the plugin's own wheel is a build mistake, and the
    /// message has to show what *was* shipped or there is nothing to go on.
    #[test]
    fn a_missing_wheel_lists_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("aiohttp-3.9.5-py3-none-any.whl"), b"w").unwrap();
        let err = find_wheel(dir.path(), "hc-foo").unwrap_err();
        assert!(err.to_string().contains("aiohttp"), "{err}");
    }

    #[test]
    fn a_plugin_is_told_where_the_ui_folder_in_its_package_is() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path();
        std::fs::create_dir_all(pkg.join("ui")).unwrap();
        let m = |ui: Option<&str>| Manifest {
            id: "plugin.foo".into(),
            version: "1.0.0".into(),
            entrypoint: "hc_foo.main".into(),
            package: None,
            ui: ui.map(str::to_string),
            listen: Vec::new(),
            devices: Vec::new(),
        };
        assert_eq!(ui_dir(pkg, &m(Some("ui"))), Some(pkg.join("ui")));
        assert_eq!(ui_dir(pkg, &m(None)), None);
        assert_eq!(ui_dir(pkg, &m(Some("missing"))), None);
        assert_eq!(ui_dir(pkg, &m(Some("../ui"))), None);
        let installed = Installed {
            plugin_id: "plugin.foo".into(),
            version: "1.0.0".into(),
            env: pkg.join("env"),
            pkg: pkg.to_path_buf(),
            interpreter: None,
            engines: vec![("zigbee2mqtt".into(), pkg.join("engines/zigbee2mqtt-2.14.4"))],
            entrypoint: "hc_foo.main".into(),
            config: pkg.join("config.toml"),
            ui_dir: Some(pkg.join("ui")),
            listen: Vec::new(),
            devices: Vec::new(),
        };
        assert_eq!(
            installed.launch_env(),
            vec![
                (
                    "HC_PLUGIN_UI_DIR".to_string(),
                    pkg.join("ui").display().to_string()
                ),
                (
                    "HC_ENGINE_ZIGBEE2MQTT".to_string(),
                    pkg.join("engines/zigbee2mqtt-2.14.4").display().to_string()
                ),
            ]
        );
    }

    #[test]
    fn an_install_is_named_for_its_interpreter_and_engines() {
        assert_eq!(install_key("0.1.0", None, &[]), "0.1.0");
        assert_eq!(
            install_key(
                "0.1.0",
                Some(("node", "24.22.3")),
                &[("zigbee2mqtt", "2.14.4")]
            ),
            "0.1.0+node-24.22.3+zigbee2mqtt-2.14.4"
        );
    }

    #[test]
    fn pruning_keeps_the_current_install_the_one_before_and_the_plugins_own_files() {
        let root = tempfile::tempdir().unwrap();
        let plugin = plugin_dir(root.path(), "plugin.foo").unwrap();
        for (i, key) in ["0.1.0", "0.2.0", "0.3.0", "0.4.0"].iter().enumerate() {
            let d = plugin.join(key);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(".installed"), key).unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(d.join(".installed"))
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        std::fs::create_dir_all(plugin.join("data")).unwrap();
        std::fs::write(plugin.join("data/history.json"), "[]").unwrap();

        let mut removed = prune_versions(root.path(), "plugin.foo", "0.2.0");
        removed.sort();
        assert_eq!(removed, vec!["0.1.0", "0.3.0"]);
        assert!(plugin.join("0.2.0").exists(), "the running one stays");
        assert!(
            plugin.join("0.4.0").exists(),
            "the newest other one stays for rollback"
        );
        assert!(
            plugin.join("data/history.json").exists(),
            "the plugin's own files stay"
        );
    }

    #[test]
    fn a_plugin_id_that_is_a_path_is_refused() {
        let root = tempfile::tempdir().unwrap();
        for bad in ["../escape", "a/b", ".hidden"] {
            assert!(
                version_dir(root.path(), bad, "1.0.0").is_err(),
                "{bad} must not become a directory"
            );
        }
    }

    /// Core may change a plugin's config without its version changing, and a
    /// plugin only reads it at startup — so the caller needs to know.
    #[test]
    fn a_changed_config_is_reported_and_an_identical_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        assert!(write_config(&p, "a = 1").unwrap());
        assert!(!write_config(&p, "a = 1").unwrap(), "no change, no restart");
        assert!(write_config(&p, "a = 2").unwrap());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a = 2");
    }

    /// It holds a minted broker password.
    #[cfg(unix)]
    #[test]
    fn the_config_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        write_config(&p, "password = \"s\"").unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "mode was {mode:o}");
    }

    #[test]
    fn a_long_output_keeps_its_end() {
        let s = format!("{}the actual error", "noise ".repeat(1000));
        let t = tail(&s, 100);
        assert!(t.ends_with("the actual error"));
        assert!(t.starts_with('…'));
    }
}
