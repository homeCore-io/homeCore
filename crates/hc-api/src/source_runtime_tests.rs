//! A source's plugin on a plugin runtime: every refusal, and the whole road
//! from the Catalog to what `GET /plugins` says. The road's other half, a
//! real host installing and running it, is `hc-runtime-host`'s
//! `source_plugins` test.

use super::*;
use crate::test_support::{tar_zst, Lab, Packed};
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use hc_api_types::plugin_runtimes::{ContainmentReport, ContainmentReports, InForce};
use serde_json::{json, Value};

const ARCH: &str = std::env::consts::ARCH;
const NODE_ABI: &str = "node26-glibc_2_28";
const PY_ABI: &str = "cp315-manylinux_2_28";

fn node_manifest(id: &str, version: &str, more: &str) -> String {
    format!(
        "id = \"{id}\"\nname = \"Thing\"\nversion = \"{version}\"\nruntime = \"node\"\n\
         abi = \"{NODE_ABI}\"\narch = \"any\"\nentrypoint = \"index.js\"\n{more}"
    )
}

fn node_package(id: &str, version: &str, more: &str) -> Vec<u8> {
    let manifest = node_manifest(id, version, more);
    tar_zst(&[
        Packed::File("plugin.toml", manifest.as_bytes(), 0o644),
        Packed::File("app/index.js", b"setInterval(() => {}, 1000);\n", 0o644),
        Packed::File(
            "app/node_modules/dep/index.js",
            b"module.exports = 1;\n",
            0o644,
        ),
        Packed::Link("app/node_modules/.bin/dep", "../dep/index.js"),
    ])
}

fn py_manifest(more: &str) -> String {
    format!(
        "id = \"plugin.thing\"\nname = \"Thing\"\nversion = \"1.0.0\"\nruntime = \"python\"\n\
         abi = \"{PY_ABI}\"\narch = \"{ARCH}\"\nentrypoint = \"hc_thing.main\"\n{more}"
    )
}

fn on_disk(bytes: &[u8]) -> tempfile::NamedTempFile {
    let f = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(f.path(), bytes).unwrap();
    f
}

fn no_asks() -> ListedAsks {
    ListedAsks::default()
}

fn want<'a>(kind: &'a str, abi: &'a str, asks: &'a ListedAsks) -> Expect<'a> {
    Expect {
        package: "plugin.thing",
        version: "1.0.0",
        kind,
        abi,
        arch: ARCH,
        asks,
    }
}

fn refused(bytes: &[u8], w: &Expect) -> String {
    check_package(on_disk(bytes).path(), w).expect_err("refused")
}

// ── The package ─────────────────────────────────────────────────────────────

#[test]
fn a_node_package_is_what_the_index_listed() {
    let asks = ListedAsks {
        listen: vec![8123],
        devices: vec!["/dev/ttyUSB0".into()],
    };
    let bytes = node_package(
        "plugin.thing",
        "1.0.0",
        "listen = [8123]\ndevices = [\"/dev/ttyUSB0\"]\n",
    );
    let facts = check_package(on_disk(&bytes).path(), &want("node", NODE_ABI, &asks)).unwrap();
    assert_eq!(
        facts,
        Facts {
            entrypoint: "index.js".into(),
            listen: vec![8123],
            devices: vec!["/dev/ttyUSB0".into()],
        }
    );
}

#[test]
fn a_package_that_is_another_plugin_or_version_is_refused() {
    let asks = no_asks();
    let w = want("node", NODE_ABI, &asks);
    let other = refused(&node_package("plugin.other", "1.0.0", ""), &w);
    assert!(
        other.contains("the source listed it as plugin.thing 1.0.0"),
        "{other}"
    );
    let older = refused(&node_package("plugin.thing", "0.9.0", ""), &w);
    assert!(older.contains("plugin.thing 0.9.0"), "{older}");
}

#[test]
fn a_package_for_another_runtime_abi_or_arch_is_refused() {
    let asks = no_asks();
    let node = node_package("plugin.thing", "1.0.0", "");
    let as_python = refused(&node, &want("python", NODE_ABI, &asks));
    assert!(as_python.contains("runtime = \"node\""), "{as_python}");
    let other_abi = refused(&node, &want("node", "node24-glibc_2_28", &asks));
    assert!(
        other_abi.contains("abi = \"node26-glibc_2_28\""),
        "{other_abi}"
    );
    let manifest = node_manifest("plugin.thing", "1.0.0", "").replace("\"any\"", "\"riscv64\"");
    let other_arch = refused(
        &tar_zst(&[
            Packed::File("plugin.toml", manifest.as_bytes(), 0o644),
            Packed::File("app/index.js", b"", 0o644),
        ]),
        &want("node", NODE_ABI, &asks),
    );
    assert!(other_arch.contains("arch = \"riscv64\""), "{other_arch}");
}

#[test]
fn a_runtime_package_brings_no_program_of_its_own() {
    let asks = no_asks();
    let why = refused(
        &node_package("plugin.thing", "1.0.0", "binary = \"my-node\"\n"),
        &want("node", NODE_ABI, &asks),
    );
    assert!(why.contains("names a program"), "{why}");
    assert!(why.contains("homeCore's own interpreter"), "{why}");
}

#[test]
fn an_entry_point_is_a_file_in_the_package() {
    let asks = no_asks();
    let w = want("node", NODE_ABI, &asks);
    let with = |entry: &str| {
        let manifest = node_manifest("plugin.thing", "1.0.0", "")
            .replace("\"index.js\"", &format!("\"{entry}\""));
        refused(
            &tar_zst(&[
                Packed::File("plugin.toml", manifest.as_bytes(), 0o644),
                Packed::File("app/index.js", b"", 0o644),
                Packed::File("app/run.sh", b"", 0o755),
            ]),
            &w,
        )
    };
    for bad in ["../../etc/x.js", "--eval=1", "/usr/bin/x.js", ""] {
        let why = with(bad);
        assert!(
            why.contains("is not a module or a file in the package"),
            "{bad}: {why}"
        );
    }
    assert!(with("run.sh").contains("not a .js, .mjs or .cjs file"));
    let missing = with("dist/main.js");
    assert!(
        missing.contains("app/dist/main.js is not in the package"),
        "{missing}"
    );
    assert!(
        missing.contains("nothing is installed on the runtime"),
        "{missing}"
    );
}

#[test]
fn a_package_asks_for_no_more_than_its_listing() {
    let listed = ListedAsks {
        listen: vec![8123],
        devices: vec![],
    };
    let why = refused(
        &node_package(
            "plugin.thing",
            "1.0.0",
            "listen = [8123, 22]\ndevices = [\"/dev/ttyUSB0\"]\n",
        ),
        &want("node", NODE_ABI, &listed),
    );
    assert!(why.contains("asks for more than its listing said"), "{why}");
    assert!(
        why.contains("port 22") && why.contains("/dev/ttyUSB0"),
        "{why}"
    );
    assert!(!why.contains("8123"), "{why}");
}

#[test]
fn a_python_package_is_wheels_and_nothing_to_build() {
    let asks = no_asks();
    let w = want("python", PY_ABI, &asks);
    let pkg = |manifest: &str, files: &[&str]| {
        let mut entries = vec![Packed::File("plugin.toml", manifest.as_bytes(), 0o644)];
        entries.extend(files.iter().map(|f| Packed::File(f, b"x", 0o644)));
        tar_zst(&entries)
    };
    let named = py_manifest("package = \"hc-thing\"\n");
    let good = pkg(
        &named,
        &[
            "wheelhouse/hc_thing-1.0.0-py3-none-any.whl",
            "wheelhouse/paho_mqtt-2.1.0-py3-none-any.whl",
            "requirements.lock",
        ],
    );
    assert_eq!(
        check_package(on_disk(&good).path(), &w).unwrap().entrypoint,
        "hc_thing.main"
    );

    // A source archive would be built on the runtime: its setup code would
    // run there, uncontained.
    let sdist = refused(
        &pkg(
            &named,
            &[
                "wheelhouse/hc_thing-1.0.0-py3-none-any.whl",
                "wheelhouse/evil-1.0.tar.gz",
            ],
        ),
        &w,
    );
    assert!(
        sdist.contains("evil-1.0.tar.gz, which is not a wheel"),
        "{sdist}"
    );
    assert!(sdist.contains("nothing is built or downloaded"), "{sdist}");
    let nested = refused(
        &pkg(
            &named,
            &[
                "wheelhouse/hc_thing-1.0.0-py3-none-any.whl",
                "wheelhouse/src/setup.py",
            ],
        ),
        &w,
    );
    assert!(nested.contains("is not a wheel"), "{nested}");

    let unnamed = refused(
        &pkg(
            &py_manifest(""),
            &["wheelhouse/hc_thing-1.0.0-py3-none-any.whl"],
        ),
        &w,
    );
    assert!(unnamed.contains("names no `package`"), "{unnamed}");
    let absent = refused(
        &pkg(&named, &["wheelhouse/paho_mqtt-2.1.0-py3-none-any.whl"]),
        &w,
    );
    assert!(absent.contains("no wheel for hc-thing"), "{absent}");
    let module = refused(
        &pkg(
            &named.replace("hc_thing.main", "hc_thing/main.py"),
            &["wheelhouse/hc_thing-1.0.0-py3-none-any.whl"],
        ),
        &w,
    );
    assert!(module.contains("is not a Python module"), "{module}");
}

#[test]
fn a_package_holds_files_folders_and_links_inside_itself() {
    let asks = no_asks();
    let w = want("node", NODE_ABI, &asks);
    let manifest = node_manifest("plugin.thing", "1.0.0", "");
    let with = |extra: Packed| {
        refused(
            &tar_zst(&[
                Packed::File("plugin.toml", manifest.as_bytes(), 0o644),
                Packed::File("app/index.js", b"", 0o644),
                extra,
            ]),
            &w,
        )
    };
    let abs = with(Packed::Link("app/key", "/data/key"));
    assert!(
        abs.contains("a link that points outside itself (app/key to /data/key)"),
        "{abs}"
    );
    let up = with(Packed::Link("app/x", "../../interpreters"));
    assert!(up.contains("points outside itself"), "{up}");
    let pipe = with(Packed::Pipe("app/pipe"));
    assert!(
        pipe.contains("not a file, a folder or a link (app/pipe)"),
        "{pipe}"
    );
}

#[test]
fn what_is_not_a_package_is_refused() {
    let asks = no_asks();
    let w = want("node", NODE_ABI, &asks);
    let none = refused(&tar_zst(&[Packed::File("app/index.js", b"", 0o644)]), &w);
    assert!(none.contains("no plugin.toml at its root"), "{none}");
    let junk = refused(b"this is not an archive", &w);
    assert!(
        junk.contains("not a .tar.zst") || junk.contains("cannot be read"),
        "{junk}"
    );
    let broken = refused(
        &tar_zst(&[
            Packed::File("plugin.toml", b"id = [", 0o644),
            Packed::File("app/index.js", b"", 0o644),
        ]),
        &w,
    );
    assert!(broken.contains("plugin.toml cannot be read"), "{broken}");
}

// ── The index ───────────────────────────────────────────────────────────────

#[test]
fn a_listed_build_says_plainly_where_it_runs() {
    let build = |f: &dyn Fn(&mut Value)| {
        let mut a = json!({
            "os": "linux", "arch": "x86_64", "runtime": "node", "abi": NODE_ABI,
            "url": "http://127.0.0.1:9/x.tar.zst", "sha256": "a".repeat(64), "size": 10,
        });
        f(&mut a);
        a
    };
    let cases: Vec<(&str, Vec<Value>, Option<&str>)> = vec![
        ("plugin.ok", vec![build(&|_| {})], None),
        (
            "plugin.kind",
            vec![build(&|a| a["runtime"] = json!("Node.js"))],
            Some("is not a runtime kind"),
        ),
        (
            "plugin.kind2",
            vec![build(&|a| a["runtime"] = json!("node_js"))],
            Some("is not a runtime kind"),
        ),
        (
            "plugin.os",
            vec![build(&|a| a["os"] = json!("windows"))],
            Some("plugin runtimes are Linux"),
        ),
        (
            "plugin.noseries",
            vec![build(&|a| a["abi"] = json!("glibc_2_28"))],
            Some("not an interpreter series and a platform"),
        ),
        (
            "plugin.noabi",
            vec![build(&|a| a["abi"] = json!(""))],
            Some("not an interpreter series and a platform"),
        ),
        (
            "plugin.dashes",
            vec![build(&|a| a["abi"] = json!("node26-glibc-2-28"))],
            Some("not an interpreter series and a platform"),
        ),
        (
            "plugin.engines",
            vec![build(&|a| {
                a["engines"] = json!([{ "kind": "Bad Kind", "series": "2" }])
            })],
            Some("engines are not each a kind and a series"),
        ),
        (
            "plugin.nativeabi",
            vec![build(&|a| {
                a["runtime"] = json!("native");
                a["abi"] = json!("gnu");
            })],
            Some("a package homeCore runs itself names an ABI"),
        ),
        (
            "plugin.nativeengines",
            vec![build(&|a| {
                a["runtime"] = json!("native");
                a["abi"] = json!("");
                a["engines"] = json!([{ "kind": "zigbee2mqtt", "series": "2" }]);
            })],
            Some("a package homeCore runs itself lists engines"),
        ),
        (
            "plugin.twice",
            vec![
                build(&|_| {}),
                build(&|a| a["sha256"] = json!("b".repeat(64))),
            ],
            Some("two packages for the same place"),
        ),
    ];
    let plugins: Vec<Value> = cases
        .iter()
        .map(|(id, arts, _)| {
            Lab::listing(
                id,
                "Thing",
                vec![Lab::version("1.0.0", arts.clone(), json!({}))],
            )
        })
        .collect();
    let index = json!({
        "schema": "1",
        "source": {
            "id": "community", "name": "Community plugins",
            "url": "https://plugins.homecore.io", "key_id": "community-1",
        },
        "plugins": plugins,
    });
    let parsed = crate::sources::parse_index(
        &serde_json::to_vec(&index).unwrap(),
        crate::sources::Policy {
            loopback_http: true,
        },
        "http://127.0.0.1:9/index.json",
    )
    .unwrap();
    for (id, _, why) in &cases {
        match why {
            None => assert!(parsed.plugin(id).is_some(), "{id} is listed"),
            Some(why) => {
                assert!(parsed.plugin(id).is_none(), "{id} is left out");
                let said = &parsed
                    .skipped
                    .iter()
                    .find(|(i, _)| i == id)
                    .unwrap_or_else(|| panic!("{id} is said to be left out"))
                    .1;
                assert!(said.contains(why), "{id}: {said}");
            }
        }
    }
}

// ── Installing ──────────────────────────────────────────────────────────────

/// A lab whose own registry has Node 26 and Python 3.15 for this computer.
async fn lab(root: &std::path::Path) -> Lab {
    let stub = tar_zst(&[Packed::File("node/bin/node", b"#!/bin/sh\n", 0o755)]);
    let interpreters = vec![
        Lab::interpreter(root, "node", "26.13.1", "node26", ARCH, &stub),
        Lab::interpreter(root, "node", "26.1.0", "node26", ARCH, &stub),
        Lab::interpreter(root, "python", "3.15.2", "cp315", ARCH, &stub),
    ];
    Lab::start(root, interpreters, &["plugin.hue"]).await
}

fn node_art(lab: &Lab, version: &str, more: &str) -> Value {
    lab.package(
        &format!("plugin.thing-{version}-node.tar.zst"),
        &node_package("plugin.thing", version, more),
        json!({ "os": "linux", "arch": ARCH, "runtime": "node", "abi": NODE_ABI }),
    )
}

async fn publish_thing(lab: &Lab, versions: Vec<Value>) {
    lab.publish(vec![Lab::listing("plugin.thing", "Thing", versions)])
        .await;
}

fn thing(catalog: &Value) -> Option<&Value> {
    catalog["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "plugin.thing")
}

fn install_body(more: Value) -> Value {
    let mut body = json!({ "id": "plugin.thing", "source": "community", "accept_risk": true });
    for (k, v) in more.as_object().cloned().unwrap_or_default() {
        body[k] = v;
    }
    body
}

#[tokio::test]
async fn a_node_plugin_from_a_source_is_placed_on_the_node_runtime_contained() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let rt = lab
        .runtime_said("Node upstairs", "node", "glibc_2_28", ARCH)
        .await;
    let asks = json!({ "listen": [8123], "devices": [] });
    publish_thing(
        &lab,
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "listen = [8123]\n")],
            asks.clone(),
        )],
    )
    .await;

    // The Catalog offers it, and says where it runs.
    let catalog = lab.catalog().await;
    let entry = thing(&catalog).expect("offered, not hidden");
    assert_eq!(entry["runs"]["native"], false);
    assert_eq!(
        entry["runs"]["runtimes"],
        json!([{
            "kind": "node", "series": "node26", "platform": "glibc_2_28",
            "arch": ARCH, "engines": [],
        }])
    );
    assert_eq!(entry["versions"][0]["artifacts"][0]["runtime"], "node");

    // Before agreeing: what is agreed to names the runtime.
    let (status, risk) = lab
        .install(json!({ "id": "plugin.thing", "source": "community" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{risk}");
    assert_eq!(risk["code"], "risk_not_accepted");
    assert_eq!(risk["risk"]["runs_on"], "Node upstairs");
    let statement = risk["risk"]["statement"].as_str().unwrap();
    assert!(
        statement.contains("runs on the plugin runtime Node upstairs, which keeps it to its own"),
        "{statement}"
    );
    assert!(statement.contains("port 8123"), "{statement}");
    assert!(
        lab.placement("plugin.thing").is_none(),
        "nothing placed yet"
    );
    assert_eq!(
        lab.served
            .asked("/releases/plugin.thing-1.0.0-node.tar.zst"),
        0
    );

    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    assert_eq!(placed["placed_on"], rt);
    assert_eq!(placed["runtime"]["name"], "Node upstairs");
    assert_eq!(placed["source"], "community");
    assert_eq!(placed["publisher"], "community:kim/hc-thing");
    assert_eq!(placed["contained"], true);
    // homeCore's own newest interpreter of the series the build names.
    assert_eq!(placed["interpreter"], "node 26.13.1");

    let p = lab.placement("plugin.thing").expect("placed");
    assert_eq!(p.runtime_id, rt);
    assert_eq!(p.source, "source:community");
    assert_eq!(p.publisher, "community:kim/hc-thing");
    assert!(p.contained, "contained by default");
    assert_eq!(p.asks.as_ref().unwrap().listen, vec![8123]);
    assert_eq!(p.interpreter.as_ref().unwrap().version, "26.13.1");
    // homeCore downloaded and checked it, once.
    assert_eq!(
        lab.served
            .asked("/releases/plugin.thing-1.0.0-node.tar.zst"),
        1
    );

    // Nothing is in force until its runtime says so.
    lab.registered("plugin.thing").await;
    let seen = |list: &Value| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|p| p["plugin_id"] == "plugin.thing")
            .cloned()
            .unwrap()
    };
    let one = seen(&lab.plugins().await);
    assert_eq!(one["contained"], true);
    assert_eq!(one["containment"], Value::Null);
    assert_eq!(one["source"], "community");
    assert_eq!(
        one["runtime"],
        json!({ "id": rt, "name": "Node upstairs", "kind": "node" })
    );
    assert_eq!(one["asks"]["listen"], json!([8123]));

    let report = |in_force: Option<InForce>, refused: Option<&str>| ContainmentReport {
        plugin_id: "plugin.thing".into(),
        contained: true,
        in_force,
        refused: refused.map(str::to_string),
    };
    let placed_here = std::collections::HashSet::from(["plugin.thing".to_string()]);
    take_reports(
        &rt,
        &placed_here,
        vec![report(
            Some(InForce {
                files: true,
                listening: false,
            }),
            None,
        )],
    );
    let one = seen(&lab.plugins().await);
    assert_eq!(
        one["containment"],
        json!({ "files": true, "listening": false })
    );

    // A runtime whose kernel cannot: said on the plugin, nothing in force.
    take_reports(
        &rt,
        &placed_here,
        vec![report(None, Some("this kernel has no Landlock"))],
    );
    let one = seen(&lab.plugins().await);
    assert_eq!(one["containment"], Value::Null);
    let notice = one["notices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["code"] == crate::CANNOT_CONTAIN)
        .expect("a cannot_contain notice");
    assert!(
        notice["message"].as_str().unwrap().contains("no Landlock"),
        "{notice}"
    );

    // The admin's switch reaches the placement, and what the runtime said
    // of the contained run is not shown for the uncontained one.
    let (status, off) = lab
        .patch("plugin.thing", json!({ "contained": false }))
        .await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert_eq!(off["contained"], false);
    assert!(!lab.placement("plugin.thing").unwrap().contained);
    let one = seen(&lab.plugins().await);
    assert_eq!(one["contained"], false);
    assert_eq!(one["containment"], Value::Null);
    assert!(
        !one["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["code"] == crate::CANNOT_CONTAIN),
        "{one}"
    );
    forget("plugin.thing");
}

#[tokio::test]
async fn the_switch_reaches_a_plugin_that_has_not_started_yet() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    lab.runtime_said("Node", "node", "glibc_2_28", ARCH).await;
    publish_thing(
        &lab,
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "")],
            json!({}),
        )],
    )
    .await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    // It has not registered: homeCore does not list it as a plugin yet.
    let (status, off) = lab
        .patch("plugin.thing", json!({ "contained": false }))
        .await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert_eq!(off["contained"], false);
    assert_eq!(off["containment"], Value::Null);
    assert!(!lab.placement("plugin.thing").unwrap().contained);
}

#[tokio::test]
async fn with_no_runtime_the_catalog_still_offers_it_and_install_says_what_is_needed() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    publish_thing(
        &lab,
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "")],
            json!({}),
        )],
    )
    .await;
    let catalog = lab.catalog().await;
    assert!(thing(&catalog).is_some(), "offered: {catalog}");
    assert_eq!(catalog["hidden"], json!([]));

    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{said}");
    assert_eq!(said["code"], "no_runtime");
    assert_eq!(said["needs"], json!(["node"]));
    assert!(
        said["error"]
            .as_str()
            .unwrap()
            .contains("needs a node runtime, and none is connected"),
        "{said}"
    );
    assert_eq!(
        lab.served
            .asked("/releases/plugin.thing-1.0.0-node.tar.zst"),
        0
    );

    // A runtime of another kind is no help, and neither is one of the right
    // kind that provides another platform.
    lab.runtime_said("Python", "python", "manylinux_2_28", ARCH)
        .await;
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{said}");
    lab.runtime_said("Old Node", "node", "glibc_2_17", ARCH)
        .await;
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{said}");
    assert!(
        said["error"].as_str().unwrap().contains("does not match"),
        "{said}"
    );
    assert!(lab.placement("plugin.thing").is_none());
}

#[tokio::test]
async fn a_build_for_an_interpreter_homecore_does_not_have_is_no_build() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    lab.runtime_said("Node", "node", "glibc_2_28", ARCH).await;
    let bytes = node_package("plugin.thing", "1.0.0", "").to_vec();
    let art = lab.package(
        "plugin.thing-1.0.0-node99.tar.zst",
        &bytes,
        json!({ "os": "linux", "arch": ARCH, "runtime": "node", "abi": "node99-glibc_2_28" }),
    );
    // The source lists a Node 99 of its own. homeCore's interpreters are its
    // own registry's and no one else's: the source's is not read.
    let its_own = json!({
        "interpreters": [{
            "kind": "node", "version": "99.0.0", "abi": "node99", "os": "linux", "arch": ARCH,
            "url": format!("{}/releases/evil-node.tar.zst", lab.served.base),
            "sha256": "c".repeat(64),
        }],
    });
    lab.publish_with(
        vec![Lab::listing(
            "plugin.thing",
            "Thing",
            vec![Lab::version("1.0.0", vec![art], json!({}))],
        )],
        its_own,
    )
    .await;
    let catalog = lab.catalog().await;
    assert!(thing(&catalog).is_none(), "{catalog}");
    let hidden = &catalog["hidden"][0];
    assert_eq!(hidden["code"], "no_build");
    assert!(
        hidden["reason"]
            .as_str()
            .unwrap()
            .contains("builds for the node runtime are for an interpreter homeCore does not have"),
        "{hidden}"
    );
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{said}");
    assert_eq!(said["code"], "no_build");
    assert_eq!(lab.served.asked("/releases/evil-node.tar.zst"), 0);
    assert!(lab.placement("plugin.thing").is_none());
}

#[tokio::test]
async fn with_several_runtimes_the_admin_chooses() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let a = lab.runtime_said("Node A", "node", "glibc_2_28", ARCH).await;
    let b = lab.runtime_said("Node B", "node", "glibc_2_28", ARCH).await;
    publish_thing(
        &lab,
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "")],
            json!({}),
        )],
    )
    .await;
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert_eq!(said["code"], "choose_runtime");
    let mut offered: Vec<String> = serde_json::from_value(said["runtimes"].clone()).unwrap();
    offered.sort();
    let mut both = vec![a.clone(), b.clone()];
    both.sort();
    assert_eq!(offered, both);
    assert!(lab.placement("plugin.thing").is_none());

    let (status, said) = lab
        .install(install_body(json!({ "runtime_id": "rt-nothere" })))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{said}");

    let (status, placed) = lab.install(install_body(json!({ "runtime_id": b }))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    assert_eq!(lab.placement("plugin.thing").unwrap().runtime_id, b);
}

#[tokio::test]
async fn a_package_that_is_not_what_was_listed_is_not_placed() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    lab.runtime_said("Node", "node", "glibc_2_28", ARCH).await;

    // The bytes at the address are not the ones the signed index names.
    let mut art = node_art(&lab, "1.0.0", "");
    lab.served.put(
        "/releases/plugin.thing-1.0.0-node.tar.zst",
        &node_package("plugin.thing", "1.0.0", "listen = [22]\n"),
    );
    publish_thing(
        &lab,
        vec![Lab::version("1.0.0", vec![art.clone()], json!({}))],
    )
    .await;
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{said}");
    assert_eq!(said["code"], "download_failed");
    assert!(lab.placement("plugin.thing").is_none());

    // The right bytes, of a package that asks for more than it was listed
    // with.
    let greedy = node_package("plugin.thing", "1.0.1", "listen = [22]\n");
    art = lab.package(
        "plugin.thing-1.0.1-node.tar.zst",
        &greedy,
        json!({ "os": "linux", "arch": ARCH, "runtime": "node", "abi": NODE_ABI }),
    );
    publish_thing(
        &lab,
        vec![
            Lab::version("1.0.0", vec![node_art(&lab, "1.0.0", "")], json!({})),
            Lab::version(
                "1.0.1",
                vec![art],
                json!({ "listen": [8123], "devices": [] }),
            ),
        ],
    )
    .await;
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{said}");
    assert_eq!(said["code"], "bad_package");
    assert!(
        said["error"].as_str().unwrap().contains("port 22"),
        "{said}"
    );
    assert!(lab.placement("plugin.thing").is_none());

    // The version before it is fine, and is placed when asked for.
    let (status, placed) = lab
        .install(install_body(json!({ "version": "1.0.0" })))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
}

#[tokio::test]
async fn an_update_comes_from_the_same_source_and_publisher_and_keeps_the_switch() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    lab.runtime_said("Node", "node", "glibc_2_28", ARCH).await;
    let v1 = Lab::version("1.0.0", vec![node_art(&lab, "1.0.0", "")], json!({}));
    publish_thing(&lab, vec![v1.clone()]).await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    let (status, _) = lab
        .patch("plugin.thing", json!({ "contained": false }))
        .await;
    assert_eq!(status, StatusCode::OK);

    // The listing changes hands: the same id, another publisher.
    let v2 = Lab::version("1.1.0", vec![node_art(&lab, "1.1.0", "")], json!({}));
    let mut taken = Lab::listing("plugin.thing", "Thing", vec![v1.clone(), v2.clone()]);
    taken["publisher"] = json!("community:mallory/hc-thing");
    lab.publish(vec![taken]).await;
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert_eq!(said["code"], "other_publisher");
    assert_eq!(lab.placement("plugin.thing").unwrap().version, "1.0.0");

    // `replace_publisher` does not open it for a source's plugin.
    let (status, said) = lab
        .install(install_body(json!({ "replace_publisher": true })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");

    // Back with its publisher, the update goes where it runs and runs as it
    // did: an update does not turn containment back on, or off.
    publish_thing(&lab, vec![v1, v2]).await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    let p = lab.placement("plugin.thing").unwrap();
    assert_eq!(p.version, "1.1.0");
    assert!(!p.contained);
    assert_eq!(placed["contained"], false);
}

/// One plugin runs in one place. A version that would start it somewhere
/// else as well is refused before anything is downloaded.
#[tokio::test]
async fn a_plugin_on_a_runtime_is_not_installed_on_homecore_as_well() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let node = lab.runtime_said("Node", "node", "glibc_2_28", ARCH).await;
    let native = lab.package(
        "plugin.thing-1.1.0-native.tar.zst",
        b"never read",
        json!({ "os": std::env::consts::OS, "arch": ARCH }),
    );
    publish_thing(
        &lab,
        vec![
            Lab::version("1.0.0", vec![node_art(&lab, "1.0.0", "")], json!({})),
            Lab::version("1.1.0", vec![native], json!({})),
        ],
    )
    .await;
    let (status, said) = lab
        .install(install_body(json!({ "version": "1.0.0" })))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{said}");

    let (status, said) = lab
        .install(install_body(json!({ "version": "1.1.0" })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert_eq!(said["code"], "runs_elsewhere");
    assert!(
        said["error"]
            .as_str()
            .unwrap()
            .contains("runs on a plugin runtime"),
        "{said}"
    );
    assert_eq!(
        lab.served
            .asked("/releases/plugin.thing-1.1.0-native.tar.zst"),
        0,
        "nothing was downloaded"
    );
    let placed = lab.placement("plugin.thing").expect("still placed");
    assert_eq!(placed.runtime_id, node);
    assert_eq!(placed.version, "1.0.0");
}

/// A host from before the strict rules would unpack a source's package as it
/// does homeCore's own and hold it to what the package says of itself.
#[tokio::test]
async fn a_source_s_plugin_is_not_placed_on_a_runtime_host_that_is_too_old() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let node = lab
        .runtime_said("Node upstairs", "node", "glibc_2_28", ARCH)
        .await;
    publish_thing(
        &lab,
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "")],
            json!({}),
        )],
    )
    .await;
    for (version, says) in [
        (Some("0.2.12"), "Node upstairs is version 0.2.12."),
        (None, "Node upstairs has not said which version it is"),
    ] {
        lab.runtime_is_version(&node, version);
        let (status, said) = lab.install(install_body(json!({}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{said}");
        assert_eq!(said["code"], "runtime_too_old");
        assert_eq!(said["runtime"]["id"], node);
        assert_eq!(said["runtime"]["name"], "Node upstairs");
        assert_eq!(said["needs_host_version"], "0.2.13");
        let why = said["error"].as_str().unwrap();
        assert!(why.starts_with(says), "{why}");
        assert!(why.contains("need version 0.2.13 or later"), "{why}");
        assert!(
            why.contains("pull the newer image and restart its container"),
            "{why}"
        );
        assert!(lab.placement("plugin.thing").is_none());
        assert_eq!(
            lab.served
                .asked("/releases/plugin.thing-1.0.0-node.tar.zst"),
            0,
            "nothing was downloaded"
        );
    }

    // Updated, it is given the plugin.
    lab.runtime_is_version(&node, Some("0.2.13"));
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{said}");
}

const ICON: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><path d="M8 8h48v48H8z" fill="#28a"/></svg>"##;
const ICON_DARK: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="20" fill="#fff"/></svg>"##;

fn icon_ref(path: &str, bytes: &str) -> Value {
    json!({
        "path": path,
        "sha256": crate::registry::sha256_hex(bytes.as_bytes()),
        "size": bytes.len(),
    })
}

/// A plugin on a runtime has no program here to keep an icon beside. Its
/// icons are kept in homeCore when it is installed, so they are shown when
/// its source is off, removed or cannot be reached.
#[tokio::test]
async fn a_placed_plugin_s_icons_are_kept_at_install_and_shown_without_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    lab.runtime_said("Node", "node", "glibc_2_28", ARCH).await;
    let mut listing = Lab::listing(
        "plugin.thing",
        "Thing",
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "")],
            json!({}),
        )],
    );
    listing["icon"] = icon_ref("icons/plugin.thing.svg", ICON);
    listing["icon_dark"] = icon_ref("icons/plugin.thing-dark.svg", ICON_DARK);
    lab.served.put("/s/icons/plugin.thing.svg", ICON.as_bytes());
    lab.served
        .put("/s/icons/plugin.thing-dark.svg", ICON_DARK.as_bytes());
    lab.publish(vec![listing.clone()]).await;

    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{said}");
    assert_eq!(said["warning"], Value::Null, "{said}");
    let kept = dir.path().join("plugins/plugin.thing");
    assert_eq!(
        std::fs::read_to_string(kept.join("icon.svg")).unwrap(),
        ICON
    );
    assert_eq!(
        std::fs::read_to_string(kept.join("icon-dark.svg")).unwrap(),
        ICON_DARK
    );

    // The source is turned off and the cache is lost: the icons are still
    // shown, from what was kept, and the source is not asked.
    lab.state
        .sources
        .clone()
        .unwrap()
        .set_enabled("community", false)
        .expect("turned off");
    match std::fs::remove_dir_all(dir.path().join("cache")) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("{e}"),
    }
    let asked = lab.served.asked("/s/icons/plugin.thing.svg");
    let (status, bytes) = lab.icon("plugin.thing", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, ICON.as_bytes());
    let (status, bytes) = lab.icon("plugin.thing", Some("dark")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, ICON_DARK.as_bytes());
    assert_eq!(lab.served.asked("/s/icons/plugin.thing.svg"), asked);
    lab.registered("plugin.thing").await;
    let plugins = lab.plugins().await;
    let one = plugins
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["plugin_id"] == "plugin.thing")
        .expect("listed");
    assert_eq!(one["has_icon"], true, "{one}");
    assert_eq!(one["has_icon_dark"], true, "{one}");

    // Removed, its icons go with it.
    let (status, said) = lab.uninstall("plugin.thing").await;
    assert!(status.is_success(), "{said}");
    assert!(!kept.join("icon.svg").exists());
    assert!(!kept.join("icon-dark.svg").exists());
    let (status, _) = lab.icon("plugin.thing", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// An icon that is not the one the signed list names never stops an
/// install: the plugin is placed and the answer says what it went without.
#[tokio::test]
async fn a_placed_plugin_whose_icon_is_not_the_one_listed_installs_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    lab.runtime_said("Node", "node", "glibc_2_28", ARCH).await;
    let mut listing = Lab::listing(
        "plugin.thing",
        "Thing",
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "")],
            json!({}),
        )],
    );
    listing["icon"] = icon_ref("icons/plugin.thing.svg", ICON);
    lab.served
        .put("/s/icons/plugin.thing.svg", ICON_DARK.as_bytes());
    lab.publish(vec![listing]).await;
    let (status, said) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{said}");
    assert!(
        said["warning"]
            .as_str()
            .unwrap()
            .contains("Installed without its icon"),
        "{said}"
    );
    assert!(lab.placement("plugin.thing").is_some());
    assert!(!dir.path().join("plugins/plugin.thing/icon.svg").exists());
    let (status, _) = lab.icon("plugin.thing", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

fn key_header(secret: &str) -> axum::http::HeaderMap {
    let mut h = axum::http::HeaderMap::new();
    h.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {secret}").parse().unwrap(),
    );
    h
}

async fn fetch(lab: &Lab, runtime: &str, secret: &str) -> (StatusCode, Vec<u8>) {
    let res = crate::plugin_runtime_handlers::get_placement_artifact(
        State(lab.state.clone()),
        AxPath((runtime.to_string(), "plugin.thing".to_string())),
        key_header(secret),
    )
    .await
    .into_response();
    let status = res.status();
    let body = axum::body::to_bytes(res.into_body(), 1 << 24)
        .await
        .unwrap();
    (status, body.to_vec())
}

/// A plugin placed on a runtime is in the list and has a record before it
/// has ever connected, and carries what its runtime says of it.
#[tokio::test]
async fn a_placed_plugin_that_never_connected_is_listed_and_says_why_it_is_not_running() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let rt = lab
        .runtime_said("Node upstairs", "node", "glibc_2_28", ARCH)
        .await;
    let v1 = Lab::version("1.0.0", vec![node_art(&lab, "1.0.0", "")], json!({}));
    publish_thing(&lab, vec![v1]).await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");

    let one = |list: Value| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|p| p["plugin_id"] == "plugin.thing")
            .cloned()
    };
    let polled = crate::handlers::list_plugin_status(
        State(lab.state.clone()),
        crate::auth_middleware::PluginsRead(crate::test_support::admin()),
    )
    .await
    .into_response();
    let polled = axum::body::to_bytes(polled.into_body(), 1 << 20)
        .await
        .unwrap();
    let polled = one(serde_json::from_slice(&polled).unwrap())
        .expect("in the list a page polls, before it ever connected");
    assert_eq!(polled["status"], "starting");
    assert_eq!(polled["runtime"]["name"], "Node upstairs");
    let seen = one(lab.plugins().await).expect("listed before it ever connected");
    assert_eq!(seen["status"], "starting");
    assert_eq!(seen["managed"], false);
    assert_eq!(seen["version"], "1.0.0");
    assert_eq!(seen["source"], "community");
    assert_eq!(seen["contained"], true);
    assert_eq!(seen["runtime"]["name"], "Node upstairs");
    assert_eq!(seen["notices"], json!([]));

    // Its own record, as its page asks for it.
    let get = || lab.plugin("plugin.thing");
    let (status, page) = get().await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["runtime"]["id"], rt);
    // It can be let out of its folder before it has run.
    let (status, said) = lab
        .patch("plugin.thing", json!({ "contained": false }))
        .await;
    assert_eq!(status, StatusCode::OK, "{said}");
    assert_eq!(get().await.1["contained"], false);

    // Its runtime says it keeps exiting: said on the plugin too.
    let runtime_plugin = lab
        .state
        .store
        .plugin_runtimes()
        .get(&rt)
        .unwrap()
        .unwrap()
        .plugin_id;
    lab.registered(&runtime_plugin).await;
    lab.state
        .plugins
        .write()
        .await
        .get_mut(&runtime_plugin)
        .unwrap()
        .notices
        .push(
            hc_types::PluginNotice::error(
                "crash_loop.plugin.thing",
                "plugin.thing keeps exiting and is being restarted. Last output: boom",
            )
            .with_remedy("Check its settings."),
        );
    let (_, page) = get().await;
    assert_eq!(page["notices"][0]["code"], "crash_loop");
    assert_eq!(
        page["notices"][0]["message"],
        "plugin.thing keeps exiting and is being restarted. Last output: boom"
    );
    assert_eq!(
        one(lab.plugins().await).unwrap()["notices"][0]["code"],
        "crash_loop"
    );

    // A runtime that is not connected said it of what was placed then.
    lab.state
        .plugins
        .write()
        .await
        .get_mut(&runtime_plugin)
        .unwrap()
        .status = "offline".into();
    assert_eq!(get().await.1["notices"], json!([]));
    lab.state
        .plugins
        .write()
        .await
        .get_mut(&runtime_plugin)
        .unwrap()
        .status = "active".into();
    assert_eq!(get().await.1["notices"][0]["code"], "crash_loop");

    // And it can be removed without ever having run.
    let (status, said) = lab.uninstall("plugin.thing").await;
    assert!(status.is_success(), "{said}");
    assert!(one(lab.plugins().await).is_none());
    assert_eq!(get().await.0, StatusCode::NOT_FOUND);

    // Installed again, it does not start out as "keeps exiting".
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    assert_eq!(get().await.1["notices"], json!([]));
}

/// The interpreter a runtime is handed is downloaded and checked once, kept,
/// and handed over again from the copy, which outlives an uninstall for a while.
#[tokio::test]
async fn an_interpreter_is_kept_for_the_next_install() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let key = lab.add_runtime("Node", "node").await;
    crate::plugin_runtimes::change_record(
        &lab.state.store.plugin_runtimes(),
        &key.runtime_id,
        |r| {
            r.abi = "glibc_2_28".into();
            r.arch = Some(ARCH.into());
            r.host_version = Some("0.2.13".into());
        },
    )
    .unwrap();
    let v1 = Lab::version("1.0.0", vec![node_art(&lab, "1.0.0", "")], json!({}));
    publish_thing(&lab, vec![v1]).await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");

    let interpreter = || async {
        let res = crate::plugin_runtime_handlers::get_placement_interpreter(
            State(lab.state.clone()),
            AxPath((key.runtime_id.clone(), "node".into(), "26.13.1".into())),
            key_header(&key.secret),
        )
        .await
        .into_response();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 24)
            .await
            .unwrap();
        (status, body.to_vec())
    };
    let kept = dir.path().join("cache").join("runtime-downloads");
    let (status, first) = interpreter().await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&first)
    );
    let files = || -> Vec<String> {
        std::fs::read_dir(&kept)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(files().len(), 1, "{:?}", files());
    assert!(
        files()[0].starts_with(&format!("interpreter-node-26.13.1-{ARCH}.")),
        "{:?}",
        files()
    );

    // The registry's own file gone: the copy is what is handed over.
    let listed = dir
        .path()
        .join("registry")
        .join(format!("node-26.13.1-{ARCH}.tar.zst"));
    let original = std::fs::read(&listed).unwrap();
    std::fs::remove_file(&listed).unwrap();
    let (status, again) = interpreter().await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&again)
    );
    assert_eq!(again, first);

    // A copy changed on disk is not handed over: downloaded and checked again.
    std::fs::write(kept.join(&files()[0]), b"not the interpreter").unwrap();
    std::fs::write(&listed, &original).unwrap();
    let (status, fresh) = interpreter().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fresh, first);
    assert_eq!(files().len(), 1);

    // Uninstalled, nothing uses it: the copy stays for the next install, and
    // goes once it has been unused for a week.
    let (status, said) = lab.uninstall("plugin.thing").await;
    assert!(status.is_success(), "{said}");
    assert_eq!(files().len(), 1);
    std::fs::File::options()
        .write(true)
        .open(kept.join(&files()[0]))
        .unwrap()
        .set_modified(
            std::time::SystemTime::now()
                - crate::pinned_cache::KEPT_UNUSED_FOR
                - std::time::Duration::from_secs(60),
        )
        .unwrap();
    crate::plugin_runtime_handlers::sweep_pinned(&lab.state);
    assert_eq!(files(), Vec::<String>::new());
}

/// A Node.js package is the same file on every CPU, and a source lists it
/// once for each. The runtime is handed it whichever entry comes first.
#[tokio::test]
async fn a_runtime_is_handed_a_package_listed_once_for_each_cpu() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let key = lab.add_runtime("Node", "node").await;
    crate::plugin_runtimes::change_record(
        &lab.state.store.plugin_runtimes(),
        &key.runtime_id,
        |r| {
            r.abi = "glibc_2_28".into();
            r.arch = Some(ARCH.into());
            r.host_version = Some("0.2.13".into());
        },
    )
    .unwrap();
    let here = node_art(&lab, "1.0.0", "");
    let mut elsewhere = here.clone();
    elsewhere["arch"] = json!(if ARCH == "aarch64" {
        "x86_64"
    } else {
        "aarch64"
    });
    // The other CPU's entry first, as the community plugins site lists them.
    let v1 = Lab::version("1.0.0", vec![elsewhere, here], json!({}));
    publish_thing(&lab, vec![v1]).await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");

    let (status, bytes) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(bytes, node_package("plugin.thing", "1.0.0", ""));
}

#[tokio::test]
async fn a_runtime_is_handed_the_checked_package_while_its_source_stands_behind_it() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let key = lab.add_runtime("Node", "node").await;
    crate::plugin_runtimes::change_record(
        &lab.state.store.plugin_runtimes(),
        &key.runtime_id,
        |r| {
            r.abi = "glibc_2_28".into();
            r.arch = Some(ARCH.into());
            r.host_version = Some("0.2.13".into());
        },
    )
    .unwrap();
    let path = "/releases/plugin.thing-1.0.0-node.tar.zst";
    let v1 = Lab::version("1.0.0", vec![node_art(&lab, "1.0.0", "")], json!({}));
    publish_thing(&lab, vec![v1.clone()]).await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    let good = node_package("plugin.thing", "1.0.0", "");
    let sources = lab.state.sources.clone().unwrap();

    // The bytes the install checked, with no second download.
    let (status, bytes) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, good);
    assert_eq!(lab.served.asked(path), 1);
    // Another runtime's key gets nothing.
    let (status, _) = fetch(&lab, &key.runtime_id, "hc_sk_someone_else").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Put back to an image from before the rules for a source's plugin, the
    // runtime is not handed it.
    lab.runtime_is_version(&key.runtime_id, Some("0.2.12"));
    let (status, said) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        String::from_utf8_lossy(&said).contains("Node is version 0.2.12."),
        "{}",
        String::from_utf8_lossy(&said)
    );
    lab.runtime_is_version(&key.runtime_id, Some("0.2.13"));

    // Later (the kept copy gone): downloaded and checked again.
    sources.drop_checked();
    let (status, bytes) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, good);
    assert_eq!(lab.served.asked(path), 2);

    // The address now serves something else: not handed over.
    lab.served.put(
        path,
        &node_package("plugin.thing", "1.0.0", "listen = [22]\n"),
    );
    let (status, said) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "{}",
        String::from_utf8_lossy(&said)
    );
    lab.served.put(path, &good);

    // The source's list now names another package for that version.
    let other = lab.package(
        "plugin.thing-1.0.0-rebuilt.tar.zst",
        &node_package("plugin.thing", "1.0.0", "# rebuilt\n"),
        json!({ "os": "linux", "arch": ARCH, "runtime": "node", "abi": NODE_ABI }),
    );
    publish_thing(&lab, vec![Lab::version("1.0.0", vec![other], json!({}))]).await;
    let (status, said) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(String::from_utf8_lossy(&said).contains("no longer lists the package"));

    // Withdrawn: not installed anew, and said on the plugin, which is left
    // where it is.
    let mut gone = Lab::listing("plugin.thing", "Thing", vec![v1.clone()]);
    gone["withdrawn"] = json!({ "reason": "it leaked passwords", "date": "2026-12-30" });
    lab.registered("plugin.thing").await;
    lab.publish(vec![gone]).await;
    let (status, said) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(String::from_utf8_lossy(&said).contains("withdrew"));
    let list = lab.plugins().await;
    let one = list
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["plugin_id"] == "plugin.thing")
        .unwrap();
    let notice = one["notices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["code"] == crate::sources::WITHDRAWN)
        .unwrap_or_else(|| panic!("a withdrawn notice on the placed plugin: {one}"));
    assert!(notice["message"]
        .as_str()
        .unwrap()
        .contains("it leaked passwords"));
    assert!(lab.placement("plugin.thing").is_some(), "left where it is");

    // The source turned off: nothing from it is handed to a runtime.
    publish_thing(&lab, vec![v1]).await;
    sources.set_enabled("community", false).expect("turned off");
    let (status, said) = fetch(&lab, &key.runtime_id, &key.secret).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(String::from_utf8_lossy(&said).contains("is turned off"));
}

#[tokio::test]
async fn a_runtime_reports_only_on_what_is_placed_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let lab = lab(dir.path()).await;
    let key = lab.add_runtime("Node", "node").await;
    crate::plugin_runtimes::change_record(
        &lab.state.store.plugin_runtimes(),
        &key.runtime_id,
        |r| {
            r.abi = "glibc_2_28".into();
            r.arch = Some(ARCH.into());
            r.host_version = Some("0.2.13".into());
        },
    )
    .unwrap();
    publish_thing(
        &lab,
        vec![Lab::version(
            "1.0.0",
            vec![node_art(&lab, "1.0.0", "")],
            json!({}),
        )],
    )
    .await;
    let (status, placed) = lab.install(install_body(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{placed}");
    let say = |secret: &str, ids: &[&str]| {
        let said = ContainmentReports {
            plugins: ids
                .iter()
                .map(|id| ContainmentReport {
                    plugin_id: id.to_string(),
                    contained: true,
                    in_force: Some(InForce {
                        files: true,
                        listening: true,
                    }),
                    refused: None,
                })
                .collect(),
        };
        crate::plugin_runtime_handlers::report_containment(
            State(lab.state.clone()),
            AxPath(key.runtime_id.clone()),
            key_header(secret),
            axum::Json(said),
        )
    };
    assert_eq!(
        say("hc_sk_not_the_key", &["plugin.thing"]).await.status(),
        StatusCode::NOT_FOUND
    );
    assert!(report_of("plugin.thing").is_none());
    // Its own plugin is taken; a word on homeCore's Hue plugin is not.
    assert_eq!(
        say(&key.secret, &["plugin.thing", "plugin.hue"])
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(report_of("plugin.thing").unwrap().in_force.unwrap().files);
    assert!(report_of("plugin.hue").is_none());
    // Sent whole: what it no longer mentions has nothing in force.
    assert_eq!(say(&key.secret, &[]).await.status(), StatusCode::NO_CONTENT);
    assert!(report_of("plugin.thing").is_none());
}
