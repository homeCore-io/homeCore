//! `hc-api` — axum HTTP + WebSocket API server.

use anyhow::{Context, Result};
use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{delete, get, patch, post, put},
    Router,
};

use hc_auth::JwtService;
use hc_core::RuleSet;
use hc_core::{CalendarHandle, EventBus};
use hc_mqtt_client::PublishHandle;
use hc_state::StateStore;
use ipnet::IpNet;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

pub mod admin_uds;
pub mod alert_handlers;
pub mod api_key_handlers;
pub mod audit;
pub mod audit_handlers;
pub mod auth_handlers;
pub mod auth_middleware;
pub mod backup;
pub mod broker_handlers;
pub mod change_audit;
mod config_secrets;
pub mod config_writer;
mod device_action_roles;
pub mod diagnostics;
pub mod display_handlers;
pub mod event_access;
pub mod event_log;
pub mod group_store;
pub mod handlers;
pub mod host_stats;
pub mod install_progress;
pub mod logs;
pub mod managed_modes;
pub mod managed_plugins;
pub mod management_rpc;
pub mod metrics;
pub mod mode_definition_store;
pub mod mosquitto_logins;
pub mod mqtt_logins;
pub mod pinned_cache;
pub mod placement;
pub mod plugin_access;
pub mod plugin_config_store;
pub mod plugin_config_watcher;
pub mod plugin_icon;
pub mod plugin_install;
pub mod plugin_layout;
pub mod plugin_runtime_handlers;
pub mod plugin_runtimes;
pub mod profile_handlers;
pub mod rate_limit;
pub mod registry;
pub mod room_lights_handlers;
pub mod rotation_handlers;
pub mod rule_file_store;
pub mod source_runtime;
pub mod sources;
pub mod streaming;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod topic_access;
pub mod ws;

use auth_middleware::require_auth;
use backup::BackupPaths;
use event_log::EventLog;
use group_store::{GroupStore, RuleGroup};
use logs::LogStreamState;
pub use managed_plugins::{ManagedPluginStore, ManagedRecord};
use metrics::MetricsCollector;
pub use plugin_config_store::PluginConfigStore;
pub use plugin_config_watcher::PluginConfigWatcher;
pub use plugin_install::{InstallContext, InstalledPlugin};
use rule_file_store::RuleFileStore;

/// Runtime command sent to a plugin supervisor task.
#[derive(Debug)]
pub enum PluginCommand {
    Start,
    Stop,
    Restart,
    /// Its settings changed: relaunch it if it is running so it reads them.
    /// A stopped plugin stays stopped and reads them when it next starts.
    Reload,
    /// Relaunch it if core is running it; a stopped plugin stays stopped.
    /// What core sends by itself (the knocked-off restart), so it never
    /// starts a plugin the operator stopped, disabled or removed.
    RestartIfRunning,
}

/// Per-plugin command sender, indexed by plugin_id.
pub type PluginCommandChannels =
    Arc<RwLock<HashMap<String, tokio::sync::mpsc::Sender<PluginCommand>>>>;

/// Registered plugin record stored in-memory.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PluginRecord {
    pub plugin_id: String,
    pub registered_at: chrono::DateTime<chrono::Utc>,
    /// "active" | "offline" | "stopped" | "starting" | "not_responding" (running
    /// but not heard from: core restarts it)
    pub status: String,
    /// Whether this plugin is enabled in homecore.toml.
    #[serde(default)]
    pub enabled: bool,
    /// true = locally-launched child process; false = remote (MQTT only).
    #[serde(default)]
    pub managed: bool,
    /// Filesystem path to the plugin's config file (local plugins only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    /// Filesystem path to the plugin binary (local plugins only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    /// Last heartbeat received from plugin (via MQTT management channel).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat: Option<chrono::DateTime<chrono::Utc>>,
    /// Timestamp of the most recent (re)start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_restart: Option<chrono::DateTime<chrono::Utc>>,
    /// Number of restarts since homecore started.
    #[serde(default)]
    pub restart_count: u32,
    /// When the current run started (for uptime calculation).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_started: Option<chrono::DateTime<chrono::Utc>>,
    /// Number of devices registered by this plugin.
    #[serde(default)]
    pub device_count: u32,
    /// Current log level if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
    /// Self-reported plugin version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Plugin has responded to the management protocol (heartbeat, etc.).
    #[serde(default)]
    pub supports_management: bool,
    /// Conditions the plugin is reporting about itself, refreshed wholesale on
    /// every heartbeat.
    ///
    /// `status` says whether the process is alive; this says whether it can
    /// actually do its job. A plugin can be `active` and completely unable to
    /// function — an Ecowitt receiver bound to loopback heartbeats happily
    /// while every gateway upload is dropped — and before this the only trace
    /// was a startup line in the log.
    ///
    /// Empty for plugins on SDKs predating notices, which is indistinguishable
    /// from "nothing to report" and needs no special handling.
    #[serde(default)]
    pub notices: Vec<hc_types::PluginNotice>,
    /// Capability manifest last published on
    /// `homecore/plugins/{id}/capabilities`. `None` until the plugin
    /// publishes, or if the published manifest failed to decode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<hc_types::Capabilities>,
    /// JSON Schema for the plugin's operator config, carried on the capability
    /// manifest. Drives the config editor's typed form; `None` → raw-TOML
    /// fallback. Not shown in the plugin list — served at
    /// `GET /plugins/:id/config/schema`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<serde_json::Value>,
    /// The plugin's own config *descriptor* — an expressive description of its
    /// configuration (sections, field kinds, conditionals, data sources) that
    /// the editor renders directly. Also carried on the capability manifest.
    /// `None` → the client auto-derives a baseline descriptor from
    /// `config_schema`. Served at `GET /plugins/:id/config/descriptor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_descriptor: Option<serde_json::Value>,
    /// The plugin's own screens, from the same manifest: which UI build the
    /// running plugin carries and where it goes. Served to anyone who can see
    /// devices at `GET /plugins/ui`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<hc_types::plugin_ui::PluginUi>,
    /// Installed artifact version, for plugins added from the registry/managed
    /// store (distinct from the SDK-reported `version`). Drives "update available".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    /// Whether homeCore keeps it to its own folder when it runs
    /// (`hc-sandbox`): on by default for a package that is not homeCore's
    /// own, and an admin's to turn off. Since core 0.3.26.
    #[serde(default)]
    pub contained: bool,
    /// What is in force for the run that last started, on this machine's
    /// kernel. `None` when it is not contained, or has not started.
    #[serde(default)]
    pub containment: Option<Containment>,
    /// What its package asks for beyond its own folder.
    #[serde(default)]
    pub asks: PluginAsks,
}

/// What containment enforces on this machine, so a screen can be honest
/// about it: an older kernel limits files and not listening.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Containment {
    /// Files and folders are limited to the plugin's own.
    pub files: bool,
    /// Listening on TCP ports is limited to the ones it asks for.
    pub listening: bool,
}

/// What a plugin's package asks for beyond its own folder. An admin sees
/// these before installing; a contained plugin gets these and no more.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginAsks {
    /// TCP ports it listens on; `0` is "a free port the system picks".
    #[serde(default)]
    pub listen: Vec<u16>,
    /// Device files it opens (`/dev/ttyUSB0`).
    #[serde(default)]
    pub devices: Vec<String>,
}

/// The notice homeCore puts on a contained plugin it could not contain, and
/// so did not start.
pub const CANNOT_CONTAIN: &str = "cannot_contain";

/// Whether a notice on a running plugin is one homeCore itself put there,
/// which the plugin's own report of itself must not wipe.
fn core_notice(code: &str) -> bool {
    code == plugin_layout::NOT_MOVED || code == sources::WITHDRAWN || code == sources::SOURCE_GONE
}

/// The volatile half of a [`PluginRecord`] — everything a live view needs to
/// stay current, and nothing that never changes.
///
/// `GET /plugins` inlines `capabilities`, `config_schema` and
/// `config_descriptor` for every plugin. On a three-plugin house that is 42 KB
/// per call, ~95% of it static and already served by
/// `/plugins/:id/{capabilities,config/schema,config/descriptor}`. A client that
/// polls to keep a device count fresh was re-downloading all of it every few
/// seconds, and the cost grows with the number of plugins installed.
///
/// Deliberately a superset of what the web client builds a plugin entry from,
/// so a poller can rebuild its whole list from this and never need the fat
/// endpoint at all. Adding a field here is cheap; adding a *large* one defeats
/// the purpose.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PluginStatus {
    pub plugin_id: String,
    pub registered_at: chrono::DateTime<chrono::Utc>,
    pub status: String,
    pub enabled: bool,
    pub managed: bool,
    pub device_count: u32,
    pub restart_count: u32,
    pub supports_management: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_restart: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_started: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    /// Carried because the config editor keys off it; it is one short string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    /// The reason this endpoint is worth polling at all — see
    /// [`PluginRecord::notices`].
    #[serde(default)]
    pub notices: Vec<hc_types::PluginNotice>,
    /// Two short fields a list needs for its "not contained" badge; see
    /// [`PluginRecord::contained`].
    #[serde(default)]
    pub contained: bool,
    #[serde(default)]
    pub containment: Option<Containment>,
}

impl From<&PluginRecord> for PluginStatus {
    fn from(r: &PluginRecord) -> Self {
        Self {
            plugin_id: r.plugin_id.clone(),
            registered_at: r.registered_at,
            status: r.status.clone(),
            enabled: r.enabled,
            managed: r.managed,
            device_count: r.device_count,
            restart_count: r.restart_count,
            supports_management: r.supports_management,
            last_heartbeat: r.last_heartbeat,
            last_restart: r.last_restart,
            uptime_started: r.uptime_started,
            log_level: r.log_level.clone(),
            version: r.version.clone(),
            installed_version: r.installed_version.clone(),
            config_path: r.config_path.clone(),
            notices: r.notices.clone(),
            contained: r.contained,
            containment: r.containment,
        }
    }
}

impl PluginRecord {
    /// A seed record for a locally-managed plugin, before it registers/starts —
    /// used when a plugin is installed at runtime so it shows in the list
    /// immediately (supervisor status updates are update-only).
    pub fn managed_seed(
        plugin_id: String,
        config_path: Option<String>,
        binary_path: Option<String>,
        enabled: bool,
        installed_version: Option<String>,
    ) -> Self {
        Self {
            plugin_id,
            registered_at: chrono::Utc::now(),
            status: if enabled { "starting" } else { "stopped" }.into(),
            enabled,
            managed: true,
            config_path,
            binary_path,
            last_heartbeat: None,
            last_restart: None,
            restart_count: 0,
            uptime_started: None,
            device_count: 0,
            log_level: None,
            version: None,
            supports_management: false,
            notices: Vec::new(),
            capabilities: None,
            config_schema: None,
            config_descriptor: None,
            ui: None,
            installed_version,
            contained: false,
            containment: None,
            asks: PluginAsks::default(),
        }
    }

    /// Take containment and what the package asks for from the installed
    /// record: what the supervisor reads when it starts the plugin.
    pub fn contain_as(&mut self, rec: &managed_plugins::ManagedRecord) {
        self.contained = rec.contained;
        self.asks = PluginAsks {
            listen: rec.listen.clone(),
            devices: rec.devices.clone(),
        };
        if !rec.contained {
            self.containment = None;
        }
    }
}

/// A plugin's files over its management channel, for a rule's Notify step
/// to fetch a picture with (`hc_core::pictures`).
pub struct PluginFilesRpc {
    pub rpc: management_rpc::ManagementRpc,
    pub store: StateStore,
}

impl hc_core::pictures::PluginFiles for PluginFilesRpc {
    fn fetch(&self, device_id: &str, path: &str) -> hc_core::pictures::FetchFuture {
        let (rpc, store) = (self.rpc.clone(), self.store.clone());
        let (device, path) = (device_id.to_string(), path.to_string());
        Box::pin(async move {
            let plugin = store
                .get_device(&device)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no device {device}"))?
                .plugin_id;
            handlers::fetch_plugin_file_with(&rpc, &plugin, "plugin_file", &path)
                .await
                .map_err(|(status, body)| anyhow::anyhow!("{status}: {body}"))
        })
    }
}

/// Shared state injected into every handler via axum's `State` extractor.
#[derive(Clone)]
pub struct AppState {
    pub store: StateStore,
    pub event_bus: EventBus,
    /// Raw `Event::MqttMessage` bus. The SSE bridge for plugin streaming
    /// actions needs this because stream events are plain MQTT publishes
    /// on `homecore/plugins/{id}/commands/{rid}/events` — they never get
    /// converted into typed events on `event_bus`. In production this is
    /// `internal_bus`; in tests with a single merged bus it's a clone of
    /// `event_bus`.
    pub raw_bus: EventBus,
    pub publish: Option<PublishHandle>,
    /// Live source rule set exactly as authored on disk/API input.
    pub source_rules_handle: Option<Arc<RuleSet>>,
    /// Live rule set — source of truth for the rule engine and all API reads.
    /// Updated atomically by the API and by the hot-reload watcher.
    /// This handle contains compiled rules with device references resolved to
    /// concrete device IDs for execution.
    pub rules_handle: Option<Arc<RuleSet>>,
    /// Write-through file store for automation rules.
    pub rule_file_store: Option<RuleFileStore>,
    /// In-memory plugin registry (plugin_id → record).
    pub plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
    /// JWT service for issuing and validating tokens.
    pub jwt: Arc<JwtService>,
    /// Bounded ring buffer of recent events for GET /events.
    pub event_log: EventLog,
    /// IP/CIDR ranges that bypass JWT authentication and receive Admin access.
    pub whitelist: Arc<Vec<IpNet>>,
    /// IP/CIDR ranges allowed to scrape `GET /api/v1/metrics`. Separate from
    /// the auth whitelist because Prometheus scrapers can't set Authorization
    /// headers, and the policy "who may bypass auth" is not the same as
    /// "who may scrape metrics". Empty (default) means the endpoint is locked
    /// down — every caller gets 403.
    pub metrics_whitelist: Arc<Vec<IpNet>>,
    /// `[auth] trusted_proxies`: the reverse proxies and UI servers whose
    /// `X-Forwarded-For` names the caller a sign-in is counted under
    /// (`rate_limit::client_ip`). It grants nothing, and never decides
    /// `whitelist`. Empty (the default): the header is never read.
    pub trusted_proxies: Arc<Vec<IpNet>>,
    /// UIDs allowed to connect to the admin UDS listener. Empty = "only the
    /// homecore service UID", which is resolved and added by main.rs at
    /// startup. Checked defensively after filesystem perms so a misconfigured
    /// socket mode can't silently grant admin access to every local user.
    pub uds_allowed_uids: Arc<std::collections::HashSet<u32>>,
    /// Refresh-token lifetime in days. Set at startup from
    /// `[auth].refresh_token_expiry_days`. Default 30.
    pub refresh_token_expiry_days: u64,
    /// Sign-ins ended (signed out, or ended from another), by session id,
    /// with when. An access token naming one is refused, so ending a session
    /// takes effect at once rather than when its token expires. Kept for one
    /// access-token lifetime; rebuilt from the token store at startup
    /// ([`AppState::load_ended_sessions`]).
    pub ended_sessions: Arc<std::sync::RwLock<HashMap<uuid::Uuid, chrono::DateTime<chrono::Utc>>>>,
    /// Path to `config/modes.toml` — used by mode API handlers.
    pub modes_path: Option<Arc<std::path::PathBuf>>,
    /// Log streaming state (broadcast channel + ring buffer).
    /// None when the log streaming feature is not configured.
    pub log_stream: Option<LogStreamState>,
    /// Warnings and errors kept on disk across restarts, for
    /// `GET /logs?persisted=true` (core 0.1.133). `None` in tests.
    pub warn_log: Option<hc_logging::WarnFile>,
    /// Prometheus metrics collector — counters updated by background task,
    /// gauges refreshed on every `/metrics` scrape.
    pub metrics: std::sync::Arc<MetricsCollector>,
    /// File paths required to produce a backup archive.
    pub backup_paths: Option<Arc<BackupPaths>>,

    /// The notification channels, so an operator can prove one works.
    ///
    /// The rule executor owns the same service; this is a second handle to it,
    /// not a second service — a test that went through a different instance
    /// would prove nothing about the one that actually delivers.
    pub notify: Option<Arc<hc_notify::NotificationService>>,
    /// Wall-clock time the server started, for uptime calculation.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// Per-rule ring buffer of recent evaluation results; provided by the rule engine.
    pub fire_history: Option<hc_core::FireHistoryHandle>,
    /// The rule engine's hub variables, for `GET /automations/variables`.
    pub hub_vars: Option<hc_core::engine::HubVars>,
    /// Rules paused by other rules, for `GET /automations/paused`.
    pub pauses: Option<hc_core::engine::Pauses>,
    /// Named rule groups (id, name, description, rule_ids).
    pub rule_groups: Option<Arc<RwLock<Vec<RuleGroup>>>>,
    /// Persistent store for rule groups (groups.json in rules dir).
    pub group_store: Option<Arc<GroupStore>>,
    /// Live calendar store — loaded `.ics` files with expanded events.
    /// `None` when no calendar directory is configured.
    pub calendar: Option<CalendarHandle>,
    /// Absolute path to the calendar directory (for fetch/delete operations).
    pub calendar_dir: Option<Arc<std::path::PathBuf>>,
    /// RRULE expansion window in days (for re-parse after fetch).
    pub calendar_expansion_days: u32,
    /// Per-plugin command channels for start/stop/restart (local plugins only).
    pub plugin_commands: PluginCommandChannels,
    /// Runtime-mutable managed-plugin store (`config/plugins/managed.toml`).
    /// Uninstall tombstones ids here so they stay removed across restarts.
    /// `None` in tests / when unconfigured.
    pub managed_plugins: Option<Arc<ManagedPluginStore>>,
    /// Where + how to install plugins (paths + broker coords). `None` in tests.
    pub plugin_install: Option<Arc<InstallContext>>,
    /// Sends a freshly-installed plugin to the supervisor for dynamic activation
    /// (no restart). Wired to a listener in `main.rs`. `None` in tests.
    pub plugin_spawn: Option<tokio::sync::mpsc::Sender<InstalledPlugin>>,
    /// Client for the remote signed plugin registry. `None` when `[registry]`
    /// isn't configured (browse/registry-install then return 503).
    pub registry: Option<Arc<registry::RegistryClient>>,
    /// The other plugin sources an admin added, and their pinned keys.
    pub sources: Option<Arc<sources::Sources>>,
    /// Policy for who may enroll as a plugin runtime. Carried on state rather
    /// than read per-request so the gate cannot drift from what the
    /// Configuration screen shows. The records themselves live in `store`.
    pub plugin_runtimes_config: Arc<hc_config::PluginRuntimesSection>,
    /// How core reaches the broker as itself, to push a removed runtime and its
    /// plugins off at once. `None` in tests, where nothing is connected.
    pub mqtt_takeover: Option<Arc<hc_mqtt_client::MqttClientConfig>>,
    /// MQTT management RPC for remote plugin config/commands.
    pub management_rpc: Option<management_rpc::ManagementRpc>,
    /// Handle for runtime log level changes.
    pub log_level_handle: Option<hc_logging::LogLevelHandle>,
    /// Version reported by `/health`, `/system/status`, and the
    /// `/system/versions` non-appliance fallback. Defaults to this
    /// crate's `CARGO_PKG_VERSION`, which is fine for tests but is
    /// hc-api's version, not the binary's. Production `main.rs` MUST
    /// override via `with_homecore_version(env!("CARGO_PKG_VERSION"))`
    /// — that's homecore's binary version. See HEALTH-VERSION-SOURCE-1
    /// in `release_0_1_4.md` for the fragility this works around.
    pub homecore_version: &'static str,
    /// `[storage] history_retention_days`: how many days of device history
    /// are kept, 0 for all of it. Reported by `/system/status`, so an app can
    /// say why a chart further back than that is empty.
    pub history_retention_days: u32,
    /// Live registry of WebSocket connections (events_stream +
    /// logs_stream). Backs `GET /api/v1/ws/connections` so an operator
    /// can distinguish "one looping client" from "many churning
    /// clients" during a reconnect storm. OPS-1 piece 3.
    pub ws_connections: ws::WsConnections,
    /// Active streaming requests. Concurrency enforcement +
    /// plugin-offline / timeout injection hang off this.
    pub streaming_registry: streaming::StreamingRegistry,
    /// In-process event cache per streaming request_id. The SSE handler
    /// replays cached events to subscribers that connect after emission
    /// began (common for fast actions — the HTTP accept→open round-trip
    /// is longer than the whole action).
    pub stream_cache: streaming::StreamCache,
    /// Live battery watcher config — `Some` when the watcher is enabled.
    /// Read by `GET /system/battery_settings`. Holding the sender here keeps
    /// open the option of a future `PATCH` updating thresholds at runtime.
    pub battery_config:
        Option<Arc<tokio::sync::watch::Sender<hc_core::battery_watcher::BatteryConfig>>>,
    /// The alert engine's active alerts (H4) — `None` when it isn't running.
    pub alerts: Option<hc_core::alerts::AlertsHandle>,
    /// The embedded broker's connections, knock-offs and deny list (core
    /// 0.1.133). `None` with an external broker: `/broker/*` answers 503.
    pub broker: Option<broker_handlers::BrokerState>,
    /// Temperatures core converted to °C as they arrived, for the vocabulary check.
    pub unit_conversions: hc_core::unit_ingest::Conversions,
    /// Path to homecore.toml — used by handlers that need to write
    /// runtime changes back to disk (currently the plugin
    /// enable/disable toggle persists via this). `None` if hc-core
    /// was started in a way that didn't surface a config path.
    pub homecore_config_path: Option<Arc<std::path::PathBuf>>,
    /// The ecosystem profiles, for Settings › Devices over MQTT. `None` when
    /// homeCore was started without them (tests).
    pub profiles: Option<Arc<hc_core::profiles::ProfileSet>>,
    /// Logins for devices that connect to the broker themselves.
    pub mqtt_logins: Option<Arc<mqtt_logins::DeviceLogins>>,
    /// With an external Mosquitto: core's logins kept there (runtimes and
    /// device logins are put in when made, since core keeps only hashes).
    pub mosquitto_logins: Option<Arc<mosquitto_logins::MosquittoLogins>>,
    /// Sender on the graceful-shutdown channel. Held by AppState so
    /// the `POST /system/restart` handler can request a clean exit;
    /// the runtime supervisor (systemd / docker / hand-rolled) is
    /// expected to spawn the process again.
    pub shutdown_tx: Option<Arc<tokio::sync::watch::Sender<bool>>>,
    /// Set by `POST /system/restart` before it signals shutdown, so the
    /// process can exit with [`RESTART_EXIT_CODE`] instead of 0. A stop by
    /// signal leaves it false.
    pub restart_requested: Arc<std::sync::atomic::AtomicBool>,
}

/// The exit status after `POST /system/restart`: EX_TEMPFAIL. A supervisor
/// restarts on it under `Restart=on-failure` (systemd), `KeepAlive` (launchd)
/// or any docker restart policy, where a clean exit of 0 would leave homeCore
/// stopped. A stop by signal still exits 0.
pub const RESTART_EXIT_CODE: i32 = 75;

/// A plugin is back: `plugin_status_changed` to `active`, so a screen showing
/// it offline or starting needn't poll to see it return.
fn announce_back(
    bus: &EventBus,
    plugin_id: &str,
    timestamp: chrono::DateTime<chrono::Utc>,
    previous_status: String,
) {
    let _ = bus.publish(hc_types::event::Event::PluginStatusChanged {
        timestamp,
        plugin_id: plugin_id.to_string(),
        status: "active".into(),
        previous_status,
    });
}

/// The copies of one plugin heard from, for the registry: which are beating,
/// and whether one has just said it is stopping.
#[derive(Default)]
struct Copies {
    instances: hc_core::plugin_identity::Instances,
    /// When a copy's stopping heartbeat came; its `offline` follows at once.
    left: Option<chrono::DateTime<chrono::Utc>>,
}

/// How long after a stopping heartbeat an `offline` is taken to be that
/// copy's goodbye. They are sent one after the other; a stop takes 2 s at
/// most.
const GOODBYE_FOLLOWS_WITHIN: chrono::Duration = chrono::Duration::seconds(10);

impl Copies {
    /// A copy's last heartbeat, saying it is stopping.
    fn leaving(
        &mut self,
        instance: &hc_types::plugin_instance::PluginInstance,
        at: chrono::DateTime<chrono::Utc>,
    ) {
        self.instances.leave(instance);
        self.left = Some(at);
    }

    /// An `offline` arrived at `now`. Whether it is the goodbye of a copy
    /// that said it was stopping while another copy still beats, so the
    /// plugin itself runs on. An `offline` with no stopping heartbeat before
    /// it (an older SDK, a Last Will) is always the plugin's.
    fn another_runs_on(&mut self, now: chrono::DateTime<chrono::Utc>) -> bool {
        let said = self
            .left
            .take()
            .is_some_and(|at| now - at <= GOODBYE_FOLLOWS_WITHIN);
        said && self.instances.any_running(now)
    }
}

/// The log level a plugin's config file starts it at (`[logging] level`),
/// for its record before it says anything itself.
pub fn configured_log_level(path: impl AsRef<std::path::Path>) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let doc: toml::Value = toml::from_str(&text).ok()?;
    doc.get("logging")?
        .get("level")?
        .as_str()
        .map(str::to_string)
}

/// Subscribe to `event_bus` and mirror `PluginRegistered`,
/// `PluginHeartbeat`, `PluginOffline`, and `PluginCapabilities` events
/// into the shared `plugins` map.
///
/// **Call this BEFORE plugins are spawned.** Plugins publish their retained
/// capability manifest on CONNACK; the MQTT retained delivery → state_bridge
/// → pub_bus chain happens during plugin startup, well before
/// `AppState::new_with_plugins` is built. If this listener is spawned only
/// inside the AppState constructor, the initial manifest events fire while
/// it has no subscriber and are lost forever (tokio broadcast does not
/// replay history on late subscribe).
pub fn spawn_plugin_registry_listener(
    event_bus: EventBus,
    plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
) {
    let mut rx = event_bus.subscribe();
    tokio::spawn(async move {
        // Which copies of each plugin are beating, to tell one of two
        // leaving from the plugin stopping.
        let mut copies: HashMap<String, Copies> = HashMap::new();
        loop {
            match rx.recv().await {
                Ok(hc_types::event::Event::PluginRegistered {
                    plugin_id,
                    timestamp,
                }) => {
                    let mut map = plugins.write().await;
                    let rec = map
                        .entry(plugin_id.clone())
                        .or_insert_with(|| PluginRecord {
                            plugin_id: plugin_id.clone(),
                            registered_at: timestamp,
                            status: "active".into(),
                            enabled: false,
                            managed: false,
                            config_path: None,
                            binary_path: None,
                            last_heartbeat: None,
                            last_restart: None,
                            restart_count: 0,
                            uptime_started: None,
                            device_count: 0,
                            log_level: None,
                            version: None,
                            supports_management: false,
                            capabilities: None,
                            config_schema: None,
                            config_descriptor: None,
                            ui: None,
                            notices: Vec::new(),
                            installed_version: None,
                            contained: false,
                            containment: None,
                            asks: PluginAsks::default(),
                        });
                    rec.registered_at = timestamp;
                    // A plugin core runs is active when it says so itself, by
                    // its heartbeat: a registration can be a retained copy from
                    // its last run, and took a plugin that never connected for
                    // a running one.
                    if !rec.managed {
                        let prev = std::mem::replace(&mut rec.status, "active".into());
                        if prev != "active" {
                            announce_back(&event_bus, &plugin_id, timestamp, prev);
                        }
                    }
                }
                Ok(hc_types::event::Event::PluginOffline {
                    plugin_id,
                    timestamp,
                }) => {
                    // The goodbye of a copy that said it was stopping, while
                    // another copy of the plugin still beats: the plugin
                    // runs on.
                    if copies
                        .get_mut(&plugin_id)
                        .is_some_and(|c| c.another_runs_on(timestamp))
                    {
                        info!(
                            plugin_id = %plugin_id,
                            "A copy of {plugin_id} stopped and said so, and another copy of it is still running: the plugin stays active"
                        );
                        continue;
                    }
                    let mut map = plugins.write().await;
                    if let Some(rec) = map.get_mut(&plugin_id) {
                        // Only a running plugin goes offline. One starting, or
                        // stopped on purpose, keeps saying so, whatever a
                        // retained goodbye from an earlier run says.
                        if matches!(rec.status.as_str(), "active" | "not_responding") {
                            let prev = std::mem::replace(&mut rec.status, "offline".into());
                            let _ =
                                event_bus.publish(hc_types::event::Event::PluginStatusChanged {
                                    timestamp,
                                    plugin_id: plugin_id.clone(),
                                    status: "offline".into(),
                                    previous_status: prev,
                                });
                        }
                    }
                }
                Ok(hc_types::event::Event::PluginHeartbeat {
                    plugin_id,
                    timestamp,
                    version,
                    sdk_version: _,
                    uptime_secs,
                    device_count,
                    notices,
                    instance,
                    stopping,
                }) => {
                    let copy = copies.entry(plugin_id.clone()).or_default();
                    if stopping {
                        // Its last beat, before its `offline`: that copy is
                        // leaving. Not a sign of life, so nothing it says is
                        // taken and an offline plugin stays offline.
                        copy.leaving(&instance, timestamp);
                        continue;
                    }
                    copy.instances.beat(&instance, timestamp);
                    let mut map = plugins.write().await;
                    let rec = map
                        .entry(plugin_id.clone())
                        .or_insert_with(|| PluginRecord {
                            plugin_id: plugin_id.clone(),
                            registered_at: timestamp,
                            status: "active".into(),
                            enabled: false,
                            managed: false,
                            config_path: None,
                            binary_path: None,
                            last_heartbeat: None,
                            last_restart: None,
                            restart_count: 0,
                            uptime_started: None,
                            device_count: 0,
                            log_level: None,
                            version: None,
                            supports_management: false,
                            capabilities: None,
                            config_schema: None,
                            config_descriptor: None,
                            ui: None,
                            notices: Vec::new(),
                            installed_version: None,
                            contained: false,
                            containment: None,
                            asks: PluginAsks::default(),
                        });
                    rec.last_heartbeat = Some(timestamp);
                    rec.supports_management = true;
                    // Replace wholesale rather than merge: the heartbeat is the
                    // plugin's current belief, so a condition it stops
                    // reporting has cleared and must disappear.
                    // Except what core itself says about the plugin for the
                    // whole run, which no heartbeat knows of.
                    let cores: Vec<_> = rec
                        .notices
                        .iter()
                        .filter(|n| core_notice(&n.code))
                        .cloned()
                        .collect();
                    rec.notices = notices;
                    rec.notices.retain(|n| !core_notice(&n.code));
                    rec.notices.extend(cores);
                    if let Some(v) = version {
                        rec.version = Some(v);
                    }
                    if let Some(u) = uptime_secs {
                        rec.uptime_started = Some(started_at(rec.uptime_started, timestamp, u));
                    }
                    if let Some(d) = device_count {
                        rec.device_count = d;
                    }
                    if matches!(
                        rec.status.as_str(),
                        "offline" | "starting" | "not_responding"
                    ) {
                        let prev = std::mem::replace(&mut rec.status, "active".into());
                        announce_back(&event_bus, &plugin_id, timestamp, prev);
                    }
                }
                Ok(hc_types::event::Event::PluginCapabilities {
                    plugin_id,
                    timestamp,
                    capabilities,
                    config_schema,
                    config_descriptor,
                    // Kept by the alert engine, which is what reads them.
                    alert_kinds: _,
                    ui,
                }) => {
                    let mut map = plugins.write().await;
                    let rec = map
                        .entry(plugin_id.clone())
                        .or_insert_with(|| PluginRecord {
                            plugin_id: plugin_id.clone(),
                            registered_at: timestamp,
                            status: "active".into(),
                            enabled: false,
                            managed: false,
                            config_path: None,
                            binary_path: None,
                            last_heartbeat: None,
                            last_restart: None,
                            restart_count: 0,
                            uptime_started: None,
                            device_count: 0,
                            log_level: None,
                            version: None,
                            supports_management: false,
                            capabilities: None,
                            config_schema: None,
                            config_descriptor: None,
                            ui: None,
                            notices: Vec::new(),
                            installed_version: None,
                            contained: false,
                            containment: None,
                            asks: PluginAsks::default(),
                        });
                    rec.capabilities = Some(capabilities);
                    if config_schema.is_some() {
                        rec.config_schema = config_schema;
                    }
                    if config_descriptor.is_some() {
                        rec.config_descriptor = config_descriptor;
                    }
                    // Wholesale: a plugin that stopped carrying a UI has none.
                    rec.ui = ui;
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        missed = n,
                        "Plugin capabilities: fell behind the event bus and missed {n} events; a \
                         plugin's capabilities may be out of date until it announces them again"
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Parse `homecore/plugins/<id>/state/set` → `<id>`, or `None` if the topic is
/// not a plugin state-write.
fn parse_plugin_state_set_topic(topic: &str) -> Option<&str> {
    match topic.split('/').collect::<Vec<_>>().as_slice() {
        ["homecore", "plugins", id, "state", "set"] => Some(*id),
        _ => None,
    }
}

/// Core of the write-back path: a plugin published a learned-state delta to
/// `homecore/plugins/<id>/state/set`. Merge it into durable storage and return
/// the `(retained topic, serialized doc)` to re-publish as the authoritative
/// `homecore/plugins/<id>/state`. `Ok(None)` when the topic isn't a state-write.
pub async fn ingest_plugin_state_set(
    store: &StateStore,
    topic: &str,
    payload: &[u8],
) -> Result<Option<(String, Vec<u8>)>> {
    let Some(id) = parse_plugin_state_set_topic(topic) else {
        return Ok(None);
    };
    let delta: serde_json::Value = serde_json::from_slice(payload)
        .with_context(|| format!("parse state/set payload for {id}"))?;
    let merged = store.plugin_state_merge(id, &delta).await?;
    let bytes = serde_json::to_vec(&merged)?;
    Ok(Some((format!("homecore/plugins/{id}/state"), bytes)))
}

/// Subscribe to the raw MQTT bus and persist plugin learned-state writes
/// (`homecore/plugins/<id>/state/set`) to redb, re-publishing the merged result
/// as the retained `homecore/plugins/<id>/state`. This is the plugin→core half
/// of the D8 learned-state channel (the core→plugin half is the retained topic,
/// restored at boot in `main.rs`).
///
/// Spawn on the **raw / internal** bus (the one carrying `Event::MqttMessage`).
pub fn spawn_plugin_state_listener(raw_bus: EventBus, store: StateStore, publish: PublishHandle) {
    let mut rx = raw_bus.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(hc_types::event::Event::MqttMessage { topic, payload, .. }) => {
                    match ingest_plugin_state_set(&store, &topic, &payload).await {
                        Ok(Some((out_topic, bytes))) => {
                            if let Err(e) = publish.publish_retained(&out_topic, bytes).await {
                                warn!(
                                    topic = %out_topic,
                                    error = %e,
                                    "Saved a plugin's learned state but could not publish it \
                                     back to {out_topic}: {e}. The plugin gets the saved state \
                                     at its next start"
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            warn!(
                                topic = %topic,
                                error = %format!("{e:#}"),
                                "Could not save the learned state a plugin sent on {topic}: \
                                 {e:#}. That write is dropped; the plugin keeps what it had"
                            )
                        }
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        missed = n,
                        "Plugin state/set: fell behind the event bus and missed {n} messages; \
                         plugin learned-state writes among them were not saved"
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Everything [`AppState::new`] needs.
///
/// A struct rather than a parameter list because there were three
/// constructors taking nine, ten and eleven arguments, each delegating to the
/// next to supply the defaults — and because these values cannot be set after
/// construction. `new` spawns background tasks that capture `plugins`,
/// `event_bus`, `raw_bus` and `publish`: a heartbeat sweep that marks plugins
/// offline, the event-log feeder, the streaming terminal observer and cache
/// populator, and a plugin-offline injector that is only spawned when
/// `publish` is already present. Handing those in afterwards through builder
/// methods would leave the tasks holding the values they were built with,
/// which fails silently — plugins that never go offline, streams watching a
/// bus nothing publishes to.
///
/// Everything optional here has a working default, so a caller names only what
/// it has: `AppStateParams::new(store, bus, jwt)`, or that as the tail of a
/// struct literal.
pub struct AppStateParams {
    pub store: StateStore,
    /// Carries typed events. In production this is `pub_bus`.
    pub event_bus: EventBus,
    pub jwt: JwtService,
    /// Carries `Event::MqttMessage`. In production this is `internal_bus`,
    /// which is distinct from [`Self::event_bus`]; the plugin-stream SSE
    /// handler and the terminal observer subscribe to it. Defaults to
    /// `event_bus`, which is what a single-bus test harness wants.
    pub raw_bus: Option<EventBus>,
    pub publish: Option<PublishHandle>,
    pub source_rules_handle: Option<Arc<RuleSet>>,
    pub rules_handle: Option<Arc<RuleSet>>,
    pub rule_file_store: Option<RuleFileStore>,
    pub whitelist: Vec<IpNet>,
    pub modes_path: Option<std::path::PathBuf>,
    /// Pre-populated in production: the registry listener is spawned *before*
    /// plugins do, so retained manifests published on CONNACK are not missed.
    pub plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
}

impl AppStateParams {
    /// The three an `AppState` cannot be built without; everything else
    /// defaults to absent, empty, or the same bus.
    pub fn new(store: StateStore, event_bus: EventBus, jwt: JwtService) -> Self {
        Self {
            store,
            event_bus,
            jwt,
            raw_bus: None,
            publish: None,
            source_rules_handle: None,
            rules_handle: None,
            rule_file_store: None,
            whitelist: Vec::new(),
            modes_path: None,
            plugins: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl AppState {
    pub fn new(params: AppStateParams) -> Self {
        let AppStateParams {
            store,
            event_bus,
            jwt,
            raw_bus,
            publish,
            source_rules_handle,
            rules_handle,
            rule_file_store,
            whitelist,
            modes_path,
            plugins,
        } = params;
        // One bus unless the caller separates them.
        let raw_bus = raw_bus.unwrap_or_else(|| event_bus.clone());
        // Plugin-registry sync listener is spawned by the caller BEFORE
        // plugins spawn (see `spawn_plugin_registry_listener`), so the
        // retained manifest events aren't missed. Spawning it here is too
        // late: plugins publish on CONNACK which happens minutes before
        // AppState is built.

        // Spawn heartbeat timeout sweep — marks plugins offline if no heartbeat
        // received within 90 seconds (for plugins that support management).
        {
            let plugins_sweep = Arc::clone(&plugins);
            let bus_sweep = event_bus.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
                loop {
                    interval.tick().await;
                    let now = chrono::Utc::now();
                    let timeout = chrono::Duration::seconds(90);
                    let mut map = plugins_sweep.write().await;
                    for rec in map.values_mut() {
                        if !rec.supports_management {
                            continue;
                        }
                        if rec.status == "stopped" {
                            continue;
                        }
                        if let Some(hb) = rec.last_heartbeat {
                            if now - hb > timeout && rec.status != "offline" {
                                let prev = rec.status.clone();
                                rec.status = "offline".into();
                                let _ = bus_sweep.publish(
                                    hc_types::event::Event::PluginStatusChanged {
                                        timestamp: now,
                                        plugin_id: rec.plugin_id.clone(),
                                        status: "offline".into(),
                                        previous_status: prev,
                                    },
                                );
                                let _ = bus_sweep.publish(hc_types::event::Event::PluginOffline {
                                    timestamp: now,
                                    plugin_id: rec.plugin_id.clone(),
                                });
                            }
                        }
                    }
                }
            });
        }

        // Spawn background task: feed events into the ring buffer.
        let event_log = EventLog::new(event_log::DEFAULT_CAPACITY);
        {
            let mut rx = event_bus.subscribe();
            let log = event_log.clone();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(event) => log.push(&event),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(
                                missed = n,
                                "Recent events log: fell behind the event bus and missed {n} \
                                 events; they are not in the list of recent events"
                            );
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        let metrics = std::sync::Arc::new(
            MetricsCollector::new().expect("failed to register Prometheus metrics"),
        );

        let state = Self {
            store,
            raw_bus,
            event_bus,
            publish,
            source_rules_handle,
            rules_handle,
            rule_file_store,
            plugins,
            jwt: Arc::new(jwt),
            event_log,
            whitelist: Arc::new(whitelist),
            metrics_whitelist: Arc::new(Vec::new()),
            trusted_proxies: Arc::new(Vec::new()),
            uds_allowed_uids: Arc::new(std::collections::HashSet::new()),
            refresh_token_expiry_days: 30,
            ended_sessions: Arc::default(),
            modes_path: modes_path.map(Arc::new),
            log_stream: None,
            warn_log: None,
            metrics,
            backup_paths: None,
            notify: None,
            started_at: chrono::Utc::now(),
            fire_history: None,
            hub_vars: None,
            pauses: None,
            rule_groups: None,
            group_store: None,
            calendar: None,
            calendar_dir: None,
            calendar_expansion_days: 400,
            plugin_commands: Arc::new(RwLock::new(HashMap::new())),
            managed_plugins: None,
            plugin_install: None,
            plugin_runtimes_config: Arc::default(),
            mqtt_takeover: None,
            plugin_spawn: None,
            registry: None,
            sources: None,
            management_rpc: None,
            log_level_handle: None,
            homecore_version: env!("CARGO_PKG_VERSION"),
            history_retention_days: hc_config::StorageSection::default().history_retention_days,
            ws_connections: ws::new_ws_connections(),
            streaming_registry: streaming::StreamingRegistry::new(),
            stream_cache: streaming::StreamCache::new(),
            battery_config: None,
            alerts: None,
            broker: None,
            unit_conversions: Default::default(),
            homecore_config_path: None,
            profiles: None,
            mqtt_logins: None,
            mosquitto_logins: None,
            shutdown_tx: None,
            restart_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        // Spawn background task to increment metrics counters from bus events.
        metrics::spawn_metrics_listener(&state, Arc::clone(&state.metrics));
        // Watch the bus for terminal stream events → release concurrency
        // slots. Stream events are raw MQTT publishes, not typed events,
        // so we need the raw bus (=internal_bus in production).
        streaming::spawn_terminal_observer(state.streaming_registry.clone(), &state.raw_bus);
        // Populate the stream-event cache from the same raw bus so late
        // SSE subscribers can see events that landed before they connected.
        streaming::spawn_stream_cache_populator(&state.raw_bus, state.stream_cache.clone());
        // Watch for PluginStatusChanged → offline, inject synthetic error
        // on every open stream belonging to the plugin.
        if let Some(pub_handle) = state.publish.clone() {
            let registry = state.streaming_registry.clone();
            let mut rx = state.event_bus.subscribe();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(hc_types::event::Event::PluginStatusChanged {
                            plugin_id,
                            status,
                            ..
                        }) if status == "offline" => {
                            streaming::inject_plugin_offline(&registry, &pub_handle, &plugin_id)
                                .await;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(
                                missed = n,
                                "Streams: fell behind the event bus and missed {n} events; a \
                                 plugin that went offline among them has its command streams \
                                 left open until they time out"
                            );
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        state
    }

    /// Populate the UDS-peer UID allow-list. Empty means no UDS connections
    /// are accepted; this must be called with at least the service UID
    /// before the UDS admin listener starts.
    pub fn with_uds_allowed_uids(mut self, uids: std::collections::HashSet<u32>) -> Self {
        self.uds_allowed_uids = Arc::new(uids);
        self
    }

    /// Attach the live battery watcher config sender. Holding the sender
    /// allows future PATCH endpoints to update thresholds at runtime.
    pub fn with_battery_config(
        mut self,
        sender: Arc<tokio::sync::watch::Sender<hc_core::battery_watcher::BatteryConfig>>,
    ) -> Self {
        self.battery_config = Some(sender);
        self
    }

    /// Serve the embedded broker's connections and deny list.
    pub fn with_broker(
        mut self,
        watch: hc_broker::BrokerWatch,
        knocked: hc_broker::KnockedOff,
    ) -> Self {
        self.broker = Some(broker_handlers::BrokerState { watch, knocked });
        self
    }

    /// [`Self::with_broker`] when `embedded`: an external broker is not watched.
    pub fn with_broker_if(
        self,
        embedded: bool,
        watch: hc_broker::BrokerWatch,
        knocked: hc_broker::KnockedOff,
    ) -> Self {
        if embedded {
            self.with_broker(watch, knocked)
        } else {
            self
        }
    }

    /// Serve the alert engine's alerts, and wake it when rules change (H4).
    pub fn with_alerts(mut self, handle: hc_core::alerts::AlertsHandle) -> Self {
        self.alerts = Some(handle);
        self
    }

    /// Read the temperatures core converted at ingest from here.
    pub fn with_unit_conversions(mut self, c: hc_core::unit_ingest::Conversions) -> Self {
        self.unit_conversions = c;
        self
    }

    /// Override the refresh-token lifetime (default 30 days).
    /// Note a session as ended: its access tokens stop working now.
    pub fn end_session(&self, sid: uuid::Uuid) {
        let keep = chrono::Duration::hours(self.jwt.expiry_hours() as i64);
        let now = chrono::Utc::now();
        if let Ok(mut m) = self.ended_sessions.write() {
            m.retain(|_, at| *at + keep > now);
            m.insert(sid, now);
        }
    }

    /// Whether this session was ended.
    pub fn session_ended(&self, sid: uuid::Uuid) -> bool {
        self.ended_sessions
            .read()
            .map(|m| m.contains_key(&sid))
            .unwrap_or(false)
    }

    /// Remember, after a restart, the sessions ended within one access-token
    /// lifetime — any older one's access tokens have expired anyway.
    pub async fn load_ended_sessions(&self) {
        let since = chrono::Utc::now() - chrono::Duration::hours(self.jwt.expiry_hours() as i64);
        match self.store.ended_sessions_since(since).await {
            Ok(list) => {
                if let Ok(mut m) = self.ended_sessions.write() {
                    m.extend(list);
                }
            }
            Err(e) => tracing::warn!(
                error = %e,
                "Could not read the sessions ended before this start: {e}. Access tokens of \
                 sessions signed out in the last {} hours work again until they expire",
                self.jwt.expiry_hours()
            ),
        }
    }

    pub fn with_refresh_token_expiry_days(mut self, days: u64) -> Self {
        self.refresh_token_expiry_days = days;
        self
    }

    /// Check whether a peer UID from SO_PEERCRED is allowed on the admin UDS.
    /// `None` peer UID means the platform could not determine it — rejected.
    pub fn uds_uid_allowed(&self, peer_uid: Option<u32>) -> bool {
        let Some(uid) = peer_uid else {
            return false;
        };
        self.uds_allowed_uids.contains(&uid)
    }

    /// Attach the persisted warn-and-above log.
    pub fn with_warn_log(mut self, w: Option<hc_logging::WarnFile>) -> Self {
        self.warn_log = w;
        self
    }

    /// Attach log streaming state (broadcast channel + ring buffer) obtained
    /// from the `BroadcastLayer` created during logging initialisation.
    pub fn with_log_stream(mut self, state: LogStreamState) -> Self {
        self.log_stream = Some(state);
        self
    }

    /// Attach file paths used by `POST /system/backup`.
    pub fn with_notify(mut self, svc: Arc<hc_notify::NotificationService>) -> Self {
        self.notify = Some(svc);
        self
    }

    pub fn with_backup_paths(mut self, paths: BackupPaths) -> Self {
        self.backup_paths = Some(Arc::new(paths));
        self
    }

    /// Attach the homecore.toml path so handlers can write runtime
    /// changes back to disk (currently used by the plugin
    /// enable/disable toggle in PATCH /plugins/{id}).
    /// Logins for devices that connect to the broker themselves.
    pub fn with_mqtt_logins(mut self, logins: Arc<mqtt_logins::DeviceLogins>) -> Self {
        self.mqtt_logins = Some(logins);
        self
    }

    /// Core's logins in an external Mosquitto, when there is one.
    pub fn with_mosquitto_logins(
        mut self,
        logins: Option<Arc<mosquitto_logins::MosquittoLogins>>,
    ) -> Self {
        self.mosquitto_logins = logins;
        self
    }

    /// The ecosystem profiles the app manages.
    pub fn with_profiles(mut self, profiles: Arc<hc_core::profiles::ProfileSet>) -> Self {
        self.profiles = Some(profiles);
        self
    }

    pub fn with_homecore_config_path(mut self, path: std::path::PathBuf) -> Self {
        self.homecore_config_path = Some(Arc::new(path));
        self
    }

    /// How many days of device history are kept (0 for all of it).
    pub fn with_history_retention_days(mut self, days: u32) -> Self {
        self.history_retention_days = days;
        self
    }

    /// Attach the graceful-shutdown sender so POST /system/restart
    /// can trigger a clean exit. The runtime supervisor is expected
    /// to spawn the process again after exit.
    pub fn with_shutdown_tx(mut self, tx: tokio::sync::watch::Sender<bool>) -> Self {
        self.shutdown_tx = Some(Arc::new(tx));
        self
    }

    /// Attach the rule engine's hub variables.
    pub fn with_hub_vars(mut self, handle: hc_core::engine::HubVars) -> Self {
        self.hub_vars = Some(handle);
        self
    }

    pub fn with_pauses(mut self, handle: hc_core::engine::Pauses) -> Self {
        self.pauses = Some(handle);
        self
    }

    /// Attach the rule fire history handle from the rule engine.
    pub fn with_fire_history(mut self, handle: hc_core::FireHistoryHandle) -> Self {
        self.fire_history = Some(handle);
        self
    }

    /// Attach the rule group store and pre-loaded groups.
    pub fn with_group_store(mut self, gs: GroupStore, groups: Vec<RuleGroup>) -> Self {
        self.group_store = Some(Arc::new(gs));
        self.rule_groups = Some(Arc::new(RwLock::new(groups)));
        self
    }

    /// Attach the calendar store handle and directory path.
    pub fn with_calendar(
        mut self,
        handle: CalendarHandle,
        dir: std::path::PathBuf,
        expansion_days: u32,
    ) -> Self {
        self.calendar = Some(handle);
        self.calendar_dir = Some(Arc::new(dir));
        self.calendar_expansion_days = expansion_days;
        self
    }

    pub fn with_plugin_commands(mut self, channels: PluginCommandChannels) -> Self {
        self.plugin_commands = channels;
        self
    }

    pub fn with_managed_plugins(mut self, store: Arc<ManagedPluginStore>) -> Self {
        self.managed_plugins = Some(store);
        self
    }

    /// Policy for plugin-runtime enrollment. The records live in the state
    /// store, so only the policy needs threading here.
    pub fn with_plugin_runtimes(mut self, config: hc_config::PluginRuntimesSection) -> Self {
        self.plugin_runtimes_config = Arc::new(config);
        self
    }

    pub fn with_mqtt_takeover(mut self, cfg: hc_mqtt_client::MqttClientConfig) -> Self {
        self.mqtt_takeover = Some(Arc::new(cfg));
        self
    }

    pub fn with_plugin_install(mut self, ctx: Arc<InstallContext>) -> Self {
        self.plugin_install = Some(ctx);
        self
    }

    pub fn with_plugin_spawn(mut self, tx: tokio::sync::mpsc::Sender<InstalledPlugin>) -> Self {
        self.plugin_spawn = Some(tx);
        self
    }

    pub fn with_registry(mut self, client: Arc<registry::RegistryClient>) -> Self {
        self.registry = Some(client);
        self
    }

    pub fn with_sources(mut self, sources: Arc<sources::Sources>) -> Self {
        self.sources = Some(sources);
        self
    }

    pub fn with_management_rpc(mut self, rpc: management_rpc::ManagementRpc) -> Self {
        self.management_rpc = Some(rpc);
        self
    }

    /// Override the version reported by `/health`, `/system/status`, and
    /// the `/system/versions` fallback with the binary crate's
    /// `CARGO_PKG_VERSION`. Production `main.rs` calls this; tests don't
    /// need to.
    pub fn with_homecore_version(mut self, version: &'static str) -> Self {
        self.homecore_version = version;
        self
    }

    pub fn with_log_level_handle(mut self, handle: hc_logging::LogLevelHandle) -> Self {
        self.log_level_handle = Some(handle);
        self
    }

    /// Configure the IP whitelist for `GET /api/v1/metrics`. An empty list
    /// (the default) leaves the endpoint locked down — every caller gets 403.
    pub fn with_metrics_whitelist(mut self, allow: Vec<IpNet>) -> Self {
        self.metrics_whitelist = Arc::new(allow);
        self
    }

    /// Set `[auth] trusted_proxies` (see [`rate_limit::parse_trusted_proxies`]):
    /// whose `X-Forwarded-For` the sign-in limit reads its caller from.
    pub fn with_trusted_proxies(mut self, proxies: Vec<IpNet>) -> Self {
        self.trusted_proxies = Arc::new(proxies);
        self
    }
}

/// Build the top-level axum `Router`.
pub fn router(state: AppState, web_admin_dist: Option<std::path::PathBuf>) -> Router {
    // Public routes — no auth required (auth is handled inside the handler).
    let public = Router::new()
        .route("/health", get(handlers::health))
        // Bill-of-materials for the install — public for symmetry with
        // /health and to support pre-auth client-version comparison
        // (CLIENT-VER-1 in 0.1.3 plan). Reads /etc/homecore/versions.json
        // when present, falls back to {"core": <CARGO_PKG_VERSION>}.
        .route("/system/versions", get(handlers::system_versions))
        .route("/metrics", get(metrics::metrics_handler))
        .route(
            "/auth/login",
            post(auth_handlers::login).layer(middleware::from_fn_with_state(
                state.clone(),
                rate_limit::login_rate_limit,
            )),
        )
        .route("/auth/refresh", post(auth_handlers::refresh))
        // Holding the refresh token is the proof; no bearer needed.
        .route("/auth/logout", post(auth_handlers::logout))
        // WebSocket stream authenticates via ?token= query param (browsers can't
        // set Authorization headers during WS upgrade).
        .route("/events/stream", get(ws::ws_events_handler))
        // Log streaming WebSocket — same auth pattern as /events/stream.
        .route("/logs/stream", get(logs::log_stream_handler))
        // Plugin command SSE — same ?token= pattern. Can't live behind the
        // Bearer middleware because EventSource can't send headers.
        .route(
            "/plugins/{id}/command/{request_id}/stream",
            get(handlers::get_plugin_stream_sse),
        )
        // A runtime checking in, and its desired state, authenticated by the
        // runtime's own secret rather than a JWT, so they cannot sit behind the
        // Bearer middleware.
        .route(
            "/plugin-runtimes/{id}/hello",
            post(plugin_runtime_handlers::hello),
        )
        .route(
            "/plugin-runtimes/{id}/placements",
            get(plugin_runtime_handlers::list_placements),
        )
        .route(
            "/plugin-runtimes/{id}/progress",
            post(plugin_runtime_handlers::report_install_progress),
        )
        .route(
            "/plugin-runtimes/{id}/containment",
            post(plugin_runtime_handlers::report_containment),
        )
        .route(
            "/plugin-runtimes/{id}/artifacts/{plugin_id}",
            get(plugin_runtime_handlers::get_placement_artifact),
        )
        .route(
            "/plugin-runtimes/{id}/interpreters/{kind}/{version}",
            get(plugin_runtime_handlers::get_placement_interpreter),
        )
        .route(
            "/plugin-runtimes/{id}/engines/{kind}/{version}",
            get(plugin_runtime_handlers::get_placement_engine),
        )
        // Webhooks are public — the path segment acts as the shared secret.
        // External services (cloud, IFTTT, etc.) POST here to fire rules.
        .route("/webhooks/{path}", post(handlers::receive_webhook));

    // Protected routes — require a valid Bearer JWT *or* a whitelisted source IP.
    let protected = Router::new()
        // Auth / user management
        .route("/auth/me", get(auth_handlers::me))
        .route("/auth/sessions", get(auth_handlers::list_sessions))
        .route(
            "/auth/sessions/end-all",
            post(auth_handlers::end_all_sessions),
        )
        .route("/auth/sessions/all", get(auth_handlers::list_all_sessions))
        .route(
            "/auth/sessions/all/{id}",
            delete(auth_handlers::end_any_session),
        )
        .route("/auth/sessions/{id}", delete(auth_handlers::end_session))
        .route("/auth/roles", get(auth_handlers::list_roles))
        .route(
            "/auth/change-password",
            post(auth_handlers::change_password),
        )
        .route(
            "/auth/users",
            get(auth_handlers::list_users).post(auth_handlers::create_user),
        )
        .route("/auth/users/{id}", delete(auth_handlers::delete_user))
        .route("/auth/users/{id}/role", patch(auth_handlers::set_user_role))
        .route(
            "/auth/users/{id}/password",
            patch(auth_handlers::set_user_password),
        )
        .route(
            "/auth/users/{id}/pin",
            delete(display_handlers::clear_user_pin),
        )
        // API keys
        .route(
            "/auth/api-keys",
            get(api_key_handlers::list_api_keys).post(api_key_handlers::create_api_key),
        )
        .route(
            "/auth/api-keys/{id}",
            delete(api_key_handlers::revoke_api_key).patch(api_key_handlers::update_api_key),
        )
        .route(
            "/auth/api-keys/{id}/rotate",
            post(api_key_handlers::rotate_api_key),
        )
        // Audit log — Admin only (handler enforces).
        .route("/audit", get(audit_handlers::list_audit))
        // Devices
        .route(
            "/devices",
            get(handlers::list_devices)
                .patch(handlers::bulk_patch_devices)
                .delete(handlers::bulk_delete_devices),
        )
        // Must stay ahead of `/devices/:id` so "orphaned" is not read as an id.
        .route("/devices/orphaned", get(handlers::orphaned_devices))
        // Devices over MQTT: the ecosystem profiles (admin only).
        .route("/mqtt", get(profile_handlers::overview))
        .route("/mqtt/profiles/{name}", get(profile_handlers::profile))
        .route(
            "/mqtt/profiles/{name}/devices",
            patch(profile_handlers::set_devices),
        )
        .route("/mqtt/device-types", get(profile_handlers::device_types))
        .route("/mqtt/devices/{id}", get(profile_handlers::device_profile))
        .route(
            "/mqtt/files/{file}/shipped",
            post(profile_handlers::take_shipped),
        )
        .route("/mqtt/catalog", post(profile_handlers::add_catalog))
        .route("/mqtt/reload", post(profile_handlers::reload))
        .route("/mqtt/on", post(profile_handlers::turn_on))
        .route("/mqtt/off", post(profile_handlers::turn_off))
        .route("/mqtt/preview", get(profile_handlers::preview))
        .route("/mqtt/try", post(profile_handlers::try_message))
        .route(
            "/mqtt/files/{file}",
            get(profile_handlers::get_file)
                .put(profile_handlers::put_file)
                .delete(profile_handlers::delete_file),
        )
        .route(
            "/mqtt/logins",
            get(profile_handlers::list_logins).post(profile_handlers::add_login),
        )
        .route(
            "/mqtt/logins/{user}",
            delete(profile_handlers::remove_login),
        )
        .route(
            "/mqtt/logins/{user}/password",
            post(profile_handlers::reset_login),
        )
        // The embedded broker: who is connected, and who is refused (0.1.133).
        .route(
            "/broker/connections",
            get(broker_handlers::list_connections),
        )
        .route(
            "/broker/deny",
            get(broker_handlers::list_deny).post(broker_handlers::add_deny),
        )
        .route("/broker/deny/{id}", delete(broker_handlers::remove_deny))
        .route("/devices/removed", get(handlers::list_removed_devices))
        .route("/devices/removed/{id}", delete(handlers::bring_back_device))
        .route(
            "/devices/{id}",
            get(handlers::get_device)
                .patch(handlers::update_device)
                .delete(handlers::delete_device),
        )
        .route("/devices/{id}/state", patch(handlers::command_device))
        .route("/devices/{id}/history", get(handlers::device_history))
        .route("/devices/{id}/schema", get(handlers::get_device_schema))
        // Artwork lives on the device (a Sonos speaker serves it from its own
        // LAN address), which a browser generally cannot reach. Core fetches it
        // and hands it back same-origin.
        .route("/devices/{id}/media/art", get(handlers::device_media_art))
        // Glue devices (unified CRUD for all glue device types)
        .route(
            "/glue",
            get(handlers::list_glue).post(handlers::create_glue),
        )
        .route(
            "/glue/{id}",
            delete(handlers::delete_glue).patch(handlers::update_glue),
        )
        // Modes (mode devices are also visible via /devices)
        .route(
            "/modes",
            get(handlers::list_modes).post(handlers::create_mode),
        )
        .route(
            "/modes/{id}",
            get(handlers::get_mode)
                .patch(handlers::patch_mode)
                .delete(handlers::delete_mode),
        )
        .route(
            "/modes/{id}/definition",
            get(handlers::get_mode_definition)
                .put(handlers::put_mode_definition)
                .delete(handlers::delete_mode_definition),
        )
        // Areas
        .route(
            "/areas",
            get(handlers::list_areas).post(handlers::create_area),
        )
        .route(
            "/areas/{id}",
            patch(handlers::patch_area).delete(handlers::delete_area),
        )
        .route("/areas/{id}/devices", put(handlers::set_area_devices))
        .route("/areas/{id}/merge", post(handlers::merge_area))
        .route("/areas/{id}/on", post(room_lights_handlers::room_on))
        .route("/areas/{id}/off", post(room_lights_handlers::room_off))
        .route(
            "/areas/{id}/saved-lights",
            get(room_lights_handlers::saved_lights),
        )
        // Displays and PINs (H3, H5)
        .route(
            "/displays",
            get(display_handlers::list_displays).post(display_handlers::create_display),
        )
        .route(
            "/displays/{id}",
            patch(display_handlers::rename_display).delete(display_handlers::delete_display),
        )
        .route("/auth/pin-session", post(display_handlers::pin_session))
        .route(
            "/auth/pin",
            put(display_handlers::set_pin).delete(display_handlers::clear_pin),
        )
        // Alerts (H4)
        .route("/alerts", get(alert_handlers::list_alerts))
        .route(
            "/alert-rules",
            get(alert_handlers::list_alert_rules).post(alert_handlers::create_alert_rule),
        )
        .route("/alert-rules/try", post(alert_handlers::try_alert_rule))
        .route(
            "/alert-rules/{id}",
            put(alert_handlers::put_alert_rule).delete(alert_handlers::delete_alert_rule),
        )
        .route(
            "/alerts/{id}/acknowledge",
            post(alert_handlers::acknowledge_alert),
        )
        .route("/alerts/{id}/press", post(alert_handlers::press_alert))
        .route("/alerts/kinds", get(alert_handlers::list_alert_kinds))
        .route(
            "/alerts/automations",
            get(alert_handlers::list_alert_automations),
        )
        .route(
            "/alert-rules/{id}/automations",
            get(alert_handlers::alert_rule_automations),
        )
        .route(
            "/alerts/kinds/{plugin_id}/{topic}",
            put(alert_handlers::put_alert_kind),
        )
        .route(
            "/alert-ignores",
            get(alert_handlers::list_alert_ignores).post(alert_handlers::create_alert_ignore),
        )
        .route(
            "/alert-ignores/{id}",
            delete(alert_handlers::delete_alert_ignore),
        )
        // Automations
        .route(
            "/automations",
            get(handlers::list_automations)
                .post(handlers::create_automation)
                .patch(handlers::bulk_patch_automations),
        )
        .route(
            "/automations/{id}",
            get(handlers::get_automation)
                .put(handlers::update_automation)
                .patch(handlers::patch_automation)
                .delete(handlers::delete_automation),
        )
        .route("/automations/{id}/test", post(handlers::test_automation))
        .route("/automations/{id}/run", post(handlers::run_automation))
        .route("/automations/repoint", post(handlers::repoint_automations))
        .route("/automations/variables", get(handlers::list_hub_variables))
        .route("/automations/paused", get(handlers::list_paused_rules))
        .route("/automations/{id}/pause", delete(handlers::resume_rule))
        .route("/automations/test", post(handlers::test_draft_automation))
        .route(
            "/automations/vocabulary",
            get(handlers::get_rule_vocabulary),
        )
        .route(
            "/automations/runs-per-day",
            get(handlers::automation_runs_per_day),
        )
        .route("/automations/{id}/ron", get(handlers::get_automation_ron))
        .route(
            "/automations/{id}/history",
            get(handlers::automation_history),
        )
        .route("/automations/{id}/clone", post(handlers::clone_automation))
        .route("/automations/stale-refs", get(handlers::stale_refs))
        .route("/automations/import", post(handlers::import_automations))
        .route("/automations/export", get(handlers::export_automations))
        // Rule groups
        .route(
            "/automations/groups",
            get(handlers::list_groups).post(handlers::create_group),
        )
        .route(
            "/automations/groups/{id}",
            get(handlers::get_group)
                .patch(handlers::patch_group)
                .delete(handlers::delete_group),
        )
        .route(
            "/automations/groups/{id}/{action}",
            post(handlers::set_group_enabled),
        )
        // Scenes
        .route(
            "/scenes",
            get(handlers::list_scenes).post(handlers::create_scene),
        )
        .route(
            "/scenes/{id}",
            get(handlers::get_scene)
                .put(handlers::update_scene)
                .delete(handlers::delete_scene),
        )
        .route("/scenes/export", get(handlers::export_scenes))
        .route("/scenes/import", post(handlers::import_scenes))
        .route("/scenes/{id}/activate", post(handlers::activate_scene))
        // Rotations
        .route(
            "/rotations",
            get(rotation_handlers::list_rotations).post(rotation_handlers::create_rotation),
        )
        .route(
            "/rotations/{id}",
            get(rotation_handlers::get_rotation)
                .put(rotation_handlers::update_rotation)
                .delete(rotation_handlers::delete_rotation),
        )
        .route(
            "/rotations/{id}/play",
            post(rotation_handlers::play_rotation),
        )
        .route(
            "/rotations/{id}/advance",
            post(rotation_handlers::advance_rotation),
        )
        // Plugins
        .route("/plugins", get(handlers::list_plugins))
        // Static, so it wins over `/plugins/:id` — a plugin literally named
        // "status" would be unreachable here, but ids are `plugin.*`.
        .route("/plugins/status", get(handlers::list_plugin_status))
        .route("/plugins/ui", get(handlers::list_plugin_uis))
        .route(
            "/plugins/{id}/ui/{build}/{*file}",
            get(handlers::get_plugin_ui_file),
        )
        .route(
            "/plugins/{id}/files/{*file}",
            get(handlers::get_plugin_file),
        )
        .route("/plugins/install", post(handlers::install_plugin))
        .route("/plugins/{id}/icon", get(plugin_icon::get_plugin_icon))
        .route(
            "/plugins/catalog/{id}/icon",
            get(plugin_icon::get_catalog_icon),
        )
        .route(
            "/plugin-runtimes",
            get(plugin_runtime_handlers::list_runtimes).post(plugin_runtime_handlers::add_runtime),
        )
        .route(
            "/plugin-runtimes/broker",
            get(plugin_runtime_handlers::broker_status),
        )
        .route(
            "/plugin-runtimes/kinds",
            get(plugin_runtime_handlers::list_kinds),
        )
        .route(
            "/plugin-runtimes/broker/open",
            post(plugin_runtime_handlers::open_broker),
        )
        // Before `/plugin-runtimes/{id}/...`: axum matches literals ahead of
        // captures, but keeping them adjacent makes the pair obvious to read.
        .route(
            "/plugin-runtimes/placements",
            get(plugin_runtime_handlers::list_all_placements),
        )
        .route(
            "/plugin-runtimes/interpreters",
            get(plugin_runtime_handlers::list_interpreters),
        )
        .route(
            "/plugin-runtimes/{id}/interpreters/update",
            post(plugin_runtime_handlers::update_interpreter),
        )
        .route(
            "/plugin-runtimes/engines",
            get(plugin_runtime_handlers::list_engines),
        )
        .route(
            "/plugin-runtimes/{id}/engines/update",
            post(plugin_runtime_handlers::update_engine),
        )
        .route(
            "/plugin-runtimes/{id}",
            delete(plugin_runtime_handlers::remove_runtime)
                .patch(plugin_runtime_handlers::update_runtime),
        )
        .route(
            "/plugin-runtimes/{id}/reset",
            post(plugin_runtime_handlers::reset_runtime),
        )
        .route(
            "/sources",
            get(sources::list_sources).post(sources::add_source),
        )
        .route("/sources/preview", post(sources::preview_source))
        .route(
            "/sources/{id}",
            patch(sources::patch_source).delete(sources::delete_source),
        )
        .route("/sources/{id}/refresh", post(sources::refresh_source))
        .route("/registry/plugins", get(handlers::browse_registry))
        .route("/registry/plugins/{id}", get(handlers::get_registry_plugin))
        .route(
            "/plugins/{id}",
            get(handlers::get_plugin)
                .delete(handlers::deregister_plugin)
                .patch(handlers::patch_plugin),
        )
        .route(
            "/plugins/{id}/removal",
            get(handlers::plugin_removal_preview),
        )
        .route("/plugins/{id}/start", post(handlers::start_plugin))
        .route("/plugins/{id}/stop", post(handlers::stop_plugin))
        .route("/plugins/{id}/restart", post(handlers::restart_plugin))
        .route(
            "/plugins/{id}/config",
            get(handlers::get_plugin_config).put(handlers::put_plugin_config),
        )
        .route(
            "/plugins/{id}/config/schema",
            get(handlers::get_plugin_config_schema),
        )
        .route(
            "/plugins/{id}/config/descriptor",
            get(handlers::get_plugin_config_descriptor),
        )
        .route("/plugins/{id}/command", post(handlers::post_plugin_command))
        .route(
            "/plugins/{id}/upload/{action}",
            post(handlers::post_plugin_upload)
                .layer(DefaultBodyLimit::max(handlers::PLUGIN_UPLOAD_MAX)),
        )
        .route("/plugins/{id}/query", post(handlers::post_plugin_query))
        .route(
            "/plugins/{id}/capabilities",
            get(handlers::get_plugin_capabilities),
        )
        .route(
            "/plugins/{id}/devices",
            delete(handlers::delete_plugin_devices),
        )
        // Events
        .route("/events", get(handlers::list_events))
        // Calendars
        .route("/calendars", get(handlers::list_calendars))
        .route("/calendars/fetch", post(handlers::fetch_calendar))
        .route("/calendars/upload", post(handlers::upload_calendar))
        .route("/calendars/{id}", delete(handlers::delete_calendar))
        .route(
            "/calendars/{id}/events",
            get(handlers::list_calendar_events),
        )
        // System
        .route("/system/status", get(handlers::system_status))
        .route("/system/vocabulary-check", get(handlers::vocabulary_check))
        .route(
            "/system/temperature-unit",
            get(handlers::get_temperature_unit).put(handlers::put_temperature_unit),
        )
        .route("/system/battery_settings", get(handlers::battery_settings))
        .route("/system/backup", post(backup::backup_handler))
        .route("/system/backups", get(backup::list_kept_handler))
        .route("/system/backups/{name}", get(backup::download_kept_handler))
        .route(
            "/system/backups/{name}/restore",
            post(backup::restore_kept_handler),
        )
        .route(
            "/system/restore",
            // Streamed to a file by the handler, which keeps its own limit
            // (`backup::RESTORE_UPLOAD_LIMIT`); axum's 2 MiB default would
            // refuse any real backup.
            post(backup::restore_handler).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/system/log-level",
            get(handlers::get_log_level).put(handlers::set_log_level),
        )
        .route(
            "/system/config",
            get(handlers::get_system_config).put(handlers::put_system_config),
        )
        .route(
            "/system/config/descriptor",
            get(handlers::get_system_config_descriptor),
        )
        .route("/notify/test", post(handlers::notify_test))
        .route("/notify/channels", get(handlers::list_notify_channels))
        .route("/system/port-check", get(handlers::port_check))
        .route("/system/restart", post(handlers::system_restart))
        // WebSocket connection registry (OPS-1 piece 3). Admin-only;
        // role check is in the handler itself, the route_layer below
        // already enforces authentication.
        .route("/ws/connections", get(handlers::list_ws_connections))
        // REST log-tail (OPS-1 piece 2). Same auth as /logs/stream;
        // CLI-friendly companion for `curl | jq` workflows.
        .route("/logs", get(logs::list_logs))
        // What has been logged lately, counted by kind (0.1.133).
        .route("/logs/summary", get(logs::log_summary))
        // One "what's wrong" view for a remote operator (0.1.133).
        .route("/diagnostics", get(diagnostics::get_diagnostics))
        // Inside authentication (a later route_layer wraps an earlier one), so
        // it knows who made each change.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            change_audit::record,
        ))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let api = Router::new()
        .merge(public)
        .merge(protected)
        .with_state(state);

    let app = Router::new().nest("/api/v1", api);

    if let Some(dist_path) = web_admin_dist {
        app.merge(hc_web_admin::router(dist_path))
    } else {
        app
    }
}

/// Bind and serve the API on the given address.
///
/// Uses `into_make_service_with_connect_info` so that the remote socket address
/// is available to middleware (required for IP whitelist checking).
///
/// When `shutdown` receives `true` the server stops accepting new connections,
/// drains in-flight requests, and returns.
/// Admin UDS listener configuration.
#[derive(Clone, Debug)]
pub struct AdminUdsConfig {
    pub path: std::path::PathBuf,
    pub group: String,
    /// Octal file mode (e.g. 0o660).
    pub mode: u32,
}

pub async fn serve(
    host: &str,
    port: u16,
    state: AppState,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    drain_timeout_secs: u64,
    web_admin_dist: Option<std::path::PathBuf>,
    admin_uds: Option<AdminUdsConfig>,
) -> Result<()> {
    let addr = format!("{host}:{port}");
    info!(%addr, "Starting homeCore's API server on {addr}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let mut shutdown_timeout = shutdown.clone();
    let signal = async move {
        loop {
            if shutdown.changed().await.is_err() {
                break;
            }
            if *shutdown.borrow() {
                break;
            }
        }
        info!(
            "Stopping homeCore's API server: homeCore is shutting down. Open requests get up to \
             {drain_timeout_secs} s to finish"
        );
    };

    // Build the router once, then clone it for each listener. The Router
    // uses Arc internally so clones are cheap.
    let app = router(state.clone(), web_admin_dist);

    // Admin UDS listener — if configured, share the same router but with
    // the admin-bypass middleware layer applied at the transport boundary.
    if let Some(uds_cfg) = admin_uds {
        match prepare_uds(&uds_cfg).await {
            Ok(uds_listener) => {
                let app_for_uds = app.clone();
                tokio::spawn(async move {
                    if let Err(e) = admin_uds::serve(uds_listener, app_for_uds).await {
                        warn!(
                            error = %e,
                            "The admin socket stopped taking requests: {e}. Local admin tools on the \
                             socket can't reach homeCore until it restarts"
                        );
                    }
                });
            }
            Err(e) => {
                warn!(
                    error = %e,
                    "Could not open the admin socket {} ({e}); homeCore runs without it, so \
                     local admin tools on it can't reach homeCore. Check [auth.admin_uds] and the \
                     folder's permissions",
                    uds_cfg.path.display()
                );
            }
        }
    }

    let mut server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(signal)
        .await
    });

    loop {
        tokio::select! {
            joined = &mut server => {
                joined??;
                return Ok(());
            }
            changed = shutdown_timeout.changed() => {
                match changed {
                    Ok(()) if *shutdown_timeout.borrow() => {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(drain_timeout_secs),
                            &mut server,
                        )
                        .await
                        {
                            Ok(joined) => {
                                joined??;
                                return Ok(());
                            }
                            Err(_) => {
                                warn!(
                                    drain_timeout_secs,
                                    "homeCore's API server: requests still open after \
                                     {drain_timeout_secs} s of shutting down were cut off"
                                );
                                server.abort();
                                let _ = server.await;
                                return Ok(());
                            }
                        }
                    }
                    Ok(()) => {}
                    Err(_) => {
                        let joined = server.await;
                        joined??;
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Bind the admin UDS, set its group + mode, and return the listener.
async fn prepare_uds(cfg: &AdminUdsConfig) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;

    // Clean any stale socket from a previous run.
    let _ = std::fs::remove_file(&cfg.path);

    // Ensure parent directory exists.
    if let Some(parent) = cfg.path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating UDS parent dir {}", parent.display()))?;
    }

    let listener = tokio::net::UnixListener::bind(&cfg.path)
        .with_context(|| format!("binding UDS at {}", cfg.path.display()))?;

    // chown to the admin group — members of this group can connect.
    let gid = admin_uds::resolve_group_gid(&cfg.group)
        .with_context(|| format!("resolving admin UDS group `{}`", cfg.group))?;
    nix::unistd::chown(&cfg.path, None, Some(nix::unistd::Gid::from_raw(gid)))
        .with_context(|| format!("chown {} to gid {gid}", cfg.path.display()))?;

    std::fs::set_permissions(&cfg.path, std::fs::Permissions::from_mode(cfg.mode))
        .with_context(|| format!("chmod {} to {:o}", cfg.path.display(), cfg.mode))?;

    admin_uds::warn_if_mode_too_loose(&cfg.path);

    info!(
        path = %cfg.path.display(),
        group = %cfg.group,
        mode = format!("{:o}", cfg.mode),
        "Admin socket open at {} (group {}, mode {:o})",
        cfg.path.display(),
        cfg.group,
        cfg.mode
    );
    Ok(listener)
}

/// When a plugin started, from a heartbeat's time and whole seconds of uptime.
/// Those wander by a second or so from beat to beat, so the time held is kept
/// unless it moved further: only a restart changes it, as clients read a
/// change to mean.
fn started_at(
    was: Option<chrono::DateTime<chrono::Utc>>,
    beat: chrono::DateTime<chrono::Utc>,
    uptime_secs: u64,
) -> chrono::DateTime<chrono::Utc> {
    let now = beat - chrono::Duration::seconds(uptime_secs as i64);
    match was {
        Some(was) if (now - was).num_seconds().abs() <= 5 => was,
        _ => now,
    }
}

#[cfg(test)]
mod started_at_tests {
    use super::started_at;
    use chrono::{Duration, TimeZone, Utc};

    #[test]
    fn a_heartbeat_keeps_it_and_a_restart_moves_it() {
        let start =
            Utc.with_ymd_and_hms(2026, 11, 9, 15, 0, 0).unwrap() + Duration::milliseconds(400);
        let first = started_at(None, start + Duration::milliseconds(900), 0);
        // 30 s later, the beat's fraction differs and the uptime is truncated.
        let beat = start + Duration::milliseconds(30_100);
        assert_eq!(started_at(Some(first), beat, 29), first);
        let restart = start + Duration::seconds(600);
        assert_eq!(started_at(Some(first), restart, 0), restart);
    }
}

#[cfg(test)]
mod plugin_status_tests {
    use super::*;

    fn fat_record() -> PluginRecord {
        let mut r = PluginRecord::managed_seed(
            "plugin.ecowitt".into(),
            Some("/homecore/config/plugins/plugin.ecowitt.toml".into()),
            Some("/homecore/plugins/plugin.ecowitt/0.1.7/hc-ecowitt".into()),
            true,
            Some("0.1.7".into()),
        );
        r.status = "active".into();
        r.device_count = 9;
        r.restart_count = 4;
        r.supports_management = true;
        r.version = Some("0.1.7".into());
        r.log_level = Some("info".into());
        r.last_heartbeat = Some(chrono::Utc::now());
        r.uptime_started = Some(chrono::Utc::now());
        r.notices = vec![hc_types::PluginNotice::warning(
            "receiver_unreachable",
            "Bound to loopback.",
        )];
        // The bulk: a realistic descriptor/schema/manifest is kilobytes each.
        r.config_schema = Some(serde_json::json!({ "padding": "x".repeat(8000) }));
        r.config_descriptor = Some(serde_json::json!({ "padding": "y".repeat(8000) }));
        r
    }

    #[test]
    fn status_keeps_every_field_a_live_view_reads() {
        let slim = PluginStatus::from(&fat_record());
        assert_eq!(slim.plugin_id, "plugin.ecowitt");
        assert_eq!(slim.status, "active");
        assert_eq!(slim.device_count, 9);
        assert_eq!(slim.restart_count, 4);
        assert_eq!(slim.installed_version.as_deref(), Some("0.1.7"));
        assert_eq!(slim.log_level.as_deref(), Some("info"));
        assert!(slim.enabled && slim.managed && slim.supports_management);
        assert!(slim.last_heartbeat.is_some() && slim.uptime_started.is_some());
        assert!(slim.config_path.is_some());
        // Notices are the whole reason a client polls this at all.
        assert_eq!(slim.notices.len(), 1);
        assert_eq!(slim.notices[0].code, "receiver_unreachable");
    }

    #[test]
    fn status_drops_the_parts_that_never_change() {
        let json = serde_json::to_value(PluginStatus::from(&fat_record())).unwrap();
        let obj = json.as_object().unwrap();
        // Each of these has its own endpoint; re-sending them on every poll is
        // exactly the cost this type exists to avoid.
        for fat in [
            "capabilities",
            "config_schema",
            "config_descriptor",
            "binary_path",
        ] {
            assert!(
                !obj.contains_key(fat),
                "{fat} must not ride along on a poll"
            );
        }
    }

    #[test]
    fn status_is_dramatically_smaller_than_the_full_record() {
        let rec = fat_record();
        let fat = serde_json::to_string(&rec).unwrap().len();
        let slim = serde_json::to_string(&PluginStatus::from(&rec))
            .unwrap()
            .len();
        // Guards the point of the endpoint: if someone adds a heavy field to
        // PluginStatus, this fails rather than quietly undoing the saving.
        assert!(
            slim * 10 < fat,
            "slim {slim} bytes vs fat {fat} — the saving has been eroded"
        );
    }
}

#[cfg(test)]
mod plugin_state_tests {
    use super::*;

    #[test]
    fn parse_state_set_topic_matches_only_state_set() {
        assert_eq!(
            parse_plugin_state_set_topic("homecore/plugins/plugin.hue/state/set"),
            Some("plugin.hue")
        );
        assert_eq!(
            parse_plugin_state_set_topic("homecore/plugins/plugin.hue/state"),
            None
        );
        assert_eq!(
            parse_plugin_state_set_topic("homecore/plugins/plugin.hue/cmd"),
            None
        );
        assert_eq!(
            parse_plugin_state_set_topic("homecore/devices/x/state/set"),
            None
        );
    }

    #[tokio::test]
    async fn ingest_merges_and_returns_retained_republish() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();

        // Non-matching topic → Ok(None).
        assert!(
            ingest_plugin_state_set(&store, "homecore/plugins/p/state", b"{}")
                .await
                .unwrap()
                .is_none()
        );

        // First write establishes the doc; returns the retained republish target.
        let (topic, bytes) = ingest_plugin_state_set(
            &store,
            "homecore/plugins/plugin.hue/state/set",
            br#"{"app_key":"k1"}"#,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(topic, "homecore/plugins/plugin.hue/state");
        let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc, serde_json::json!({ "app_key": "k1" }));

        // Second write shallow-merges (adds a key, keeps the first).
        let (_t, bytes2) = ingest_plugin_state_set(
            &store,
            "homecore/plugins/plugin.hue/state/set",
            br#"{"published_ids":["a","b"]}"#,
        )
        .await
        .unwrap()
        .unwrap();
        let doc2: serde_json::Value = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(
            doc2,
            serde_json::json!({ "app_key": "k1", "published_ids": ["a", "b"] })
        );

        // Persisted durably.
        assert_eq!(
            store.plugin_state_get("plugin.hue").await.unwrap().unwrap(),
            doc2
        );

        // Bad payload on a matching topic → Err (the listener logs and drops it).
        assert!(ingest_plugin_state_set(
            &store,
            "homecore/plugins/plugin.hue/state/set",
            b"not json"
        )
        .await
        .is_err());
    }
}

/// One of two copies of a plugin stopping, a lone copy stopping, and
/// heartbeats from before there was a `stopping` field, through the
/// registry's listener as core runs it.
#[cfg(test)]
mod stopping_copy_tests {
    use super::*;
    use chrono::{Duration, Utc};
    use hc_types::event::Event;
    use hc_types::plugin_instance::PluginInstance;

    const ID: &str = "plugin.hue";

    fn beat(copy: &str, at: chrono::DateTime<Utc>, stopping: bool) -> Event {
        Event::PluginHeartbeat {
            timestamp: at,
            plugin_id: ID.into(),
            version: None,
            sdk_version: None,
            uptime_secs: Some(1),
            device_count: Some(if stopping { 99 } else { 4 }),
            notices: vec![],
            instance: PluginInstance {
                instance_id: (!copy.is_empty()).then(|| copy.to_string()),
                pid: Some(1),
                ..Default::default()
            },
            stopping,
        }
    }

    fn offline(at: chrono::DateTime<Utc>) -> Event {
        Event::PluginOffline {
            timestamp: at,
            plugin_id: ID.into(),
        }
    }

    struct Registry {
        bus: EventBus,
        plugins: Arc<RwLock<HashMap<String, PluginRecord>>>,
        changes: tokio::sync::broadcast::Receiver<Event>,
    }

    impl Registry {
        fn start() -> Self {
            let bus = EventBus::new(256);
            let plugins = Arc::new(RwLock::new(HashMap::new()));
            let changes = bus.subscribe();
            spawn_plugin_registry_listener(bus.clone(), plugins.clone());
            Self {
                bus,
                plugins,
                changes,
            }
        }

        /// Send `events` and wait until the listener has taken them all: a
        /// registration sent last is seen in the record.
        async fn send(&self, events: Vec<Event>) {
            let mark = Utc::now();
            for e in events {
                self.bus.publish(e).unwrap();
            }
            self.bus
                .publish(Event::PluginRegistered {
                    plugin_id: "plugin.mark".into(),
                    timestamp: mark,
                })
                .unwrap();
            for _ in 0..500 {
                let taken = self
                    .plugins
                    .read()
                    .await
                    .get("plugin.mark")
                    .is_some_and(|r| r.registered_at == mark);
                if taken {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            panic!("the registry did not take the events");
        }

        async fn status(&self) -> String {
            self.plugins.read().await[ID].status.clone()
        }

        /// The statuses announced for the plugin so far.
        fn announced(&mut self) -> Vec<String> {
            let mut out = Vec::new();
            while let Ok(e) = self.changes.try_recv() {
                if let Event::PluginStatusChanged {
                    plugin_id, status, ..
                } = e
                {
                    if plugin_id == ID {
                        out.push(status);
                    }
                }
            }
            out
        }
    }

    #[tokio::test]
    async fn one_of_two_copies_stopping_leaves_the_plugin_active() {
        let mut r = Registry::start();
        let t = Utc::now();
        let s = Duration::seconds;
        r.send(vec![
            beat("aaaa", t - s(60), false),
            beat("bbbb", t - s(50), false),
            beat("aaaa", t - s(2), false),
            beat("bbbb", t - s(1), false),
            beat("aaaa", t, true),
            offline(t),
        ])
        .await;
        assert_eq!(r.status().await, "active");
        assert!(!r.announced().contains(&"offline".to_string()));
        // What the leaving copy said last is not taken.
        let rec = r.plugins.read().await[ID].clone();
        assert_eq!(rec.device_count, 4);
        assert_eq!(rec.last_heartbeat, Some(t - s(1)));

        // The other copy then stops too: offline at once.
        r.send(vec![beat("bbbb", t + s(5), true), offline(t + s(5))])
            .await;
        assert_eq!(r.status().await, "offline");
        assert_eq!(r.announced(), ["offline"]);
    }

    #[tokio::test]
    async fn a_lone_copy_stopping_goes_offline_at_once() {
        let mut r = Registry::start();
        let t = Utc::now();
        r.send(vec![
            beat("aaaa", t - Duration::seconds(30), false),
            beat("aaaa", t, true),
            offline(t),
        ])
        .await;
        assert_eq!(r.status().await, "offline");
        assert_eq!(r.announced(), ["offline"]);
        let rec = r.plugins.read().await[ID].clone();
        assert_eq!(rec.last_heartbeat, Some(t - Duration::seconds(30)));

        // A stopping beat is no sign of life: an offline plugin stays so.
        r.send(vec![beat("aaaa", t + Duration::seconds(1), true)])
            .await;
        assert_eq!(r.status().await, "offline");
        assert!(r.announced().is_empty());
    }

    #[tokio::test]
    async fn a_stopping_beat_from_a_copy_never_heard_from_is_harmless() {
        let mut r = Registry::start();
        let t = Utc::now();
        // Before anything else is known of the plugin: no record is made.
        r.send(vec![beat("zzzz", t, true)]).await;
        assert!(!r.plugins.read().await.contains_key(ID));

        // With one copy running: the stranger's goodbye does not take the
        // plugin offline, and the copy that runs is not forgotten.
        r.send(vec![
            beat("aaaa", t, false),
            beat("zzzz", t, true),
            offline(t),
        ])
        .await;
        assert_eq!(r.status().await, "active");
        // And one with no instance id at all.
        r.send(vec![beat("", t, true), offline(t)]).await;
        assert_eq!(r.status().await, "active");
        assert!(!r.announced().contains(&"offline".to_string()));
    }

    /// An SDK from before the field: its heartbeats have no `stopping`, and
    /// its goodbye is the `offline` alone. As it always was, also with two
    /// copies: the plugin reads offline until the other copy's next beat.
    #[tokio::test]
    async fn a_goodbye_without_a_stopping_beat_is_as_it_was() {
        let old: Event = serde_json::from_value(serde_json::json!({
            "type": "plugin_heartbeat",
            "timestamp": Utc::now(),
            "plugin_id": ID,
            "version": null,
            "sdk_version": null,
            "uptime_secs": 1,
            "device_count": 4,
        }))
        .unwrap();
        assert!(matches!(
            old,
            Event::PluginHeartbeat {
                stopping: false,
                ..
            }
        ));
        let mut r = Registry::start();
        let t = Utc::now();
        r.send(vec![
            beat("aaaa", t - Duration::seconds(2), false),
            beat("bbbb", t - Duration::seconds(1), false),
            offline(t),
        ])
        .await;
        assert_eq!(r.status().await, "offline");
        r.send(vec![beat("bbbb", t + Duration::seconds(20), false)])
            .await;
        assert_eq!(r.status().await, "active");
        assert_eq!(r.announced(), ["offline", "active"]);

        // A stopping beat long before an unrelated `offline` (a Last Will,
        // say) does not cover it.
        r.send(vec![
            beat("aaaa", t + Duration::seconds(21), true),
            offline(t + Duration::seconds(60)),
        ])
        .await;
        assert_eq!(r.status().await, "offline");
    }
}
