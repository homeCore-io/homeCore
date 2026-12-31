//! A source's plugin, end to end: listed in a source served from this machine,
//! installed through homeCore's API, fetched and run by this host, contained.
//!
//! Real pieces throughout: homeCore's router and sources (`hc_api`, with its
//! test lab), this host's client, reconciler and supervisor, the adapters the
//! runtime images ship (`docker/runtime-*/adapter.toml`), and a real Node.js
//! and Python. Only the interpreter archive is a stand-in: a link to the
//! Node.js or Python already on this machine, where homeCore's registry has a
//! whole one.
//!
//! Each test says so and passes without checking anything when this machine
//! has no Node.js (or no Python and uv), or cannot contain a process.

use crate::adapter::Adapter;
use crate::core_client::CoreClient;
use crate::reconcile::{ContainStates, Reconciler};
use hc_api::test_support::{tar_zst, Lab, Packed};
use hc_api_types::plugin_runtimes::{HelloRequest, RuntimeCapabilities};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const ARCH: &str = std::env::consts::ARCH;

/// A program on PATH, by its real place on disk.
fn program(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .and_then(|p| std::fs::canonicalize(p).ok())
}

fn output(program: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Why this machine cannot run the test, if it cannot.
fn cannot_contain() -> Option<String> {
    match hc_sandbox::probe() {
        hc_sandbox::Support::Unsupported(why) => {
            Some(format!("it cannot contain a process ({why})"))
        }
        _ => None,
    }
}

/// A contained plugin may run what is under these and its own folders. An
/// interpreter somewhere else on this machine (a home directory) could not
/// be started contained, which would say nothing about the code under test.
fn reachable(real: &Path) -> bool {
    ["/usr", "/lib", "/lib64", "/nix/store"]
        .iter()
        .any(|root| real.starts_with(root))
}

fn skip(test: &str, why: &str) {
    eprintln!("SKIPPED {test}: {why}. Nothing was checked.");
}

fn adapter(kind: &str) -> Adapter {
    Adapter::load(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../docker")
            .join(format!("runtime-{kind}"))
            .join("adapter.toml"),
    )
    .expect("the adapter the runtime image ships")
}

/// What the tiny plugin leaves behind: where it could write and read, and
/// what it was started with.
const NODE_PLUGIN: &str = r#"
const fs = require('fs');
const path = require('path');
const config = process.argv[2];
const mine = path.dirname(path.dirname(config));
const root = path.dirname(path.dirname(mine));
const tryTo = (f) => { try { f(); return true; } catch (e) { return false; } };
const proof = {
  language: 'node ' + process.versions.node,
  config_read: tryTo(() => fs.readFileSync(config, 'utf8')),
  wrote_outside: tryTo(() => fs.writeFileSync(path.join(root, 'escaped-node'), 'x')),
  read_secret: tryTo(() => fs.readFileSync(path.join(root, 'secret.txt'), 'utf8')),
  has_runtime_key: 'HC_RUNTIME_KEY' in process.env,
  data: process.env.HOMECORE_PLUGIN_DATA || null,
  dep: require('dep'),
};
fs.writeFileSync(path.join(mine, 'proof.json'), JSON.stringify(proof));
setInterval(() => {}, 1000);
"#;

const PY_PLUGIN: &str = r#"
import json, os, sys, time

def tried(f):
    try:
        f()
        return True
    except Exception:
        return False

def main():
    config = sys.argv[1]
    mine = os.path.dirname(os.path.dirname(config))
    root = os.path.dirname(os.path.dirname(mine))
    proof = {
        "language": "python %d.%d" % sys.version_info[:2],
        "config_read": tried(lambda: open(config).read()),
        "wrote_outside": tried(lambda: open(os.path.join(root, "escaped-python"), "w").write("x")),
        "read_secret": tried(lambda: open(os.path.join(root, "secret.txt")).read()),
        "has_runtime_key": "HC_RUNTIME_KEY" in os.environ,
        "data": os.environ.get("HOMECORE_PLUGIN_DATA"),
    }
    with open(os.path.join(mine, "proof.json"), "w") as f:
        json.dump(proof, f)
    while True:
        time.sleep(1)

if __name__ == "__main__":
    main()
"#;

fn node_package(abi: &str) -> Vec<u8> {
    let manifest = format!(
        "id = \"plugin.tiny\"\nname = \"Tiny\"\nversion = \"1.0.0\"\nruntime = \"node\"\n\
         abi = \"{abi}\"\narch = \"any\"\nentrypoint = \"index.js\"\n"
    );
    tar_zst(&[
        Packed::File("plugin.toml", manifest.as_bytes(), 0o644),
        Packed::File("app/index.js", NODE_PLUGIN.as_bytes(), 0o644),
        // A dependency, vendored as the build script leaves it.
        Packed::File(
            "app/node_modules/dep/index.js",
            b"module.exports = 'vendored';\n",
            0o644,
        ),
    ])
}

/// A wheel of the tiny plugin: a zip, as `pip wheel` writes one.
fn wheel() -> Vec<u8> {
    use std::io::Write;
    let files: [(&str, &str); 5] = [
        ("hc_tiny/__init__.py", ""),
        ("hc_tiny/main.py", PY_PLUGIN),
        (
            "hc_tiny-1.0.0.dist-info/METADATA",
            "Metadata-Version: 2.1\nName: hc-tiny\nVersion: 1.0.0\n",
        ),
        (
            "hc_tiny-1.0.0.dist-info/WHEEL",
            "Wheel-Version: 1.0\nGenerator: homecore-test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
        ),
        (
            "hc_tiny-1.0.0.dist-info/RECORD",
            "hc_tiny/__init__.py,,\nhc_tiny/main.py,,\nhc_tiny-1.0.0.dist-info/METADATA,,\n\
             hc_tiny-1.0.0.dist-info/WHEEL,,\nhc_tiny-1.0.0.dist-info/RECORD,,\n",
        ),
    ];
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in files {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn python_package(abi: &str) -> Vec<u8> {
    let manifest = format!(
        "id = \"plugin.tiny\"\nname = \"Tiny\"\nversion = \"1.0.0\"\nruntime = \"python\"\n\
         abi = \"{abi}\"\narch = \"{ARCH}\"\nentrypoint = \"hc_tiny.main\"\npackage = \"hc-tiny\"\n"
    );
    let wheel = wheel();
    tar_zst(&[
        Packed::File("plugin.toml", manifest.as_bytes(), 0o644),
        Packed::File("wheelhouse/hc_tiny-1.0.0-py3-none-any.whl", &wheel, 0o644),
    ])
}

async fn proof(at: &Path) -> Value {
    let started = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(at) {
            if let Ok(v) = serde_json::from_str(&text) {
                return v;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the plugin never wrote {}",
            at.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn listed<'a>(plugins: &'a Value, id: &str) -> &'a Value {
    plugins
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["plugin_id"] == id)
        .unwrap_or_else(|| panic!("{id} in {plugins}"))
}

/// The whole road, for one language.
///
/// `interpreter` is `(archive, version, series)`; `package` the source's
/// package for the ABI `<series>-<platform>`.
async fn a_source_plugin_runs_contained(
    kind: &str,
    interpreter: (Vec<u8>, String, String),
    package: fn(&str) -> Vec<u8>,
) {
    let (archive, version, series) = interpreter;
    let adapter = adapter(kind);
    let abi = format!("{series}-{}", adapter.abi);
    let core_dir = tempfile::tempdir().unwrap();
    let host_dir = tempfile::tempdir().unwrap();
    let host_root = std::fs::canonicalize(host_dir.path()).unwrap();
    std::fs::write(host_root.join("secret.txt"), "the runtime's key").unwrap();

    // homeCore: its own registry has the interpreter; a community plugins source
    // lists the plugin for the runtime kind and nothing else.
    let lab = Lab::start(
        core_dir.path(),
        vec![Lab::interpreter(
            core_dir.path(),
            kind,
            &version,
            &series,
            ARCH,
            &archive,
        )],
        &[],
    )
    .await;
    let base = lab.serve().await;
    let key = lab.add_runtime("Runtime under test", kind).await;
    let art = lab.package(
        "plugin.tiny-1.0.0.tar.zst",
        &package(&abi),
        json!({ "os": "linux", "arch": ARCH, "runtime": kind, "abi": abi }),
    );
    lab.publish(vec![Lab::listing(
        "plugin.tiny",
        "Tiny",
        vec![Lab::version(
            "1.0.0",
            vec![art],
            json!({ "listen": [], "devices": [] }),
        )],
    )])
    .await;

    // The host connects with its key and says what it runs on.
    let http = reqwest::Client::new();
    let client = || CoreClient::new(http.clone(), &base, &key.runtime_id, &key.secret);
    client()
        .hello(&HelloRequest {
            capabilities: RuntimeCapabilities {
                kind: kind.into(),
                abi: adapter.abi.clone(),
                arch: ARCH.into(),
            },
            host_version: env!("CARGO_PKG_VERSION").into(),
            hostname: "test".into(),
            network_mode: "host".into(),
            page_port: None,
            page_url: None,
        })
        .await
        .expect("hello");

    // An admin installs it from the Catalog.
    let (status, placed) = lab
        .install(json!({ "id": "plugin.tiny", "source": "community", "accept_risk": true }))
        .await;
    assert_eq!(status, 202, "{placed}");
    assert_eq!(placed["placed_on"], key.runtime_id);
    assert_eq!(placed["contained"], true);
    assert_eq!(placed["interpreter"], format!("{kind} {version}"));

    // The host converges: interpreter and package from homeCore, installed
    // with the image's own adapter, started contained.
    let states = Arc::new(ContainStates::default());
    let mut reconciler = Reconciler::new(host_root.clone(), adapter, client(), |_, _| {})
        .with_contain_states(states.clone());
    let pass = reconciler.pass().await.expect("a pass");
    assert_eq!(pass.failed, vec![], "nothing failed");
    assert_eq!(pass.started, vec!["plugin.tiny".to_string()]);

    let mine = host_root.join("plugins/plugin.tiny");
    let said = proof(&mine.join("proof.json")).await;
    assert_eq!(said["config_read"], true, "{said}");
    assert_eq!(
        said["wrote_outside"], false,
        "kept to its own folder: {said}"
    );
    assert_eq!(said["read_secret"], false, "kept to its own folder: {said}");
    assert_eq!(
        said["has_runtime_key"], false,
        "a short environment: {said}"
    );
    assert_eq!(
        said["data"],
        json!(mine.join("data").display().to_string()),
        "{said}"
    );
    assert!(!host_root.join(format!("escaped-{kind}")).exists());
    if kind == "node" {
        assert_eq!(said["dep"], "vendored", "{said}");
    }

    // The host tells homeCore what is in force, and homeCore shows that.
    assert!(client().containment(&states.all()).await);
    lab.registered("plugin.tiny").await;
    let plugins = lab.plugins().await;
    let one = listed(&plugins, "plugin.tiny");
    assert_eq!(one["contained"], true);
    assert_eq!(one["containment"]["files"], true, "{one}");
    assert_eq!(one["source"], "community");
    assert_eq!(one["runtime"]["id"], key.runtime_id);
    assert_eq!(one["runtime"]["kind"], kind);

    // The admin's switch reaches the host: it restarts without containment,
    // and homeCore then says nothing is in force.
    let (status, off) = lab
        .patch("plugin.tiny", json!({ "contained": false }))
        .await;
    assert_eq!(status, 200, "{off}");
    assert_eq!(
        off["containment"],
        Value::Null,
        "not said until the host says: {off}"
    );
    std::fs::remove_file(mine.join("proof.json")).unwrap();
    let pass = reconciler.pass().await.expect("a pass");
    assert_eq!(pass.restarted, vec!["plugin.tiny".to_string()]);
    let said = proof(&mine.join("proof.json")).await;
    assert_eq!(said["wrote_outside"], true, "no longer contained: {said}");
    assert_eq!(said["read_secret"], true, "{said}");
    assert!(client().containment(&states.all()).await);
    let plugins = lab.plugins().await;
    let one = listed(&plugins, "plugin.tiny");
    assert_eq!(one["contained"], false);
    assert_eq!(one["containment"], Value::Null);

    reconciler.stop_all().await;
}

/// An interpreter archive for the test: a link to the one on this machine.
fn linked(at: &str, real: &Path) -> Vec<u8> {
    tar_zst(&[Packed::Link(at, real.to_str().expect("a plain path"))])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_plugin_from_a_source_is_installed_and_runs_contained() {
    const TEST: &str = "a_node_plugin_from_a_source_is_installed_and_runs_contained";
    if let Some(why) = cannot_contain() {
        return skip(
            TEST,
            &format!("this machine has no way to run it contained: {why}"),
        );
    }
    let Some(node) = program("node") else {
        return skip(TEST, "there is no node on PATH");
    };
    if !reachable(&node) {
        return skip(
            TEST,
            &format!(
                "node is at {}, where a contained plugin may not run a program",
                node.display()
            ),
        );
    }
    let Some(version) = output(&node, &["--version"]) else {
        return skip(TEST, "node --version did not run");
    };
    let version = version.trim_start_matches('v').to_string();
    let series = format!("node{}", version.split('.').next().unwrap_or_default());
    a_source_plugin_runs_contained(
        "node",
        (linked("node/bin/node", &node), version, series),
        node_package,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_python_plugin_from_a_source_is_installed_and_runs_contained() {
    const TEST: &str = "a_python_plugin_from_a_source_is_installed_and_runs_contained";
    if let Some(why) = cannot_contain() {
        return skip(
            TEST,
            &format!("this machine has no way to run it contained: {why}"),
        );
    }
    let (Some(python), Some(_uv)) = (program("python3"), program("uv")) else {
        return skip(TEST, "there is no python3, or no uv, on PATH");
    };
    // Where the interpreter itself is, past any wrapper.
    let Some(real) = output(&python, &["-c", "import sys; print(sys.executable)"])
        .and_then(|p| std::fs::canonicalize(p).ok())
    else {
        return skip(TEST, "python3 did not say where it is");
    };
    if !reachable(&real) {
        return skip(
            TEST,
            &format!(
                "python3 is at {}, where a contained plugin may not run a program",
                real.display()
            ),
        );
    }
    let Some(version) = output(
        &python,
        &["-c", "import sys; print('%d.%d.%d' % sys.version_info[:3])"],
    ) else {
        return skip(TEST, "python3 did not say its version");
    };
    let mut parts = version.split('.');
    let series = format!(
        "cp{}{}",
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default()
    );
    a_source_plugin_runs_contained(
        "python",
        (linked("python/bin/python3", &python), version, series),
        python_package,
    )
    .await;
}
