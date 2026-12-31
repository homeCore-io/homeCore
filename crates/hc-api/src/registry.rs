//! Remote plugin **registry** (Phase C) — a static, signed JSON index describing
//! installable plugins, hosted anywhere (self-hostable). This slice is the
//! security foundation: the index model + **detached ed25519 signature
//! verification**. Fetch (http/file), browse endpoints, and install-from-registry
//! build on it.
//!
//! Trust (R4): a single project key signs the index; core ships its public key
//! (config `[registry].public_key`, base64). The signature is **detached** —
//! over the exact bytes of `index.json` (served alongside as `index.json.sig`)
//! — so there is no JSON-canonicalization ambiguity. Each artifact also carries
//! a `sha256` and a `key_id`, so per-publisher trust is an additive change later.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

/// One downloadable build of a plugin version.
///
/// Native artifacts are a static binary core unpacks and runs itself. Runtime
/// artifacts are hermetic bundles that only make sense inside a matching plugin
/// runtime — see `docs/pluginRuntimesPlan.md`, piece 2.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub os: String,
    pub arch: String,
    /// `native` (the default, and what every entry published before runtimes
    /// existed means) or a runtime kind such as `python`.
    ///
    /// Defaulted rather than required so an index written by an older publisher
    /// keeps working untouched: absent means native, which is what it was.
    #[serde(default = "default_runtime")]
    pub runtime: String,
    /// ABI the artifact was built against, e.g. `cp312-manylinux_2_28`. Empty
    /// for native artifacts, where os/arch already say everything.
    #[serde(default)]
    pub abi: String,
    /// Absolute URL of the `.tar.zst` artifact.
    pub url: String,
    /// Hex sha256 of the artifact bytes.
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    /// Signing key id — single project key for now; enables per-publisher later.
    #[serde(default)]
    pub key_id: String,
    /// Engines this build needs beside it on its runtime: programs too large
    /// or too tied to one CPU to ship inside a plugin, which the plugin starts
    /// itself (Zigbee2MQTT for the Zigbee plugin). Each names a kind and a
    /// series; the index's `engines` lists the builds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub engines: Vec<EngineNeed>,
}

/// An engine a plugin build needs: any version of `series` of `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineNeed {
    /// e.g. `zigbee2mqtt`.
    pub kind: String,
    /// The line of versions the plugin was written for, e.g. `2`.
    pub series: String,
}

/// What `runtime` means when an index entry does not say.
pub fn default_runtime() -> String {
    "native".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginVersion {
    pub version: String,
    /// The oldest homeCore it runs on; empty when it doesn't say.
    #[serde(default)]
    pub min_core: String,
    #[serde(default)]
    pub artifacts: Vec<ArtifactRef>,
    /// What this version asks for beyond its own folder, when the index says
    /// (a source of other people's plugins does, so the person installing is
    /// told first). Its package may ask for no more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asks: Option<crate::plugin_install::ListedAsks>,
}

impl PluginVersion {
    /// Whether it runs on homeCore `core`.
    pub fn runs_on(&self, core: &str) -> bool {
        self.min_core.trim().is_empty()
            || compare_versions(core, &self.min_core) != std::cmp::Ordering::Less
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryPlugin {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub versions: Vec<PluginVersion>,
    /// The package runs once per homeCore: no "Add another" for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single_instance: bool,
    /// MQTT topic branches outside `homecore/` the plugin owns when it runs on
    /// a runtime (`zigbee2mqtt`). Core never opens a runtime package, so it
    /// reads them here; a package core installs itself says so in its own
    /// `plugin.toml`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<String>,
    /// The plugin's icon, a file the registry serves beside the index, from
    /// the newest version that carries one. See `plugin_icon`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<IconRef>,
    /// The same for dark themes, when the author drew one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_dark: Option<IconRef>,
}

/// A plugin's icon as the index lists it. The index is signed, so the hash
/// here is what the file must be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconRef {
    /// Where it is, relative to the index: `icons/plugin.wled.svg`.
    pub path: String,
    /// Hex sha256 of the file.
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    /// `image/svg+xml` or `image/png`. Told by the registry; core decides
    /// from the bytes.
    #[serde(default, rename = "type")]
    pub content_type: String,
}

/// An interpreter plugin runtimes run plugins on, built by
/// homeCore-io/interpreters. See `docs/pythonInterpretersPlan.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Interpreter {
    /// e.g. `python`, the runtime kind it serves.
    pub kind: String,
    /// e.g. `3.13.18`.
    pub version: String,
    /// The series a plugin's ABI tag names, e.g. `cp313`.
    pub abi: String,
    pub os: String,
    pub arch: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub key_id: String,
    /// The python-build-standalone release it was built from.
    #[serde(default)]
    pub upstream: String,
    /// True once its series gets no more fixes upstream.
    #[serde(default)]
    pub eol: bool,
}

/// The signed index document (the exact bytes of `index.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryIndex {
    #[serde(default)]
    pub schema: String,
    #[serde(default)]
    pub plugins: Vec<RegistryPlugin>,
    #[serde(default)]
    pub interpreters: Vec<Interpreter>,
    /// Engines plugins run beside themselves on a runtime, in an
    /// interpreter's shape: `kind` is the engine (`zigbee2mqtt`), `abi` its
    /// series (`2`). Absent from an index written before engines existed.
    #[serde(default)]
    pub engines: Vec<Interpreter>,
}

impl RegistryIndex {
    pub fn plugin(&self, id: &str) -> Option<&RegistryPlugin> {
        self.plugins.iter().find(|p| p.id == id)
    }

    /// The newest interpreter of a series, for a runtime on `arch`.
    pub fn newest_interpreter(&self, kind: &str, series: &str, arch: &str) -> Option<&Interpreter> {
        self.interpreters
            .iter()
            .filter(|i| i.kind == kind && i.abi == series && i.os == "linux" && i.arch == arch)
            .reduce(
                |best, i| match compare_versions(&i.version, &best.version) {
                    std::cmp::Ordering::Greater => i,
                    _ => best,
                },
            )
    }

    /// One interpreter by its exact version.
    pub fn interpreter(&self, kind: &str, version: &str, arch: &str) -> Option<&Interpreter> {
        self.interpreters
            .iter()
            .find(|i| i.kind == kind && i.version == version && i.os == "linux" && i.arch == arch)
    }

    /// The newest engine of a series, for a runtime on `arch`.
    pub fn newest_engine(&self, kind: &str, series: &str, arch: &str) -> Option<&Interpreter> {
        self.engines
            .iter()
            .filter(|e| e.kind == kind && e.abi == series && e.os == "linux" && e.arch == arch)
            .reduce(
                |best, e| match compare_versions(&e.version, &best.version) {
                    std::cmp::Ordering::Greater => e,
                    _ => best,
                },
            )
    }

    /// One engine by its exact version.
    pub fn engine(&self, kind: &str, version: &str, arch: &str) -> Option<&Interpreter> {
        self.engines
            .iter()
            .find(|e| e.kind == kind && e.version == version && e.os == "linux" && e.arch == arch)
    }

    /// The engines a build needs, each at the version `keep` already pins when
    /// the index still lists it, else the newest of its series. An engine
    /// changes version only when an admin says so, so a plugin update leaves
    /// it where it was. Err names the first need the index cannot meet.
    pub fn engines_for<'a>(
        &'a self,
        art: &ArtifactRef,
        arch: &str,
        keep: &[(String, String)],
    ) -> Result<Vec<&'a Interpreter>, String> {
        art.engines
            .iter()
            .map(|need| {
                keep.iter()
                    .find(|(kind, _)| *kind == need.kind)
                    .and_then(|(_, version)| self.engine(&need.kind, version, arch))
                    .filter(|e| e.abi == need.series)
                    .or_else(|| self.newest_engine(&need.kind, &need.series, arch))
                    .ok_or_else(|| {
                        format!(
                            "the registry lists no {} {} for {arch}, which this plugin needs to run",
                            need.kind, need.series
                        )
                    })
            })
            .collect()
    }

    /// What a runtime of `kind` on `platform` and `arch` would run of `pv`: the
    /// artifact, and the newest interpreter of its series.
    ///
    /// When a version publishes builds for several series, the newest series
    /// that has an interpreter wins. An artifact whose series has no interpreter
    /// in the index is skipped, since nothing could run it.
    pub fn runtime_build<'a>(
        &'a self,
        pv: &'a PluginVersion,
        kind: &str,
        platform: &str,
        arch: &str,
    ) -> Option<(&'a ArtifactRef, &'a Interpreter)> {
        pv.artifacts
            .iter()
            .filter(|a| {
                a.runtime == kind
                    && a.arch == arch
                    && hc_api_types::plugin_runtimes::platform_of(&a.abi) == platform
            })
            .filter_map(|a| {
                let series = hc_api_types::plugin_runtimes::series_of(&a.abi)?;
                Some((a, self.newest_interpreter(kind, series, arch)?))
            })
            .max_by(|(_, x), (_, y)| compare_versions(&x.version, &y.version))
    }
}

impl RegistryPlugin {
    /// The newest version listed, **by comparison rather than by position**.
    ///
    /// This used to be `versions.last()`, on the theory that the registry
    /// publishes in order. It does not: `update-index.py` re-sorts the list on
    /// every write, and it sorted version *strings* — so `0.1.14` landed before
    /// `0.1.4` and the last entry was whatever happened to sort highest as
    /// text. Every plugin that reached `0.1.10` therefore installed a version
    /// several releases old, and `POST /plugins/install` with no `version` is
    /// exactly the fresh-install path the web UI uses.
    ///
    /// The index sort is fixed too, but position stays untrustworthy on
    /// purpose: an index is a remote document, and one written by an older
    /// script is still the one core has to read correctly.
    pub fn latest(&self) -> Option<&PluginVersion> {
        self.versions.iter().reduce(
            |best, pv| match compare_versions(&pv.version, &best.version) {
                std::cmp::Ordering::Greater => pv,
                _ => best,
            },
        )
    }
    pub fn version(&self, v: &str) -> Option<&PluginVersion> {
        self.versions.iter().find(|pv| pv.version == v)
    }
    /// The newest version that runs on homeCore `core`.
    pub fn latest_for(&self, core: &str) -> Option<&PluginVersion> {
        self.versions.iter().filter(|pv| pv.runs_on(core)).reduce(
            |best, pv| match compare_versions(&pv.version, &best.version) {
                std::cmp::Ordering::Greater => pv,
                _ => best,
            },
        )
    }
}

/// Compare two version strings by numeric segment, so `0.1.10` is newer than
/// `0.1.9`.
///
/// Deliberately the same rules as hc-web's `RegistryPlugin.compareVersions`,
/// because the two answer halves of one question: core decides what an
/// unversioned install resolves to, and hc-web decides whether to offer the
/// update. If they disagree, the UI offers an update that installs something
/// else. Not a full semver implementation, and does not pretend to be:
///
/// - segments split on `.`, `+` and `-`; numeric pairs compare numerically and
///   anything else compares as text, so a suffix is ordered rather than fatal,
/// - a *numeric* extra segment means more version (`0.2` < `0.2.1`), while a
///   non-numeric one is a pre-release and sorts before its release
///   (`0.2.0-rc1` < `0.2.0`).
pub(crate) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let split = |s: &str| -> Vec<String> {
        s.split(['.', '+', '-'])
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect()
    };
    let (x, y) = (split(a), split(b));

    for i in 0..x.len().max(y.len()) {
        let (l, r) = (x.get(i), y.get(i));
        let ln = l.and_then(|s| s.parse::<u64>().ok());
        let rn = r.and_then(|s| s.parse::<u64>().ok());

        let ord = match (l, r) {
            // One side ran out of segments: a numeric extra is more version,
            // a non-numeric extra is a pre-release of what the other side is.
            (None, _) => {
                if rn.is_some() {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, None) => {
                if ln.is_some() {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(l), Some(r)) => match (ln, rn) {
                (Some(ln), Some(rn)) => ln.cmp(&rn),
                _ => l.cmp(r),
            },
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

impl PluginVersion {
    /// The artifact matching this host's os/arch, if any.
    /// The native artifact for this host, if any.
    ///
    /// Runtime artifacts are excluded deliberately: they are not runnable by
    /// core, and matching one here would hand the supervisor a wheelhouse to
    /// exec.
    pub fn artifact_for(&self, os: &str, arch: &str) -> Option<&ArtifactRef> {
        self.artifacts
            .iter()
            .find(|a| a.is_native() && a.os == os && a.arch == arch)
    }

    /// Runtime kinds this version publishes for, native excluded.
    ///
    /// Used to explain a failed placement: "needs a python runtime" is worth
    /// more to an operator than "no artifact matched".
    pub fn runtime_kinds(&self) -> Vec<&str> {
        let mut kinds: Vec<&str> = self
            .artifacts
            .iter()
            .filter(|a| !a.is_native())
            .map(|a| a.runtime.as_str())
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        kinds
    }
}

impl ArtifactRef {
    /// Whether core can run this itself.
    pub fn is_native(&self) -> bool {
        self.runtime.is_empty() || self.runtime == "native"
    }
}

/// Verify a detached ed25519 signature over `bytes`, then parse the index.
/// The whole point of the registry: nothing is trusted (and no binary is ever
/// installed) unless this passes.
pub fn verify_and_parse(
    bytes: &[u8],
    signature: &[u8],
    public_key_b64: &str,
) -> Result<RegistryIndex> {
    verify_detached(bytes, signature, public_key_b64)
        .context("verifying registry index signature")?;
    serde_json::from_slice(bytes).context("parsing registry index JSON")
}

/// Verify a detached ed25519 signature (`signature`, raw 64 bytes) over `bytes`
/// using a base64-encoded 32-byte ed25519 public key.
pub fn verify_detached(bytes: &[u8], signature: &[u8], public_key_b64: &str) -> Result<()> {
    use base64::Engine;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    let pk_bytes = base64::engine::general_purpose::STANDARD
        .decode(public_key_b64.trim())
        .context("decoding registry public key (base64)")?;
    let pk_arr: [u8; 32] = pk_bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("registry public key must be 32 bytes"))?;
    let vk = VerifyingKey::from_bytes(&pk_arr).context("invalid registry public key")?;

    let sig_arr: [u8; 64] = signature
        .try_into()
        .map_err(|_| anyhow::anyhow!("signature must be 64 bytes"))?;
    let sig = Signature::from_bytes(&sig_arr);

    vk.verify(bytes, &sig)
        .map_err(|_| anyhow::anyhow!("signature verification failed"))
}

/// Hex sha256 of some bytes (artifact integrity).
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// How long the registry's server has to take a connection.
const CONNECT_WITHIN: std::time::Duration = std::time::Duration::from_secs(15);
/// How long it may send nothing, before its answer or in the middle of one.
/// Not a limit on the whole download: a runtime is hundreds of megabytes.
const IDLE_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// The HTTP client the registry is fetched with: one that gives up on a
/// server that stops answering.
///
/// It had no time limit of any kind. A registry that took the connection and
/// then said nothing (or a download whose route went away halfway) left the
/// install waiting for good, holding the lock that lets one install run at a
/// time, so every later install waited behind it; nothing was logged.
fn http_client(
    connect_within: std::time::Duration,
    idle_for: std::time::Duration,
) -> reqwest::Client {
    match reqwest::Client::builder()
        .connect_timeout(connect_within)
        .read_timeout(idle_for)
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            tracing::error!(
                error = %e,
                "Could not build the registry's HTTP client with its time limits ({e}); using \
                 one without, so a registry that stops answering can hold an install up until \
                 the request is given up"
            );
            reqwest::Client::new()
        }
    }
}

/// The client small signed files (a source's index, its key) are read with.
pub(crate) fn small_http_client() -> reqwest::Client {
    http_client(CONNECT_WITHIN, std::time::Duration::from_secs(30))
}

/// A client for a remote (or local) signed registry index.
///
/// The index is fetched and signature-checked **fresh on every call** — never
/// cached. A registry can gain a plugin or a new version at any time, and a
/// stale list that only clears on a core restart is a worse failure than a
/// cheap re-fetch: browse and install are user-initiated and infrequent.
pub struct RegistryClient {
    url: String,
    public_key: String,
    http: reqwest::Client,
    /// The icons listed by the index last fetched and verified, by plugin
    /// id: `(icon, icon_dark)`. `None` until an index has been read. Kept so
    /// that serving a Catalog page's icons does not fetch the index once per
    /// picture.
    icons: std::sync::RwLock<Option<IconsListed>>,
    /// Icons that could not be fetched or were refused, by sha256, and when:
    /// they are tried again later, not on every request.
    pub(crate) icon_failures:
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

/// Each listed plugin's `(icon, icon_dark)`.
type IconsListed = std::collections::HashMap<String, (Option<IconRef>, Option<IconRef>)>;

impl RegistryClient {
    pub fn new(url: String, public_key: String) -> Self {
        Self {
            url,
            public_key,
            http: http_client(CONNECT_WITHIN, IDLE_FOR),
            icons: std::sync::RwLock::new(None),
            icon_failures: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// The icons the registry lists for `id`, light and dark, from the index
    /// last verified; the index is fetched when none has been yet.
    pub async fn icons_of(&self, id: &str) -> Result<(Option<IconRef>, Option<IconRef>)> {
        let known = self
            .icons
            .read()
            .unwrap()
            .as_ref()
            .map(|m| m.get(id).cloned().unwrap_or((None, None)));
        match known {
            Some(found) => Ok(found),
            None => {
                let idx = self.index().await?;
                Ok(idx
                    .plugin(id)
                    .map(|p| (p.icon.clone(), p.icon_dark.clone()))
                    .unwrap_or((None, None)))
            }
        }
    }

    /// One icon's bytes from the registry, never more than `at_most`: the
    /// file beside the index that `icon.path` names.
    pub async fn fetch_icon(&self, icon: &IconRef, at_most: u64) -> Result<Vec<u8>> {
        let url = icon_url(&self.url, &icon.path)?;
        fetch_capped(&self.http, &url, at_most)
            .await
            .with_context(|| format!("fetching {url}"))
    }

    /// The verified index — always fetched and signature-checked fresh, so a
    /// newly-published plugin or version is visible without a core restart.
    pub async fn index(&self) -> Result<RegistryIndex> {
        self.fetch_index().await
    }

    async fn fetch_index(&self) -> Result<RegistryIndex> {
        let bytes = fetch_bytes(&self.http, &self.url, 0, &|_, _| {})
            .await
            .with_context(|| format!("fetching registry index {}", self.url))?;
        let sig_raw = fetch_bytes(&self.http, &format!("{}.sig", self.url), 0, &|_, _| {})
            .await
            .context("fetching registry index signature (.sig)")?;
        // The .sig is base64 of the 64-byte detached signature.
        let sig = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            String::from_utf8_lossy(&sig_raw).trim(),
        )
        .context("decoding index signature (base64)")?;
        let idx = verify_and_parse(&bytes, &sig, &self.public_key)?;
        *self.icons.write().unwrap() = Some(
            idx.plugins
                .iter()
                .filter(|p| p.icon.is_some() || p.icon_dark.is_some())
                .map(|p| (p.id.clone(), (p.icon.clone(), p.icon_dark.clone())))
                .collect(),
        );
        Ok(idx)
    }

    /// The whole version entry for `id`, so a caller can see every artifact
    /// rather than only the one that matches this host.
    ///
    /// Placement needs this: deciding a plugin belongs on a python runtime means
    /// looking at artifacts core itself cannot run, which `resolve` deliberately
    /// hides.
    /// A version of `id`: the one named, or the newest that runs on homeCore
    /// `core`. A named version is returned whatever it needs — whether to
    /// install it is the caller's question ([`PluginVersion::runs_on`]).
    pub async fn version_of(
        &self,
        id: &str,
        version: Option<&str>,
        core: &str,
    ) -> Result<PluginVersion> {
        Ok(self.version_and_index(id, version, core).await?.0)
    }

    /// [`Self::version_of`], with the verified index it came from, for a caller
    /// that also needs the interpreters it lists.
    pub async fn version_and_index(
        &self,
        id: &str,
        version: Option<&str>,
        core: &str,
    ) -> Result<(PluginVersion, RegistryIndex)> {
        let idx = self.index().await?;
        let pv = version_in(&idx, id, version, core)?;
        Ok((pv, idx))
    }

    /// Resolve `(artifact, resolved_version)` for `id` matching this host's
    /// os/arch: the version named, or the newest that runs on homeCore `core`.
    ///
    /// With no version named this used to take the newest of all, whatever
    /// homeCore it needed, while the check before the download looked at the
    /// newest that runs here: the install passed the check on one version and
    /// downloaded another, one that needs a newer homeCore.
    pub async fn resolve(
        &self,
        id: &str,
        version: Option<&str>,
        core: &str,
    ) -> Result<(ArtifactRef, String)> {
        let pv = self.version_of(id, version, core).await?;
        Ok((host_artifact(&pv, id)?, pv.version))
    }

    /// Download an artifact to a temp file and verify its sha256. Returns the
    /// temp file (kept alive by the caller until the install reads it).
    pub async fn download_artifact(&self, art: &ArtifactRef) -> Result<tempfile::NamedTempFile> {
        self.download_verified(&art.url, &art.sha256, art.size, &|_, _| {})
            .await
    }

    /// The same, telling `progress` the bytes so far and the size as they
    /// arrive: what a runtime's install shows while it waits.
    pub async fn download_artifact_counted(
        &self,
        art: &ArtifactRef,
        progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<tempfile::NamedTempFile> {
        self.download_verified(&art.url, &art.sha256, art.size, progress)
            .await
    }

    /// Download an interpreter or an engine and verify its sha256, as for an
    /// artifact, counted the same way.
    pub async fn download_interpreter(
        &self,
        interp: &Interpreter,
        progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<tempfile::NamedTempFile> {
        self.download_verified(&interp.url, &interp.sha256, interp.size, progress)
            .await
    }

    async fn download_verified(
        &self,
        url: &str,
        sha256: &str,
        listed_size: u64,
        progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<tempfile::NamedTempFile> {
        let bytes = fetch_bytes(&self.http, url, listed_size, progress)
            .await
            .with_context(|| format!("downloading artifact {url}"))?;
        let got = sha256_hex(&bytes);
        if !got.eq_ignore_ascii_case(sha256.trim()) {
            bail!("artifact sha256 mismatch: expected {sha256}, got {got}");
        }
        let mut f = tempfile::NamedTempFile::new().context("creating temp artifact file")?;
        std::io::Write::write_all(&mut f, &bytes).context("writing downloaded artifact")?;
        Ok(f)
    }
}

/// A version of `id` in `idx`: the one named, or the newest that runs on
/// homeCore `core`.
/// The artifact of `pv` (a version of plugin `id`) that this host can run.
/// For a caller that has already chosen and checked the version: choosing
/// again from the index could pick a different one.
pub fn host_artifact(pv: &PluginVersion, id: &str) -> Result<ArtifactRef> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    pv.artifact_for(os, arch)
        .cloned()
        .ok_or_else(|| anyhow!("no `{id}` {} artifact for {os}/{arch}", pv.version))
}

fn version_in(
    idx: &RegistryIndex,
    id: &str,
    version: Option<&str>,
    core: &str,
) -> Result<PluginVersion> {
    let plugin = idx
        .plugin(id)
        .ok_or_else(|| anyhow!("plugin `{id}` is not in the registry"))?;
    let pv = match version {
        Some(v) => plugin
            .version(v)
            .ok_or_else(|| anyhow!("version `{v}` of `{id}` not found"))?,
        None => match plugin.latest_for(core) {
            Some(pv) => pv,
            None => {
                let newest = plugin
                    .latest()
                    .ok_or_else(|| anyhow!("`{id}` has no published versions"))?;
                return Err(anyhow!(
                    "no version of `{id}` runs on homeCore {core}: the newest, {}, needs {}",
                    newest.version,
                    newest.min_core
                ));
            }
        },
    };
    Ok(pv.clone())
}

/// Fetch bytes from an `http(s)://` URL, a `file://` URL, or a plain local path,
/// telling `progress` the bytes so far and the size (the server's, else the
/// one the index lists) as they arrive.
async fn fetch_bytes(
    http: &reqwest::Client,
    url: &str,
    listed_size: u64,
    progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
) -> Result<Vec<u8>> {
    let local = |path: &str| -> Result<Vec<u8>> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {path}"))?;
        progress(bytes.len() as u64, Some(bytes.len() as u64));
        Ok(bytes)
    };
    if let Some(path) = url.strip_prefix("file://") {
        return local(path);
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        // Said in words: reqwest's own "operation timed out" names neither
        // who stopped nor what was being waited for.
        let stalled = |e: reqwest::Error, got: usize| {
            if e.is_timeout() {
                anyhow::anyhow!(
                    "the server stopped answering after {got} bytes of {url}; try again"
                )
            } else {
                anyhow::Error::from(e)
            }
        };
        let mut resp = http
            .get(url)
            .send()
            .await
            .map_err(|e| stalled(e, 0))?
            .error_for_status()?;
        let total = resp
            .content_length()
            .or((listed_size > 0).then_some(listed_size));
        let mut bytes = Vec::with_capacity(total.unwrap_or(0).min(256 * 1024 * 1024) as usize);
        progress(0, total);
        while let Some(chunk) = resp.chunk().await.map_err(|e| stalled(e, bytes.len()))? {
            bytes.extend_from_slice(&chunk);
            progress(bytes.len() as u64, total);
        }
        return Ok(bytes);
    }
    local(url)
}

/// Where an icon is: `path` beside the index at `index_url`. The path is
/// one plain file under `icons/`, so a listing cannot point anywhere else.
pub fn icon_url(index_url: &str, path: &str) -> Result<String> {
    let name = path.strip_prefix("icons/").unwrap_or_default();
    let plain = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !plain {
        bail!("icon path {path:?} is not a file under icons/");
    }
    let base = match index_url.rfind('/') {
        Some(i) => &index_url[..=i],
        None => "",
    };
    Ok(format!("{base}{path}"))
}

/// [`fetch_bytes`] for a small file: gives up as soon as it is larger than
/// `at_most`, without reading the rest.
pub(crate) async fn fetch_capped(
    http: &reqwest::Client,
    url: &str,
    at_most: u64,
) -> Result<Vec<u8>> {
    let too_large = || anyhow!("it is larger than {at_most} bytes");
    if url.starts_with("http://") || url.starts_with("https://") {
        let mut resp = http.get(url).send().await?.error_for_status()?;
        if resp.content_length().is_some_and(|n| n > at_most) {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if (bytes.len() + chunk.len()) as u64 > at_most {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(bytes);
    }
    let path = url.strip_prefix("file://").unwrap_or(url);
    let size = std::fs::metadata(path)
        .with_context(|| format!("reading {path}"))?
        .len();
    if size > at_most {
        return Err(too_large());
    }
    std::fs::read(path).with_context(|| format!("reading {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn an_icon_is_a_plain_file_beside_the_index() {
        let at = |p: &str| icon_url("https://r.example/x/index.json", p);
        assert_eq!(
            at("icons/plugin.wled.svg").unwrap(),
            "https://r.example/x/icons/plugin.wled.svg"
        );
        for bad in [
            "icons/../index.json",
            "icons/a/b.svg",
            "https://evil.example/a.svg",
            "icons/",
            "icons/.hidden",
            "plugin.wled.svg",
        ] {
            assert!(at(bad).is_err(), "{bad}");
        }
    }

    fn keypair(seed: u8) -> (SigningKey, String) {
        let sk = SigningKey::from_bytes(&[seed; 32]);
        let pk = base64::engine::general_purpose::STANDARD.encode(sk.verifying_key().to_bytes());
        (sk, pk)
    }

    fn sample() -> Vec<u8> {
        br#"{"schema":"1","plugins":[{"id":"plugin.lutron","name":"Lutron","versions":[{"version":"1.2.0","artifacts":[{"os":"linux","arch":"x86_64","url":"https://x/hc-lutron.tar.zst","sha256":"ab"}]}]}]}"#.to_vec()
    }

    /// The registry client had no time limit: a server that took the
    /// connection and never answered, or stopped partway through a file,
    /// held the install (and the one-install-at-a-time lock) for good.
    #[tokio::test]
    async fn a_registry_that_stops_answering_fails_the_fetch_instead_of_hanging() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            let mut n = 0;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request).await;
                if n == 1 {
                    // The second time: start a file, then go quiet.
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nhalf")
                        .await
                        .unwrap();
                }
                held.push(stream);
                n += 1;
            }
        });
        let short = std::time::Duration::from_millis(200);
        let http = http_client(short, short);
        let url = format!("http://{addr}/index.json");
        for what in ["never answers", "stops partway"] {
            let got = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                fetch_bytes(&http, &url, 0, &|_, _| {}),
            )
            .await
            .unwrap_or_else(|_| panic!("a server that {what} was waited on for good"));
            let e = format!("{:#}", got.expect_err(what));
            assert!(e.contains("stopped answering"), "{what}: {e}");
        }
        server.abort();
    }

    #[test]
    fn verify_and_parse_accepts_a_valid_signature() {
        let (sk, pk) = keypair(7);
        let bytes = sample();
        let sig = sk.sign(&bytes).to_bytes();

        let index = verify_and_parse(&bytes, &sig, &pk).unwrap();
        assert_eq!(index.schema, "1");
        let p = index.plugin("plugin.lutron").unwrap();
        let v = p.latest().unwrap();
        assert_eq!(v.version, "1.2.0");
        assert!(v.artifact_for("linux", "x86_64").is_some());
        assert!(v.artifact_for("linux", "aarch64").is_none());
    }

    fn with_interpreters() -> RegistryIndex {
        serde_json::from_value(serde_json::json!({
            "schema": "1",
            "plugins": [{
                "id": "plugin.mcp",
                "versions": [{
                    "version": "0.2.0",
                    "artifacts": [
                        {"os": "linux", "arch": "x86_64", "runtime": "python",
                         "abi": "cp312-manylinux_2_28", "url": "u12", "sha256": "a"},
                        {"os": "linux", "arch": "x86_64", "runtime": "python",
                         "abi": "cp313-manylinux_2_28", "url": "u13", "sha256": "b"},
                        {"os": "linux", "arch": "x86_64", "runtime": "python",
                         "abi": "cp315-manylinux_2_28", "url": "u15", "sha256": "c"}
                    ]
                }]
            }],
            "interpreters": [
                {"kind": "python", "version": "3.12.16", "abi": "cp312", "os": "linux",
                 "arch": "x86_64", "url": "i", "sha256": "1"},
                {"kind": "python", "version": "3.13.9", "abi": "cp313", "os": "linux",
                 "arch": "x86_64", "url": "i", "sha256": "2"},
                {"kind": "python", "version": "3.13.18", "abi": "cp313", "os": "linux",
                 "arch": "x86_64", "url": "i", "sha256": "3"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn an_index_without_interpreters_still_reads() {
        let index: RegistryIndex = serde_json::from_slice(&sample()).unwrap();
        assert!(index.interpreters.is_empty());
    }

    #[test]
    fn the_newest_patch_of_a_series_is_chosen_by_number() {
        let index = with_interpreters();
        let i = index
            .newest_interpreter("python", "cp313", "x86_64")
            .unwrap();
        assert_eq!(i.version, "3.13.18");
        assert!(index
            .newest_interpreter("python", "cp313", "aarch64")
            .is_none());
    }

    #[test]
    fn a_runtime_gets_the_newest_series_the_index_can_run() {
        let index = with_interpreters();
        let pv = &index.plugin("plugin.mcp").unwrap().versions[0];
        // cp315 is published but has no interpreter, so cp313 wins.
        let (art, interp) = index
            .runtime_build(pv, "python", "manylinux_2_28", "x86_64")
            .unwrap();
        assert_eq!(art.url, "u13");
        assert_eq!(interp.version, "3.13.18");
        assert!(index
            .runtime_build(pv, "python", "manylinux_2_34", "x86_64")
            .is_none());
        assert!(index
            .runtime_build(pv, "node", "manylinux_2_28", "x86_64")
            .is_none());
    }

    /// Nothing about Python is special: a Node build and interpreter are found
    /// the same way, by kind, series, platform and arch.
    #[test]
    fn any_kind_with_an_interpreter_is_runnable() {
        let index: RegistryIndex = serde_json::from_value(serde_json::json!({
            "plugins": [{"id": "plugin.matter", "name": "Matter", "versions": [{
                "version": "0.2.0",
                "artifacts": [
                    {"os": "linux", "arch": "aarch64", "runtime": "node",
                     "abi": "node24-glibc_2_28", "url": "n24", "sha256": "a"},
                    {"os": "linux", "arch": "aarch64", "runtime": "node",
                     "abi": "node26-glibc_2_28", "url": "n26", "sha256": "b"}
                ]
            }]}],
            "interpreters": [
                {"kind": "node", "version": "24.11.0", "abi": "node24", "os": "linux",
                 "arch": "aarch64", "url": "i", "sha256": "1"},
                {"kind": "node", "version": "24.11.1", "abi": "node24", "os": "linux",
                 "arch": "aarch64", "url": "i", "sha256": "2"},
                {"kind": "python", "version": "3.13.18", "abi": "cp313", "os": "linux",
                 "arch": "aarch64", "url": "i", "sha256": "3"}
            ]
        }))
        .unwrap();
        let pv = &index.plugin("plugin.matter").unwrap().versions[0];
        // node26 has no interpreter, so the node24 build runs, on the newest patch.
        let (art, interp) = index
            .runtime_build(pv, "node", "glibc_2_28", "aarch64")
            .unwrap();
        assert_eq!(art.url, "n24");
        assert_eq!(interp.version, "24.11.1");
        // A Python runtime is not offered a Node build.
        assert!(index
            .runtime_build(pv, "python", "glibc_2_28", "aarch64")
            .is_none());
        assert_eq!(
            crate::plugin_runtime_handlers::index_kinds(&index),
            ["node", "python"]
        );
    }

    fn engines_index() -> RegistryIndex {
        serde_json::from_value(serde_json::json!({
            "plugins": [{"id": "plugin.zigbee", "topics": ["zigbee2mqtt"], "versions": [{
                "version": "0.1.0",
                "artifacts": [{"os": "linux", "arch": "x86_64", "runtime": "node",
                    "abi": "node24-glibc_2_28", "url": "p", "sha256": "0",
                    "engines": [{"kind": "zigbee2mqtt", "series": "2"}]}]
            }]}],
            "engines": [
                {"kind": "zigbee2mqtt", "version": "2.14.4", "abi": "2", "os": "linux",
                 "arch": "x86_64", "url": "e", "sha256": "1"},
                {"kind": "zigbee2mqtt", "version": "2.15.0", "abi": "2", "os": "linux",
                 "arch": "x86_64", "url": "e", "sha256": "2"},
                {"kind": "zigbee2mqtt", "version": "3.0.0", "abi": "3", "os": "linux",
                 "arch": "x86_64", "url": "e", "sha256": "3"},
                {"kind": "zigbee2mqtt", "version": "2.16.0", "abi": "2", "os": "linux",
                 "arch": "aarch64", "url": "e", "sha256": "4"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn a_build_gets_the_newest_engine_of_its_series_for_the_runtimes_cpu() {
        let index = engines_index();
        let plugin = index.plugin("plugin.zigbee").unwrap();
        assert_eq!(plugin.topics, vec!["zigbee2mqtt"]);
        let art = &plugin.versions[0].artifacts[0];
        let got = index.engines_for(art, "x86_64", &[]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].version, "2.15.0");
    }

    #[test]
    fn a_plugin_update_keeps_the_engine_it_already_runs() {
        let index = engines_index();
        let art = &index.plugins[0].versions[0].artifacts[0];
        let keep = |v: &str| vec![("zigbee2mqtt".to_string(), v.to_string())];
        assert_eq!(
            index.engines_for(art, "x86_64", &keep("2.14.4")).unwrap()[0].version,
            "2.14.4"
        );
        // One the index dropped, or of another series, gives way to the newest.
        assert_eq!(
            index.engines_for(art, "x86_64", &keep("2.13.0")).unwrap()[0].version,
            "2.15.0"
        );
        assert_eq!(
            index.engines_for(art, "x86_64", &keep("3.0.0")).unwrap()[0].version,
            "2.15.0"
        );
    }

    #[test]
    fn a_build_whose_engine_the_index_lacks_says_which() {
        let index = engines_index();
        let art = &index.plugins[0].versions[0].artifacts[0];
        let why = index.engines_for(art, "riscv64", &[]).unwrap_err();
        assert!(
            why.contains("zigbee2mqtt 2") && why.contains("riscv64"),
            "{why}"
        );
    }

    #[test]
    fn an_index_from_before_engines_still_reads() {
        let index: RegistryIndex = serde_json::from_value(serde_json::json!({
            "plugins": [{"id": "plugin.a", "versions": [{"version": "1.0.0", "artifacts": [
                {"os": "linux", "arch": "x86_64", "url": "u", "sha256": "0"}]}]}]
        }))
        .unwrap();
        assert!(index.engines.is_empty());
        let art = &index.plugins[0].versions[0].artifacts[0];
        assert!(art.engines.is_empty());
        assert!(index.engines_for(art, "x86_64", &[]).unwrap().is_empty());
    }

    fn plugin_with(versions: &[&str]) -> RegistryPlugin {
        RegistryPlugin {
            id: "plugin.demo".into(),
            name: String::new(),
            description: String::new(),
            category: String::new(),
            single_instance: false,
            topics: Vec::new(),
            icon: None,
            icon_dark: None,
            versions: versions
                .iter()
                .map(|v| PluginVersion {
                    version: (*v).into(),
                    min_core: String::new(),
                    artifacts: vec![],
                    asks: None,
                })
                .collect(),
        }
    }

    /// The bug this guards, in the exact shape the live index had it: the
    /// publisher sorts versions as strings, so "0.1.14" comes before "0.1.4"
    /// and the last entry is not the newest. `latest()` used to take the last
    /// entry, so a fresh install of hc-lutron resolved 0.1.7 while 0.1.14 was
    /// published — and it did that for nine of the eleven plugins.
    #[test]
    fn latest_is_newest_not_last_in_a_string_sorted_index() {
        let p = plugin_with(&[
            "0.1.10", "0.1.11", "0.1.12", "0.1.13", "0.1.14", "0.1.4", "0.1.5", "0.1.6", "0.1.7",
        ]);
        assert_eq!(p.latest().unwrap().version, "0.1.14");
    }

    #[test]
    fn a_version_runs_on_the_homecore_it_says_or_newer() {
        let mut p = plugin_with(&["0.1.0", "0.2.0", "0.3.0"]);
        p.versions[1].min_core = "0.1.80".into();
        p.versions[2].min_core = "0.1.90".into();
        assert!(p.versions[0].runs_on("0.1.1"));
        assert!(p.versions[1].runs_on("0.1.80") && p.versions[1].runs_on("0.1.81"));
        assert!(!p.versions[2].runs_on("0.1.81"));
        assert_eq!(p.latest_for("0.1.81").unwrap().version, "0.2.0");
        assert_eq!(p.latest_for("0.1.79").unwrap().version, "0.1.0");
        assert_eq!(p.latest_for("0.1.95").unwrap().version, "0.3.0");
    }

    #[test]
    fn latest_handles_the_ordinary_cases() {
        assert!(plugin_with(&[]).latest().is_none());
        assert_eq!(plugin_with(&["0.1.0"]).latest().unwrap().version, "0.1.0");
        // Already in order — the common case must not regress.
        assert_eq!(
            plugin_with(&["0.1.0", "0.2.0", "1.0.0"])
                .latest()
                .unwrap()
                .version,
            "1.0.0"
        );
    }

    /// Same rules as hc-web's `RegistryPlugin.compareVersions`. The two decide
    /// halves of one question — what an unversioned install resolves to, and
    /// whether to offer the update — so they have to agree.
    #[test]
    fn compare_versions_matches_the_web_clients_rules() {
        use std::cmp::Ordering;
        assert_eq!(compare_versions("0.1.10", "0.1.9"), Ordering::Greater);
        assert_eq!(compare_versions("0.1.9", "0.1.10"), Ordering::Less);
        assert_eq!(compare_versions("1.2.3", "1.2.3"), Ordering::Equal);
        // A numeric extra segment is more version.
        assert_eq!(compare_versions("0.2.1", "0.2"), Ordering::Greater);
        // A non-numeric extra segment is a pre-release of the release it leads to.
        assert_eq!(compare_versions("0.2.0-rc1", "0.2.0"), Ordering::Less);
        assert_eq!(compare_versions("0.2.0", "0.2.0-rc1"), Ordering::Greater);
        // Suffixes are ordered rather than fatal.
        assert_eq!(
            compare_versions("0.2.0-rc2", "0.2.0-rc1"),
            Ordering::Greater
        );
    }

    /// A pre-release must not out-rank the release, or `latest()` would hand a
    /// release candidate to every fresh install.
    #[test]
    fn latest_prefers_a_release_over_its_pre_release() {
        let p = plugin_with(&["0.2.0-rc1", "0.2.0", "0.2.0-rc2"]);
        assert_eq!(p.latest().unwrap().version, "0.2.0");
    }

    #[test]
    fn verify_rejects_tampered_bytes() {
        let (sk, pk) = keypair(7);
        let bytes = sample();
        let sig = sk.sign(&bytes).to_bytes();
        let mut tampered = bytes.clone();
        tampered[10] ^= 0xff;
        assert!(verify_and_parse(&tampered, &sig, &pk).is_err());
    }

    #[test]
    fn verify_rejects_wrong_key() {
        let (sk, _) = keypair(7);
        let bytes = sample();
        let sig = sk.sign(&bytes).to_bytes();
        let (_, other_pk) = keypair(9);
        assert!(verify_and_parse(&bytes, &sig, &other_pk).is_err());
    }

    #[tokio::test]
    async fn client_fetches_verifies_resolves_and_downloads() {
        let tmp = tempfile::tempdir().unwrap();

        // A real artifact + its sha256.
        let artifact_bytes = b"fake .tar.zst contents".to_vec();
        let artifact_path = tmp.path().join("hc-demo.tar.zst");
        std::fs::write(&artifact_path, &artifact_bytes).unwrap();
        let sha = sha256_hex(&artifact_bytes);

        // index.json referencing it for THIS host's os/arch, then sign it.
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let index_json = format!(
            r#"{{"schema":"1","plugins":[{{"id":"plugin.demo","name":"Demo","versions":[{{"version":"1.0.0","artifacts":[{{"os":"{os}","arch":"{arch}","url":"file://{}","sha256":"{sha}"}}]}}]}}]}}"#,
            artifact_path.display()
        );
        let index_path = tmp.path().join("index.json");
        std::fs::write(&index_path, &index_json).unwrap();
        let (sk, pk) = keypair(7);
        let sig_b64 = base64::engine::general_purpose::STANDARD
            .encode(sk.sign(index_json.as_bytes()).to_bytes());
        std::fs::write(tmp.path().join("index.json.sig"), sig_b64).unwrap();

        let client = RegistryClient::new(format!("file://{}", index_path.display()), pk);

        // browse (fetch + verify)
        let idx = client.index().await.unwrap();
        assert_eq!(idx.plugin("plugin.demo").unwrap().name, "Demo");

        // resolve for this host
        let (art, ver) = client.resolve("plugin.demo", None, "0.3.0").await.unwrap();
        assert_eq!(ver, "1.0.0");
        assert_eq!(art.sha256, sha);

        // download + verify sha256
        let f = client.download_artifact(&art).await.unwrap();
        assert_eq!(std::fs::read(f.path()).unwrap(), artifact_bytes);

        // a wrong sha256 is rejected
        let mut bad = art.clone();
        bad.sha256 = "deadbeef".into();
        assert!(client.download_artifact(&bad).await.is_err());

        // an unknown plugin / bad version fails resolution
        assert!(client.resolve("plugin.nope", None, "0.3.0").await.is_err());
        assert!(client
            .resolve("plugin.demo", Some("9.9.9"), "0.3.0")
            .await
            .is_err());
    }

    /// Installing with no version named checked the newest version that runs
    /// on this homeCore, then downloaded the newest of all: a build that
    /// needs a newer homeCore.
    #[tokio::test]
    async fn resolving_with_no_version_takes_the_newest_that_runs_on_this_core() {
        let tmp = tempfile::tempdir().unwrap();
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let artifact = |name: &str| {
            format!(
                r#"{{"os":"{os}","arch":"{arch}","url":"file:///nowhere/{name}","sha256":"{name}"}}"#
            )
        };
        let index_json = format!(
            r#"{{"schema":"1","plugins":[{{"id":"plugin.demo","name":"Demo","versions":[{{"version":"1.0.0","artifacts":[{}]}},{{"version":"2.0.0","min_core":"9.0.0","artifacts":[{}]}}]}}]}}"#,
            artifact("old"),
            artifact("new")
        );
        let index_path = tmp.path().join("index.json");
        std::fs::write(&index_path, &index_json).unwrap();
        let (sk, pk) = keypair(7);
        let sig_b64 = base64::engine::general_purpose::STANDARD
            .encode(sk.sign(index_json.as_bytes()).to_bytes());
        std::fs::write(tmp.path().join("index.json.sig"), sig_b64).unwrap();
        let client = RegistryClient::new(format!("file://{}", index_path.display()), pk);

        let (art, ver) = client.resolve("plugin.demo", None, "0.3.0").await.unwrap();
        assert_eq!((ver.as_str(), art.sha256.as_str()), ("1.0.0", "old"));
        let (art, ver) = client.resolve("plugin.demo", None, "9.1.0").await.unwrap();
        assert_eq!((ver.as_str(), art.sha256.as_str()), ("2.0.0", "new"));
        // A version asked for by name is that version, for the caller to judge.
        let (_, ver) = client
            .resolve("plugin.demo", Some("2.0.0"), "0.3.0")
            .await
            .unwrap();
        assert_eq!(ver, "2.0.0");
    }
}
