//! The shape of `homecore.toml`.
//!
//! Lifted out of `src/main.rs` unchanged. It lived in the binary crate, which
//! meant nothing else in the workspace could see it — including `hc-api`,
//! which serves `GET/PUT /system/config` and now needs to describe these
//! sections rather than hand the operator a text box. Moving it is the
//! prerequisite for that; the structs themselves are untouched apart from
//! visibility.
//!
//! See `claude-notes/plans/system_config_descriptor.md`.

/// `homecore.toml` described in the config-descriptor vocabulary, so a client
/// renders it with the renderer it already has for plugins.
#[cfg(feature = "descriptor")]
pub mod descriptor;

use hc_influx::InfluxConfig;
use hc_logging::LoggingConfig;
use hc_notify::ChannelConfig;
use serde::Deserialize;
use std::path::Path;

/// Resolve a path string field:
///   - empty string  → `{base}/{relative_default}`
///   - relative path → `{base}/{path}`
///   - absolute path → unchanged
pub fn resolve_path(field: &mut String, base: &Path, relative_default: &str) {
    if field.is_empty() {
        *field = base.join(relative_default).to_string_lossy().into_owned();
    } else if !Path::new(field.as_str()).is_absolute() {
        *field = base.join(field.as_str()).to_string_lossy().into_owned();
    }
}

/// Resolve an optional path string: only touches it when Some and relative.
pub fn resolve_opt_path(field: &mut Option<String>, base: &Path) {
    if let Some(p) = field {
        if !Path::new(p.as_str()).is_absolute() {
            *field = Some(base.join(p.as_str()).to_string_lossy().into_owned());
        }
    }
}

/// Top-level config shape (subset — just what main.rs needs to parse).
#[derive(Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AppConfig {
    #[serde(default)]
    pub server: ServerSection,
    #[serde(default)]
    pub broker: BrokerSection,
    #[serde(default)]
    pub location: LocationSection,
    #[serde(default)]
    pub storage: StorageSection,
    #[serde(default)]
    pub profiles: ProfilesSection,
    #[serde(default)]
    pub rules: RulesSection,
    #[serde(default)]
    pub auth: AuthSection,
    #[serde(default)]
    pub notify: NotifySection,
    #[serde(default)]
    pub startup: StartupSection,
    #[serde(default)]
    pub shutdown: ShutdownConfig,
    #[serde(default)]
    pub scheduler: SchedulerSection,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub web_admin: WebAdminSection,
    #[serde(default)]
    pub plugins: Vec<PluginEntry>,
    #[serde(default)]
    pub calendars: CalendarsSection,
    #[serde(default)]
    pub battery: BatterySection,
    #[serde(default)]
    pub alerts: AlertsSection,
    #[serde(default)]
    pub backup: BackupSection,
    #[serde(default)]
    pub influx: InfluxConfig,
    #[serde(default)]
    pub metrics: MetricsSection,
    #[serde(default)]
    pub registry: RegistrySection,
    /// `[[sources]]`: other plugin sources, beside homeCore's own registry.
    #[serde(default)]
    pub sources: Vec<SourceSection>,
    #[serde(default)]
    pub plugin_runtimes: PluginRuntimesSection,
}

/// `[registry]` — the remote signed plugin registry. Both fields must be set to
/// enable browse + registry-install; otherwise those endpoints return 503.
#[derive(Deserialize, Default, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RegistrySection {
    /// URL (or local path / `file://`) of the signed `index.json`.
    #[serde(default)]
    pub url: Option<String>,
    /// Base64-encoded ed25519 public key that signs the index.
    #[serde(default)]
    pub public_key: Option<String>,
}

/// `[[sources]]`: a plugin source beside homeCore's own registry, written here
/// in place of adding it in Settings, Plugins, Sources. A source is a signed
/// list of plugins at an https address. homeCore does not review what a
/// source lists. One written here is changed here, not in the app.
#[derive(Deserialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SourceSection {
    /// The source's address (https), or that of its `index.json`.
    pub url: String,
    /// The name it is shown by. Absent: the one the source gives itself.
    #[serde(default)]
    pub name: Option<String>,
    /// The source's key (base64 of 32 bytes, as its `pubkey.txt`). Only a
    /// list signed with it is used.
    pub public_key: String,
    /// Off: nothing from it is listed or installed.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// `[plugin_runtimes]` — container-hosted plugins written in other languages.
///
/// A runtime is a container the operator runs; homeCore never manages it. An
/// admin adds one in Settings, which makes its login and shows the key to paste
/// into it. See `docs/pluginRuntimesPlan.md`.
///
/// Older files may still carry `mode`, `whitelist_only` and the pending and
/// denial limits from when runtimes asked to join. They are ignored.
#[derive(Deserialize, Clone, Debug)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginRuntimesSection {
    /// Master switch. Off means the runtime endpoints 404: a deployment that
    /// will never host a runtime should not carry the surface.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for PluginRuntimesSection {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl AppConfig {
    /// Fill in any empty/relative path fields using `base_dir` as the root.
    /// Called after loading the TOML file so explicit absolute paths in config
    /// are always honoured; only unset (empty) or relative paths are resolved.
    pub fn resolve_paths(&mut self, base: &Path) {
        self.storage.resolve(base);
        self.profiles.resolve(base);
        self.rules.resolve(base);
        self.broker.resolve(base);
        self.logging.resolve_paths(base);
        self.calendars.resolve(base);
        for plugin in &mut self.plugins {
            plugin.resolve(base);
        }
    }
}

/// A single `[[plugins]]` entry — a plugin binary homeCore will spawn and
/// supervise.
#[derive(Deserialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PluginEntry {
    /// Identifier used in log messages (e.g. "plugin.yolink").
    pub id: String,
    /// Path to the compiled plugin binary.
    /// Relative paths are resolved against base_dir.
    pub binary: String,
    /// Path to the plugin's config file, passed as its first argument.
    /// Relative paths are resolved against base_dir.
    pub config: String,
    /// Set to false to disable this plugin without removing the entry.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// MQTT topic branches outside `homecore/` this plugin owns (`espresense`
    /// → `espresense/#`), for devices that speak only their own topics. Set
    /// by whoever installs it: from the package, or here for a listed one.
    #[serde(default)]
    pub topics: Vec<String>,
}

pub fn default_true() -> bool {
    true
}

impl PluginEntry {
    pub fn resolve(&mut self, base: &Path) {
        resolve_path(&mut self.binary, base, "");
        resolve_path(&mut self.config, base, "");
    }
}

/// `[rules]` section of homecore.toml.
#[derive(Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RulesSection {
    /// Directory containing per-rule TOML files.
    /// Default: `{base_dir}/rules`
    #[serde(default)]
    pub dir: String,
}

impl RulesSection {
    pub fn resolve(&mut self, base: &Path) {
        resolve_path(&mut self.dir, base, "rules");
    }
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ServerSection {
    #[serde(default = "default_server_host")]
    pub host: String,
    #[serde(default = "default_server_port")]
    pub port: u16,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            host: default_server_host(),
            port: default_server_port(),
        }
    }
}

pub fn default_server_host() -> String {
    "0.0.0.0".into()
}
pub fn default_server_port() -> u16 {
    8080
}

/// `[backup]` section of homecore.toml — backups homeCore makes by itself.
#[derive(Deserialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BackupSection {
    /// Make one this often, in hours. Default 24 (daily); 0 only when asked.
    #[serde(default = "default_backup_every_hours")]
    pub every_hours: u32,
    /// How many to keep; older ones are deleted. Default 7.
    #[serde(default = "default_backup_keep")]
    pub keep: u32,
    /// Where they're kept; relative to homeCore's home. Default `backups`.
    #[serde(default = "default_backup_dir")]
    pub dir: String,
}

impl Default for BackupSection {
    fn default() -> Self {
        Self {
            every_hours: default_backup_every_hours(),
            keep: default_backup_keep(),
            dir: default_backup_dir(),
        }
    }
}

pub fn default_backup_every_hours() -> u32 {
    24
}
pub fn default_backup_keep() -> u32 {
    7
}
pub fn default_backup_dir() -> String {
    "backups".into()
}

/// `[alerts]` section of homecore.toml — what homeCore does with the alerts
/// it raises itself.
#[derive(Deserialize, Clone, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AlertsSection {
    /// A notification channel (or `all`) told when a built-in alert — wet,
    /// smoke, jammed, offline — is raised. Unset: shown, not sent. A low
    /// battery is `[battery]`'s, and a time rule names its own.
    #[serde(default)]
    pub notify_channel: Option<String>,
    /// Minutes with no word from any of a plugin's devices, while homeCore
    /// sent them commands, before the plugin counts as `silent`. Unset: 30.
    #[serde(default)]
    pub plugin_silent_after_mins: Option<u32>,
}

/// `[battery]` section of homecore.toml — drives the battery watcher.
#[derive(Deserialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BatterySection {
    /// Battery percentage at or below which the latch engages.
    #[serde(default = "default_battery_threshold")]
    pub threshold_pct: f64,
    /// Recovery band added to threshold to clear the latch.
    #[serde(default = "default_battery_recover")]
    pub recover_band_pct: f64,
    /// Optional hc-notify channel for the built-in notification shortcut.
    /// Leave unset to disable the shortcut (rules-engine still receives the
    /// `device.battery_low` events either way).
    #[serde(default)]
    pub notify_channel: Option<String>,
    /// When true and `notify_channel` is set, recovery edges also notify.
    #[serde(default)]
    pub notify_on_recovered: bool,
}

impl Default for BatterySection {
    fn default() -> Self {
        Self {
            threshold_pct: default_battery_threshold(),
            recover_band_pct: default_battery_recover(),
            notify_channel: None,
            notify_on_recovered: false,
        }
    }
}

pub fn default_battery_threshold() -> f64 {
    20.0
}
pub fn default_battery_recover() -> f64 {
    5.0
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StorageSection {
    /// Path to the redb state database.
    /// Default: `{base_dir}/data/state.redb`
    #[serde(default)]
    pub state_db_path: String,
    /// Path to the SQLite history database.
    /// Default: `{base_dir}/data/history.db`
    #[serde(default)]
    pub history_db_path: String,
    /// Days of device state history to keep. Older rows are deleted at
    /// startup and then about once an hour.
    ///
    /// Default 30. `0` keeps history forever, and so does a value too large
    /// for its cutoff date to exist. Read at startup: a change applies after
    /// a restart.
    #[serde(default = "default_history_retention_days")]
    pub history_retention_days: u32,
}

impl Default for StorageSection {
    fn default() -> Self {
        Self {
            state_db_path: String::new(),
            history_db_path: String::new(),
            history_retention_days: default_history_retention_days(),
        }
    }
}

pub fn default_history_retention_days() -> u32 {
    30
}

impl StorageSection {
    pub fn resolve(&mut self, base: &Path) {
        resolve_path(&mut self.state_db_path, base, "data/state.redb");
        resolve_path(&mut self.history_db_path, base, "data/history.db");
    }
}

#[derive(Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProfilesSection {
    /// Directory containing ecosystem profile TOML files (Shelly, Tasmota, etc.).
    /// Default: `{base_dir}/config/profiles`
    #[serde(default)]
    pub dir: String,
}

impl ProfilesSection {
    pub fn resolve(&mut self, base: &Path) {
        resolve_path(&mut self.dir, base, "config/profiles");
    }
}

/// `[broker]` section of homecore.toml.
#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BrokerSection {
    #[serde(default = "default_broker_host")]
    pub host: String,
    #[serde(default = "default_broker_port")]
    pub port: u16,
    /// MQTT v5 listener port. Default 1884; `0` turns it off.
    #[serde(default = "default_broker_v5_port")]
    pub v5_port: Option<u16>,
    pub tls_port: Option<u16>,
    /// Path to TLS certificate file.  Relative paths are resolved against
    /// base_dir; absolute paths are used as-is.
    pub cert_path: Option<String>,
    /// Path to TLS private key file.  Same resolution rules as cert_path.
    pub key_path: Option<String>,
    /// Per-client credentials.  When any entries are present the broker
    /// requires authentication on all connections.
    #[serde(default)]
    pub clients: Vec<ClientAclConfig>,
    /// An external broker (Mosquitto, EMQX) to use instead of the embedded
    /// one, as `mqtt://host:port` (the port defaults to 1883). When it is set
    /// the embedded broker isn't started, so `host`, `port`, `v5_port` and the
    /// TLS listener are unused. `clients` still gives core its own
    /// `internal.core` login, and is what `hc-cli broker
    /// generate-mosquitto-config` writes the broker's ACL from.
    #[serde(default)]
    pub external_url: Option<String>,
}

impl Default for BrokerSection {
    fn default() -> Self {
        Self {
            host: default_broker_host(),
            port: default_broker_port(),
            v5_port: default_broker_v5_port(),
            tls_port: None,
            cert_path: None,
            key_path: None,
            clients: vec![],
            external_url: None,
        }
    }
}

impl BrokerSection {
    pub fn resolve(&mut self, base: &Path) {
        resolve_opt_path(&mut self.cert_path, base);
        resolve_opt_path(&mut self.key_path, base);
    }

    /// `external_url` as a host and port, or `None` for the embedded broker.
    /// A blank value counts as unset. TLS (`mqtts://`) is refused: core's own
    /// MQTT client doesn't speak it.
    pub fn external(&self) -> Result<Option<(String, u16)>, String> {
        let Some(url) = self
            .external_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        else {
            return Ok(None);
        };
        let rest = if let Some(r) = url
            .strip_prefix("mqtt://")
            .or_else(|| url.strip_prefix("tcp://"))
        {
            r
        } else if url.starts_with("mqtts://") || url.starts_with("ssl://") {
            return Err(format!(
                "[broker] external_url = \"{url}\": TLS to an external broker isn't supported; \
                 use mqtt:// on a trusted network or a local TLS-terminating proxy"
            ));
        } else if url.contains("://") {
            return Err(format!(
                "[broker] external_url = \"{url}\": expected mqtt://host:port"
            ));
        } else {
            url
        };
        let rest = rest.trim_end_matches('/');
        let (host, port) = match rest.strip_prefix('[') {
            // [v6]:port or [v6]
            Some(v6) => {
                let (h, tail) = v6
                    .split_once(']')
                    .ok_or_else(|| format!("[broker] external_url = \"{url}\": unclosed ["))?;
                (h.to_string(), tail.strip_prefix(':'))
            }
            None => match rest.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p)),
                None => (rest.to_string(), None),
            },
        };
        if host.is_empty() || host.contains('/') {
            return Err(format!(
                "[broker] external_url = \"{url}\": expected mqtt://host:port"
            ));
        }
        let port =
            match port {
                None => 1883,
                Some(p) => p.parse::<u16>().ok().filter(|p| *p != 0).ok_or_else(|| {
                    format!("[broker] external_url = \"{url}\": bad port \"{p}\"")
                })?,
            };
        Ok(Some((host, port)))
    }
}

pub fn default_broker_host() -> String {
    "0.0.0.0".into()
}
pub fn default_broker_v5_port() -> Option<u16> {
    Some(1884)
}
pub fn default_broker_port() -> u16 {
    1883
}

/// A single `[[broker.clients]]` entry.
#[derive(Deserialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ClientAclConfig {
    pub id: String,
    pub password: String,
    #[serde(default)]
    pub allow_pub: Vec<String>,
    #[serde(default)]
    pub allow_sub: Vec<String>,
}

#[derive(Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NotifySection {
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
}

/// `[startup]` section of homecore.toml.
#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StartupSection {
    /// Seconds to wait after launch before publishing initial mode states.
    ///
    /// Plugins need time to connect and subscribe to their cmd topics.
    /// If a rule fires during this window (e.g. mode_night already on at
    /// restart) and the target plugin hasn't subscribed yet, the command is
    /// silently dropped.  Increase this value if you have plugins with long
    /// startup times.  Default: 10 s.
    #[serde(default = "default_startup_delay")]
    pub plugin_ready_delay_secs: u64,
}

pub fn default_startup_delay() -> u64 {
    10
}

impl Default for StartupSection {
    fn default() -> Self {
        Self {
            plugin_ready_delay_secs: default_startup_delay(),
        }
    }
}

/// `[shutdown]` section of homecore.toml.
#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ShutdownConfig {
    /// Seconds to wait for in-flight rule action tasks to finish during graceful
    /// shutdown before forcing a stop.  Default: 10 s.
    #[serde(default = "default_drain_timeout")]
    pub drain_timeout_secs: u64,
}

pub fn default_drain_timeout() -> u64 {
    10
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        Self {
            drain_timeout_secs: default_drain_timeout(),
        }
    }
}

/// `[web_admin]` section of homecore.toml.
#[derive(Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WebAdminSection {
    /// Enable the built-in admin UI served by homeCore.
    ///
    /// When enabled, homeCore serves the pre-built Leptos/WASM admin UI
    /// as static files and preserves the API under `/api/v1`.
    /// Requires `dist_path` to point to a valid `trunk build` output directory.
    #[serde(default)]
    pub enabled: bool,

    /// Path to the Leptos UI build output directory (trunk build --release).
    /// Relative paths are resolved against base_dir.
    /// Required when enabled = true.
    #[serde(default)]
    pub dist_path: Option<String>,
}

/// `[calendars]` section of homecore.toml.
#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CalendarsSection {
    /// Directory containing `.ics` calendar files.
    /// Default: `{base_dir}/config/calendars`
    #[serde(default)]
    pub dir: String,
    /// How many days forward to expand recurring events.  Default: 400.
    #[serde(default = "default_expansion_days")]
    pub expansion_days: u32,
}

pub fn default_expansion_days() -> u32 {
    400
}

impl Default for CalendarsSection {
    fn default() -> Self {
        Self {
            dir: String::new(),
            expansion_days: default_expansion_days(),
        }
    }
}

impl CalendarsSection {
    pub fn resolve(&mut self, base: &Path) {
        resolve_path(&mut self.dir, base, "config/calendars");
    }
}

/// `[scheduler]` section of homecore.toml.
#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SchedulerSection {
    /// How many minutes back from startup to search for missed time-based
    /// triggers (SunEvent and TimeOfDay).  Any rule whose scheduled time falls
    /// within `(now - window, now]` is fired immediately on startup so that a
    /// brief process restart does not silently skip an automation.
    ///
    /// Set to 0 to disable catch-up entirely.  Default: 15.
    #[serde(default = "default_catchup_window")]
    pub catchup_window_minutes: u32,
}

pub fn default_catchup_window() -> u32 {
    15
}

impl Default for SchedulerSection {
    fn default() -> Self {
        Self {
            catchup_window_minutes: default_catchup_window(),
        }
    }
}

/// A field left out takes its default, as a section left out does: setting the
/// temperature unit on a config with no `[location]` wrote one holding only
/// `temperature_unit`, which then failed to load, and homeCore started on
/// defaults for everything.
#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct LocationSection {
    pub latitude: f64,
    pub longitude: f64,
    /// IANA zone name (e.g. `"America/New_York"`). Drives every
    /// user-facing timestamp — log file/stderr output, console-style
    /// API endpoints, mode-manager "what time is it locally" checks.
    /// Storage stays UTC. Falls back to UTC when unset or unparseable;
    /// the parse error is logged at startup so a typo is visible
    /// without reading the source.
    #[serde(default)]
    pub timezone: Option<String>,
    /// The household's temperature unit, `"°C"` or `"°F"` (`"C"`, `"F"`,
    /// `"celsius"`, `"fahrenheit"` are read too). What server-side text —
    /// notifications, alert messages — shows a temperature in. Devices and
    /// rules stay °C; a person's own setting in the app still wins there.
    /// Unset or unreadable is °C, and an unreadable value is logged at startup.
    #[serde(default)]
    pub temperature_unit: Option<String>,
}

impl Default for LocationSection {
    fn default() -> Self {
        Self {
            latitude: 38.9072,
            longitude: -77.0369,
            timezone: None,
            temperature_unit: None,
        }
    }
}

/// `[metrics]` section — gates `GET /api/v1/metrics` by source IP.
///
/// Prometheus scrapers can't easily set Authorization headers, so the
/// metrics endpoint is gated by network identity instead. The whitelist
/// defaults to empty, which means **no IPs are allowed** — operators must
/// explicitly list the scrape source(s) before metrics become reachable.
///
/// This is deliberate and is not going to be auto-discovered from the host's
/// interfaces. Metrics expose device counts, rule counts, and plugin health;
/// defaulting them open to whatever subnet the machine happens to sit on would
/// widen the attack surface silently, and "it worked without me configuring it"
/// is exactly how an endpoint ends up exposed on a network nobody audited.
/// Opening it stays an explicit act.
#[derive(Deserialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MetricsSection {
    /// IP addresses or CIDR ranges allowed to scrape `/api/v1/metrics`.
    /// Both IPv4 and IPv6 are supported.
    /// Example: `whitelist = ["127.0.0.1/32", "10.0.0.0/24"]`.
    ///
    /// Empty (the default) means the endpoint returns 403 to every caller. It
    /// says so at startup, and the 403 body names the exact CIDR line to add.
    #[serde(default)]
    pub whitelist: Vec<String>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AuthSection {
    /// HMAC-SHA256 secret for signing JWTs. **Deprecated** — prefer leaving
    /// this unset and letting the core manage `jwt_secret_file` automatically.
    /// If set, takes precedence over `jwt_secret_file` and emits a warning.
    pub jwt_secret: Option<String>,
    /// Path to a file holding the persistent JWT HS256 secret. When unset,
    /// defaults to `<parent-of-state_db_path>/jwt_secret`. The file is
    /// auto-generated with 0600 perms on first startup and re-used across
    /// restarts so issued tokens survive reboots.
    #[serde(default)]
    pub jwt_secret_file: Option<std::path::PathBuf>,
    #[serde(default = "default_expiry")]
    pub token_expiry_hours: u64,
    /// Refresh-token lifetime in days. A successful login also returns a
    /// long-lived refresh token; each `/auth/refresh` call rotates it.
    /// Default: 30 days.
    #[serde(default = "default_refresh_days")]
    pub refresh_token_expiry_days: u64,
    /// How many days of audit-log history to keep. Entries older than this
    /// are pruned by a background task that runs every 6 hours.
    /// Default: 365 days.
    #[serde(default = "default_audit_retention_days")]
    pub audit_retention_days: u64,
    /// IP addresses or CIDR ranges that may access all API endpoints without
    /// a JWT.  Requests from these addresses receive full Admin access.
    /// Parsed as standard CIDR notation.  Both IPv4 and IPv6 are supported.
    /// Example: ["127.0.0.1/32", "::1/128", "192.168.1.0/24"]
    ///
    /// **Deprecated** — prefer `[auth.admin_uds]` for same-host admin
    /// tooling. This option will be removed in a future release.
    #[serde(default)]
    pub whitelist: Vec<String>,
    /// Addresses or CIDR ranges of the reverse proxies and UI servers that
    /// sign people in on their behalf. Only a request from one of these has
    /// its `X-Forwarded-For` header read, and only to count sign-in tries
    /// per caller instead of per proxy: the caller is the right-most entry
    /// that is not itself a trusted proxy. It grants nothing: not sign-in,
    /// not `whitelist` access.
    /// Example: ["127.0.0.1", "172.18.0.0/16"]
    ///
    /// Empty (the default): the header is never read, and everyone signing
    /// in through one proxy shares that proxy's five tries a minute.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    /// Admin-only Unix domain socket listener for `hc-cli` and other
    /// same-host admin tooling. Replaces the CIDR whitelist.
    #[serde(default)]
    pub admin_uds: AdminUdsSection,
    /// Path where the auto-generated initial admin password is written
    /// the first time homeCore boots with no users in the store. Set to
    /// the empty string to disable file output (password is still
    /// printed to logs).
    ///
    /// Defaults to `<parent-of-state_db_path>/INITIAL_ADMIN_PASSWORD`,
    /// 0600. The file should be deleted by the operator after first
    /// login; homeCore does NOT re-write it on subsequent boots.
    #[serde(default)]
    pub initial_admin_password_file: Option<std::path::PathBuf>,
}

#[derive(Deserialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AdminUdsSection {
    #[serde(default)]
    pub enabled: bool,
    /// Default: `/run/homecore/admin.sock`.
    #[serde(default = "default_admin_uds_path")]
    pub path: String,
    /// POSIX group that owns the socket. Members of this group can connect.
    #[serde(default = "default_admin_uds_group")]
    pub group: String,
    /// Mode for the socket file, as an octal string (e.g. "0660").
    #[serde(default = "default_admin_uds_mode")]
    pub mode: String,
    /// Extra UIDs allowed to connect. The process UID is always allowed.
    #[serde(default)]
    pub allowed_uids: Vec<u32>,
}

pub fn default_admin_uds_path() -> String {
    "/run/homecore/admin.sock".into()
}
pub fn default_admin_uds_group() -> String {
    "homecore-admin".into()
}
pub fn default_admin_uds_mode() -> String {
    "0660".into()
}

impl Default for AdminUdsSection {
    fn default() -> Self {
        Self {
            enabled: false,
            path: default_admin_uds_path(),
            group: default_admin_uds_group(),
            mode: default_admin_uds_mode(),
            allowed_uids: vec![],
        }
    }
}

pub fn default_expiry() -> u64 {
    24
}

pub fn default_refresh_days() -> u64 {
    30
}

pub fn default_audit_retention_days() -> u64 {
    365
}

impl Default for AuthSection {
    fn default() -> Self {
        Self {
            jwt_secret: None,
            jwt_secret_file: None,
            token_expiry_hours: 24,
            refresh_token_expiry_days: 30,
            audit_retention_days: 365,
            whitelist: vec![],
            trusted_proxies: vec![],
            admin_uds: AdminUdsSection::default(),
            initial_admin_password_file: None,
        }
    }
}

#[cfg(test)]
mod external_broker_tests {
    use super::BrokerSection;

    fn ext(url: &str) -> Result<Option<(String, u16)>, String> {
        BrokerSection {
            external_url: Some(url.into()),
            ..BrokerSection::default()
        }
        .external()
    }

    #[test]
    fn an_external_broker_is_read_as_host_and_port() {
        assert_eq!(BrokerSection::default().external(), Ok(None));
        assert_eq!(ext("  "), Ok(None));
        assert_eq!(
            ext("mqtt://mosquitto:1883"),
            Ok(Some(("mosquitto".into(), 1883)))
        );
        assert_eq!(
            ext("mqtt://192.168.1.20"),
            Ok(Some(("192.168.1.20".into(), 1883)))
        );
        assert_eq!(
            ext("tcp://broker.local:1884/"),
            Ok(Some(("broker.local".into(), 1884)))
        );
        assert_eq!(ext("broker:1885"), Ok(Some(("broker".into(), 1885))));
        assert_eq!(
            ext("mqtt://[fd00::5]:1883"),
            Ok(Some(("fd00::5".into(), 1883)))
        );
    }

    #[test]
    fn a_broker_address_core_cant_use_is_refused() {
        for bad in [
            "mqtts://broker:8883",
            "http://broker:1883",
            "mqtt://broker:0",
            "mqtt://broker:port",
            "mqtt://:1883",
            "mqtt://[fd00::5",
        ] {
            assert!(ext(bad).is_err(), "{bad}");
        }
    }
}
