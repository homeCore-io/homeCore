//! A homeCore with a source and plugin runtimes, for tests: here, and in
//! `hc-runtime-host`, whose end-to-end test installs a source's plugin onto a
//! real host against this (`--features test-support`).
//!
//! Everything is served from this machine on a port the system picks, and
//! every key is made in the test and gone with it. Never compiled into a
//! release.

use crate::auth_middleware::{PluginsRead, PluginsWrite};
use crate::registry::RegistryClient;
use crate::sources::Sources;
use crate::AppState;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A key nobody has seen before and nobody keeps.
pub fn throwaway_key() -> SigningKey {
    let mut seed = [0u8; 32];
    seed[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    seed[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    SigningKey::from_bytes(&seed)
}

pub(crate) fn admin() -> hc_auth::Claims {
    let role = hc_auth::Role::Admin;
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

async fn answer(res: Response) -> (StatusCode, Value) {
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24)
        .await
        .expect("the answer's body");
    let body =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    (status, body)
}

/// One thing in a package.
pub enum Packed<'a> {
    /// A file, with its mode.
    File(&'a str, &'a [u8], u32),
    /// A symbolic link and what it points at.
    Link(&'a str, &'a str),
    /// A named pipe: something that is neither file, folder nor link.
    Pipe(&'a str),
}

/// A `.tar.zst` of `entries`, as the build scripts make one.
pub fn tar_zst(entries: &[Packed]) -> Vec<u8> {
    let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap());
    for e in entries {
        let mut h = tar::Header::new_gnu();
        match e {
            Packed::File(name, bytes, mode) => {
                h.set_size(bytes.len() as u64);
                h.set_mode(*mode);
                h.set_cksum();
                tar.append_data(&mut h, name, *bytes).unwrap();
            }
            Packed::Link(name, to) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                h.set_mode(0o777);
                tar.append_link(&mut h, name, to).unwrap();
            }
            Packed::Pipe(name) => {
                h.set_entry_type(tar::EntryType::Fifo);
                h.set_size(0);
                h.set_mode(0o644);
                h.set_cksum();
                tar.append_data(&mut h, name, &[][..]).unwrap();
            }
        }
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// Files served from this machine: a source's index and its packages.
#[derive(Clone)]
pub struct Served {
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// How many times each path was asked for.
    asked: Arc<Mutex<HashMap<String, usize>>>,
    pub base: String,
}

impl Served {
    pub async fn start() -> Self {
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (served, counted) = (files.clone(), asked.clone());
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let (served, counted) = (served.clone(), counted.clone());
            async move {
                *counted
                    .lock()
                    .unwrap()
                    .entry(uri.path().to_string())
                    .or_default() += 1;
                match served.lock().unwrap().get(uri.path()) {
                    Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { files, asked, base }
    }

    pub fn put(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), bytes.to_vec());
    }

    /// How many times `path` was asked for.
    pub fn asked(&self, path: &str) -> usize {
        self.asked.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

/// A homeCore with one community plugins source, its own registry, and plugin
/// runtimes turned on.
pub struct Lab {
    pub state: AppState,
    pub served: Served,
    pub root: PathBuf,
    source_key: SigningKey,
    added: Mutex<bool>,
}

impl Lab {
    /// `interpreters` is what homeCore's own registry lists for runtimes
    /// (see [`Lab::interpreter`]); `official_ids` the plugins it lists.
    pub async fn start(root: &Path, interpreters: Vec<Value>, official_ids: &[&str]) -> Self {
        let store = hc_state::StateStore::open(
            root.join("state.redb").to_str().unwrap(),
            root.join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let config_plugins = root.join("config").join("plugins");
        let ctx = crate::plugin_install::InstallContext {
            plugins_dir: root.join("plugins"),
            config_plugins_dir: config_plugins.clone(),
            broker_host: "127.0.0.1".into(),
            broker_port: 1883,
            listed_topics: Vec::new(),
        };
        // homeCore's own registry: a signed file.
        let plugins: Vec<Value> = official_ids
            .iter()
            .map(|id| json!({ "id": id, "name": "Official", "versions": [] }))
            .collect();
        let index = serde_json::to_vec(
            &json!({ "schema": "1", "plugins": plugins, "interpreters": interpreters }),
        )
        .unwrap();
        let k = throwaway_key();
        std::fs::create_dir_all(root.join("registry")).unwrap();
        std::fs::write(root.join("registry/index.json"), &index).unwrap();
        std::fs::write(
            root.join("registry/index.json.sig"),
            b64(&k.sign(&index).to_bytes()),
        )
        .unwrap();
        let registry = Arc::new(RegistryClient::new(
            format!("file://{}", root.join("registry/index.json").display()),
            b64(k.verifying_key().as_bytes()),
        ));
        let state = AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24),
        ))
        .with_managed_plugins(Arc::new(crate::ManagedPluginStore::load(
            config_plugins.clone(),
        )))
        .with_plugin_install(Arc::new(ctx))
        .with_plugin_runtimes(hc_config::PluginRuntimesSection { enabled: true })
        .with_registry(registry)
        .with_sources(Arc::new(Sources::open_with(
            &config_plugins,
            &[],
            crate::sources::Policy {
                loopback_http: true,
            },
        )));
        Self {
            state,
            served: Served::start().await,
            root: root.to_path_buf(),
            source_key: throwaway_key(),
            added: Mutex::new(false),
        }
    }

    /// Serve homeCore's API on a port the system picks, for a runtime host
    /// to connect to. The address.
    pub async fn serve(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = crate::router(self.state.clone(), None);
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap()
        });
        base
    }

    /// An interpreter for homeCore's own registry: the archive is written
    /// under the lab's folder and listed by a `file://` address.
    pub fn interpreter(
        root: &Path,
        kind: &str,
        version: &str,
        series: &str,
        arch: &str,
        archive: &[u8],
    ) -> Value {
        let dir = root.join("registry");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{kind}-{version}-{arch}.tar.zst"));
        std::fs::write(&path, archive).unwrap();
        json!({
            "kind": kind, "version": version, "abi": series,
            "os": "linux", "arch": arch,
            "url": format!("file://{}", path.display()),
            "sha256": crate::registry::sha256_hex(archive),
            "size": archive.len(),
        })
    }

    /// Serve a package and give its listing in the source's index.
    pub fn package(&self, name: &str, bytes: &[u8], more: Value) -> Value {
        let path = format!("/releases/{name}");
        self.served.put(&path, bytes);
        let mut art = json!({
            "url": format!("{}{path}", self.served.base),
            "sha256": crate::registry::sha256_hex(bytes),
            "key_id": "community-1",
            "size": bytes.len(),
        });
        for (k, v) in more.as_object().cloned().unwrap_or_default() {
            art[k] = v;
        }
        art
    }

    /// One plugin's listing, as the community plugins source writes one.
    pub fn listing(id: &str, name: &str, versions: Vec<Value>) -> Value {
        json!({
            "id": id, "name": name,
            "description": "A plugin for a test.",
            "category": "Other",
            "versions": versions,
            "repo": "kim/hc-thing", "repo_id": 123456789,
            "publisher": "community:kim/hc-thing",
            "source": "open", "license": "MIT",
            "contact": "https://github.com/kim/hc-thing/issues",
            "listed": "2026-12-28",
        })
    }

    /// One version of a listing.
    pub fn version(v: &str, artifacts: Vec<Value>, asks: Value) -> Value {
        json!({
            "version": v, "min_core": "0.1.0",
            "published": "2026-12-28T10:00:00Z", "tag": format!("v{v}"),
            "asks": asks,
            "artifacts": artifacts,
        })
    }

    /// Publish the source's index, signed; the first time, add the source.
    /// `more` is merged into the index beside `plugins`.
    pub async fn publish_with(&self, plugins: Vec<Value>, more: Value) {
        let mut index = json!({
            "schema": "1",
            "source": {
                "id": "community", "name": "Community plugins",
                "url": "https://plugins.homecore.io", "key_id": "community-1",
            },
            "plugins": plugins,
        });
        for (k, v) in more.as_object().cloned().unwrap_or_default() {
            index[k] = v;
        }
        let bytes = serde_json::to_vec(&index).unwrap();
        self.served.put("/s/index.json", &bytes);
        self.served.put(
            "/s/index.json.sig",
            b64(&self.source_key.sign(&bytes).to_bytes()).as_bytes(),
        );
        self.served.put(
            "/s/pubkey.txt",
            b64(self.source_key.verifying_key().as_bytes()).as_bytes(),
        );
        let sources = self.state.sources.clone().unwrap();
        let first = !std::mem::replace(&mut *self.added.lock().unwrap(), true);
        if first {
            let url = format!("{}/s/index.json", self.served.base);
            let p = sources.preview(&url).await.expect("the source's preview");
            sources
                .add(&url, &p.fingerprint, "kim")
                .await
                .expect("added");
        } else {
            sources
                .refresh("community", false)
                .await
                .expect("read again");
        }
        crate::sources::apply_notices(&self.state).await;
    }

    pub async fn publish(&self, plugins: Vec<Value>) {
        self.publish_with(plugins, json!({})).await
    }

    /// Add a runtime as an admin does. The key is what the runtime is given.
    pub async fn add_runtime(
        &self,
        name: &str,
        kind: &str,
    ) -> hc_api_types::plugin_runtimes::ConnectionKey {
        let res = crate::plugin_runtime_handlers::add_runtime(
            State(self.state.clone()),
            PluginsWrite(admin()),
            Json(hc_api_types::plugin_runtimes::AddRuntimeRequest {
                name: name.into(),
                kind: kind.into(),
                homecore_url: "http://127.0.0.1:8080".into(),
                max_plugins: None,
            }),
        )
        .await
        .into_response();
        let (status, body) = answer(res).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        serde_json::from_value(body["details"].clone()).expect("the runtime's key")
    }

    /// Add a runtime that has already said what it runs on, with no host
    /// behind it. Its id.
    pub async fn runtime_said(&self, name: &str, kind: &str, platform: &str, arch: &str) -> String {
        let key = self.add_runtime(name, kind).await;
        let (platform, arch) = (platform.to_string(), arch.to_string());
        crate::plugin_runtimes::change_record(
            &self.state.store.plugin_runtimes(),
            &key.runtime_id,
            move |r| {
                r.abi = platform;
                r.arch = Some(arch);
                r.host_version = Some(crate::plugin_runtimes::SOURCE_MIN_HOST_VERSION.into());
            },
        )
        .unwrap()
        .expect("the runtime just added");
        key.runtime_id
    }

    /// The runtime's host is this version (`None`: it never said).
    pub fn runtime_is_version(&self, runtime_id: &str, version: Option<&str>) {
        let version = version.map(str::to_string);
        crate::plugin_runtimes::change_record(
            &self.state.store.plugin_runtimes(),
            runtime_id,
            move |r| r.host_version = version,
        )
        .unwrap()
        .expect("a runtime that was added");
    }

    /// `POST /plugins/install`.
    pub async fn install(&self, body: Value) -> (StatusCode, Value) {
        answer(
            crate::handlers::install_plugin(
                State(self.state.clone()),
                PluginsWrite(admin()),
                Json(body),
            )
            .await
            .into_response(),
        )
        .await
    }

    /// `GET /plugins`.
    pub async fn plugins(&self) -> Value {
        answer(
            crate::handlers::list_plugins(State(self.state.clone()), PluginsRead(admin()))
                .await
                .into_response(),
        )
        .await
        .1
    }

    /// `GET /plugins/{id}`: one plugin's own record.
    pub async fn plugin(&self, id: &str) -> (StatusCode, Value) {
        answer(
            crate::handlers::get_plugin(
                State(self.state.clone()),
                PluginsRead(admin()),
                AxPath(id.to_string()),
            )
            .await
            .into_response(),
        )
        .await
    }

    /// `PATCH /plugins/{id}`.
    pub async fn patch(&self, id: &str, body: Value) -> (StatusCode, Value) {
        answer(
            crate::handlers::patch_plugin(
                State(self.state.clone()),
                PluginsWrite(admin()),
                AxPath(id.to_string()),
                Json(body),
            )
            .await
            .into_response(),
        )
        .await
    }

    /// `DELETE /plugins/{id}`.
    pub async fn uninstall(&self, id: &str) -> (StatusCode, Value) {
        answer(
            crate::handlers::deregister_plugin(
                State(self.state.clone()),
                PluginsWrite(admin()),
                AxPath(id.to_string()),
                axum::extract::Query(crate::handlers::UninstallQuery::default()),
            )
            .await
            .into_response(),
        )
        .await
    }

    /// `GET /plugins/{id}/icon`: the status and the picture.
    pub async fn icon(&self, id: &str, theme: Option<&str>) -> (StatusCode, Vec<u8>) {
        let res = crate::plugin_icon::get_plugin_icon(
            State(self.state.clone()),
            crate::auth_middleware::PluginsRead(admin()),
            AxPath(id.to_string()),
            axum::extract::Query(crate::plugin_icon::IconQuery {
                theme: theme.map(str::to_string),
                source: None,
            }),
            axum::http::HeaderMap::new(),
        )
        .await
        .into_response();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    /// `GET /plugins/registry`: the Catalog.
    pub async fn catalog(&self) -> Value {
        answer(
            crate::handlers::browse_registry(State(self.state.clone()), PluginsRead(admin()))
                .await
                .into_response(),
        )
        .await
        .1
    }

    /// Put a plugin in homeCore's list as running, as one that registered
    /// over MQTT would be. A hosted plugin is only listed once it has.
    pub async fn registered(&self, plugin_id: &str) {
        let mut rec =
            crate::PluginRecord::managed_seed(plugin_id.to_string(), None, None, true, None);
        rec.managed = false;
        rec.status = "active".into();
        self.state
            .plugins
            .write()
            .await
            .insert(plugin_id.to_string(), rec);
    }

    /// The placement of a plugin, if it is on a runtime.
    pub fn placement(
        &self,
        plugin_id: &str,
    ) -> Option<hc_state::plugin_runtime_store::PlacementRecord> {
        self.state
            .store
            .plugin_runtimes()
            .placement_of(plugin_id)
            .unwrap()
    }
}
