//! Making what is running match what core says should be running.
//!
//! Core holds the desired state and the runtime converges on it. That is the
//! whole reason a lost container volume costs nothing: the identity is the only
//! thing core cannot regenerate, and everything else here is rebuilt from the
//! placement list on the next pass.
//!
//! Convergence rather than events, deliberately. A missed message, a restart
//! mid-install, a container that was down when something was placed — all of
//! them are the same case, which is "what is here disagrees with what should
//! be", and all of them are fixed by the same code path.

use crate::adapter::{self, Adapter};
use crate::broker::BrokerHost;
use crate::core_client::{CoreClient, Desired};
use crate::install::{self, Installed};
use crate::supervisor::{self, Supervised};
use anyhow::{Context, Result};
use hc_api_types::plugin_runtimes::{InstallStep, InterpreterRef};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;

/// A plugin this host currently has running.
struct Running {
    version: String,
    /// Its install directory: version and interpreter. A placement whose key
    /// differs is a new install, even at the same plugin version.
    key: String,
    /// e.g. `python 3.13.18`, for the runtime's page.
    interpreter: Option<String>,
    /// The config it was launched with. A plugin reads its config once, at
    /// startup, so a change here is a restart rather than a no-op.
    config: String,
    /// Whether it was started contained. A change is a restart.
    contained: bool,
    /// When this version was started, for the runtime's page.
    since: chrono::DateTime<chrono::Utc>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// One hosted plugin, as the runtime's page shows it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Hosted {
    pub plugin_id: String,
    pub version: String,
    /// e.g. `python 3.13.18`.
    pub interpreter: Option<String>,
    pub since: chrono::DateTime<chrono::Utc>,
}

/// What one pass did, for the log line and for the tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pass {
    pub started: Vec<String>,
    pub restarted: Vec<String>,
    pub stopped: Vec<String>,
    pub unchanged: Vec<String>,
    /// Plugins that could not be provisioned this pass, with the reason. Not
    /// fatal: one plugin whose wheelhouse is broken must not stop the others
    /// from running, and the next pass tries again.
    pub failed: Vec<(String, String)>,
}

impl Pass {
    pub fn changed_anything(&self) -> bool {
        !self.started.is_empty() || !self.restarted.is_empty() || !self.stopped.is_empty()
    }
}

/// Called with `(plugin_id, looping)` when a hosted plugin starts or stops
/// crash-looping, so the host can raise and withdraw a notice. Shared with every
/// supervisor task, hence the `Arc`.
type CrashLoopReporter = Arc<dyn Fn(&str, bool) + Send + Sync>;

/// Hosted plugins someone asked to restart (the runtime's `restart_plugin`
/// action), carried out by the next pass: stopped, then started again by the
/// same convergence as everything else.
pub type RestartRequests = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

pub struct Reconciler {
    root: PathBuf,
    adapter: Adapter,
    client: CoreClient,
    running: HashMap<String, Running>,
    on_crash_loop: CrashLoopReporter,
    /// Makes the broker address in each hosted plugin's config reachable from
    /// this container. None in tests, which never connect.
    broker: Option<BrokerHost>,
    /// Restarts asked for since the last pass.
    restarts: RestartRequests,
    /// Told when a plugin that is to run contained cannot be (with why), and
    /// when it can again (`None`).
    on_cannot_contain: ContainReporter,
    /// Whether this machine can contain a process. Its own in tests.
    probe: fn() -> hc_sandbox::Support,
    /// How each hosted plugin runs, for homeCore to be told.
    states: Arc<ContainStates>,
}

type ContainReporter = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;

/// How each hosted plugin runs, for homeCore: what the supervisors and the
/// reconciler last saw, sent whole whenever it changes.
#[derive(Default)]
pub struct ContainStates {
    said: std::sync::Mutex<HashMap<String, hc_api_types::plugin_runtimes::ContainmentReport>>,
    changed: tokio::sync::Notify,
}

impl ContainStates {
    fn set(
        &self,
        plugin_id: &str,
        contained: bool,
        in_force: Option<(bool, bool)>,
        refused: Option<&str>,
    ) {
        let report = hc_api_types::plugin_runtimes::ContainmentReport {
            plugin_id: plugin_id.to_string(),
            contained,
            in_force: in_force.map(
                |(files, listening)| hc_api_types::plugin_runtimes::InForce { files, listening },
            ),
            refused: refused.map(str::to_string),
        };
        let mut said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        if said.get(plugin_id) != Some(&report) {
            said.insert(plugin_id.to_string(), report);
            self.changed.notify_one();
        }
    }

    fn remove(&self, plugin_id: &str) {
        let mut said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        if said.remove(plugin_id).is_some() {
            self.changed.notify_one();
        }
    }

    /// Everything, sorted by plugin id.
    pub fn all(&self) -> hc_api_types::plugin_runtimes::ContainmentReports {
        let said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        let mut plugins: Vec<_> = said.values().cloned().collect();
        plugins.sort_by(|a, b| a.plugin_id.cmp(&b.plugin_id));
        hc_api_types::plugin_runtimes::ContainmentReports { plugins }
    }

    /// Resolves when something changed since this was last awaited.
    pub async fn changed(&self) {
        self.changed.notified().await
    }
}

impl Reconciler {
    pub fn new(
        root: PathBuf,
        adapter: Adapter,
        client: CoreClient,
        on_crash_loop: impl Fn(&str, bool) + Send + Sync + 'static,
    ) -> Self {
        Self {
            root,
            adapter,
            client,
            running: HashMap::new(),
            on_crash_loop: Arc::new(on_crash_loop),
            broker: None,
            restarts: RestartRequests::default(),
            on_cannot_contain: Arc::new(|_, _| {}),
            probe: hc_sandbox::probe,
            states: Arc::default(),
        }
    }

    /// Who to tell when a plugin homeCore says runs contained cannot be on
    /// this runtime (it is then not started), and when it can again.
    pub fn with_contain_reporter(
        mut self,
        report: impl Fn(&str, Option<&str>) + Send + Sync + 'static,
    ) -> Self {
        self.on_cannot_contain = Arc::new(report);
        self
    }

    /// What a contained plugin may reach on this runtime. Everything of its
    /// own is in `plugins/<id>/`: its installs (each with the settings file
    /// homeCore sends and what the plugin keeps beside it), `logs/` and
    /// `data/`. It may change that folder and nothing else; it may read and
    /// run its package, its interpreter and its engines.
    ///
    /// Its whole folder is writable, its unpacked package included: the SDKs
    /// keep the device list beside the settings file, which is inside the
    /// install. Nothing shared with another plugin is.
    fn contain(&self, d: &Desired, installed: &Installed) -> Result<supervisor::Contain> {
        let plugin_dir = install::plugin_dir(&self.root, &d.plugin_id)?;
        let data_dir = plugin_dir.join("data");
        let devices: Vec<PathBuf> = installed
            .devices
            .iter()
            .filter(|dev| {
                let ok = hc_sandbox::valid_device_path(dev);
                if !ok {
                    tracing::error!(
                        plugin_id = %d.plugin_id, device = %dev,
                        "{}'s package asks for {dev:?}, which is not a device file under \
                         /dev; it is not given it. Its publisher has to correct the package",
                        d.plugin_id
                    );
                }
                ok
            })
            .map(PathBuf::from)
            .collect();
        let mut policy = hc_sandbox::plugin_policy(&hc_sandbox::PluginPlaces {
            config: installed.config.clone(),
            program: None,
            program_dirs: installed
                .config
                .parent()
                .map(Path::to_path_buf)
                .into_iter()
                .collect(),
            runtime_dirs: installed
                .interpreter
                .iter()
                .cloned()
                .chain(installed.engines.iter().map(|(_, dir)| dir.clone()))
                .collect(),
            data_dir: data_dir.clone(),
            listen: installed.listen.clone(),
            devices,
        });
        policy.read_write.push(plugin_dir);
        Ok(supervisor::Contain {
            policy,
            data_dir,
            probe: self.probe,
            on_refused: {
                let (notice, states) = (self.on_cannot_contain.clone(), self.states.clone());
                Arc::new(move |id, why| {
                    notice(id, why);
                    states.set(id, true, None, why);
                })
            },
            on_applied: {
                let states = self.states.clone();
                Arc::new(move |id, files, listening| {
                    states.set(id, true, Some((files, listening)), None)
                })
            },
        })
    }

    /// Share what is said of each plugin's containment with whoever tells
    /// homeCore.
    pub fn with_contain_states(mut self, states: Arc<ContainStates>) -> Self {
        self.states = states;
        self
    }

    pub fn with_broker(mut self, broker: BrokerHost) -> Self {
        self.broker = Some(broker);
        self
    }

    /// Share the set the `restart_plugin` action writes to.
    pub fn with_restarts(mut self, restarts: RestartRequests) -> Self {
        self.restarts = restarts;
        self
    }

    pub fn hosted(&self) -> usize {
        self.running.len()
    }

    /// What is running now, sorted by plugin id.
    pub fn hosted_list(&self) -> Vec<Hosted> {
        let mut out: Vec<Hosted> = self
            .running
            .iter()
            .map(|(id, r)| Hosted {
                plugin_id: id.clone(),
                version: r.version.clone(),
                interpreter: r.interpreter.clone(),
                since: r.since,
            })
            .collect();
        out.sort_by(|a, b| a.plugin_id.cmp(&b.plugin_id));
        out
    }

    /// Ask core what should be here, and make it so.
    ///
    /// A failure to reach core leaves everything running. The alternative —
    /// stopping plugins because the list could not be fetched — would turn a
    /// core restart into an outage in every runtime at once.
    pub async fn pass(&mut self) -> Result<Pass> {
        let mut desired = self
            .client
            .placements()
            .await
            .context("fetching the desired state")?;
        // Rewritten before the comparison with what is running, so an unchanged
        // config stays unchanged and does not restart the plugin every pass.
        if let Some(broker) = &self.broker {
            for d in &mut desired {
                d.config = broker.rewrite_config(&d.config);
            }
        }
        Ok(self.converge(desired).await)
    }

    /// The decision half, with the fetch already done. Separated so it can be
    /// driven from a test without an HTTP server.
    pub async fn converge(&mut self, desired: Vec<Desired>) -> Pass {
        let mut pass = Pass::default();

        // Restarts asked for: stopped here, started again below like anything
        // wanted and not running. One that isn't running is started anyway.
        let asked: Vec<String> = self
            .restarts
            .lock()
            .map(|mut set| set.drain().collect())
            .unwrap_or_default();
        let mut restarting = Vec::new();
        for id in asked {
            if self.running.contains_key(&id) {
                tracing::info!(plugin_id = %id, "restarting, as asked");
                self.stop(&id).await;
                restarting.push(id);
            }
        }

        // Gone from the list means removed. Stop first, so nothing is running
        // out of a directory that is about to be deleted.
        let wanted: Vec<&str> = desired.iter().map(|d| d.plugin_id.as_str()).collect();
        let departed: Vec<String> = self
            .running
            .keys()
            .filter(|id| !wanted.contains(&id.as_str()))
            .cloned()
            .collect();
        for id in departed {
            self.stop(&id).await;
            self.states.remove(&id);
            if let Err(e) = remove_plugin_dir(&self.root, &id) {
                tracing::warn!(plugin_id = %id, error = %e, "could not remove a departed plugin");
            }
            pass.stopped.push(id);
        }

        // Installed but not running and not wanted: left from before a restart,
        // or from another homeCore this runtime was moved from. Core is the
        // record of what belongs here, so the rest is a cache nobody will ask for.
        for id in installed_ids(&self.root) {
            if !wanted.contains(&id.as_str()) && !self.running.contains_key(&id) {
                match remove_plugin_dir(&self.root, &id) {
                    Ok(()) => {
                        tracing::info!(plugin_id = %id, "removed a plugin homeCore no longer places here")
                    }
                    Err(e) => {
                        tracing::warn!(plugin_id = %id, error = %e, "could not remove a leftover plugin")
                    }
                }
            }
        }

        for d in desired {
            match self.converge_one(&d).await {
                Ok(Outcome::Unchanged) => pass.unchanged.push(d.plugin_id),
                Ok(outcome) => {
                    // A new install is running: keep it and the one before it,
                    // for rollback, and drop anything older.
                    for old in install::prune_versions(&self.root, &d.plugin_id, &d.install_key()) {
                        tracing::info!(plugin_id = %d.plugin_id, install = %old, "removed an old install");
                    }
                    if outcome == Outcome::Started && !restarting.contains(&d.plugin_id) {
                        pass.started.push(d.plugin_id);
                    } else {
                        pass.restarted.push(d.plugin_id);
                    }
                }
                Err(e) => {
                    tracing::error!(plugin_id = %d.plugin_id, error = %format!("{e:#}"),
                        "could not provision a placed plugin; will retry");
                    self.client
                        .progress(
                            &d.plugin_id,
                            InstallStep::Failed,
                            None,
                            Some(format!("{e:#}")),
                        )
                        .await;
                    pass.failed.push((d.plugin_id, format!("{e:#}")));
                }
            }
        }
        if pass.changed_anything() {
            for gone in install::prune_interpreters(&self.root) {
                tracing::info!(interpreter = %gone, "removed an interpreter nothing here uses");
            }
            for gone in install::prune_cached(&self.root, install::Cache::Engines) {
                tracing::info!(engine = %gone, "Removed the engine {gone}: no install here uses it");
            }
        }
        pass
    }

    async fn converge_one(&mut self, d: &Desired) -> Result<Outcome> {
        if let Some(running) = self.running.get(&d.plugin_id) {
            // Running as placed, and what it runs on is still here. With its
            // interpreter or an engine gone it only exits and is started
            // again: that is put back below, and the plugin restarted.
            if running.key == d.install_key()
                && running.config == d.config
                && running.contained == d.contained
                && self.missing_under(d).is_none()
            {
                return Ok(Outcome::Unchanged);
            }
        }
        let replacing = self.running.contains_key(&d.plugin_id);

        // Install before stopping anything. A version that fails to install
        // should leave the old one running rather than replacing a working
        // plugin with nothing.
        let installed = held_to_asks(d, self.provision(d).await?);
        let argv = adapter::render(&self.adapter.launch, &installed.launch_vars())
            .with_context(|| format!("rendering the launch command for {}", d.plugin_id))?;

        let contain = if d.contained {
            Some(self.contain(d, &installed)?)
        } else {
            None
        };

        if replacing {
            self.stop(&d.plugin_id).await;
        }
        // Not contained (any more): what was said about that no longer holds.
        if contain.is_none() {
            (self.on_cannot_contain)(&d.plugin_id, None);
        }
        // Nothing is in force until a run has started; its supervisor says.
        self.states.set(&d.plugin_id, contain.is_some(), None, None);
        self.said(d, InstallStep::Starting, None).await;
        self.start(d, argv, installed.launch_env(), contain);
        self.said(d, InstallStep::Running, None).await;

        Ok(if replacing {
            Outcome::Restarted
        } else {
            Outcome::Started
        })
    }

    /// Tell homeCore the step this plugin's install is on.
    async fn said(&self, d: &Desired, step: InstallStep, item: Option<&InterpreterRef>) {
        self.client.progress(&d.plugin_id, step, item, None).await;
    }

    /// Get this version onto disk, reusing it when it is already there.
    ///
    /// The config is written on every pass regardless: core owns it and may
    /// change it without the version changing.
    async fn provision(&self, d: &Desired) -> Result<Installed> {
        let key = d.install_key();
        if install::is_installed(&self.root, &d.plugin_id, &key) {
            // Its interpreter or an engine may have gone from under it (a
            // folder deleted, a volume partly restored). The install points
            // at where those are kept, so fetching them again mends it.
            if let Some(gone) = self.missing_under(d) {
                tracing::warn!(
                    plugin_id = %d.plugin_id,
                    "{} is installed here, but {gone} it runs on is missing from this runtime's \
                     folder. Fetching it from homeCore again, then starting the plugin",
                    d.plugin_id
                );
                if let Some(i) = &d.interpreter {
                    if !install::is_interpreter_installed(&self.root, &i.kind, &i.version) {
                        self.said(d, InstallStep::Interpreter, Some(i)).await;
                        self.interpreter(i).await?;
                    }
                }
                for e in &d.engines {
                    if !install::is_cached(&self.root, install::Cache::Engines, &e.kind, &e.version)
                    {
                        self.said(d, InstallStep::Engine, Some(e)).await;
                        self.engine(e).await?;
                    }
                }
            }
            let installed = install::existing(&self.root, &d.plugin_id, &key)?;
            install::write_config(&installed.config, &d.config)?;
            return Ok(installed);
        }

        let interpreter = match &d.interpreter {
            Some(i) => {
                if !install::is_interpreter_installed(&self.root, &i.kind, &i.version) {
                    self.said(d, InstallStep::Interpreter, Some(i)).await;
                }
                Some(self.interpreter(i).await?)
            }
            None => None,
        };

        let mut engines = Vec::new();
        for e in &d.engines {
            if !install::is_cached(&self.root, install::Cache::Engines, &e.kind, &e.version) {
                self.said(d, InstallStep::Engine, Some(e)).await;
            }
            engines.push((e.kind.clone(), self.engine(e).await?));
        }

        // A new interpreter for a version already here needs no download: the
        // package the old install was made from carries every wheel.
        let bytes = match self.reusable_artifact(d) {
            Some(bytes) => bytes,
            None => {
                tracing::info!(plugin_id = %d.plugin_id, version = %d.version, "fetching artifact");
                self.said(d, InstallStep::Package, None).await;
                self.client.artifact(&d.plugin_id, &d.sha256).await?
            }
        };
        self.said(d, InstallStep::Setup, None).await;
        let asks = d.asks.clone().unwrap_or_default();
        install::install_target(
            &self.root,
            &self.adapter,
            &install::Target {
                plugin_id: &d.plugin_id,
                package: d.package(),
                version: &d.version,
                key: &key,
                interpreter: interpreter.as_deref(),
                engines: &engines,
                source: d.from_source.then_some(install::SourceRules {
                    asks: &asks,
                    probe: self.probe,
                }),
            },
            &bytes,
            &d.config,
        )
        .await
    }

    /// The interpreter or engine a placement names that is not in this
    /// runtime's folder, in words ("the python 3.15.2 interpreter"), or None
    /// when everything it runs on is here.
    fn missing_under(&self, d: &Desired) -> Option<String> {
        if let Some(i) = &d.interpreter {
            if !install::is_interpreter_installed(&self.root, &i.kind, &i.version) {
                return Some(format!("the {} {} interpreter", i.kind, i.version));
            }
        }
        d.engines
            .iter()
            .find(|e| !install::is_cached(&self.root, install::Cache::Engines, &e.kind, &e.version))
            .map(|e| format!("the {} {} engine", e.kind, e.version))
    }

    /// The interpreter a placement names, unpacked here, fetching it through
    /// core the first time.
    async fn interpreter(
        &self,
        i: &hc_api_types::plugin_runtimes::InterpreterRef,
    ) -> Result<PathBuf> {
        if install::is_interpreter_installed(&self.root, &i.kind, &i.version) {
            return install::interpreter_dir(&self.root, &i.kind, &i.version);
        }
        tracing::info!(kind = %i.kind, version = %i.version, "fetching interpreter");
        let bytes = self
            .client
            .interpreter(i)
            .await
            .with_context(|| format!("fetching {} {}", i.kind, i.version))?;
        install::install_interpreter(&self.root, &i.kind, &i.version, &bytes)
    }

    /// An engine a placement names, unpacked here, fetching it through core
    /// the first time.
    async fn engine(&self, e: &hc_api_types::plugin_runtimes::InterpreterRef) -> Result<PathBuf> {
        use install::Cache::Engines;
        if install::is_cached(&self.root, Engines, &e.kind, &e.version) {
            return install::cached_dir(&self.root, Engines, &e.kind, &e.version);
        }
        tracing::info!(kind = %e.kind, version = %e.version,
            "Fetching the {} {} engine from homeCore; a large one takes a few minutes", e.kind, e.version);
        let bytes = self
            .client
            .engine(e)
            .await
            .with_context(|| format!("fetching the {} {} engine", e.kind, e.version))?;
        install::install_cached(&self.root, Engines, &e.kind, &e.version, &bytes)
    }

    /// The artifact bytes of this version, rebuilt from an install already on
    /// disk, when its sha256 still matches what core placed.
    fn reusable_artifact(&self, d: &Desired) -> Option<Vec<u8>> {
        let saved = install::plugin_dir(&self.root, &d.plugin_id)
            .ok()?
            .read_dir()
            .ok()?
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("artifact.tar.zst"))
            .find(|p| p.exists())?;
        let bytes = std::fs::read(saved).ok()?;
        crate::core_client::verify_sha256(&bytes, &d.sha256).ok()?;
        Some(bytes)
    }

    fn start(
        &mut self,
        d: &Desired,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        contain: Option<supervisor::Contain>,
    ) {
        let (tx, rx) = watch::channel(false);
        let plugin_id = d.plugin_id.clone();
        let notify = self.on_crash_loop.clone();
        let task = tokio::spawn(async move {
            supervisor::supervise(
                Supervised {
                    plugin_id: plugin_id.clone(),
                    argv,
                    env,
                    contain,
                },
                rx,
                move |id, looping| notify(id, looping),
            )
            .await;
        });
        self.running.insert(
            d.plugin_id.clone(),
            Running {
                version: d.version.clone(),
                key: d.install_key(),
                interpreter: d
                    .interpreter
                    .as_ref()
                    .map(|i| format!("{} {}", i.kind, i.version)),
                config: d.config.clone(),
                contained: d.contained,
                since: chrono::Utc::now(),
                shutdown: tx,
                task,
            },
        );
    }

    /// Stop a plugin and wait for it to actually be gone.
    ///
    /// Waited on rather than fired and forgotten: the next thing that happens is
    /// usually installing over the directory it was running from.
    async fn stop(&mut self, plugin_id: &str) {
        let Some(running) = self.running.remove(plugin_id) else {
            return;
        };
        tracing::info!(%plugin_id, "stopping hosted plugin");
        let _ = running.shutdown.send(true);
        match tokio::time::timeout(STOP_TIMEOUT, running.task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(%plugin_id, error = %e, "supervisor task failed"),
            Err(_) => tracing::warn!(
                %plugin_id,
                "supervisor did not stop within {}s — continuing anyway",
                STOP_TIMEOUT.as_secs()
            ),
        }
    }

    /// Stop everything, in the order a shutdown should.
    pub async fn stop_all(&mut self) {
        let ids: Vec<String> = self.running.keys().cloned().collect();
        for id in ids {
            self.stop(&id).await;
        }
    }
}

/// What a source's plugin may have beyond its own folder is what homeCore
/// says, from the source's signed index, whatever its package says. One from
/// homeCore's own registry says for itself.
fn held_to_asks(d: &Desired, mut installed: Installed) -> Installed {
    if d.from_source {
        let asks = d.asks.clone().unwrap_or_default();
        installed.listen = asks.listen;
        installed.devices = asks.devices;
    }
    installed
}

const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Unchanged,
    Started,
    Restarted,
}

/// Delete everything belonging to a plugin that is no longer placed here.
///
/// Eager, per `docs/pluginRuntimesPlan.md`: the version directory is the
/// rollback mechanism for an *upgrade*, and a removal is not an upgrade. Keeping
/// environments for plugins core no longer places here would grow the volume
/// with things nothing will ever ask for again.
/// Every plugin with a directory under `<root>/plugins`.
fn installed_ids(root: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(root.join("plugins"))
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn remove_plugin_dir(root: &std::path::Path, plugin_id: &str) -> Result<()> {
    let dir = install::plugin_dir(root, plugin_id)?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::Path;

    /// `tail -f` on the config file stays up the way a real plugin does, so a
    /// restart is observable rather than being lost in supervisor backoff.
    fn adapter() -> Adapter {
        Adapter {
            kind: "test".into(),
            abi: "none".into(),
            create_env: vec!["true".into()],
            install: vec!["true".into()],
            launch: vec!["tail".into(), "-f".into(), "{config}".into()],
        }
    }

    fn artifact(id: &str, version: &str) -> Vec<u8> {
        let manifest = format!(
            "id = \"{id}\"\nname = \"T\"\nversion = \"{version}\"\n\
             runtime = \"test\"\nabi = \"none\"\narch = \"x86_64\"\n\
             entrypoint = \"t.main\"\n"
        );
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap();
        {
            let mut b = tar::Builder::new(&mut enc);
            let body = manifest.as_bytes();
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, "plugin.toml", body).unwrap();
            b.finish().unwrap();
        }
        let mut out = enc.finish().unwrap();
        out.flush().unwrap();
        out
    }

    /// Put a version on disk the way a previous pass would have, so `converge`
    /// takes the already-installed path and needs no HTTP.
    async fn preinstall(root: &Path, id: &str, version: &str) {
        install::install(
            root,
            &adapter(),
            id,
            version,
            &artifact(id, version),
            "seed = 1",
        )
        .await
        .expect("preinstall");
    }

    fn desired(id: &str, version: &str, config: &str) -> Desired {
        Desired {
            plugin_id: id.into(),
            package: None,
            version: version.into(),
            sha256: "unused — already installed".into(),
            config: config.into(),
            interpreter: None,
            engines: Vec::new(),
            contained: false,
            from_source: false,
            asks: None,
        }
    }

    /// A package can say anything of itself. For a source's plugin the
    /// runtime goes by what homeCore sent.
    #[tokio::test]
    async fn a_source_s_plugin_gets_what_homecore_lists_not_what_its_package_says() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let on_disk = || {
            let mut i = install::existing(root.path(), "plugin.t", "0.1.0").unwrap();
            i.listen = vec![22];
            i.devices = vec!["/dev/sda".into()];
            i
        };
        let from_source = Desired {
            from_source: true,
            asks: Some(hc_api_types::plugin_runtimes::PlacedAsks {
                listen: vec![8123],
                devices: vec![],
            }),
            ..desired("plugin.t", "0.1.0", "a = 1")
        };
        let held = held_to_asks(&from_source, on_disk());
        assert_eq!(held.listen, vec![8123]);
        assert!(held.devices.is_empty());
        // homeCore sent no list: it gets nothing beyond its folder.
        let unlisted = Desired {
            asks: None,
            ..from_source
        };
        let held = held_to_asks(&unlisted, on_disk());
        assert!(held.listen.is_empty() && held.devices.is_empty());
        // homeCore's own says for itself, as before.
        let own = held_to_asks(&desired("plugin.t", "0.1.0", "a = 1"), on_disk());
        assert_eq!(own.listen, vec![22]);
    }

    fn contained(d: Desired) -> Desired {
        Desired {
            contained: true,
            ..d
        }
    }

    /// Launches a script that leaves marks: `<config>.ran` beside its
    /// settings, its environment in its private folder, and a try at each
    /// of `outside`.
    fn marking_adapter(outside: &[PathBuf]) -> Adapter {
        let tries: String = outside
            .iter()
            .map(|p| format!("touch '{}' 2>/dev/null; ", p.display()))
            .collect();
        Adapter {
            launch: vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "touch \"$0.ran\"; {tries}\
                     [ -n \"$HOMECORE_PLUGIN_DATA\" ] && env > \"$HOMECORE_PLUGIN_DATA/env\" \
                     && touch \"$TMPDIR/scratch\"; touch \"$0.done\"; exec sleep 30"
                ),
                "{config}".into(),
            ],
            ..adapter()
        }
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let t = std::time::Instant::now();
        while !done() {
            assert!(t.elapsed() < std::time::Duration::from_secs(10), "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    fn no_landlock() -> hc_sandbox::Support {
        hc_sandbox::Support::Unsupported(hc_sandbox::Unsupported::NoLandlock)
    }

    /// Turning containment on or off in homeCore restarts the plugin under
    /// the new rule; nothing else about the placement changed.
    #[tokio::test]
    async fn a_change_of_containment_restarts_the_plugin() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let mut r = reconciler(root.path());
        let plain = desired("plugin.t", "0.1.0", "a = 1");
        assert_eq!(r.converge(vec![plain.clone()]).await.started, ["plugin.t"]);
        let pass = r.converge(vec![contained(plain.clone())]).await;
        assert_eq!(pass.restarted, ["plugin.t"], "{pass:?}");
        let pass = r.converge(vec![contained(plain.clone())]).await;
        assert_eq!(pass.unchanged, ["plugin.t"], "{pass:?}");
        let pass = r.converge(vec![plain]).await;
        assert_eq!(pass.restarted, ["plugin.t"], "{pass:?}");
        r.stop_all().await;
    }

    /// On a runtime that cannot contain it, a plugin homeCore says runs
    /// contained is not started and the runtime says why. Once an admin
    /// turns containment off it starts, and the notice goes.
    #[tokio::test]
    async fn a_plugin_that_cannot_be_contained_here_is_not_started() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let said: Arc<std::sync::Mutex<Vec<(String, Option<String>)>>> = Arc::default();
        let sink = said.clone();
        let mut r = Reconciler::new(
            root.path().to_path_buf(),
            marking_adapter(&[]),
            CoreClient::new(
                reqwest::Client::new(),
                "http://127.0.0.1:1",
                "rt-test",
                "hc_sk_unused",
            ),
            |_, _| {},
        )
        .with_contain_reporter(move |id, why| {
            sink.lock()
                .unwrap()
                .push((id.to_string(), why.map(str::to_string)))
        });
        r.probe = no_landlock;
        let ran = install::version_dir(root.path(), "plugin.t", "0.1.0")
            .unwrap()
            .join("config.toml.ran");

        let d = desired("plugin.t", "0.1.0", "a = 1");
        r.converge(vec![contained(d.clone())]).await;
        wait_for("nothing was said", || !said.lock().unwrap().is_empty()).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!ran.exists(), "it was started uncontained");
        let first = said.lock().unwrap()[0].clone();
        assert_eq!(first.0, "plugin.t");
        assert!(
            first.1.as_deref().is_some_and(|w| w.contains("Landlock")),
            "{first:?}"
        );

        r.converge(vec![d]).await;
        wait_for("it did not start once uncontained", || ran.exists()).await;
        assert_eq!(
            said.lock().unwrap().last().cloned(),
            Some(("plugin.t".to_string(), None))
        );
        r.stop_all().await;
    }

    /// Contained for real: the plugin writes in its own folder (beside its
    /// settings, its private folder, its temporary folder), gets a short
    /// environment, and cannot write to the runtime's own files or another
    /// plugin's.
    #[tokio::test]
    async fn a_contained_plugin_is_kept_to_its_own_folder() {
        if let hc_sandbox::Support::Unsupported(why) = hc_sandbox::probe() {
            eprintln!("SKIPPED: this machine cannot contain a process: {why}");
            return;
        }
        std::env::set_var("HC_RUNTIME_KEY", "not-for-plugins");
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        preinstall(&root, "plugin.t", "0.1.0").await;
        preinstall(&root, "plugin.other", "0.1.0").await;
        let outside = [
            root.join("runtime-key"),
            root.join("plugins/plugin.other/taken"),
            root.join("plugins/plugin.other/0.1.0/config.toml.taken"),
        ];
        let mut r = Reconciler::new(
            root.clone(),
            marking_adapter(&outside),
            CoreClient::new(
                reqwest::Client::new(),
                "http://127.0.0.1:1",
                "rt-test",
                "hc_sk_unused",
            ),
            |_, _| {},
        );
        let key = install::version_dir(&root, "plugin.t", "0.1.0").unwrap();
        r.converge(vec![contained(desired("plugin.t", "0.1.0", "a = 1"))])
            .await;
        wait_for("the contained plugin did not run", || {
            key.join("config.toml.done").exists()
        })
        .await;
        assert!(key.join("config.toml.ran").exists());
        let data = root.join("plugins/plugin.t/data");
        assert!(data.join("tmp/scratch").exists());
        for out in &outside {
            assert!(!out.exists(), "it wrote {}", out.display());
        }
        let env = std::fs::read_to_string(data.join("env")).unwrap();
        assert!(!env.contains("not-for-plugins"), "{env}");
        assert!(
            env.contains(&format!("HOMECORE_PLUGIN_DATA={}", data.display())),
            "{env}"
        );
        assert!(env.contains(&format!("HOME={}", data.display())), "{env}");
        r.stop_all().await;
    }

    /// Unreachable on purpose: a test that reaches provisioning over HTTP has
    /// found a bug, because everything it needs is already on disk.
    fn reconciler(root: &Path) -> Reconciler {
        Reconciler::new(
            root.to_path_buf(),
            adapter(),
            CoreClient::new(
                reqwest::Client::new(),
                "http://127.0.0.1:1",
                "rt-test",
                "hc_sk_unused",
            ),
            |_, _| {},
        )
    }

    #[tokio::test]
    async fn a_placed_plugin_is_started_and_then_left_alone() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let mut r = reconciler(root.path());

        let first = r
            .converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        assert_eq!(first.started, vec!["plugin.t"]);
        assert_eq!(r.hosted(), 1);

        // The second pass is the common case — nothing must move.
        let second = r
            .converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        assert_eq!(second.unchanged, vec!["plugin.t"]);
        assert!(!second.changed_anything(), "{second:?}");

        r.stop_all().await;
    }

    /// A plugin reads its config once, at startup. Writing a new one without
    /// restarting would leave core's UI showing a setting the plugin is not
    /// using — which is worse than not applying it at all, because it looks
    /// applied.
    /// `restart_plugin`: the next pass stops it and starts it again, and a
    /// plugin not running here is no request at all.
    #[tokio::test]
    async fn a_restart_asked_for_stops_and_starts_the_plugin() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let restarts = RestartRequests::default();
        let mut r = reconciler(root.path()).with_restarts(restarts.clone());

        r.converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        let before = r.hosted_list()[0].since;
        restarts.lock().unwrap().insert("plugin.t".into());
        restarts.lock().unwrap().insert("plugin.elsewhere".into());
        let pass = r
            .converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;

        assert_eq!(pass.restarted, vec!["plugin.t"]);
        assert!(pass.started.is_empty() && pass.unchanged.is_empty());
        assert!(r.hosted_list()[0].since >= before);
        assert!(restarts.lock().unwrap().is_empty(), "requests are used up");
        let pass = r
            .converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        assert_eq!(pass.unchanged, vec!["plugin.t"], "once");

        r.stop_all().await;
    }

    #[tokio::test]
    async fn a_config_change_restarts_the_plugin() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let mut r = reconciler(root.path());

        r.converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        let pass = r
            .converge(vec![desired("plugin.t", "0.1.0", "a = 2")])
            .await;

        assert_eq!(pass.restarted, vec!["plugin.t"]);
        let cfg = install::version_dir(root.path(), "plugin.t", "0.1.0")
            .unwrap()
            .join("config.toml");
        assert_eq!(std::fs::read_to_string(cfg).unwrap(), "a = 2");

        r.stop_all().await;
    }

    #[tokio::test]
    async fn an_upgrade_switches_versions_and_keeps_the_old_one_for_rollback() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        preinstall(root.path(), "plugin.t", "0.2.0").await;
        let mut r = reconciler(root.path());

        r.converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        let pass = r
            .converge(vec![desired("plugin.t", "0.2.0", "a = 1")])
            .await;
        assert_eq!(pass.restarted, vec!["plugin.t"]);

        // Rollback is a placement change, not a re-download.
        assert!(
            install::is_installed(root.path(), "plugin.t", "0.1.0"),
            "the previous version must survive an upgrade"
        );

        r.stop_all().await;
    }

    fn interpreter_archive() -> Vec<u8> {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap();
        {
            let mut b = tar::Builder::new(&mut enc);
            let mut h = tar::Header::new_gnu();
            h.set_size(2);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, "python/bin/python3", &b"#!"[..])
                .unwrap();
            b.finish().unwrap();
        }
        enc.finish().unwrap()
    }

    fn on(d: Desired, python: &str) -> Desired {
        let bytes = artifact(&d.plugin_id, &d.version);
        Desired {
            sha256: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes)),
            interpreter: Some(hc_api_types::plugin_runtimes::InterpreterRef {
                kind: "python".into(),
                version: python.into(),
                sha256: "unused, already unpacked".into(),
            }),
            ..d
        }
    }

    /// An adapter that fails unless it is handed the unpacked interpreter.
    fn interpreter_adapter() -> Adapter {
        Adapter {
            create_env: vec![
                "test".into(),
                "-x".into(),
                "{interpreter}/python/bin/python3".into(),
            ],
            ..adapter()
        }
    }

    fn with_engine(d: Desired, version: &str) -> Desired {
        Desired {
            engines: vec![hc_api_types::plugin_runtimes::InterpreterRef {
                kind: "zigbee2mqtt".into(),
                version: version.into(),
                sha256: "unused, already unpacked".into(),
            }],
            ..d
        }
    }

    /// An engine update is a new install beside the old one, from the package
    /// already on disk, started with the new engine. The install before keeps
    /// its engine as the way back, and an engine nothing names goes.
    #[tokio::test]
    async fn an_engine_update_restarts_the_plugin_with_the_new_engine() {
        use install::Cache::Engines;
        let root = tempfile::tempdir().unwrap();
        let unpack = |v: &str| {
            install::install_cached(
                root.path(),
                Engines,
                "zigbee2mqtt",
                v,
                &interpreter_archive(),
            )
            .unwrap();
        };
        unpack("2.14.4");
        let bytes = artifact("plugin.t", "0.1.0");
        let base = Desired {
            sha256: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes)),
            ..desired("plugin.t", "0.1.0", "a = 1")
        };
        let first = with_engine(base.clone(), "2.14.4");
        let key = first.install_key();
        assert_eq!(key, "0.1.0+zigbee2mqtt-2.14.4");
        let engine = install::cached_dir(root.path(), Engines, "zigbee2mqtt", "2.14.4").unwrap();
        install::install_target(
            root.path(),
            &adapter(),
            &install::Target {
                plugin_id: "plugin.t",
                package: "plugin.t",
                version: "0.1.0",
                key: &key,
                interpreter: None,
                engines: &[("zigbee2mqtt".to_string(), engine.clone())],
                source: None,
            },
            &bytes,
            "a = 1",
        )
        .await
        .expect("first install");
        // After a restart of the host, the install still knows its engine.
        let again = install::existing(root.path(), "plugin.t", &key).unwrap();
        assert_eq!(again.engines, vec![("zigbee2mqtt".to_string(), engine)]);

        let mut r = reconciler(root.path());
        assert_eq!(r.converge(vec![first]).await.started, vec!["plugin.t"]);
        unpack("2.15.0");
        unpack("2.15.1");
        let pass = r.converge(vec![with_engine(base.clone(), "2.15.0")]).await;
        assert_eq!(pass.restarted, vec!["plugin.t"], "{pass:?}");
        assert!(install::is_installed(root.path(), "plugin.t", &key));
        assert!(install::is_cached(
            root.path(),
            Engines,
            "zigbee2mqtt",
            "2.14.4"
        ));
        assert!(install::is_cached(
            root.path(),
            Engines,
            "zigbee2mqtt",
            "2.15.0"
        ));
        assert!(
            !install::is_cached(root.path(), Engines, "zigbee2mqtt", "2.15.1"),
            "an engine no install names is removed"
        );
        r.stop_all().await;
    }

    /// A plugin whose interpreter went from under it is not left running as it
    /// is, exiting each time it starts: the interpreter is asked for again,
    /// and the plugin restarted once it is back.
    #[tokio::test]
    async fn an_interpreter_gone_from_under_a_plugin_is_fetched_again() {
        let root = tempfile::tempdir().unwrap();
        install::install_interpreter(root.path(), "python", "3.13.17", &interpreter_archive())
            .unwrap();
        let placed = || on(desired("plugin.t", "0.1.0", "a = 1"), "3.13.17");
        let key = placed().install_key();
        install::install_target(
            root.path(),
            &interpreter_adapter(),
            &install::Target {
                plugin_id: "plugin.t",
                package: "plugin.t",
                version: "0.1.0",
                key: &key,
                interpreter: Some(
                    &install::interpreter_dir(root.path(), "python", "3.13.17").unwrap(),
                ),
                engines: &[],
                source: None,
            },
            &artifact("plugin.t", "0.1.0"),
            "a = 1",
        )
        .await
        .expect("first install");
        let mut r = reconciler(root.path());
        r.adapter = interpreter_adapter();
        assert_eq!(r.converge(vec![placed()]).await.started, vec!["plugin.t"]);
        // Nothing missing: left as it is.
        let pass = r.converge(vec![placed()]).await;
        assert!(!pass.changed_anything(), "{pass:?}");

        std::fs::remove_dir_all(
            install::interpreter_dir(root.path(), "python", "3.13.17").unwrap(),
        )
        .unwrap();
        // homeCore cannot be reached in this test, so asking for it fails:
        // said, and tried again on the next pass.
        let pass = r.converge(vec![placed()]).await;
        assert_eq!(pass.failed.len(), 1, "{pass:?}");
        assert!(
            pass.failed[0].1.contains("fetching python 3.13.17"),
            "{pass:?}"
        );

        // Put back by hand here, nothing is missing any more and nothing is
        // asked for. (A fetch that works restarts the plugin in its own pass.)
        install::install_interpreter(root.path(), "python", "3.13.17", &interpreter_archive())
            .unwrap();
        let pass = r.converge(vec![placed()]).await;
        assert!(pass.failed.is_empty(), "{pass:?}");
        assert!(!pass.changed_anything(), "{pass:?}");
    }

    /// An interpreter update is a new environment beside the old one, made from
    /// the package already on disk. Nothing is downloaded but the interpreter,
    /// and that is already here, so the unreachable core is never asked.
    #[tokio::test]
    async fn an_interpreter_update_rebuilds_from_the_package_on_disk() {
        let root = tempfile::tempdir().unwrap();
        install::install_interpreter(root.path(), "python", "3.13.17", &interpreter_archive())
            .unwrap();
        let first = on(desired("plugin.t", "0.1.0", "a = 1"), "3.13.17");
        let key = first.install_key();
        assert_eq!(key, "0.1.0+python-3.13.17");
        install::install_target(
            root.path(),
            &interpreter_adapter(),
            &install::Target {
                plugin_id: "plugin.t",
                package: "plugin.t",
                version: "0.1.0",
                key: &key,
                interpreter: Some(
                    &install::interpreter_dir(root.path(), "python", "3.13.17").unwrap(),
                ),
                engines: &[],
                source: None,
            },
            &artifact("plugin.t", "0.1.0"),
            "a = 1",
        )
        .await
        .expect("first install");

        let mut r = reconciler(root.path());
        r.adapter = interpreter_adapter();
        assert_eq!(r.converge(vec![first]).await.started, vec!["plugin.t"]);

        for v in ["3.13.18", "3.13.19"] {
            install::install_interpreter(root.path(), "python", v, &interpreter_archive()).unwrap();
        }
        let pass = r
            .converge(vec![on(desired("plugin.t", "0.1.0", "a = 1"), "3.13.18")])
            .await;
        assert_eq!(pass.restarted, vec!["plugin.t"], "{pass:?}");
        assert_eq!(
            r.hosted_list()[0].interpreter.as_deref(),
            Some("python 3.13.18")
        );
        // The one before stays for rollback, with its interpreter.
        assert!(install::is_installed(
            root.path(),
            "plugin.t",
            "0.1.0+python-3.13.17"
        ));
        assert!(install::is_interpreter_installed(
            root.path(),
            "python",
            "3.13.17"
        ));
        // 3.13.19 was unpacked, but nothing was made from it.
        assert!(!install::is_interpreter_installed(
            root.path(),
            "python",
            "3.13.19"
        ));

        // A second update leaves two installs, and the oldest interpreter goes
        // with the install that used it.
        install::install_interpreter(root.path(), "python", "3.13.19", &interpreter_archive())
            .unwrap();
        let pass = r
            .converge(vec![on(desired("plugin.t", "0.1.0", "a = 1"), "3.13.19")])
            .await;
        assert_eq!(pass.restarted, vec!["plugin.t"], "{pass:?}");
        assert!(!install::is_installed(
            root.path(),
            "plugin.t",
            "0.1.0+python-3.13.17"
        ));
        assert!(install::is_installed(
            root.path(),
            "plugin.t",
            "0.1.0+python-3.13.18"
        ));
        assert!(!install::is_interpreter_installed(
            root.path(),
            "python",
            "3.13.17"
        ));
        assert!(install::is_interpreter_installed(
            root.path(),
            "python",
            "3.13.18"
        ));

        r.stop_all().await;
    }

    /// Gone from the list is core saying it was removed. Stopping without
    /// deleting would leave a volume full of environments nothing will ask for
    /// again.
    #[tokio::test]
    async fn a_departed_plugin_is_stopped_and_deleted() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let mut r = reconciler(root.path());

        r.converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        let pass = r.converge(Vec::new()).await;

        assert_eq!(pass.stopped, vec!["plugin.t"]);
        assert_eq!(r.hosted(), 0);
        assert!(
            !install::plugin_dir(root.path(), "plugin.t")
                .unwrap()
                .exists(),
            "a removed plugin leaves nothing behind"
        );
    }

    /// Installed but never started in this run (left from another homeCore, or
    /// from before a restart) and not wanted now: removed too. A wanted one
    /// installed the same way is kept and started.
    #[tokio::test]
    async fn a_leftover_plugin_nobody_places_here_is_removed() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.old", "0.1.0").await;
        preinstall(root.path(), "plugin.kept", "0.1.0").await;
        let mut r = reconciler(root.path());

        let pass = r
            .converge(vec![desired("plugin.kept", "0.1.0", "a = 1")])
            .await;

        assert_eq!(pass.started, vec!["plugin.kept"]);
        assert!(!install::plugin_dir(root.path(), "plugin.old")
            .unwrap()
            .exists());
        assert!(install::plugin_dir(root.path(), "plugin.kept")
            .unwrap()
            .exists());
        r.stop_all().await;
    }

    /// One plugin that cannot be provisioned must not take the others down with
    /// it. `plugin.broken` is not installed and core is unreachable, so it fails
    /// where a real one would fail on a bad wheelhouse.
    #[tokio::test]
    async fn a_plugin_that_cannot_be_provisioned_does_not_block_the_rest() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.good", "0.1.0").await;
        let mut r = reconciler(root.path());

        let pass = r
            .converge(vec![
                desired("plugin.broken", "9.9.9", "a = 1"),
                desired("plugin.good", "0.1.0", "a = 1"),
            ])
            .await;

        assert_eq!(pass.started, vec!["plugin.good"]);
        assert_eq!(pass.failed.len(), 1, "{pass:?}");
        assert_eq!(pass.failed[0].0, "plugin.broken");
        assert_eq!(r.hosted(), 1);

        r.stop_all().await;
    }

    /// A version that will not install must leave the running one alone. The
    /// failure mode being avoided is an upgrade that stops a working plugin and
    /// then cannot start its replacement.
    #[tokio::test]
    async fn a_failed_upgrade_leaves_the_running_version_up() {
        let root = tempfile::tempdir().unwrap();
        preinstall(root.path(), "plugin.t", "0.1.0").await;
        let mut r = reconciler(root.path());

        r.converge(vec![desired("plugin.t", "0.1.0", "a = 1")])
            .await;
        // 0.2.0 was never installed and core is unreachable.
        let pass = r
            .converge(vec![desired("plugin.t", "0.2.0", "a = 1")])
            .await;

        assert_eq!(pass.failed.len(), 1, "{pass:?}");
        assert_eq!(r.hosted(), 1, "the old version must still be running");

        r.stop_all().await;
    }
}
