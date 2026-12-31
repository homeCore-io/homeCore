//! A source's plugin on a plugin runtime.
//!
//! A plugin from a source that is written in Node.js or Python runs where
//! homeCore's own such plugins run: on a plugin runtime. It gets there with
//! what a source's plugin gets on homeCore's own computer, and no less:
//!
//! - **homeCore downloads and checks the package**, from a host the source's
//!   signed index allows, against the sha256 that index lists. The runtime is
//!   handed those bytes by homeCore and is never given an address.
//! - **The package is read before it is placed** ([`check_package`]): it is
//!   the plugin and version asked for, built for that runtime, asks for no
//!   more than its listing said, and brings nothing that would run while it
//!   is installed (a Python package is wheels only; nothing is built).
//! - **The interpreter is homeCore's own.** It comes from homeCore's own
//!   signed registry, chosen by the series the build names. Nothing in a
//!   source's index or in a package names or brings one.
//! - **It runs contained by default**, and what it may have beyond its own
//!   folder is what the index listed, sent to the runtime with the placement.
//! - **The runtime says what is in force** ([`take_reports`]), and that, not
//!   a guess, is what `GET /plugins` shows.

use crate::plugin_install::ListedAsks;
use hc_api_types::plugin_runtimes::{entrypoint_ok, link_stays_inside, ContainmentReport};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

/// The most files a package for a runtime may carry. A Node package with
/// its `node_modules` is thousands of small files; this is far past that.
const ENTRIES_MAX: usize = 200_000;
/// The most a package may unpack to.
const UNPACKED_MAX: u64 = 2 * 1024 * 1024 * 1024;
/// The most a `plugin.toml` may be.
const MANIFEST_MAX: u64 = 256 * 1024;

/// What a package must be, from the source's signed index and the runtime it
/// is going to.
#[derive(Debug, Clone)]
pub struct Expect<'a> {
    /// The plugin id it is listed as.
    pub package: &'a str,
    pub version: &'a str,
    /// The runtime kind: `node`, `python`.
    pub kind: &'a str,
    /// The ABI the index lists for the build: `node24-glibc_2_28`.
    pub abi: &'a str,
    /// The architecture the index lists for the build.
    pub arch: &'a str,
    /// What the index said it asks for.
    pub asks: &'a ListedAsks,
}

/// What a checked package said of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub entrypoint: String,
    pub listen: Vec<u16>,
    pub devices: Vec<String>,
}

/// A runtime package's `plugin.toml`, as far as homeCore reads it.
#[derive(Debug, serde::Deserialize)]
struct Manifest {
    id: String,
    version: String,
    #[serde(default)]
    runtime: String,
    #[serde(default)]
    abi: String,
    #[serde(default)]
    arch: String,
    #[serde(default)]
    entrypoint: String,
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    binary: Option<toml::Value>,
    #[serde(default)]
    ui: Option<String>,
    #[serde(default)]
    listen: Vec<u16>,
    #[serde(default)]
    devices: Vec<String>,
}

/// Read a downloaded package for a plugin runtime and say whether it is what
/// the index listed. The reason, in a sentence, when it is not.
///
/// Nothing is unpacked: the archive is walked, and only `plugin.toml` is
/// read.
pub fn check_package(path: &Path, want: &Expect) -> Result<Facts, String> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("the downloaded package could not be opened ({e})"))?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .map_err(|e| format!("the package is not a .tar.zst ({e})"))?;
    let mut tar = tar::Archive::new(decoder);
    let entries = tar
        .entries()
        .map_err(|e| format!("the package is not a .tar.zst ({e})"))?;

    let mut manifest: Option<String> = None;
    let mut files: HashSet<String> = HashSet::new();
    let (mut count, mut total) = (0usize, 0u64);
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("the package cannot be read ({e})"))?;
        count += 1;
        if count > ENTRIES_MAX {
            return Err(format!("the package holds more than {ENTRIES_MAX} files"));
        }
        let at = entry
            .path()
            .map_err(|e| format!("a file in the package has no readable name ({e})"))?
            .into_owned();
        let name = at.to_string_lossy().trim_start_matches("./").to_string();
        if at.is_absolute()
            || at
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("the package has a file outside itself ({name})"));
        }
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            let target = entry
                .link_name()
                .map_err(|e| format!("the link {name} cannot be read ({e})"))?
                .ok_or_else(|| format!("the link {name} points at nothing"))?
                .into_owned();
            // A hard link's target is a path from the package's root.
            let from = if kind.is_hard_link() {
                Path::new("")
            } else {
                at.as_path()
            };
            if !link_stays_inside(from, &target) {
                return Err(format!(
                    "the package has a link that points outside itself ({name} to {})",
                    target.display()
                ));
            }
            continue;
        }
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(format!(
                "the package has something that is not a file, a folder or a link ({name})"
            ));
        }
        total = total.saturating_add(entry.size());
        if total > UNPACKED_MAX {
            return Err(format!(
                "the package unpacks to more than {UNPACKED_MAX} bytes"
            ));
        }
        if name == "plugin.toml" {
            if entry.size() > MANIFEST_MAX {
                return Err(format!(
                    "its plugin.toml is larger than {MANIFEST_MAX} bytes"
                ));
            }
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text)
                .map_err(|e| format!("its plugin.toml cannot be read ({e})"))?;
            manifest = Some(text);
        }
        files.insert(name);
    }

    let text = manifest.ok_or("the package has no plugin.toml at its root")?;
    let m: Manifest =
        toml::from_str(&text).map_err(|e| format!("its plugin.toml cannot be read ({e})"))?;
    if m.id != want.package || m.version != want.version {
        return Err(format!(
            "the package is {} {}, and the source listed it as {} {}",
            m.id, m.version, want.package, want.version
        ));
    }
    if m.binary.is_some() {
        return Err(
            "its plugin.toml names a program (`binary`); a package for a plugin runtime \
             brings no program, the runtime runs its entry point on homeCore's own interpreter"
                .into(),
        );
    }
    if m.runtime != want.kind {
        return Err(format!(
            "its plugin.toml says runtime = {:?}, and the source listed the package for the {} \
             runtime",
            m.runtime, want.kind
        ));
    }
    if m.abi != want.abi {
        return Err(format!(
            "its plugin.toml says abi = {:?}, and the source listed the package as {}",
            m.abi, want.abi
        ));
    }
    if m.arch != want.arch && m.arch != "any" {
        return Err(format!(
            "its plugin.toml says arch = {:?}, and the source listed the package for {}",
            m.arch, want.arch
        ));
    }
    if !entrypoint_ok(&m.entrypoint) {
        return Err(format!(
            "its entry point {:?} is not a module or a file in the package",
            m.entrypoint
        ));
    }
    if let Some(ui) = m.ui.as_deref() {
        if ui.starts_with('/') || ui.contains("..") {
            return Err(format!("its screens folder {ui:?} is not in the package"));
        }
    }
    crate::plugin_install::check_asks_listed(want.asks, &m.listen, &m.devices)
        .map_err(|e| e.to_string())?;

    match want.kind {
        "node" => {
            let entry = format!("app/{}", m.entrypoint);
            if ![".js", ".mjs", ".cjs"]
                .iter()
                .any(|ext| m.entrypoint.ends_with(ext))
            {
                return Err(format!(
                    "its entry point {} is not a .js, .mjs or .cjs file",
                    m.entrypoint
                ));
            }
            if !files.contains(&entry) {
                return Err(format!(
                    "its entry point {entry} is not in the package. A Node.js package is \
                     plugin.toml and app/, with every dependency already in app/node_modules: \
                     nothing is installed on the runtime"
                ));
            }
        }
        "python" => {
            let module_ok = m.entrypoint.split('.').all(|part| {
                let mut c = part.chars();
                c.next()
                    .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
                    && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
            });
            if !module_ok {
                return Err(format!(
                    "its entry point {:?} is not a Python module (hc_foo.main)",
                    m.entrypoint
                ));
            }
            let Some(dist) = m.package.as_deref().filter(|p| !p.is_empty()) else {
                return Err(
                    "its plugin.toml names no `package`: the wheel in wheelhouse/ that is the \
                     plugin itself"
                        .into(),
                );
            };
            let wheels: Vec<&str> = files
                .iter()
                .filter_map(|f| f.strip_prefix("wheelhouse/"))
                .collect();
            // Only wheels: anything else in there is something `pip` would
            // have to build, and building runs the package's own code on the
            // runtime, outside containment.
            if let Some(other) = wheels
                .iter()
                .find(|w| w.contains('/') || !w.ends_with(".whl"))
            {
                return Err(format!(
                    "wheelhouse/ holds {other}, which is not a wheel. A Python package brings \
                     every dependency as a built wheel: nothing is built or downloaded on the \
                     runtime"
                ));
            }
            let normal = dist.replace(['-', '.'], "_").to_lowercase();
            if !wheels.iter().any(|w| {
                w.split('-')
                    .next()
                    .is_some_and(|d| d.to_lowercase() == normal)
            }) {
                return Err(format!(
                    "wheelhouse/ holds no wheel for {dist}, the package its plugin.toml names"
                ));
            }
        }
        _ => {}
    }
    Ok(Facts {
        entrypoint: m.entrypoint,
        listen: m.listen,
        devices: m.devices,
    })
}

// ── Installing ──────────────────────────────────────────────────────────────

/// How an install of a source's plugin went on from choosing where it runs.
pub(crate) enum Outcome {
    /// It runs on homeCore's own computer: this is its package, and the
    /// install goes on as any install here does.
    OnCore(crate::registry::ArtifactRef),
    /// It was placed on a plugin runtime, or refused: the answer.
    Answered(Box<axum::response::Response>),
}

fn answer(code: axum::http::StatusCode, body: serde_json::Value) -> Outcome {
    use axum::response::IntoResponse;
    Outcome::Answered(Box::new((code, axum::Json(body)).into_response()))
}

/// Choose where a source's plugin runs and, when that is a plugin runtime,
/// place it there: package downloaded and checked first, interpreter and
/// engines from homeCore's own registry, contained unless it already runs
/// there without.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn install(
    s: &crate::AppState,
    mp: &crate::managed_plugins::ManagedPluginStore,
    ctx: &crate::plugin_install::InstallContext,
    sources: &crate::sources::Sources,
    found: &crate::sources::Resolved,
    id: &str,
    instance: &str,
    asked_runtime: Option<&str>,
    accept_risk: bool,
) -> Outcome {
    use axum::http::StatusCode;
    use hc_api_types::plugin_runtimes::platform_of;
    use serde_json::json;

    let pv = &found.version;
    let refused = |code: StatusCode, word: &str, why: String| {
        tracing::warn!(
            plugin_id = %instance, source = %found.source_id, code = word,
            "Did not install {instance} ({id} {}) from {}: {why}",
            pv.version, found.source_name
        );
        answer(code, json!({ "error": why, "code": word }))
    };
    let runtimes = match s.store.plugin_runtimes().list() {
        Ok(r) => r,
        Err(e) => {
            return refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "source_error",
                format!("the plugin runtimes could not be read ({e}); nothing was changed"),
            )
        }
    };
    let placements = match s.store.plugin_runtimes().all_placements() {
        Ok(p) => p,
        Err(e) => {
            return refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "source_error",
                format!(
                    "what is placed on the plugin runtimes could not be read ({e}); nothing \
                     was changed"
                ),
            )
        }
    };
    let candidates = crate::placement::candidates(&runtimes, &placements, instance);
    let offered = crate::placement::Offered {
        native_for_this_host: found.native.is_some(),
        runtime_artifacts: found
            .runs
            .runtimes
            .iter()
            .map(|r| (r.kind.as_str(), r.platform.as_str(), r.arch.as_str()))
            .collect(),
        kinds: pv.runtime_kinds(),
    };
    // An update goes where the plugin already runs, unless asked otherwise.
    let current = placements
        .iter()
        .find(|p| p.plugin_id == instance)
        .map(|p| p.runtime_id.clone());
    let here = mp.record(instance).is_some();
    let requested = asked_runtime.or(current.as_deref());

    // One plugin runs in one place. On a runtime already, and this version
    // only has a package for homeCore's own computer: say that, before the
    // runtime is asked for something the version does not publish.
    if current.is_some() && found.native.is_some() && offered.runtime_artifacts.is_empty() {
        return refused(
            StatusCode::CONFLICT,
            "runs_elsewhere",
            format!(
                "{instance} runs on a plugin runtime, and {} {} only has a package for \
                 homeCore's own computer. Remove it first, then install this version",
                found.name, pv.version
            ),
        );
    }

    let runtime_id = match crate::placement::decide(&offered, &candidates, requested) {
        crate::placement::Placement::Core => {
            let Some(native) = found.native.clone() else {
                return refused(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "no_build",
                    format!(
                        "{} {} has no package for this computer",
                        found.name, pv.version
                    ),
                );
            };
            if current.is_some() {
                return refused(
                    StatusCode::CONFLICT,
                    "runs_elsewhere",
                    format!(
                        "{instance} runs on a plugin runtime, and this would install it on \
                         homeCore's own computer as well. Remove it first"
                    ),
                );
            }
            if !accept_risk {
                let p = found.risk_not_accepted(id, None);
                return answer(p.status(), p.body());
            }
            return Outcome::OnCore(native);
        }
        crate::placement::Placement::Runtime(runtime_id) => runtime_id,
        crate::placement::Placement::Ambiguous(ids) => {
            return answer(
                StatusCode::CONFLICT,
                json!({
                    "error": "more than one runtime can host this plugin; choose one",
                    "code": "choose_runtime",
                    "runtimes": ids,
                    "hint": "repeat the request with runtime_id set",
                }),
            );
        }
        crate::placement::Placement::Impossible(why) => {
            tracing::warn!(
                plugin_id = %instance, source = %found.source_id,
                "Did not install {instance} ({id} {}) from {}: {why}",
                pv.version, found.source_name
            );
            return answer(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({
                    "error": why,
                    "code": "no_runtime",
                    "needs": pv.runtime_kinds(),
                }),
            );
        }
    };
    if here {
        return refused(
            StatusCode::CONFLICT,
            "runs_elsewhere",
            format!(
                "{instance} is installed on homeCore's own computer, and this version would run \
                 on a plugin runtime as well. Remove it first"
            ),
        );
    }
    let Some(rec) = runtimes.iter().find(|r| r.runtime_id == runtime_id) else {
        return refused(
            StatusCode::CONFLICT,
            "no_runtime",
            format!("runtime {runtime_id} was removed while this was installing"),
        );
    };
    // Only a runtime host that holds a source's plugin to the rules gets one.
    if let Some(why) =
        crate::plugin_runtimes::too_old_for_sources(&rec.name, rec.host_version.as_deref())
    {
        tracing::warn!(
            plugin_id = %instance, source = %found.source_id, runtime_id = %rec.runtime_id,
            "Did not install {instance} from {} on {}: {why}. Nothing was downloaded or placed",
            found.source_name, rec.name
        );
        return answer(
            StatusCode::CONFLICT,
            json!({
                "error": why,
                "code": "runtime_too_old",
                "runtime": {
                    "id": rec.runtime_id,
                    "name": rec.name,
                    "kind": rec.kind,
                    "host_version": rec.host_version,
                },
                "needs_host_version": crate::plugin_runtimes::SOURCE_MIN_HOST_VERSION,
            }),
        );
    }
    // The interpreter and the engines are homeCore's own, from its own
    // signed registry, and nothing else: a source names a series, never a
    // program.
    let Some(managed) = found.managed.as_deref() else {
        return refused(
            StatusCode::BAD_GATEWAY,
            "official_unreadable",
            "homeCore's own registry has not been read, and the interpreter a plugin runtime \
             runs this on comes from there; nothing was installed. Try again"
                .into(),
        );
    };
    let arch = rec.arch.as_deref().unwrap_or_default();
    let Some((art, interp)) =
        managed
            .index
            .runtime_build(pv, &rec.kind, platform_of(&rec.abi), arch)
    else {
        return refused(
            StatusCode::CONFLICT,
            "no_build",
            format!(
                "{} {} has no package for {} {} on {arch} that homeCore has an interpreter for",
                found.name, pv.version, rec.kind, rec.abi
            ),
        );
    };
    if !accept_risk {
        let p = found.risk_not_accepted(id, Some(&rec.name));
        return answer(p.status(), p.body());
    }

    // The MQTT topic branches it owns outside homecore/: one plugin each.
    let topics = match crate::topic_access::copy_branches(id, instance, &found.topics) {
        Ok(t) => t,
        Err(e) => {
            return refused(
                StatusCode::CONFLICT,
                "topics",
                format!("the source's entry for {id}: {e:#}"),
            )
        }
    };
    let owners = {
        let records = mp.records();
        crate::topic_access::branch_owners(
            ctx.listed_topics
                .iter()
                .map(|(id, t)| (id.as_str(), t.as_slice()))
                .chain(records.iter().map(|r| (r.id.as_str(), r.topics.as_slice())))
                .chain(
                    placements
                        .iter()
                        .map(|p| (p.plugin_id.as_str(), p.topics.as_slice())),
                ),
        )
    };
    if let Some((b, other)) = topics
        .iter()
        .find_map(|b| owners.get(b).filter(|o| *o != instance).map(|o| (b, o)))
    {
        return refused(
            StatusCode::CONFLICT,
            "topics",
            format!(
                "this plugin uses the MQTT topics {b}/, which {other} already has; remove that \
                 plugin first"
            ),
        );
    }
    let kept: Vec<(String, String)> = placements
        .iter()
        .filter(|p| p.plugin_id == instance)
        .flat_map(|p| p.engines.iter())
        .map(|e| (e.kind.clone(), e.version.clone()))
        .collect();
    let engines = match managed.index.engines_for(art, arch, &kept) {
        Ok(list) => list,
        Err(why) => return refused(StatusCode::CONFLICT, "no_engine", why),
    };

    // homeCore downloads the package, checks its sha256 against the source's
    // signed index, and reads it, before anything is placed.
    let file = match found.client.download_artifact(art).await {
        Ok(f) => f,
        Err(e) => {
            return refused(
                StatusCode::BAD_GATEWAY,
                "download_failed",
                format!(
                    "the package could not be downloaded, or is not the one the source's signed \
                     list names ({e:#}). Nothing was changed; try again"
                ),
            )
        }
    };
    // Where a package from another source came from is worth a line of its
    // own, as it is when homeCore runs the plugin itself.
    tracing::info!(
        plugin_id = %instance, source = %found.source_id, url = %art.url,
        sha256 = %art.sha256, bytes = art.size,
        "Downloaded {id} {}, listed by {}, from {} ({} bytes): its sha256 matches the list the \
         source signed. Reading the package next, before it is placed on runtime {}",
        pv.version, found.source_name, art.url, art.size, rec.name
    );
    let want = Expect {
        package: id,
        version: &pv.version,
        kind: &art.runtime,
        abi: &art.abi,
        arch: &art.arch,
        asks: &found.asks,
    };
    if let Err(why) = check_package(file.path(), &want) {
        return refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_package",
            format!(
                "the package of {} {} is refused: {why}. Nothing was installed; its publisher \
                 has to release it again",
                found.name, pv.version
            ),
        );
    }
    sources.keep_checked(&art.sha256, file);

    let pinned =
        |i: &crate::registry::Interpreter| hc_state::plugin_runtime_store::PlacedInterpreter {
            kind: i.kind.clone(),
            version: i.version.clone(),
            abi: i.abi.clone(),
            sha256: i.sha256.clone(),
        };
    let from = crate::plugin_runtime_handlers::PlacedFrom {
        source: found.origin.source.clone(),
        publisher: found.origin.publisher.clone(),
        asks: hc_state::plugin_runtime_store::PlacedAsks {
            listen: found.asks.listen.clone(),
            devices: found.asks.devices.clone(),
        },
    };
    if let Err(e) = crate::plugin_runtime_handlers::place_on_runtime(
        s,
        &runtime_id,
        instance,
        id,
        &pv.version,
        &art.url,
        &art.sha256,
        Some(pinned(interp)),
        engines.iter().map(|e| pinned(e)).collect(),
        topics,
        Some(&from),
    ) {
        return refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "source_error",
            format!("recording the placement failed ({e:#}); nothing was installed"),
        );
    }
    crate::handlers::bring_back_uninstalled(s, instance).await;
    let profile_warning = crate::profile_handlers::profile_in_the_way(s, instance);
    // Its icons, kept here now: shown later whether or not the source can be
    // reached then.
    let icon_warning = match sources.icons_of(&found.source_id, id) {
        Some((client, light, dark)) => {
            crate::plugin_icon::keep_placed_icons(
                &client,
                id,
                instance,
                light.as_ref(),
                dark.as_ref(),
                &ctx.plugins_dir,
            )
            .await
        }
        None => None,
    };
    if let Some(why) = &icon_warning {
        tracing::warn!(
            plugin_id = %instance, source = %found.source_id,
            "Placed {instance} from {}: {why}", found.source_name
        );
    }
    let warning = match (profile_warning, icon_warning) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (a, b) => a.or(b),
    };
    if instance != id && mp.name_of(instance).is_none() {
        let name = crate::plugin_install::copy_name(&found.name, instance);
        if let Err(e) = mp.set_name(instance, &name) {
            tracing::warn!(
                plugin_id = %instance, error = %e,
                "Placed {instance}, a copy of {id}, but could not record its name {name:?} \
                 ({e}); it is shown by its id until someone names it"
            );
        }
    }
    let contained = crate::plugin_runtime_handlers::placement_contained(s, instance);
    tracing::info!(
        plugin_id = %instance, package = %id, version = %pv.version, %runtime_id,
        source = %found.source_id, publisher = %found.origin.publisher,
        "Placed {instance} ({id} {}) from {} on runtime {} ({runtime_id}), on {} {}; package \
         downloaded and checked here, the runtime installs and starts it{}",
        pv.version, found.source_name, rec.name, interp.kind, interp.version,
        if contained == Some(true) { " contained" } else { " without containment, as it ran before" }
    );
    answer(
        StatusCode::ACCEPTED,
        json!({
            "placed_on": runtime_id,
            "runtime": { "id": runtime_id, "name": rec.name, "kind": rec.kind },
            "plugin_id": instance,
            "version": pv.version,
            "interpreter": format!("{} {}", interp.kind, interp.version),
            "engines": engines
                .iter()
                .map(|e| format!("{} {}", e.kind, e.version))
                .collect::<Vec<_>>(),
            "source": found.source_id,
            "source_name": found.source_name,
            "from": art.url,
            "publisher": found.origin.publisher,
            "contained": contained,
            "asks": found.asks,
            "note": "The runtime installs and starts it on its next reconcile.",
            "warning": warning,
        }),
    )
}

// ── What each runtime says is in force ──────────────────────────────────────

/// By plugin id: the runtime that said it, and what it said.
static REPORTS: LazyLock<Mutex<HashMap<String, (String, ContainmentReport)>>> =
    LazyLock::new(Mutex::default);

fn reports() -> std::sync::MutexGuard<'static, HashMap<String, (String, ContainmentReport)>> {
    REPORTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Take a runtime's word on how each plugin placed on it runs. `placed` is
/// what homeCore placed there: a word on anything else is not kept. What the
/// runtime does not mention has nothing in force.
pub fn take_reports(runtime_id: &str, placed: &HashSet<String>, said: Vec<ContainmentReport>) {
    let mut all = reports();
    all.retain(|_, (rt, _)| rt != runtime_id);
    for r in said {
        if placed.contains(&r.plugin_id) {
            all.insert(r.plugin_id.clone(), (runtime_id.to_string(), r));
        }
    }
}

/// What its runtime last said of a placed plugin.
pub fn report_of(plugin_id: &str) -> Option<ContainmentReport> {
    reports().get(plugin_id).map(|(_, r)| r.clone())
}

/// Forget what was said of a plugin: it was moved, or removed.
pub fn forget(plugin_id: &str) {
    reports().remove(plugin_id);
}

/// The notice on a placed plugin its runtime could not contain, and so did
/// not start.
pub fn cannot_contain_notice(why: &str) -> hc_types::PluginNotice {
    hc_types::PluginNotice::error(
        crate::CANNOT_CONTAIN,
        format!(
            "This plugin was not started. It is set to run contained (kept to its own folder), \
             and the plugin runtime it is on could not do that: {why}."
        ),
    )
    .with_remedy(
        "An admin can run it without containment from the plugin's page. It could then read \
         everything that runtime can, including the runtime's key to homeCore. Or run the \
         runtime on Linux 5.13 or later, with a container setup that allows Landlock."
            .to_string(),
    )
}

#[cfg(test)]
#[path = "source_runtime_tests.rs"]
mod tests;
