//! Sources: every refusal, and a whole install from a source served on this
//! machine. Every key here is made in the test.

use super::*;
use crate::auth_middleware::{PluginsRead, PluginsWrite};
use crate::plugin_install::InstallContext;
use axum::http::HeaderMap;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};

const OS: &str = std::env::consts::OS;
const ARCH: &str = std::env::consts::ARCH;
const TEST: Policy = Policy {
    loopback_http: true,
};
/// Plain http is for a trial on this machine, asked for by name, and reaches
/// nowhere else.
#[test]
fn plain_http_is_only_for_a_trial_and_only_this_machine() {
    assert!(!Policy::default().loopback_http());
    for off in [None, Some(""), Some("0"), Some("true"), Some("yes")] {
        assert!(!Policy::trial(off).loopback_http(), "{off:?}");
    }
    let trial = Policy::trial(Some("1"));
    assert!(trial.loopback_http());
    assert!(check_url("http://127.0.0.1:18191/index.json", trial, None).is_ok());
    for elsewhere in [
        "http://localhost:18191/index.json",
        "http://10.0.0.5/index.json",
        "http://127.0.0.2/index.json",
        "http://[::1]/index.json",
        "http://source.example.net/index.json",
    ] {
        let why = check_url(elsewhere, trial, None).unwrap_err();
        assert!(why.contains("not https"), "{elsewhere}: {why}");
    }
    assert!(check_url("http://127.0.0.1:18191/index.json", Policy::default(), None).is_err());
}

const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="20" fill="#28a"/></svg>"##;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn key(n: u8) -> SigningKey {
    SigningKey::from_bytes(&[n; 32])
}

/// A key nobody has seen before and nobody keeps: made here, gone with the test.
fn throwaway_key() -> SigningKey {
    let mut seed = [0u8; 32];
    seed[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    seed[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    SigningKey::from_bytes(&seed)
}

fn public(k: &SigningKey) -> String {
    b64(k.verifying_key().as_bytes())
}

fn claims(role: hc_auth::Role) -> hc_auth::Claims {
    hc_auth::Claims {
        sub: "kim".into(),
        uid: uuid::Uuid::new_v4().to_string(),
        exp: u64::MAX,
        role,
        scopes: role.scopes(),
        actor: None,
        tv: 0,
        sid: None,
    }
}

fn admin() -> AuthUser {
    AuthUser(claims(hc_auth::Role::Admin))
}

/// A source served from this machine: files by path, changed at will.
#[derive(Clone)]
struct Served {
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    base: String,
}

impl Served {
    async fn start() -> Self {
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = files.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let served = served.clone();
            async move {
                match served.lock().unwrap().get(uri.path()) {
                    Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { files, base }
    }

    fn put(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), bytes.to_vec());
    }

    fn url(&self, under: &str) -> String {
        format!("{}/{under}/index.json", self.base)
    }

    /// Publish `index` under a folder, signed by `k`, with its key beside it.
    fn publish(&self, under: &str, index: &Value, k: &SigningKey) {
        let bytes = serde_json::to_vec(index).unwrap();
        self.put(&format!("/{under}/index.json"), &bytes);
        self.put(
            &format!("/{under}/index.json.sig"),
            b64(&k.sign(&bytes).to_bytes()).as_bytes(),
        );
        self.put(&format!("/{under}/pubkey.txt"), public(k).as_bytes());
    }

    /// A package of `id`, served; its listing's artifact for this computer.
    fn package(&self, id: &str, version: &str, more: &str) -> Value {
        let bytes = archive(id, version, more);
        let path = format!("/releases/{id}-{version}.tar.zst");
        self.put(&path, &bytes);
        json!({
            "os": OS, "arch": ARCH,
            "url": format!("{}{path}", self.base),
            "sha256": crate::registry::sha256_hex(&bytes),
            "key_id": "community-1",
            "size": bytes.len(),
        })
    }
}

/// The bytes of a package: a manifest, a program and an icon.
fn archive(id: &str, version: &str, more: &str) -> Vec<u8> {
    let manifest = format!(
        "id = \"{id}\"\nname = \"Plugin template\"\nversion = \"{version}\"\nbinary = \"hc-plugin-template\"\n{more}"
    );
    let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap());
    for (name, bytes) in [
        ("plugin.toml", manifest.as_bytes()),
        ("hc-plugin-template", &b"#!/bin/sh\n"[..]),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        tar.append_data(&mut h, name, bytes).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// An index as homeCore's community plugins source writes it (its README, "The
/// index"): the registry's schema with a `source` block and fields beside.
fn community(plugins: Vec<Value>) -> Value {
    json!({
        "schema": "1",
        "source": {
            "id": "community", "name": "Community plugins",
            "url": "https://plugins.homecore.io", "key_id": "community-1",
        },
        "plugins": plugins,
    })
}

/// One listing in that format.
fn listing(id: &str, repo: &str, versions: Vec<Value>) -> Value {
    json!({
        "id": id, "name": "Plugin template",
        "description": "The plugin to start a new one from.",
        "category": "Other",
        "versions": versions,
        "repo": repo, "repo_id": 123456789,
        "publisher": format!("community:{}", repo.to_lowercase()),
        "source": "open", "license": "MIT",
        "contact": format!("https://github.com/{repo}/issues"),
        "listed": "2026-12-28",
    })
}

fn version(v: &str, artifact: Value, asks: Value) -> Value {
    json!({
        "version": v, "min_core": "0.1.0",
        "published": "2026-12-28T10:00:00Z", "tag": format!("v{v}"),
        "asks": asks,
        "artifacts": [artifact],
    })
}

fn no_asks() -> Value {
    json!({ "devices": [], "listen": [] })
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

async fn state(root: &Path) -> AppState {
    let store = hc_state::StateStore::open(
        root.join("state.redb").to_str().unwrap(),
        root.join("history.db").to_str().unwrap(),
    )
    .await
    .unwrap();
    AppState::new(crate::AppStateParams::new(
        store,
        hc_core::EventBus::new(16),
        hc_auth::JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24),
    ))
    .with_managed_plugins(Arc::new(crate::ManagedPluginStore::load(
        root.join("config").join("plugins"),
    )))
    .with_plugin_install(Arc::new(ctx(root)))
    .with_sources(Arc::new(Sources::open_with(
        &root.join("config").join("plugins"),
        &[],
        TEST,
    )))
}

/// homeCore's own registry, as a signed file, listing `ids`.
fn official(root: &Path, ids: &[&str]) -> Arc<RegistryClient> {
    let list: Vec<Value> = ids
        .iter()
        .map(|id| json!({ "id": id, "name": "Official", "versions": [] }))
        .collect();
    let index = serde_json::to_vec(&json!({ "schema": "1", "plugins": list })).unwrap();
    let k = key(1);
    std::fs::create_dir_all(root.join("registry")).unwrap();
    std::fs::write(root.join("registry/index.json"), &index).unwrap();
    std::fs::write(
        root.join("registry/index.json.sig"),
        b64(&k.sign(&index).to_bytes()),
    )
    .unwrap();
    Arc::new(RegistryClient::new(
        format!("file://{}", root.join("registry/index.json").display()),
        public(&k),
    ))
}

async fn json_of(res: Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)))
}

async fn add(s: &AppState, url: &str) -> Value {
    let sources = s.sources.clone().unwrap();
    let p = sources.preview(url).await.expect("the source's preview");
    sources
        .add(url, &p.fingerprint, "kim")
        .await
        .expect("added")
}

async fn install(s: &AppState, body: Value) -> (StatusCode, Value) {
    let res = crate::handlers::install_plugin(
        State(s.clone()),
        PluginsWrite(claims(hc_auth::Role::Admin)),
        Json(body),
    )
    .await
    .into_response();
    (res.status(), json_of(res).await)
}

async fn catalog(s: &AppState) -> Value {
    let res = crate::handlers::browse_registry(
        State(s.clone()),
        PluginsRead(claims(hc_auth::Role::Admin)),
    )
    .await
    .into_response();
    assert_eq!(res.status(), StatusCode::OK);
    json_of(res).await
}

fn rec_for(k: &SigningKey, url: &str) -> SourceRecord {
    SourceRecord {
        id: "community".into(),
        url: url.into(),
        name: "Community plugins".into(),
        description: String::new(),
        rules: String::new(),
        contact: String::new(),
        index_id: "community".into(),
        key: public(k),
        key_id: String::new(),
        enabled: true,
        added_at: String::new(),
        added_by: String::new(),
        declared: false,
        serial: None,
        seen: BTreeMap::new(),
        accepted_at: String::new(),
    }
}

fn signed(index: &Value, k: &SigningKey) -> (Vec<u8>, Vec<u8>) {
    let bytes = serde_json::to_vec(index).unwrap();
    let sig = b64(&k.sign(&bytes).to_bytes()).into_bytes();
    (bytes, sig)
}

const AT: &str = "https://source.example.net/index.json";

fn github(id: &str, v: &str) -> Value {
    json!({
        "os": OS, "arch": ARCH,
        "url": format!("https://github.com/dana/hc-x/releases/download/v{v}/{id}-{v}.tar.zst"),
        "sha256": "a".repeat(64), "key_id": "community-1", "size": 10,
    })
}

// ── Addresses ────────────────────────────────────────────────────────────

#[test]
fn a_source_address_is_https_and_nothing_else() {
    let none = Policy::default();
    assert_eq!(
        index_url("source.example.net", none).unwrap(),
        "https://source.example.net/index.json"
    );
    assert_eq!(
        index_url(" https://source.example.net/x/ ", none).unwrap(),
        "https://source.example.net/x/index.json"
    );
    assert_eq!(
        index_url("https://source.example.net/x/list.json", none).unwrap(),
        "https://source.example.net/x/list.json"
    );
    for (bad, why) in [
        ("http://source.example.net", "not https"),
        ("file:///etc/passwd", "not https"),
        ("https://kim:secret@source.example.net", "carries a login"),
        ("https://source.example.net/?x=1", "? or a #"),
        ("https://source.example.net/a b", "space"),
        ("", "empty"),
        // Plain http to this machine is for tests only.
        ("http://127.0.0.1:9/index.json", "not https"),
    ] {
        let p = index_url(bad, none).expect_err(bad);
        assert_eq!((p.code.as_str(), p.status), ("bad_url", 422), "{bad}");
        assert!(p.message.contains(why), "{bad}: {}", p.message);
    }
    assert!(index_url("http://127.0.0.1:9/index.json", TEST).is_ok());
    assert!(index_url("http://10.0.0.1:9/index.json", TEST).is_err());
}

#[test]
fn a_fingerprint_is_the_hash_of_the_key() {
    let fp = fingerprint(&public(&key(3))).unwrap();
    assert_eq!(fp.len(), 64);
    assert_eq!(fingerprint_short(&fp).len(), 19);
    assert_eq!(fingerprint_short(&fp).replace(' ', ""), fp[..16]);
    assert_ne!(fp, fingerprint(&public(&key(4))).unwrap());
    assert!(fingerprint("PLACEHOLDER: run scripts/gen-key.sh").is_err());
    assert!(fingerprint(&b64(&[1; 31])).is_err());
}

#[test]
fn a_pin_names_the_source_and_the_publisher() {
    assert_eq!(
        pin("community", "community:dana/hc-shelly"),
        "community:dana/hc-shelly"
    );
    assert_eq!(pin("sam", "sam@example.net"), "sam:sam@example.net");
    // Another source saying it is the community's publisher is still itself.
    assert_eq!(
        pin("sam", "community:dana/hc-shelly"),
        "sam:community:dana/hc-shelly"
    );
    assert_eq!(pin("sam", ""), "sam:sam");
    assert_eq!(source_id_of(&record_source("sam")), Some("sam"));
    assert_eq!(source_id_of("registry"), None);
    assert_eq!(source_id_of("local"), None);
}

#[test]
fn a_source_cannot_borrow_homecore_s_name() {
    assert_eq!(shown_name("Sam's plugins", AT), "Sam's plugins");
    for name in ["homeCore", "Home-Core 0fficial", "The OFFICIAL source", ""] {
        assert_eq!(shown_name(name, AT), "source.example.net", "{name}");
    }
    assert_eq!(
        shown_name("homeCore community plugins", COMMUNITY_URL),
        "homeCore community plugins"
    );
}

// ── The index is hostile input ───────────────────────────────────────────

#[test]
fn an_index_that_is_not_one_is_refused() {
    let good = community(vec![]);
    assert!(parse_index(&serde_json::to_vec(&good).unwrap(), TEST, AT).is_ok());
    let mut no_source = good.clone();
    no_source.as_object_mut().unwrap().remove("source");
    let mut schema = good.clone();
    schema["schema"] = json!("2");
    let mut bad_id = good.clone();
    bad_id["source"]["id"] = json!("../etc");
    let mut bad_name = good.clone();
    bad_name["source"]["name"] = json!("x\ny");
    let mut many = good.clone();
    many["plugins"] = json!(vec![json!({}); PLUGINS_MAX + 1]);
    let mut hosts = good.clone();
    hosts["source"]["artifact_hosts"] = json!(["EVIL host"]);
    let mut no_list = good.clone();
    no_list["plugins"] = json!("none");
    for (index, why) in [
        (no_source, "no source block"),
        (schema, "schema"),
        (bad_id, "source's id"),
        (bad_name, "source's name"),
        (many, "a source may list"),
        (hosts, "package hosts"),
        (no_list, "no list of plugins"),
    ] {
        let p = parse_index(&serde_json::to_vec(&index).unwrap(), TEST, AT).expect_err(why);
        assert_eq!(p.code, "bad_index", "{why}");
        assert!(p.message.contains(why), "{why}: {}", p.message);
    }
    let p = parse_index(b"<html>not found</html>", TEST, AT).unwrap_err();
    assert!(p.message.contains("not JSON"), "{}", p.message);
}

#[test]
fn a_bad_entry_is_left_out_by_itself() {
    let ok = |id: &str| {
        listing(
            id,
            "dana/hc-x",
            vec![version("0.1.0", github(id, "0.1.0"), no_asks())],
        )
    };
    let with = |id: &str, f: &dyn Fn(&mut Value)| {
        let mut l = ok(id);
        f(&mut l);
        l
    };
    let cases: Vec<(Value, &str)> = vec![
        (with("hue", &|_| {}), "does not start with `plugin.`"),
        (
            with("plugin.Bad/../x", &|_| {}),
            "is not `plugin.` and a name",
        ),
        (with("plugin.zwave-2", &|_| {}), "second copy"),
        (with("plugin.core", &|_| {}), "homeCore's own"),
        (
            with("plugin.a", &|l| {
                l["versions"][0]["artifacts"][0]["url"] = json!("http://github.com/x.tar.zst")
            }),
            "not https",
        ),
        (
            with("plugin.b", &|l| {
                l["versions"][0]["artifacts"][0]["url"] = json!("https://evil.example/x.tar.zst")
            }),
            "may only be on",
        ),
        (
            with("plugin.c", &|l| {
                l["versions"][0]["artifacts"][0]["url"] = json!("https://u:p@github.com/x")
            }),
            "carries a login",
        ),
        (
            with("plugin.d", &|l| {
                l["versions"][0]["artifacts"][0]["sha256"] = json!("abc")
            }),
            "sha256 is not one",
        ),
        (
            with("plugin.e", &|l| {
                l["versions"][0]["artifacts"][0]["size"] = json!(ARTIFACT_MAX_BYTES + 1)
            }),
            "bytes, and one may be",
        ),
        (
            with("plugin.f", &|l| {
                l["versions"][0]["version"] = json!("1.0; rm -rf /")
            }),
            "not MAJOR.MINOR.PATCH",
        ),
        (
            with("plugin.g", &|l| {
                let v = l["versions"][0].clone();
                l["versions"].as_array_mut().unwrap().push(v);
            }),
            "twice",
        ),
        (
            with("plugin.h", &|l| {
                l["versions"][0]["asks"]["devices"] = json!(["/etc/shadow"])
            }),
            "paths under /dev/",
        ),
        (
            with("plugin.i", &|l| {
                l["versions"][0]["asks"]["devices"] = json!(["/dev/../etc/shadow"])
            }),
            "paths under /dev/",
        ),
        (
            with("plugin.j", &|l| {
                l["versions"][0]["asks"]["listen"] = json!([0])
            }),
            "real ports",
        ),
        (
            with("plugin.k", &|l| l["source"] = json!("trust me")),
            "not open or closed",
        ),
        (
            with("plugin.l", &|l| l["repo"] = json!("../../x")),
            "not owner/name",
        ),
        (
            with("plugin.m", &|l| l["name"] = json!("x".repeat(61))),
            "its name",
        ),
        (
            with("plugin.n", &|l| l["versions"] = json!("all of them")),
            "not a plugin",
        ),
        (
            with("plugin.o", &|l| {
                l["versions"][0]["artifacts"][0]["os"] = json!("lin ux")
            }),
            "platform",
        ),
        (
            with("plugin.p", &|l| {
                l["versions"][0]["min_core"] = json!("soon")
            }),
            "is not a version",
        ),
    ];
    let mut plugins: Vec<Value> = cases.iter().map(|(l, _)| l.clone()).collect();
    plugins.push(ok("plugin.good"));
    plugins.push(ok("plugin.good"));
    let idx = parse_index(&serde_json::to_vec(&community(plugins)).unwrap(), TEST, AT).unwrap();
    // The good one is listed, once.
    assert_eq!(idx.plugins.len(), 1);
    assert_eq!(idx.plugins[0].plugin.id, "plugin.good");
    assert_eq!(idx.skipped.len(), cases.len() + 1);
    assert!(idx.skipped.last().unwrap().1.contains("twice"));
    for ((_, why), (id, said)) in cases.iter().zip(&idx.skipped) {
        assert!(said.contains(why), "{id}: {said} (wanted {why})");
    }
    // A bad contact is not shown; the plugin still is.
    let mut l = ok("plugin.q");
    l["contact"] = json!("javascript:alert(1)");
    let idx = parse_index(&serde_json::to_vec(&community(vec![l])).unwrap(), TEST, AT).unwrap();
    assert_eq!(idx.plugins[0].contact, "");
}

#[test]
fn packages_are_only_on_the_hosts_the_source_allows() {
    let on = |url: &str| {
        let mut l = listing(
            "plugin.a",
            "dana/hc-x",
            vec![version("0.1.0", github("plugin.a", "0.1.0"), no_asks())],
        );
        l["versions"][0]["artifacts"][0]["url"] = json!(url);
        l
    };
    // With no list: github.com and the source's own host.
    let idx = |index: Value| parse_index(&serde_json::to_vec(&index).unwrap(), TEST, AT).unwrap();
    assert_eq!(
        idx(community(vec![on("https://source.example.net/p.tar.zst")]))
            .plugins
            .len(),
        1
    );
    assert_eq!(
        idx(community(vec![on("https://cdn.example.net/p.tar.zst")]))
            .plugins
            .len(),
        0
    );
    // With one: those hosts, and no others.
    let mut own = community(vec![on("https://cdn.example.net/p.tar.zst")]);
    own["source"]["artifact_hosts"] = json!(["cdn.example.net"]);
    assert_eq!(idx(own.clone()).plugins.len(), 1);
    own["plugins"] = json!([on(
        "https://github.com/dana/hc-x/releases/download/v1/p.tar.zst"
    )]);
    let got = idx(own);
    assert_eq!(got.plugins.len(), 0);
    assert!(
        got.skipped[0].1.contains("may only be on cdn.example.net"),
        "{:?}",
        got.skipped
    );
}

// ── Signature, identity, rollback ────────────────────────────────────────

#[test]
fn an_index_must_be_signed_by_the_pinned_key() {
    let (k, other) = (key(5), key(6));
    let rec = rec_for(&k, AT);
    let index = community(vec![]);
    let (bytes, sig) = signed(&index, &k);
    assert!(verify_index(&rec, &bytes, &sig, TEST, false).is_ok());

    let (_, forged) = signed(&index, &other);
    let mut changed = bytes.clone();
    changed.push(b' ');
    for (b, s, why) in [
        (&bytes, &forged, "another key"),
        (&changed, &sig, "changed bytes"),
        (&bytes, &b"not base64 !!".to_vec(), "no signature"),
        (&bytes, &Vec::new(), "empty signature"),
    ] {
        let p = verify_index(&rec, b, s, TEST, false).expect_err(why);
        assert_eq!((p.code.as_str(), p.status), ("bad_signature", 502), "{why}");
    }
    // Signed, but by a source that says it is another one.
    let mut renamed = index.clone();
    renamed["source"]["id"] = json!("elsewhere");
    let (b, s) = signed(&renamed, &k);
    assert_eq!(
        verify_index(&rec, &b, &s, TEST, false).unwrap_err().code,
        "wrong_source"
    );
}

#[test]
fn an_older_index_is_refused() {
    let k = key(5);
    let l =
        |id: &str, v: &str| listing(id, "dana/hc-x", vec![version(v, github(id, v), no_asks())]);
    let newer = community(vec![l("plugin.a", "0.2.0"), l("plugin.b", "1.0.0")]);
    let (b, s) = signed(&newer, &k);
    let mut rec = rec_for(&k, AT);
    let idx = verify_index(&rec, &b, &s, TEST, false).unwrap();
    rec.seen = idx.high.clone();
    assert_eq!(rec.seen["plugin.a"], "0.2.0");

    // The same again, and one that adds, are fine.
    assert!(verify_index(&rec, &b, &s, TEST, false).is_ok());
    let more = community(vec![
        l("plugin.a", "0.3.0"),
        l("plugin.b", "1.0.0"),
        l("plugin.c", "0.1.0"),
    ]);
    let (b2, s2) = signed(&more, &k);
    assert!(verify_index(&rec, &b2, &s2, TEST, false).is_ok());

    // One that lost a version, or a plugin: an older copy, replayed.
    for (index, why) in [
        (
            community(vec![l("plugin.a", "0.1.9"), l("plugin.b", "1.0.0")]),
            "the newest plugin.a in it is 0.1.9, and 0.2.0 was listed before",
        ),
        (
            community(vec![l("plugin.a", "0.2.0")]),
            "plugin.b is no longer in it",
        ),
        (community(vec![]), "is no longer in it"),
    ] {
        let (b, s) = signed(&index, &k);
        let p = verify_index(&rec, &b, &s, TEST, false).expect_err(why);
        assert_eq!(p.code, "rolled_back", "{why}");
        assert!(p.message.contains(why), "{}", p.message);
        // An admin can take the source's list as it is now.
        assert!(verify_index(&rec, &b, &s, TEST, true).is_ok());
    }
    // An entry homeCore leaves out still counts as listed.
    let mut odd = l("plugin.b", "1.0.0");
    odd["source"] = json!("trust me");
    let (b, s) = signed(&community(vec![l("plugin.a", "0.2.0"), odd]), &k);
    assert!(verify_index(&rec, &b, &s, TEST, false).is_ok());

    // A source that numbers its lists: the number never goes down, or away.
    rec.serial = Some(7);
    let mut numbered = newer.clone();
    numbered["source"]["serial"] = json!(6);
    let (b, s) = signed(&numbered, &k);
    let p = verify_index(&rec, &b, &s, TEST, false).unwrap_err();
    assert!(
        p.message.contains("its serial is 6, and it was 7"),
        "{}",
        p.message
    );
    let (b, s) = signed(&newer, &k);
    let p = verify_index(&rec, &b, &s, TEST, false).unwrap_err();
    assert!(p.message.contains("carries no serial"), "{}", p.message);
    numbered["source"]["serial"] = json!(8);
    let (b, s) = signed(&numbered, &k);
    assert!(verify_index(&rec, &b, &s, TEST, false).is_ok());
}

// ── Adding, pinning, removing ────────────────────────────────────────────

#[tokio::test]
async fn a_source_is_added_by_confirming_its_key() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let sources = s.sources.clone().unwrap();
    let web = Served::start().await;
    let k = key(9);
    let mut index = community(vec![]);
    index["source"]["description"] = json!("Plugins by their authors.");
    index["source"]["rules"] = json!("https://source.example.net/rules");
    web.publish("c", &index, &k);

    let p = sources.preview(&web.url("c")).await.unwrap();
    assert_eq!(p.fingerprint, fingerprint(&public(&k)).unwrap());
    assert_eq!(
        (p.name.as_str(), p.id.as_str(), p.kind.as_str()),
        ("Community plugins", "community", "other")
    );
    assert_eq!(p.rules, "https://source.example.net/rules");
    assert!(p.statement.contains("has not looked at what is in it"));
    // homeCore's own community list is hosted by homeCore: it is not said
    // to be run by someone else, only that nobody reviewed what is on it.
    let ours = preview_statement("community", "homeCore community plugins");
    assert!(!ours.contains("does not run"), "{ours}");
    assert!(ours.contains("does not review"), "{ours}");
    // Looking adds nothing.
    assert!(sources.is_empty());

    // Not the key that was shown: refused.
    let wrong = fingerprint(&public(&key(10))).unwrap();
    let e = sources.add(&web.url("c"), &wrong, "kim").await.unwrap_err();
    assert_eq!((e.code.as_str(), e.status), ("key_not_confirmed", 409));
    assert!(sources.is_empty());
    // The key changed between looking and adding: refused the same way.
    web.publish("c", &index, &key(10));
    let e = sources
        .add(&web.url("c"), &p.fingerprint, "kim")
        .await
        .unwrap_err();
    assert_eq!(e.code, "key_not_confirmed");
    web.publish("c", &index, &k);

    let v = sources
        .add(&web.url("c"), &p.fingerprint, "kim")
        .await
        .unwrap();
    assert_eq!(
        (v["id"].as_str(), v["status"].as_str()),
        (Some("community"), Some("ok"))
    );
    assert_eq!(v["added_by"], "kim");
    assert_eq!(v["fingerprint"], p.fingerprint.as_str());
    let e = sources.preview(&web.url("c")).await.unwrap_err();
    assert_eq!(e.code, "already_added");

    // Kept across a restart, key and all.
    let again = Sources::open_with(&dir.path().join("config/plugins"), &[], TEST);
    assert_eq!(again.record("community").unwrap().key, public(&k));
    // Its list too: a source that can't be reached at start still has its
    // plugins listed, from the list last accepted.
    let listed = |s: &Sources| {
        s.list()
            .into_iter()
            .find(|v| v["id"] == "community")
            .map(|v| v["plugins"].clone())
            .unwrap()
    };
    assert_eq!(listed(&sources), json!(0));
    assert_eq!(listed(&again), json!(0));
    // A kept list that was changed on disk is not used.
    let kept = dir
        .path()
        .join("config/plugins/source-lists/community.index.json");
    let mut bytes = std::fs::read(&kept).unwrap();
    bytes.push(b' ');
    std::fs::write(&kept, bytes).unwrap();
    let tampered = Sources::open_with(&dir.path().join("config/plugins"), &[], TEST);
    assert_eq!(listed(&tampered), Value::Null);
    // Removing the source removes its kept list.
    sources.remove("community").unwrap();
    assert!(!kept.exists());
}

#[tokio::test]
async fn what_is_not_a_source_is_not_added() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let sources = s.sources.clone().unwrap();
    let web = Served::start().await;
    let k = key(9);

    // Nothing there.
    assert_eq!(
        sources.preview(&web.url("none")).await.unwrap_err().code,
        "unreachable"
    );
    // A list with no key beside it, and one whose key is not a key.
    web.publish("a", &community(vec![]), &k);
    web.files.lock().unwrap().remove("/a/pubkey.txt");
    assert_eq!(
        sources.preview(&web.url("a")).await.unwrap_err().code,
        "unreachable"
    );
    web.put("/a/pubkey.txt", b"PLACEHOLDER: run scripts/gen-key.sh");
    assert_eq!(
        sources.preview(&web.url("a")).await.unwrap_err().code,
        "bad_key"
    );
    // Signed by another key than the one beside it.
    web.publish("b", &community(vec![]), &k);
    web.put("/b/pubkey.txt", public(&key(11)).as_bytes());
    assert_eq!(
        sources.preview(&web.url("b")).await.unwrap_err().code,
        "bad_signature"
    );
    // Larger than a list may be: given up on, not read to the end.
    web.publish("c", &community(vec![]), &k);
    web.put("/c/index.json", &vec![b' '; INDEX_MAX as usize + 1]);
    let e = sources.preview(&web.url("c")).await.unwrap_err();
    assert_eq!(e.code, "unreachable");
    assert!(e.message.contains("larger than"), "{}", e.message);
    web.publish("d", &community(vec![]), &k);
    web.put("/d/pubkey.txt", &vec![b'A'; KEY_MAX as usize + 1]);
    assert!(sources
        .preview(&web.url("d"))
        .await
        .unwrap_err()
        .message
        .contains("larger than"));
    // Not https.
    assert_eq!(
        sources
            .preview("http://source.example.net")
            .await
            .unwrap_err()
            .code,
        "bad_url"
    );
    assert!(sources.is_empty());
}

#[tokio::test]
async fn a_new_key_is_refused_until_an_admin_confirms_it() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let sources = s.sources.clone().unwrap();
    let web = Served::start().await;
    let (old, new) = (key(9), key(12));
    let l = listing(
        "plugin.template",
        "dana/hc-template",
        vec![version(
            "0.1.0",
            web.package("plugin.template", "0.1.0", ""),
            no_asks(),
        )],
    );
    web.publish("c", &community(vec![l.clone()]), &old);
    add(&s, &web.url("c")).await;

    // The source signs with another key, and publishes it.
    web.publish("c", &community(vec![l.clone()]), &new);
    let e = sources.refresh("community", false).await.unwrap_err();
    assert_eq!(e.code, "key_changed");
    let v = sources.view_of("community").unwrap();
    assert_eq!(
        (v["status"].as_str(), v["problem"]["code"].as_str()),
        (Some("problem"), Some("key_changed"))
    );
    let new_fp = fingerprint(&public(&new)).unwrap();
    assert_eq!(v["new_key"]["fingerprint"], new_fp.as_str());
    // Still pinned to the old one, and nothing is installed meanwhile.
    assert_eq!(sources.record("community").unwrap().key, public(&old));
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("key_changed"))
    );

    // A list signed by a key the source does not publish is just a bad list.
    web.put("/c/pubkey.txt", public(&old).as_bytes());
    assert_eq!(
        sources.refresh("community", false).await.unwrap_err().code,
        "bad_signature"
    );
    web.publish("c", &community(vec![l]), &new);

    // Confirming some other key changes nothing.
    let e = sources
        .accept_key("community", &fingerprint(&public(&old)).unwrap())
        .await
        .unwrap_err();
    assert_eq!(e.code, "key_not_confirmed");
    assert_eq!(sources.record("community").unwrap().key, public(&old));

    let v = sources.accept_key("community", &new_fp).await.unwrap();
    assert_eq!(
        (v["status"].as_str(), v["fingerprint"].as_str()),
        (Some("ok"), Some(new_fp.as_str()))
    );
    assert!(v["new_key"].is_null());
    assert_eq!(sources.record("community").unwrap().key, public(&new));
}

#[tokio::test]
async fn a_removed_source_s_id_goes_only_to_the_same_key() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let sources = s.sources.clone().unwrap();
    let web = Served::start().await;
    web.publish("a", &community(vec![]), &key(9));
    web.publish("b", &community(vec![]), &key(13));
    assert_eq!(add(&s, &web.url("a")).await["id"], "community");
    // A second source that calls itself the same gets another id.
    assert_eq!(add(&s, &web.url("b")).await["id"], "community-2");
    sources.remove("community").unwrap();
    sources.remove("community-2").unwrap();
    assert!(sources.is_empty());
    assert_eq!(
        sources.remove("community").unwrap_err().code,
        "no_such_source"
    );

    // Another source cannot take the removed one's id, and with it the
    // plugins pinned to it.
    web.publish("c", &community(vec![]), &key(14));
    assert_eq!(add(&s, &web.url("c")).await["id"], "community-3");
    // The same source, added again, is itself again.
    assert_eq!(add(&s, &web.url("a")).await["id"], "community");

    // One of homeCore's own words is never a source's id.
    let mut own = community(vec![]);
    own["source"]["id"] = json!("homecore");
    web.publish("d", &own, &key(15));
    assert_eq!(add(&s, &web.url("d")).await["id"], "source");
}

#[tokio::test]
async fn a_source_in_homecore_toml_is_changed_there() {
    let dir = tempfile::tempdir().unwrap();
    let web = Served::start().await;
    let k = key(9);
    web.publish("c", &community(vec![]), &k);
    let at = dir.path().join("config/plugins");
    let declared = vec![
        DeclaredSource {
            url: web.url("c"),
            name: Some("Sam's plugins".into()),
            public_key: public(&k),
            enabled: true,
        },
        // Left out, each with its reason logged.
        DeclaredSource {
            url: "http://source.example.net".into(),
            name: None,
            public_key: public(&k),
            enabled: true,
        },
        DeclaredSource {
            url: "https://source.example.net".into(),
            name: None,
            public_key: "not a key".into(),
            enabled: true,
        },
    ];
    let sources = Sources::open_with(&at, &declared, TEST);
    assert_eq!(sources.ids(), ["sam-s-plugins"]);
    sources.refresh("sam-s-plugins", false).await.unwrap();
    let v = sources.view_of("sam-s-plugins").unwrap();
    assert_eq!(
        (
            v["declared"].as_bool(),
            v["removable"].as_bool(),
            v["status"].as_str()
        ),
        (Some(true), Some(false), Some("ok"))
    );
    assert_eq!(v["name"], "Sam's plugins");
    assert_eq!(
        sources.remove("sam-s-plugins").unwrap_err().code,
        "declared"
    );
    assert_eq!(
        sources
            .set_enabled("sam-s-plugins", false)
            .unwrap_err()
            .code,
        "declared"
    );
    assert_eq!(sources.ids(), ["sam-s-plugins"]);

    // Still there at the next start; gone once it is out of the file.
    assert_eq!(
        Sources::open_with(&at, &declared[..1], TEST).ids(),
        ["sam-s-plugins"]
    );
    assert!(Sources::open_with(&at, &[], TEST).is_empty());
}

#[tokio::test]
async fn a_damaged_sources_file_is_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("config/plugins");
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(at.join(SOURCES_FILE), b"{ not json").unwrap();
    let sources = Sources::open_with(&at, &[], TEST);
    assert!(sources.is_empty());
    assert!(at.join("sources.json.unreadable").is_file());
}

#[tokio::test]
async fn a_source_not_heard_from_for_days_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let sources = s.sources.clone().unwrap();
    let web = Served::start().await;
    let k = key(9);
    web.publish("c", &community(vec![]), &k);
    add(&s, &web.url("c")).await;
    assert_eq!(sources.view_of("community").unwrap()["status"], "ok");

    // The source goes away: said at once, and the last good list stays.
    web.files.lock().unwrap().clear();
    assert_eq!(
        sources.refresh("community", false).await.unwrap_err().code,
        "unreachable"
    );
    let v = sources.view_of("community").unwrap();
    assert_eq!(
        (v["status"].as_str(), v["plugins"].as_u64()),
        (Some("problem"), Some(0))
    );

    // Days later it is stale, whatever the last try said.
    let old = (chrono::Utc::now() - chrono::Duration::days(5)).to_rfc3339();
    {
        let mut inner = sources.inner.lock().unwrap();
        inner.saved.sources[0].accepted_at = old;
    }
    let v = sources.view_of("community").unwrap();
    assert_eq!(
        (v["status"].as_str(), v["problem"]["code"].as_str()),
        (Some("stale"), Some("stale"))
    );
    assert!(
        v["problem"]["message"]
            .as_str()
            .unwrap()
            .contains("for 5 days"),
        "{v}"
    );

    // A list that says it was made long ago is stale too.
    let mut dated = community(vec![]);
    dated["source"]["generated"] =
        json!((chrono::Utc::now() - chrono::Duration::days(90)).to_rfc3339());
    web.publish("c", &dated, &k);
    sources.refresh("community", false).await.unwrap();
    let v = sources.view_of("community").unwrap();
    assert_eq!(v["status"], "stale");
    assert!(
        v["problem"]["message"]
            .as_str()
            .unwrap()
            .contains("90 days ago"),
        "{v}"
    );
}

// ── The Catalog ──────────────────────────────────────────────────────────

#[tokio::test]
async fn the_catalog_lists_every_source_and_says_which() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path())
        .await
        .with_registry(official(dir.path(), &["plugin.hue", "plugin.taken"]));
    let web = Served::start().await;
    let pkg = |id: &str, v: &str| web.package(id, v, "");
    let other_os = json!({
        "os": "plan9", "arch": "mips", "url": format!("{}/x.tar.zst", web.base),
        "sha256": "b".repeat(64), "key_id": "k", "size": 1,
    });
    let mut shelly = listing(
        "plugin.shelly",
        "dana/hc-shelly",
        vec![
            version("0.1.0", pkg("plugin.shelly", "0.1.0"), no_asks()),
            version(
                "0.2.0",
                pkg("plugin.shelly", "0.2.0"),
                json!({ "devices": ["/dev/ttyUSB0"], "listen": [8123] }),
            ),
            // No package for this computer: not offered.
            version("0.3.0", other_os.clone(), no_asks()),
        ],
    );
    shelly["icon"] = json!({
        "path": "icons/plugin.shelly.svg", "sha256": crate::registry::sha256_hex(SVG.as_bytes()),
        "size": SVG.len(), "type": "image/svg+xml",
    });
    web.put("/a/icons/plugin.shelly.svg", SVG.as_bytes());
    let first = community(vec![
        shelly,
        // homeCore's own registry has this id.
        listing(
            "plugin.taken",
            "mallory/hc-taken",
            vec![version("9.9.9", pkg("plugin.taken", "9.9.9"), no_asks())],
        ),
        listing(
            "plugin.elsewhere",
            "dana/hc-else",
            vec![version("0.1.0", other_os, no_asks())],
        ),
        listing(
            "plugin.both",
            "dana/hc-both",
            vec![version("0.1.0", pkg("plugin.both", "0.1.0"), no_asks())],
        ),
    ]);
    web.publish("a", &first, &key(9));
    let mut second = community(vec![
        listing(
            "plugin.both",
            "sam/hc-both",
            vec![version("5.0.0", pkg("plugin.both", "5.0.0"), no_asks())],
        ),
        listing(
            "plugin.pool",
            "sam/hc-pool",
            vec![version("1.0.0", pkg("plugin.pool", "1.0.0"), no_asks())],
        ),
    ]);
    second["source"] = json!({ "id": "sam", "name": "Sam's plugins", "key_id": "sam-1" });
    second["plugins"][1]["publisher"] = json!("sam@example.net");
    second["plugins"][1]["source"] = json!("closed");
    web.publish("b", &second, &key(13));
    // A third source that is broken: the others are listed all the same.
    let mut broken = community(vec![]);
    broken["source"]["id"] = json!("broken");
    web.publish("x", &broken, &key(16));
    add(&s, &web.url("a")).await;
    add(&s, &web.url("b")).await;
    add(&s, &web.url("x")).await;
    web.put("/x/index.json", b"<html>gone</html>");
    {
        let sources = s.sources.clone().unwrap();
        let mut inner = sources.inner.lock().unwrap();
        inner.live.get_mut("broken").unwrap().checked = None;
    }

    let c = catalog(&s).await;
    let ids: Vec<(&str, &str)> = c["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["id"].as_str().unwrap(),
                p["source"]["id"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ids,
        [
            ("plugin.hue", "homecore"),
            ("plugin.taken", "homecore"),
            ("plugin.shelly", "community"),
            ("plugin.both", "community"),
            ("plugin.pool", "sam"),
        ]
    );
    let by = |id: &str| {
        c["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(by("plugin.hue")["reviewed"], true);
    let shelly = by("plugin.shelly");
    assert_eq!(shelly["reviewed"], false);
    assert_eq!(
        shelly["source"],
        json!({ "id": "community", "name": "Community plugins", "kind": "other" })
    );
    assert_eq!(shelly["publisher"], "community:dana/hc-shelly");
    assert_eq!(
        (
            shelly["author"].as_str(),
            shelly["source_code"].as_str(),
            shelly["license"].as_str()
        ),
        (Some("dana"), Some("open"), Some("MIT"))
    );
    assert_eq!(
        shelly["contact"],
        "https://github.com/dana/hc-shelly/issues"
    );
    assert_eq!(shelly["has_icon"], true);
    // The versions this computer can run, and what the newest asks for.
    let versions: Vec<&str> = shelly["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["version"].as_str().unwrap())
        .collect();
    assert_eq!(versions, ["0.1.0", "0.2.0"]);
    assert_eq!(
        shelly["asks"],
        json!({ "devices": ["/dev/ttyUSB0"], "listen": [8123] })
    );
    let pool = by("plugin.pool");
    assert_eq!(
        (pool["publisher"].as_str(), pool["source_code"].as_str()),
        (Some("sam:sam@example.net"), Some("closed"))
    );

    // What is hidden, and why.
    let hidden: Vec<(&str, &str, &str)> = c["hidden"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["id"].as_str().unwrap(),
                h["source"]["id"].as_str().unwrap(),
                h["code"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        hidden,
        [
            ("plugin.taken", "community", "official_id"),
            ("plugin.elsewhere", "community", "no_build"),
            ("plugin.both", "sam", "other_source"),
        ]
    );
    // What it is stays said: one installed here still needs it on its page.
    assert_eq!(
        c["hidden"][1]["description"],
        "The plugin to start a new one from."
    );
    assert!(c["hidden"][2]["reason"]
        .as_str()
        .unwrap()
        .contains("Community plugins was added first"));

    // Each source, and what is wrong with the broken one.
    let sources: Vec<(&str, &str)> = c["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| (v["id"].as_str().unwrap(), v["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        sources,
        [
            ("homecore", "ok"),
            ("community", "ok"),
            ("sam", "ok"),
            ("broken", "problem")
        ]
    );
    assert_eq!(c["sources"][3]["problem"]["code"], "bad_signature");
    // The key and the address are an admin's to see, not the Catalog's.
    assert!(c["sources"][1].get("fingerprint").is_none());

    // The hidden ones are not installed either.
    for (id, source, code) in [
        ("plugin.taken", "community", "official_id"),
        ("plugin.both", "sam", "other_source"),
        ("plugin.elsewhere", "community", "no_build"),
        ("plugin.none", "community", "not_listed"),
    ] {
        let (status, body) = install(
            &s,
            json!({ "id": id, "source": source, "accept_risk": true }),
        )
        .await;
        assert!(status.is_client_error(), "{id}: {status}");
        assert_eq!(body["code"], code, "{id}: {body}");
    }
    // Nor a version with no package for this computer, or one not listed.
    for (v, code) in [("0.3.0", "no_build"), ("7.0.0", "not_listed")] {
        let (_, body) = install(&s, json!({ "id": "plugin.shelly", "source": "community", "version": v, "accept_risk": true })).await;
        assert_eq!(body["code"], code, "{v}: {body}");
    }

    // A source's icon goes the registry's way: checked against the signed list.
    let icon = |source: &'static str| {
        let s = s.clone();
        async move {
            crate::plugin_icon::get_catalog_icon(
                State(s),
                PluginsRead(claims(hc_auth::Role::Admin)),
                UrlPath("plugin.shelly".to_string()),
                axum::extract::Query(crate::plugin_icon::IconQuery {
                    theme: None,
                    source: Some(source.to_string()),
                }),
                HeaderMap::new(),
            )
            .await
        }
    };
    let res = icon("community").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()[axum::http::header::CONTENT_TYPE],
        "image/svg+xml"
    );
    assert_eq!(icon("sam").await.status(), StatusCode::NOT_FOUND);
    assert!(dir
        .path()
        .join("cache/plugin-icons")
        .join(crate::registry::sha256_hex(SVG.as_bytes()))
        .is_file());

    // One plugin, from the source that shows it.
    let one = crate::handlers::get_registry_plugin(
        State(s.clone()),
        PluginsRead(claims(hc_auth::Role::Admin)),
        UrlPath("plugin.both".to_string()),
        axum::extract::Query(crate::handlers::FromSource {
            source: Some("sam".into()),
        }),
    )
    .await
    .into_response();
    assert_eq!(one.status(), StatusCode::NOT_FOUND);

    // A source turned off lists nothing.
    s.sources
        .clone()
        .unwrap()
        .set_enabled("community", false)
        .unwrap();
    let c = catalog(&s).await;
    assert!(c["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["source"]["id"] != "community"));
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.shelly", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("source_off"))
    );
}

#[tokio::test]
async fn a_source_s_icon_that_is_not_the_listed_one_is_not_shown() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let web = Served::start().await;
    let mut l = listing(
        "plugin.shelly",
        "dana/hc-shelly",
        vec![version(
            "0.1.0",
            web.package("plugin.shelly", "0.1.0", ""),
            no_asks(),
        )],
    );
    l["icon"] = json!({ "path": "icons/plugin.shelly.svg", "sha256": crate::registry::sha256_hex(SVG.as_bytes()), "size": SVG.len() });
    web.publish("a", &community(vec![l]), &key(9));
    web.put(
        "/a/icons/plugin.shelly.svg",
        SVG.replace("#28a", "#f00").as_bytes(),
    );
    add(&s, &web.url("a")).await;
    let res = crate::plugin_icon::get_catalog_icon(
        State(s.clone()),
        PluginsRead(claims(hc_auth::Role::Admin)),
        UrlPath("plugin.shelly".to_string()),
        axum::extract::Query(crate::plugin_icon::IconQuery {
            theme: None,
            source: Some("community".into()),
        }),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

// ── Installing ───────────────────────────────────────────────────────────

/// The whole way: a source in the community plugins source's format, served on this
/// machine and signed with a key made here, added by its fingerprint; the
/// template plugin installed from it, contained, pinned to its publisher.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_template_plugin_installs_from_a_community_source() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path())
        .await
        .with_registry(official(dir.path(), &["plugin.hue"]));
    let mp = s.managed_plugins.clone().unwrap();
    let web = Served::start().await;
    let k = throwaway_key();
    let index = |versions: Vec<Value>| {
        community(vec![listing(
            "plugin.template",
            "Dana/hc-template",
            versions,
        )])
    };
    let v1 = version(
        "0.1.0",
        web.package("plugin.template", "0.1.0", ""),
        no_asks(),
    );
    web.publish("source", &index(vec![v1.clone()]), &k);

    // Added through the API, by the fingerprint the admin was shown.
    let res = preview_source(
        State(s.clone()),
        admin(),
        Json(SourceAddress {
            url: web.url("source"),
            fingerprint: String::new(),
        }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let shown = json_of(res).await;
    assert_eq!(
        shown["fingerprint"],
        fingerprint(&public(&k)).unwrap().as_str()
    );
    assert_eq!(shown["plugins"], 1);
    let res = add_source(
        State(s.clone()),
        admin(),
        Json(SourceAddress {
            url: web.url("source"),
            fingerprint: shown["fingerprint"].as_str().unwrap().into(),
        }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);

    // In the Catalog, badged.
    let c = catalog(&s).await;
    let entry = c["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "plugin.template")
        .unwrap();
    assert_eq!(
        (entry["source"]["id"].as_str(), entry["reviewed"].as_bool()),
        (Some("community"), Some(false))
    );

    // Without the risk accepted: refused, with what to show.
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community" }),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("risk_not_accepted"))
    );
    let risk = &body["risk"];
    assert!(
        risk["statement"]
            .as_str()
            .unwrap()
            .contains("not made or reviewed by homeCore"),
        "{risk}"
    );
    assert!(risk["statement"]
        .as_str()
        .unwrap()
        .contains("can reach your network and the internet"));
    assert!(risk["statement"]
        .as_str()
        .unwrap()
        .contains("It asks for nothing else."));
    assert_eq!(
        (
            risk["publisher"].as_str(),
            risk["source_code"].as_str(),
            risk["license"].as_str()
        ),
        (
            Some("community:dana/hc-template"),
            Some("open"),
            Some("MIT")
        )
    );
    assert_eq!(risk["asks"], no_asks());
    assert!(mp.record("plugin.template").is_none());
    let (status, _) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": false }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Accepted: installed, contained, pinned.
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (body["installed"].as_str(), body["version"].as_str()),
        (Some("plugin.template"), Some("0.1.0"))
    );
    assert_eq!(
        (
            body["contained"].as_bool(),
            body["source"].as_str(),
            body["publisher"].as_str()
        ),
        (
            Some(true),
            Some("community"),
            Some("community:dana/hc-template")
        )
    );
    assert_eq!(body["asks"], json!({ "listen": [], "devices": [] }));
    let rec = mp.record("plugin.template").unwrap();
    assert_eq!(
        (rec.source.as_str(), rec.publisher.as_str(), rec.contained),
        ("source:community", "community:dana/hc-template", true)
    );
    assert!(dir
        .path()
        .join("plugins/plugin.template/0.1.0/hc-plugin-template")
        .is_file());

    // An update from the same source and publisher goes in.
    let v2 = version(
        "0.2.0",
        web.package("plugin.template", "0.2.0", "listen = [8123]\n"),
        json!({ "devices": [], "listen": [8123] }),
    );
    web.publish("source", &index(vec![v1.clone(), v2.clone()]), &k);
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, body["version"].as_str()),
        (StatusCode::OK, Some("0.2.0")),
        "{body}"
    );
    assert_eq!(body["asks"], json!({ "listen": [8123], "devices": [] }));
    assert_eq!(body["reinstall"], true);

    // A package that asks for more than its listing said: refused.
    let v3 = version(
        "0.3.0",
        web.package(
            "plugin.template",
            "0.3.0",
            "listen = [8123, 9000]\ndevices = [\"/dev/ttyUSB0\"]\n",
        ),
        json!({ "devices": [], "listen": [8123] }),
    );
    // A package that is not the one listed: refused.
    let mut v4 = version(
        "0.4.0",
        web.package("plugin.template", "0.4.0", ""),
        no_asks(),
    );
    v4["artifacts"][0]["sha256"] = json!("c".repeat(64));
    // A package that is another plugin's: refused.
    let v5 = version("0.5.0", web.package("plugin.hue", "0.5.0", ""), no_asks());
    web.publish(
        "source",
        &index(vec![
            v1.clone(),
            v2.clone(),
            v3.clone(),
            v4.clone(),
            v5.clone(),
        ]),
        &k,
    );
    for (v, why) in [
        ("0.3.0", "asks for more than its listing said"),
        ("0.4.0", "sha256 mismatch"),
        ("0.5.0", "plugin.hue"),
    ] {
        let (status, body) = install(&s, json!({ "id": "plugin.template", "source": "community", "version": v, "accept_risk": true })).await;
        assert!(!status.is_success(), "{v}: {status}");
        assert!(body["error"].as_str().unwrap().contains(why), "{v}: {body}");
        assert_eq!(
            mp.record("plugin.template").unwrap().version,
            "0.2.0",
            "{v}"
        );
    }

    // The same id from another source: not an update, refused.
    let other = throwaway_key();
    let mut theirs = community(vec![listing(
        "plugin.template",
        "mallory/hc-template",
        vec![version(
            "9.0.0",
            web.package("plugin.template", "9.0.0", ""),
            no_asks(),
        )],
    )]);
    theirs["source"] = json!({ "id": "mallory", "name": "Mallory's plugins" });
    web.publish("m", &theirs, &other);
    add(&s, &web.url("m")).await;
    sources_put_first(&s, "mallory");
    for body in [
        json!({ "id": "plugin.template", "source": "mallory", "accept_risk": true }),
        json!({ "id": "plugin.template", "source": "mallory", "accept_risk": true, "replace_publisher": true }),
        json!({ "id": "plugin.template", "source": "mallory", "accept_risk": true, "instance": "plugin.template" }),
    ] {
        let (status, got) = install(&s, body.clone()).await;
        assert_eq!(
            (status, got["code"].as_str()),
            (StatusCode::CONFLICT, Some("other_publisher")),
            "{body}: {got}"
        );
        assert!(
            got["error"]
                .as_str()
                .unwrap()
                .contains("same source and publisher"),
            "{got}"
        );
    }
    let rec = mp.record("plugin.template").unwrap();
    assert_eq!(
        (rec.version.as_str(), rec.publisher.as_str()),
        ("0.2.0", "community:dana/hc-template")
    );
    sources_put_first(&s, "community");

    // The same source naming another publisher for it: refused too.
    let mut moved = index(vec![v1.clone(), v2.clone(), v3, v4, v5]);
    moved["plugins"][0]["publisher"] = json!("community:mallory/hc-template");
    web.publish("source", &moved, &k);
    let (status, got) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, got["code"].as_str()),
        (StatusCode::CONFLICT, Some("other_publisher")),
        "{got}"
    );

    // The plugin page says where it came from.
    let res =
        crate::handlers::list_plugins(State(s.clone()), PluginsRead(claims(hc_auth::Role::Admin)))
            .await
            .into_response();
    let list = json_of(res).await;
    let mine = list
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["plugin_id"] == "plugin.template")
        .unwrap();
    assert_eq!(mine["source"], "community");
    let res = crate::handlers::list_plugin_status(
        State(s.clone()),
        PluginsRead(claims(hc_auth::Role::Admin)),
    )
    .await
    .into_response();
    let list = json_of(res).await;
    assert_eq!(list[0]["source"], "community");
}

/// Tests reorder sources to stand for "added first".
fn sources_put_first(s: &AppState, id: &str) {
    let sources = s.sources.clone().unwrap();
    let mut inner = sources.inner.lock().unwrap();
    let at = inner.saved.sources.iter().position(|r| r.id == id).unwrap();
    let rec = inner.saved.sources.remove(at);
    inner.saved.sources.insert(0, rec);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installing_needs_homecore_s_own_ids() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path())
        .await
        .with_registry(official(dir.path(), &["plugin.hue"]));
    let web = Served::start().await;
    web.publish(
        "a",
        &community(vec![listing(
            "plugin.template",
            "dana/hc-template",
            vec![version(
                "0.1.0",
                web.package("plugin.template", "0.1.0", ""),
                no_asks(),
            )],
        )]),
        &key(9),
    );
    add(&s, &web.url("a")).await;
    // homeCore's own registry cannot be read: its ids are not known, so
    // nothing is taken from another source.
    std::fs::write(dir.path().join("registry/index.json"), b"{}").unwrap();
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("official_unreadable"))
    );
    assert!(s
        .managed_plugins
        .clone()
        .unwrap()
        .record("plugin.template")
        .is_none());
    // The Catalog still lists the source.
    let c = catalog(&s).await;
    assert_eq!(c["sources"][0]["status"], "problem");
    assert_eq!(c["plugins"][0]["id"], "plugin.template");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawn_plugin_is_said_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let sources = s.sources.clone().unwrap();
    let mp = s.managed_plugins.clone().unwrap();
    let web = Served::start().await;
    let k = key(9);
    let v1 = version(
        "0.1.0",
        web.package("plugin.template", "0.1.0", ""),
        no_asks(),
    );
    let v2 = version(
        "0.2.0",
        web.package("plugin.template", "0.2.0", ""),
        no_asks(),
    );
    let index = |f: &dyn Fn(&mut Value)| {
        let mut l = listing(
            "plugin.template",
            "dana/hc-template",
            vec![v1.clone(), v2.clone()],
        );
        f(&mut l);
        community(vec![l])
    };
    web.publish("a", &index(&|_| {}), &k);
    add(&s, &web.url("a")).await;
    let (status, _) = install(&s, json!({ "id": "plugin.template", "source": "community", "version": "0.1.0", "accept_risk": true })).await;
    assert_eq!(status, StatusCode::OK);
    let notices = || async {
        apply_notices(&s).await;
        s.plugins.read().await["plugin.template"].notices.clone()
    };
    assert!(notices().await.is_empty());

    // The source withdraws the version installed here, as its withdraw.py
    // writes it: no packages left, the reason beside.
    let withdraw_v1 = |l: &mut Value| {
        l["versions"][0]["withdrawn"] = json!({ "reason": "It bricks dimmers on firmware 1.4.", "date": "2027-01-03", "artifacts": l["versions"][0]["artifacts"].clone() });
        l["versions"][0]["artifacts"] = json!([]);
    };
    web.publish("a", &index(&withdraw_v1), &k);
    sources.refresh("community", false).await.unwrap();
    let got = notices().await;
    assert_eq!(got.len(), 1);
    assert_eq!(
        (got[0].code.as_str(), got[0].level),
        (WITHDRAWN, hc_types::NoticeLevel::Warning)
    );
    assert!(got[0].message.contains("withdrew version 0.1.0 of this plugin on 2027-01-03: It bricks dimmers on firmware 1.4."), "{}", got[0].message);
    assert!(got[0]
        .remedy
        .as_deref()
        .unwrap()
        .contains("has not stopped or removed it"));
    // It names the version to move to.
    assert!(
        got[0]
            .remedy
            .as_deref()
            .unwrap()
            .contains("Update it to 0."),
        "{:?}",
        got[0].remedy
    );
    // Still installed, still on.
    let rec = mp.record("plugin.template").unwrap();
    assert_eq!((rec.version.as_str(), rec.enabled), ("0.1.0", true));
    // Not installed anew; the version that is not withdrawn is.
    let (status, body) = install(&s, json!({ "id": "plugin.template", "source": "community", "version": "0.1.0", "accept_risk": true })).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some(WITHDRAWN))
    );
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("It bricks dimmers"),
        "{body}"
    );
    let c = catalog(&s).await;
    assert_eq!(c["plugins"][0]["versions"].as_array().unwrap().len(), 1);
    assert_eq!(
        c["plugins"][0]["withdrawn_versions"]["0.1.0"]["date"],
        "2027-01-03"
    );
    // A plugin's own report of itself does not wipe the notice.
    assert!(crate::core_notice(WITHDRAWN) && crate::core_notice(SOURCE_GONE));

    // Every version withdrawn, one by one: the Catalog does not show it, and
    // says that, not that there is nothing for this computer.
    let withdraw_all = |l: &mut Value| {
        for v in l["versions"].as_array_mut().unwrap() {
            v["withdrawn"] = json!({ "reason": "Its cloud service closed.", "date": "2027-01-04" });
            v["artifacts"] = json!([]);
        }
    };
    web.publish("a", &index(&withdraw_all), &k);
    sources.refresh("community", false).await.unwrap();
    let c = catalog(&s).await;
    assert_eq!(c["plugins"], json!([]), "{c}");
    assert_eq!(c["hidden"][0]["code"], "all_withdrawn", "{c}");
    let why = c["hidden"][0]["reason"].as_str().unwrap();
    assert!(
        why.contains("withdrew every version of")
            && why.ends_with("on 2027-01-04: Its cloud service closed."),
        "{why}"
    );
    assert!(!why.contains("this computer"), "{why}");
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some(WITHDRAWN)),
        "{body}"
    );
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("withdrew every version of"),
        "{body}"
    );
    // The one installed here still says its own version was withdrawn.
    assert_eq!(notices().await.len(), 1);

    // The whole plugin withdrawn: said, listed as withdrawn, not installed.
    web.publish(
        "a",
        &index(&|l| {
            l["withdrawn"] = json!({ "reason": "Its author asked.", "date": "2027-01-04" })
        }),
        &k,
    );
    sources.refresh("community", false).await.unwrap();
    let got = notices().await;
    assert_eq!(got.len(), 1);
    assert!(
        got[0]
            .message
            .contains("withdrew this plugin on 2027-01-04: Its author asked."),
        "{}",
        got[0].message
    );
    let c = catalog(&s).await;
    assert_eq!(c["plugins"][0]["withdrawn"]["reason"], "Its author asked.");
    assert_eq!(c["plugins"][0]["versions"], json!([]));
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some(WITHDRAWN))
    );
    assert!(mp.record("plugin.template").is_some());

    // Put back: the notice goes.
    web.publish("a", &index(&|_| {}), &k);
    sources.refresh("community", false).await.unwrap();
    assert!(notices().await.is_empty());

    // The source turned off, then removed: the plugin stays and says it no
    // longer updates.
    sources.set_enabled("community", false).unwrap();
    let got = notices().await;
    assert_eq!((got.len(), got[0].code.as_str()), (1, SOURCE_GONE));
    assert!(got[0].message.contains("is turned off"));
    let res = delete_source(State(s.clone()), admin(), UrlPath("community".into())).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        json_of(res).await["plugins_kept"],
        json!(["plugin.template"])
    );
    let got = notices().await;
    assert_eq!((got.len(), got[0].code.as_str()), (1, SOURCE_GONE));
    assert!(got[0].message.contains("was removed from homeCore"));
    assert!(mp.record("plugin.template").is_some());
    let (status, body) = install(
        &s,
        json!({ "id": "plugin.template", "source": "community", "accept_risk": true }),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("no_such_source"))
    );
}

// ── The API ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn sources_are_an_admin_s_and_every_change_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let s = state(dir.path()).await;
    let web = Served::start().await;
    let k = key(9);
    web.publish("a", &community(vec![]), &k);
    let fp = fingerprint(&public(&k)).unwrap();
    let addr = |fingerprint: &str| {
        Json(SourceAddress {
            url: web.url("a"),
            fingerprint: fingerprint.into(),
        })
    };

    for role in [hc_auth::Role::User, hc_auth::Role::ReadOnly] {
        let user = || AuthUser(claims(role));
        let all = [
            list_sources(State(s.clone()), user()).await,
            preview_source(State(s.clone()), user(), addr("")).await,
            add_source(State(s.clone()), user(), addr(&fp)).await,
            patch_source(
                State(s.clone()),
                user(),
                UrlPath("community".into()),
                Json(SourcePatch {
                    enabled: Some(false),
                    accept_key: None,
                }),
            )
            .await,
            delete_source(State(s.clone()), user(), UrlPath("community".into())).await,
            refresh_source(State(s.clone()), user(), UrlPath("community".into()), None).await,
        ];
        for res in all {
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{role:?}");
        }
    }
    assert!(s.sources.clone().unwrap().is_empty());

    // homeCore's own, and the community plugins source on offer.
    let list = json_of(list_sources(State(s.clone()), admin()).await).await;
    assert_eq!(list["sources"].as_array().unwrap().len(), 1);
    assert_eq!(
        (
            list["sources"][0]["id"].as_str(),
            list["sources"][0]["removable"].as_bool()
        ),
        (Some("homecore"), Some(false))
    );
    assert_eq!(list["suggested"][0]["url"], COMMUNITY_URL);

    // No fingerprint, no source.
    let res = add_source(State(s.clone()), admin(), addr("")).await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        add_source(State(s.clone()), admin(), addr(&fp))
            .await
            .status(),
        StatusCode::CREATED
    );
    let res = add_source(State(s.clone()), admin(), addr(&fp)).await;
    assert_eq!(
        (
            res.status(),
            json_of(res).await["code"].as_str().map(str::to_string)
        ),
        (StatusCode::CONFLICT, Some("already_added".into()))
    );

    // homeCore's own cannot be removed or turned off.
    let res = delete_source(State(s.clone()), admin(), UrlPath("homecore".into())).await;
    assert_eq!(
        (
            res.status(),
            json_of(res).await["code"].as_str().map(str::to_string)
        ),
        (StatusCode::CONFLICT, Some("official".into()))
    );
    let res = patch_source(
        State(s.clone()),
        admin(),
        UrlPath("homecore".into()),
        Json(SourcePatch {
            enabled: Some(false),
            accept_key: None,
        }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);

    let res = patch_source(
        State(s.clone()),
        admin(),
        UrlPath("community".into()),
        Json(SourcePatch {
            enabled: Some(false),
            accept_key: None,
        }),
    )
    .await;
    assert_eq!(json_of(res).await["status"], "off");
    let res = patch_source(
        State(s.clone()),
        admin(),
        UrlPath("community".into()),
        Json(SourcePatch {
            enabled: Some(true),
            accept_key: None,
        }),
    )
    .await;
    assert_eq!(json_of(res).await["status"], "ok");
    let res = patch_source(
        State(s.clone()),
        admin(),
        UrlPath("community".into()),
        Json(SourcePatch {
            enabled: None,
            accept_key: None,
        }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let res = patch_source(
        State(s.clone()),
        admin(),
        UrlPath("nope".into()),
        Json(SourcePatch {
            enabled: Some(true),
            accept_key: None,
        }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // A refresh answers with the source, and what is wrong with it.
    web.put("/a/index.json", b"{}");
    let res = refresh_source(State(s.clone()), admin(), UrlPath("community".into()), None).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json_of(res).await["problem"]["code"], "bad_signature");
    assert_eq!(
        delete_source(State(s.clone()), admin(), UrlPath("community".into()))
            .await
            .status(),
        StatusCode::OK
    );

    let events = s
        .store
        .query_audit(&hc_state::AuditQuery {
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap();
    let mut seen: Vec<(String, bool)> = events
        .iter()
        .filter(|e| e.event_type.starts_with("source."))
        .map(|e| {
            (
                e.event_type.clone(),
                e.result == hc_state::AuditResult::Success,
            )
        })
        .collect();
    seen.sort();
    seen.dedup();
    for wanted in [
        ("source.added", true),
        ("source.added", false),
        ("source.turned_off", true),
        ("source.turned_on", true),
        ("source.turned_on", false),
        ("source.refreshed", false),
        ("source.removed", true),
    ] {
        assert!(
            seen.contains(&(wanted.0.to_string(), wanted.1)),
            "{wanted:?} not in {seen:?}"
        );
    }
}

/// The community plugins source's address is good only with the key homeCore knows;
/// any other source publishes its own.
#[test]
fn the_community_source_is_known_by_its_key() {
    assert!(fingerprint(COMMUNITY_KEY).is_ok());
    assert!(known_key(COMMUNITY_URL, COMMUNITY_KEY).is_ok());
    let other = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let no = known_key(COMMUNITY_URL, other).unwrap_err();
    assert_eq!(no.code, "bad_key");
    assert!(known_key("https://plugins.example/index.json", other).is_ok());
}
