//! How far a runtime is with installing each plugin placed on it, for the
//! Catalog to show while an admin waits.
//!
//! Two halves meet here. The runtime says which step it is on
//! (`POST /plugin-runtimes/{id}/progress`): the interpreter, an engine, the
//! package, setting up, starting. homeCore knows the bytes, because every one
//! of those downloads comes through it from the registry. Nothing is stored:
//! a restart of homeCore forgets it and the next report fills it in again.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use hc_api_types::plugin_runtimes::{InstallReport, InstallStep};
use serde_json::{json, Value};

/// A report older than this is from an install nobody is waiting on any more.
const STALE: Duration = Duration::from_secs(15 * 60);

struct Entry {
    runtime_id: String,
    step: InstallStep,
    kind: Option<String>,
    version: Option<String>,
    /// The step shown is the one the last try failed on; the runtime has not
    /// started again yet.
    failed: bool,
    /// Why the last try failed. Kept while the runtime tries again, so the
    /// reason does not blink away with every retry.
    error: Option<String>,
    at: Instant,
}

struct Download {
    done: u64,
    total: Option<u64>,
    started: Instant,
    at: Instant,
}

#[derive(Default)]
struct Progress {
    /// By plugin id: a plugin is placed on one runtime.
    reports: HashMap<String, Entry>,
    /// By runtime id and what is fetched (`engine zigbee2mqtt 2.14.4`).
    downloads: HashMap<(String, String), Download>,
}

static PROGRESS: LazyLock<Mutex<Progress>> = LazyLock::new(Mutex::default);

fn with<T>(f: impl FnOnce(&mut Progress) -> T) -> T {
    let mut p = PROGRESS.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut p)
}

/// The name a download goes by: the step, and the kind and version it fetches,
/// or the plugin for its own package.
pub fn fetch_key(step: InstallStep, kind: &str, version: &str) -> String {
    format!("{} {kind} {version}", step.word())
}

/// The name a plugin's own package downloads under.
pub fn package_key(plugin_id: &str) -> String {
    format!("{} {plugin_id}", InstallStep::Package.word())
}

/// Take a runtime's word on where it is with one plugin.
pub fn report(runtime_id: &str, r: InstallReport) {
    with(|p| {
        if r.step == InstallStep::Running {
            p.reports.remove(&r.plugin_id);
            return;
        }
        let earlier = p.reports.remove(&r.plugin_id);
        let now = Instant::now();
        let entry = match (r.step, earlier) {
            // A failure is of the step the runtime was on: keep that step, so
            // the admin sees which one it was.
            (InstallStep::Failed, Some(was)) => Entry {
                failed: true,
                error: r.error.or(was.error),
                at: now,
                ..was
            },
            (_, earlier) => Entry {
                runtime_id: runtime_id.to_string(),
                step: r.step,
                kind: r.kind,
                version: r.version,
                failed: r.step == InstallStep::Failed,
                error: r.error.or(earlier.and_then(|e| e.error)),
                at: now,
            },
        };
        p.reports.insert(r.plugin_id, entry);
    });
}

/// Count the bytes of one download from the registry for a runtime.
pub fn downloading(runtime_id: &str, key: &str, done: u64, total: Option<u64>) {
    with(|p| {
        let now = Instant::now();
        let d = p
            .downloads
            .entry((runtime_id.to_string(), key.to_string()))
            .or_insert(Download {
                done: 0,
                total,
                started: now,
                at: now,
            });
        // The same thing asked for again (a retry) starts over.
        if done < d.done {
            d.started = now;
        }
        d.done = done;
        d.total = total.or(d.total);
        d.at = now;
    });
}

/// Where a runtime is with one plugin, as the placements list carries it;
/// `None` when it has said nothing lately (installed and running, or a
/// runtime too old to say).
pub fn of(plugin_id: &str) -> Option<Value> {
    with(|p| {
        let now = Instant::now();
        p.reports.retain(|_, e| now.duration_since(e.at) < STALE);
        p.downloads.retain(|_, d| now.duration_since(d.at) < STALE);
        let e = p.reports.get(plugin_id)?;
        let key = match (e.step, &e.kind, &e.version) {
            (InstallStep::Package, _, _) => Some(package_key(plugin_id)),
            (InstallStep::Interpreter | InstallStep::Engine, Some(k), Some(v)) => {
                Some(fetch_key(e.step, k, v))
            }
            _ => None,
        };
        let d = key.and_then(|k| p.downloads.get(&(e.runtime_id.clone(), k)));
        Some(json!({
            "step": e.step,
            "kind": e.kind,
            "version": e.version,
            "failed": e.failed,
            "error": e.error,
            "done_bytes": d.map(|d| d.done),
            "total_bytes": d.and_then(|d| d.total),
            "download_ms": d.map(|d| d.at.duration_since(d.started).as_millis() as u64),
            "step_ms": now.duration_since(e.at).as_millis() as u64,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(plugin: &str, step: InstallStep, kv: Option<(&str, &str)>) -> InstallReport {
        InstallReport {
            plugin_id: plugin.into(),
            step,
            kind: kv.map(|(k, _)| k.into()),
            version: kv.map(|(_, v)| v.into()),
            error: None,
        }
    }

    #[test]
    fn a_step_carries_the_bytes_homecore_counted_for_it() {
        let rt = "rt-bytes";
        report(
            rt,
            step("plugin.pa", InstallStep::Engine, Some(("z2m", "2.14.4"))),
        );
        let key = fetch_key(InstallStep::Engine, "z2m", "2.14.4");
        downloading(rt, &key, 0, Some(1000));
        downloading(rt, &key, 400, Some(1000));
        let p = of("plugin.pa").unwrap();
        assert_eq!(p["step"], "engine");
        assert_eq!(p["done_bytes"], 400);
        assert_eq!(p["total_bytes"], 1000);

        // The next step has no download of its own.
        report(rt, step("plugin.pa", InstallStep::Setup, None));
        let p = of("plugin.pa").unwrap();
        assert_eq!(p["step"], "setup");
        assert!(p["done_bytes"].is_null());
    }

    #[test]
    fn another_runtimes_download_is_not_shown() {
        report("rt-a", step("plugin.pb", InstallStep::Package, None));
        downloading("rt-other", &package_key("plugin.pb"), 5, Some(10));
        assert!(of("plugin.pb").unwrap()["done_bytes"].is_null());
    }

    #[test]
    fn a_failure_is_kept_while_the_runtime_tries_again_and_gone_once_it_runs() {
        let rt = "rt-fail";
        report(
            rt,
            step("plugin.pc", InstallStep::Engine, Some(("z2m", "2"))),
        );
        let mut failed = step("plugin.pc", InstallStep::Failed, None);
        failed.error = Some("no space left".into());
        report(rt, failed);
        let p = of("plugin.pc").unwrap();
        // The step it failed on, not a step of its own.
        assert_eq!(p["step"], "engine");
        assert_eq!(p["failed"], true);
        assert_eq!(p["error"], "no space left");

        report(rt, step("plugin.pc", InstallStep::Package, None));
        let p = of("plugin.pc").unwrap();
        assert_eq!(p["step"], "package");
        assert_eq!(p["failed"], false);
        assert_eq!(p["error"], "no space left");

        report(rt, step("plugin.pc", InstallStep::Running, None));
        assert!(of("plugin.pc").is_none());
    }
}
